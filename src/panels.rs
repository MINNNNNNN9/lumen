//! 系統的「選資料夾」與「儲存為」面板。檔案路徑一律由使用者在這裡選，不接受網頁或
//! 內部頁面給的。兩個面板都附在視窗上，打開後立刻返回，不會卡住主迴圈。

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, Message};
use objc2_app_kit::{NSApplication, NSModalResponse, NSModalResponseOK, NSOpenPanel, NSSavePanel, NSWindow};
use objc2_foundation::{NSString, NSURL};
use std::path::{Path, PathBuf};

fn folder_url(dir: &Path) -> Retained<NSURL> {
    NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true)
}

fn show(panel: &NSSavePanel, window: Option<&NSWindow>, done: impl Fn(Option<PathBuf>) + 'static) {
    // block 抓著面板，面板才活得到使用者回答；系統呼叫完就會放掉 block，不會循環引用
    let shown = panel.retain();
    let finished = RcBlock::new(move |response: NSModalResponse| {
        let chosen = if response == NSModalResponseOK { shown.URL() } else { None };
        let path = chosen
            .and_then(|url| url.path())
            .map(|p| PathBuf::from(p.to_string()));
        // 回覆時面板可能還在畫面上，先收掉，接著要開的視窗才不用排在它後面
        shown.orderOut(None);
        done(path);
    });
    match window {
        Some(window) => panel.beginSheetModalForWindow_completionHandler(window, &finished),
        None => panel.beginWithCompletionHandler(&finished),
    }
}

/// 選一個資料夾。取消時 `done` 收到 None。
pub fn choose_folder(window: &NSWindow, start: &Path, mtm: MainThreadMarker, done: impl Fn(Option<PathBuf>) + 'static) {
    #[cfg(feature = "selftest")]
    let Some(done) = fake::take_over(done) else { return };
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setCanChooseFiles(false);
    panel.setCanChooseDirectories(true);
    panel.setAllowsMultipleSelection(false);
    panel.setCanCreateDirectories(true);
    panel.setMessage(Some(&NSString::from_str("選擇下載的檔案要存放的資料夾")));
    panel.setPrompt(Some(&NSString::from_str("選擇")));
    panel.setDirectoryURL(Some(&folder_url(start)));
    show(&panel, Some(window), done);
}

/// 問一個檔案要存到哪裡，已經有同名檔案時系統會先問要不要取代。`window` 是 None 時
/// 用目前的主視窗。回傳面板，用來在中途收掉它。
pub fn save_as(
    window: Option<Retained<NSWindow>>,
    dir: &Path,
    name: &str,
    mtm: MainThreadMarker,
    done: impl Fn(Option<PathBuf>) + 'static,
) -> Option<Retained<NSSavePanel>> {
    #[cfg(feature = "selftest")]
    let done = fake::take_over(done)?;
    let panel = NSSavePanel::savePanel(mtm);
    panel.setCanCreateDirectories(true);
    // 不隱藏副檔名：讓使用者看清楚下載的到底是什麼檔案
    panel.setExtensionHidden(false);
    panel.setDirectoryURL(Some(&folder_url(dir)));
    panel.setNameFieldStringValue(&NSString::from_str(name));
    let window = window.or_else(|| NSApplication::sharedApplication(mtm).mainWindow());
    show(&panel, window.as_deref(), done);
    Some(panel)
}

/// 視窗要關了，收掉還附在上面的面板，等於使用者按了取消。
pub fn window_closing(window: &NSWindow) {
    for sheet in window.sheets().to_vec() {
        if let Ok(panel) = sheet.downcast::<NSSavePanel>() {
            unsafe { panel.cancel(None) };
        }
    }
}

/// 測試時沒有人能操作面板，改由測試回答。
#[cfg(feature = "selftest")]
pub mod fake {
    use std::cell::{Cell, RefCell};
    use std::path::PathBuf;

    type Done = Box<dyn Fn(Option<PathBuf>)>;

    thread_local! {
        /// 開著時不顯示真的面板
        pub static ON: Cell<bool> = const { Cell::new(false) };
        static WAITING: RefCell<Vec<Done>> = const { RefCell::new(Vec::new()) };
    }

    pub fn take_over<F: Fn(Option<PathBuf>) + 'static>(done: F) -> Option<F> {
        if !ON.with(|o| o.get()) {
            return Some(done);
        }
        WAITING.with(|w| w.borrow_mut().push(Box::new(done)));
        None
    }

    pub fn waiting() -> usize {
        WAITING.with(|w| w.borrow().len())
    }

    /// 回答最早的那個面板
    pub fn answer(path: Option<PathBuf>) {
        let done = WAITING.with(|w| w.borrow_mut().remove(0));
        done(path);
    }
}
