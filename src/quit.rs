//! 全程只問一個問題。所有視窗都同意、下載也確認過，才真正結束。
//! 中途取消時不必重建分頁，表單、捲動位置和私密視窗都還在。

use crate::app::{App, Shared};
use crate::{UserEvent, bookmark_dialogs, dialogs, downloads, page};
use dispatch2::DispatchQueue;
use objc2::ffi::class_addMethod;
use objc2::runtime::{AnyClass, AnyObject, Imp, MessageReceiver, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_app_kit::{NSApplication, NSApplicationTerminateReply as Reply};
use std::cell::{Cell, OnceCell};
use std::collections::HashSet;
use std::rc::{Rc, Weak};
use wry::WebViewExtMacOS;

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    #[default]
    Idle,
    Page(u64),
    Downloads,
    Finishing,
}

#[derive(Default)]
pub struct Plan {
    checked: HashSet<u64>,
    warned: HashSet<u64>,
}

impl Shared {
    pub fn checking_quit(&self) -> bool {
        self.quit_stage.get() != Stage::Idle
    }
}

impl App {
    pub fn begin_quit(&mut self, last_window_checked: bool) {
        if self.shared.checking_quit() {
            return;
        }
        // 已經有 ⌘W 或換頁的問題時，不能把那次的回答當成同意結束。
        if self.windows.iter().any(|w| w.tabs.iter().any(|t| t.page.leaving.undecided())) {
            self.finish_quit(false);
            return;
        }
        downloads::dismiss_asking();
        if last_window_checked {
            self.quit_plan.checked.extend(self.windows[0].tabs.iter().map(|t| t.id));
        }
        self.check_next();
    }

    pub fn quit_answer(&mut self, stage: Stage, yes: bool) {
        if self.shared.quit_stage.get() != stage {
            return;
        }
        if yes {
            self.check_next();
        } else {
            self.finish_quit(false);
        }
    }

    fn check_next(&mut self) {
        // 等待回答時可能又開了分頁或開始了下載。只略過這一輪已查過的編號。
        for w in &mut self.windows {
            for i in 0..w.tabs.len() {
                let id = w.tabs[i].id;
                if !self.quit_plan.checked.insert(id) {
                    continue;
                }
                self.shared.quit_stage.set(Stage::Page(id));
                if !w.may_close(i) {
                    return;
                }
            }
        }
        let open: HashSet<_> = self.shared.downloads.borrow().items.iter()
            .filter(|d| d.state.is_open()).map(|d| d.id).collect();
        if open.is_subset(&self.quit_plan.warned) {
            return self.finish_quit(true);
        }
        let count = open.len();
        self.quit_plan.warned = open;
        self.shared.quit_stage.set(Stage::Downloads);
        let w = self.active();
        w.focus_for_quit();
        if let Some(view) = w.active_view() {
            dialogs::close_for(page::address(&view.webview()), w.ns_window());
        }
        bookmark_dialogs::cancel(w.ns_window());
        let proxy = w.proxy.clone();
        let mtm = MainThreadMarker::new().expect("主執行緒");
        dialogs::confirm_quit(w.ns_window(), count, mtm, move |yes| {
            let _ = proxy.send_event(UserEvent::QuitAnswer(Stage::Downloads, yes));
        });
    }

    fn finish_quit(&mut self, yes: bool) {
        self.quit_plan = Plan::default();
        self.shared.quit_stage.set(if yes { Stage::Finishing } else { Stage::Idle });
        if SYSTEM_PENDING.replace(false) {
            // 同意時 AppKit 會同步呼叫 applicationWillTerminate:，讓 tao 送出 LoopDestroyed。
            // 等本次事件處理完才回覆，避免重入主迴圈；取消登出也必須明確回覆。
            DispatchQueue::main().exec_async(move || {
                let mtm = MainThreadMarker::new().expect("主執行緒");
                NSApplication::sharedApplication(mtm).replyToApplicationShouldTerminate(yes);
            });
        } else if yes {
            self.shared.quitting.set(true);
        }
    }
}

impl crate::Browser {
    pub fn focus_for_quit(&mut self) {
        if self.window.is_minimized() {
            self.window.set_minimized(false);
        }
        self.window.set_focus();
        self.focused_at = std::time::Instant::now();
    }
}

thread_local! {
    static SHARED: OnceCell<Weak<Shared>> = const { OnceCell::new() };
    static SYSTEM_PENDING: Cell<bool> = const { Cell::new(false) };
}

/// Dock 結束、登出和關機都經過 NSApplicationDelegate。只補上 tao 沒有的
/// applicationShouldTerminate:，保留它原本的開啟網址與結束存檔處理。
pub fn install(shared: &Rc<Shared>, mtm: MainThreadMarker) {
    let app = NSApplication::sharedApplication(mtm);
    let delegate = app.delegate().expect("tao 的 NSApplicationDelegate");
    let object: &AnyObject = (*delegate).as_ref();
    let class = object.class();
    let selector = sel!(applicationShouldTerminate:);
    // SAFETY: Objective-C 的回傳型別是 NSUInteger（64 位元），參數是 self、_cmd、NSApplication。
    type Callback = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut NSApplication) -> Reply;
    let imp = unsafe { std::mem::transmute::<Callback, Imp>(should_terminate) };
    let added = class.instance_method(selector).is_none()
        && unsafe { class_addMethod(class as *const AnyClass as *mut AnyClass, selector, imp, c"Q@:@".as_ptr()) }.as_bool();
    if added {
        SHARED.with(|s| s.set(Rc::downgrade(shared)).expect("只安裝一次"));
        app.setDelegate(Some(&delegate));
    } else {
        eprintln!("[quit] 無法安裝系統結束前確認");
    }
}

unsafe extern "C-unwind" fn should_terminate(_: *mut AnyObject, _: Sel, _: *mut NSApplication) -> Reply {
    let Some(shared) = SHARED.with(|s| s.get().and_then(Weak::upgrade)) else { return Reply::TerminateNow };
    if shared.quit_stage.get() == Stage::Finishing {
        return Reply::TerminateNow;
    }
    if !SYSTEM_PENDING.replace(true) && !shared.checking_quit() && shared.proxy.send_event(UserEvent::Quit).is_err() {
        SYSTEM_PENDING.set(false);
        return Reply::TerminateCancel;
    }
    Reply::TerminateLater
}
