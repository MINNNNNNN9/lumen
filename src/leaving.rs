//! 離開網頁和關掉分頁：網頁有還沒儲存的內容時先問使用者（`beforeunload`），以及網頁自己
//! 呼叫 `window.close()`。
//!
//! 使用者一定走得掉：對話框永遠有「離開」，第二次起可以勾「不要再問」，網頁太忙或沒有反應時
//! 最多等 [`CLOSE_GRACE`]，再按一次 ⌘W 就直接關掉。結束整個程式時由 quit.rs 逐一詢問，不當場關分頁。

use crate::quit::Stage;
use crate::dialogs::{self, Reply};
use crate::page::{self, ESC, Event, Source, What, text};
use crate::{Browser, output, siteprompts};
use objc2::runtime::NSObjectProtocol;
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::NSAlert;
use objc2_web_kit::WKWebView;
use std::time::{Duration, Instant};
use wry::WebViewExtMacOS;

/// 「要離開嗎？」的第一個按鈕；另一個是留下
const LEAVE: usize = 0;
/// WebKit 問網頁能不能關時只等 50 毫秒。差不多這麼久才來的通知，可能是它等到放棄了
const TRY_CLOSE_TIMEOUT: Duration = Duration::from_millis(40);
/// 網頁太忙時再多等這麼久
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// 回答之後，這段時間內收到的關閉通知是之前那次留下來的
const SETTLED_GRACE: Duration = Duration::from_secs(1);

/// 每個分頁自己的狀態
#[derive(Default)]
pub struct State {
    /// 使用者要關這個分頁（或整個視窗），什麼時候開始等網頁同意的
    closing: Option<Instant>,
    /// 「要離開嗎？」正開著
    open: bool,
    /// 在等別的分頁先問完的問題（`dialogs::question` 的編號）
    waiting: Option<u64>,
    /// 這個網站問過幾次；第二次起可以選擇不要再問
    asked: u32,
    quietly: bool,
    /// 上次有結論（離開或留下）的時間
    settled: Option<Instant>,
    /// 用 `window.open` 或連結開了這個分頁的分頁
    pub opener: Option<u64>,
}

impl State {
    /// 換到別的網站了，之前的決定不再適用。
    pub fn site_changed(&mut self) {
        self.asked = 0;
        self.quietly = false;
    }

    pub fn closing(&self) -> bool {
        self.closing.is_some()
    }

    /// 正在決定要不要離開這個網頁，還沒有結論
    pub fn undecided(&self) -> bool {
        self.asking() || self.closing()
    }

    /// 問了還沒有回答，或在排隊等著問
    fn asking(&self) -> bool {
        self.open || self.waiting.is_some()
    }
}

/// 每個視窗的狀態
#[derive(Default)]
pub struct WindowState {
    /// 要關整個視窗，正在等每個網頁同意；有一個留下就全部不關
    closing: bool,
}

/// 由 UI delegate 呼叫：網頁在離開前要確認。
pub fn requested(webview: &WKWebView, done: impl FnOnce(bool) + 'static) {
    let id = dialogs::question(move |reply| done(reply.is_some_and(|r| r.button == LEAVE)));
    page::ask(webview, id, What::Leave { id });
}

impl Browser {
    /// 使用者要關分頁（⌘W、分頁上的叉叉、右鍵選單）。網頁有還沒儲存的內容時會先問；
    /// `close_tab` 則是直接關掉，不問。
    pub fn request_close(&mut self, idx: usize) {
        if self.checking_quit() {
            return;
        }
        let Some(tab) = self.tabs.get(idx) else { return };
        // 已經在問了，讓使用者回答，不要因為多按了一次就丟掉內容
        if tab.page.leaving.asking() {
            return self.ask_next();
        }
        // 等網頁回應的時候又按一次，就是不想等了
        if tab.page.leaving.closing() || self.may_close(idx) {
            self.close_tab(idx);
        }
    }

    /// 使用者要關整個視窗。回傳 true 表示現在就可以關；false 表示有網頁要問，都同意之後會送出
    /// `CloseWindow`。
    pub fn may_close_window(&mut self) -> bool {
        if self.checking_quit() {
            return false;
        }
        if self.tabs.iter().any(|t| t.page.leaving.asking()) {
            self.ask_next();
            return false;
        }
        let again = std::mem::replace(&mut self.leaving.closing, true);
        if again {
            return true; // 網頁沒有反應，使用者不想等了
        }
        let mut now = true;
        for i in 0..self.tabs.len() {
            now &= self.may_close(i);
        }
        self.leaving.closing = !now;
        now
    }

    /// 問網頁能不能關。回傳 true 表示不用等；false 的話，之後會走到 `agreed` 或 `stayed`。
    pub(crate) fn may_close(&mut self, idx: usize) -> bool {
        let tab = &mut self.tabs[idx];
        let webview = tab.view.as_ref().map(|v| v.webview()).filter(|w| w.respondsToSelector(sel!(_tryClose)));
        let Some(webview) = webview.filter(|_| !tab.page.leaving.quietly) else { return true };
        // 網頁沒有要在離開前做事時馬上就能關，不然之後會收到 `What::Closed` 或 `What::Leave`
        let now: bool = unsafe { msg_send![&*webview, _tryClose] };
        tab.page.leaving.closing = (!now).then(Instant::now);
        now
    }

    /// 網頁同意關了，或等太久了。
    pub fn agreed(&mut self, idx: usize) {
        let leaving = &mut self.tabs[idx].page.leaving;
        leaving.closing = None;
        leaving.settled = Some(Instant::now());
        let stage = Stage::Page(self.tabs[idx].id);
        if self.quit_stage.get() == stage {
            let _ = self.proxy.send_event(crate::UserEvent::QuitAnswer(stage, true));
        } else if !self.leaving.closing {
            self.close_tab(idx);
        } else if !self.tabs.iter().any(|t| t.page.leaving.closing()) {
            self.leaving.closing = false;
            let _ = self.proxy.send_event(crate::UserEvent::CloseWindow(self.window.id()));
        }
    }

    /// 使用者要留在這個網頁。如果是要關整個視窗，就整個不關了。
    fn stayed(&mut self, idx: usize) {
        self.cancel_leaving(idx);
        let stage = Stage::Page(self.tabs[idx].id);
        if self.quit_stage.get() == stage {
            let _ = self.proxy.send_event(crate::UserEvent::QuitAnswer(stage, false));
        }
        if std::mem::take(&mut self.leaving.closing) {
            (0..self.tabs.len()).for_each(|i| self.cancel_leaving(i));
        }
        self.load_ended();
    }

    /// 不關這個分頁了，在排隊的問題也不用問了。
    pub fn cancel_leaving(&mut self, idx: usize) {
        let leaving = &mut self.tabs[idx].page.leaving;
        leaving.closing = None;
        leaving.open = false;
        leaving.settled = Some(Instant::now());
        if let Some(id) = leaving.waiting.take() {
            dialogs::reply(id, None);
        }
    }

    pub fn ask_leave(&mut self, idx: usize, id: u64) {
        let leaving = &self.tabs[idx].page.leaving;
        let closing = leaving.closing();
        let quiet = leaving.quietly || self.tabs[idx].dialogs_blocked;
        // 背景分頁自己要換頁時不打擾使用者；如果是使用者要關它，就先切過去再問
        if quiet || (idx != self.active && !closing) {
            dialogs::reply(id, Some(Reply { button: LEAVE, ..Reply::default() }));
            if closing {
                self.agreed(idx);
            }
            return;
        }
        // 一次關很多分頁時一個一個問
        if self.tabs.iter().any(|t| t.page.leaving.open) {
            self.tabs[idx].page.leaving.waiting = Some(id);
            return;
        }
        if self.quit_stage.get() == Stage::Page(self.tabs[idx].id) {
            self.focus_for_quit();
        }
        if idx != self.active {
            self.select(idx);
        }
        let webview = self.tabs[idx].view.as_ref().map(|v| v.webview());
        let quitting = dialogs::confirming_quit_on(self.ns_window());
        let (Some(webview), Some(mtm), false) = (webview, MainThreadMarker::new(), quitting) else {
            dialogs::reply(id, None);
            return self.stayed(idx);
        };
        // 同一個網頁問到一半的其他問題（要不要給它用相機）不用回答了
        dialogs::close_for(page::address(&webview), self.ns_window());
        let leaving = &mut self.tabs[idx].page.leaving;
        leaving.open = true;
        leaving.asked += 1;
        let offer_quiet = leaving.asked > 1;
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&text(&siteprompts::leave_title(page::page_origin(&webview).as_deref())));
        alert.setInformativeText(&text("你在這個網頁填的內容或做的變更可能還沒儲存。"));
        alert.addButtonWithTitle(&text("離開"));
        alert.addButtonWithTitle(&text("留下")).setKeyEquivalent(&text(ESC));
        if offer_quiet {
            alert.setShowsSuppressionButton(true);
            if let Some(button) = alert.suppressionButton() {
                button.setTitle(&text("離開這個網站的網頁時不要再問"));
            }
        }
        self.show_question(idx, id, &webview, alert, Vec::new(), |reply| What::LeaveAnswered { reply });
    }

    pub fn leave_answered(&mut self, idx: usize, reply: Option<Reply>) {
        let leaving = &mut self.tabs[idx].page.leaving;
        // 已經取消了（分頁搬到別的視窗）
        if !leaving.open {
            return;
        }
        leaving.open = false;
        leaving.quietly |= reply.as_ref().is_some_and(|r| r.checked);
        if !reply.is_some_and(|r| r.button == LEAVE) {
            self.stayed(idx);
        } else if leaving.closing() {
            // 不等 WebKit 的通知：網頁太忙時它已經放棄等待，不會再通知了
            self.agreed(idx);
        }
        self.ask_next();
    }

    /// 畫面上沒有「要離開嗎？」了，換下一個在排隊的分頁問。
    pub fn ask_next(&mut self) {
        while !self.tabs.iter().any(|t| t.page.leaving.open) {
            let next = self.tabs.iter_mut().enumerate().find_map(|(i, t)| Some((i, t.page.leaving.waiting.take()?)));
            let Some((idx, id)) = next else { return };
            self.ask_leave(idx, id);
        }
    }

    /// WebKit 說可以關了。可能是使用者要關、網頁也同意（或等太久），也可能是網頁自己要關。
    pub fn page_closed(&mut self, idx: usize) {
        let leaving = &self.tabs[idx].page.leaving;
        if leaving.asking() {
            return;
        }
        if let Some(since) = leaving.closing {
            if since.elapsed() < TRY_CLOSE_TIMEOUT {
                return self.agreed(idx);
            }
            return self.confirm_silence(idx, since);
        }
        // 網頁自己呼叫 window.close()：只能關網頁開出來的分頁，不能關使用者開的
        let Some(opener) = leaving.opener else { return };
        if leaving.settled.is_some_and(|at| at.elapsed() < SETTLED_GRACE) {
            return;
        }
        // 關掉的話正在印的也沒了，等它印完
        if self.tabs[idx].view.as_ref().is_some_and(|v| output::is_printing(page::address(&v.webview()))) {
            self.tabs[idx].page.output.close_after = true;
            return;
        }
        let was_active = idx == self.active;
        self.close_tab(idx);
        // 登入視窗關掉後回到要求登入的那一頁
        if was_active && let Some(i) = self.tab_index(opener) {
            self.select(i);
        }
    }

    /// 網頁很忙時，WebKit 不等它問就放棄了，還沒儲存的內容會不見。腳本是照順序執行的，所以
    /// 再送一個過去，等它回來就知道網頁沒有要問；完全沒反應就不等了。
    fn confirm_silence(&self, idx: usize, since: Instant) {
        let Some(view) = &self.tabs[idx].view else { return };
        let (tab, proxy) = (self.tabs[idx].id, self.proxy.clone());
        let close = move || {
            let event = Event { source: Source::Tab(tab), what: What::CloseNow { since } };
            let _ = proxy.send_event(crate::UserEvent::Page(event));
        };
        let on_reply = close.clone();
        page::run_quietly(&view.webview(), "0", move |_| on_reply());
        std::thread::spawn(move || {
            std::thread::sleep(CLOSE_GRACE);
            close();
        });
    }

    /// 等到了（見 `confirm_silence`）。這段時間網頁可能跳出問題，或使用者選了留下。
    pub fn close_now(&mut self, idx: usize, since: Instant) {
        let leaving = &self.tabs[idx].page.leaving;
        if leaving.closing == Some(since) && !leaving.asking() {
            self.agreed(idx);
        }
    }
}
