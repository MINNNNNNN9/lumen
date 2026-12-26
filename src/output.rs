//! 把網頁帶出去：列印、儲存為 PDF、另存新檔。
//!
//! 列印用 WebKit 的列印工作加上系統的列印面板，分頁、紙張和「存成 PDF」都由系統處理。
//! 「儲存為 PDF」則是整個網頁一頁到底，不照紙張切開。

use crate::downloads;
use crate::page::{self, What, text};
use crate::{Browser, host_of, panels};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol};
use objc2::{AnyThread, MainThreadMarker, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSPrintInfo, NSPrintOperation, NSSavePanel, NSWindow};
use objc2_foundation::{NSArray, NSCopying, NSData, NSError, NSPoint, NSRect, NSString};
use objc2_web_kit::WKWebView;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::path::PathBuf;
use wry::WebViewExtMacOS;

/// 網頁要求列印、被使用者取消幾次之後就不再理它
const MAX_CANCELS: u32 = 2;
/// 檔名最多幾個字。檔案系統的上限是 255 個位元組，中文一個字佔三個，還要留給副檔名
const MAX_NAME_CHARS: usize = 75;
/// 列印的邊界，半英寸
const MARGIN: f64 = 36.0;

/// 每個分頁自己的狀態
#[derive(Default)]
pub struct State {
    canceled: u32,
    /// 進行中的列印是網頁要求的
    by_page: bool,
    /// 網頁在列印時要關掉自己（常見的寫法是 `print(); close();`），印完再關
    pub close_after: bool,
}

impl State {
    /// 使用者主動重新載入了，可以再要求列印。
    pub fn forgive(&mut self) {
        self.canceled = 0;
    }
}

thread_local! {
    /// 進行中的列印：(WKWebView 的位址, 列印工作)
    static PRINTING: RefCell<Vec<(usize, Retained<NSPrintOperation>)>> = const { RefCell::new(Vec::new()) };
    /// 網頁要求列印的框架，等主迴圈處理。網頁常把要印的內容放在看不見的框架裡
    static FRAMES: RefCell<HashMap<usize, Retained<AnyObject>>> = RefCell::new(HashMap::new());
    static WATCHER: Retained<Watcher> = unsafe { msg_send![Watcher::alloc(), init] };
}

define_class!(
    /// 列印結束時收通知
    #[unsafe(super(NSObject))]
    #[name = "LumenPrintWatcher"]
    struct Watcher;

    unsafe impl NSObjectProtocol for Watcher {}

    impl Watcher {
        #[unsafe(method(printOperationDidRun:success:contextInfo:))]
        fn did_run(&self, operation: &NSPrintOperation, success: Bool, _context: *mut c_void) {
            // 列印可以在別的執行緒進行，不保證在哪裡通知
            let selector = if success.as_bool() { sel!(printed:) } else { sel!(canceled:) };
            unsafe {
                let _: () = msg_send![
                    self,
                    performSelectorOnMainThread: selector,
                    withObject: operation,
                    waitUntilDone: false
                ];
            }
        }

        #[unsafe(method(printed:))]
        fn printed(&self, operation: &NSPrintOperation) {
            finished(operation, true);
        }

        #[unsafe(method(canceled:))]
        fn canceled(&self, operation: &NSPrintOperation) {
            finished(operation, false);
        }
    }
);

fn finished(operation: &NSPrintOperation, printed: bool) {
    let webview = PRINTING.with(|p| {
        let mut all = p.borrow_mut();
        let i = all.iter().position(|(_, o)| std::ptr::eq(&**o, operation))?;
        Some(all.remove(i).0)
    });
    if let Some(webview) = webview {
        page::emit(page::Source::WebView(webview), What::Printed { printed });
    }
}

/// 由 UI delegate 呼叫：網頁呼叫了 `print()`。
pub fn requested(webview: &WKWebView, frame: &AnyObject) {
    FRAMES.with(|f| f.borrow_mut().insert(page::address(webview), frame.retain()));
    if !page::send(webview, What::Print) {
        FRAMES.with(|f| f.borrow_mut().remove(&page::address(webview)));
    }
}

pub fn is_printing(webview: usize) -> bool {
    is_printing_for(|owner| owner == webview)
}

pub fn is_printing_for(owns: impl Fn(usize) -> bool) -> bool {
    PRINTING.with(|p| p.borrow().iter().any(|(owner, _)| owns(*owner)))
}

/// 分頁要關了或被切走了：收掉它的列印面板，和網頁的對話框一樣。
pub fn close_for(webview: usize, window: &NSWindow) {
    if is_printing(webview)
        && let Some(sheet) = window.attachedSheet()
        && sheet.downcast_ref::<NSSavePanel>().is_none()
    {
        window.endSheet_returnCode(&sheet, 0);
    }
}

/// 視窗要關了，不一定等得到列印結束的通知。
pub fn forget(webview: usize) {
    PRINTING.with(|p| p.borrow_mut().retain(|(owner, _)| *owner != webview));
}

fn operation(webview: &WKWebView, frame: Option<&AnyObject>) -> Option<Retained<NSPrintOperation>> {
    // 複製一份：直接改共用的那份，會影響之後所有的列印
    let info: Retained<NSPrintInfo> = NSPrintInfo::sharedPrintInfo().copy();
    info.setTopMargin(MARGIN);
    info.setBottomMargin(MARGIN);
    info.setLeftMargin(MARGIN);
    info.setRightMargin(MARGIN);
    let selector = sel!(_printOperationWithPrintInfo:forFrame:);
    let operation: Option<Retained<NSPrintOperation>> = match frame {
        Some(frame) if webview.respondsToSelector(selector) => unsafe {
            msg_send![webview, _printOperationWithPrintInfo: &*info, forFrame: frame]
        },
        _ => Some(unsafe { webview.printOperationWithPrintInfo(&info) }),
    };
    let operation = operation?;
    // WebKit 給的 view 沒有大小，不設的話印出來是空白的
    if let Some(view) = operation.view() {
        view.setFrame(NSRect::new(NSPoint::new(0.0, 0.0), info.paperSize()));
    }
    // 網頁在另一個行程裡排版，在主執行緒等它的話整個 Lumen 會停住
    operation.setCanSpawnSeparateThread(true);
    Some(operation)
}

fn run(webview: &WKWebView, window: &NSWindow, operation: Retained<NSPrintOperation>) {
    PRINTING.with(|p| p.borrow_mut().push((page::address(webview), operation.clone())));
    WATCHER.with(|watcher| unsafe {
        operation.runOperationModalForWindow_delegate_didRunSelector_contextInfo(
            window,
            Some(watcher),
            Some(sel!(printOperationDidRun:success:contextInfo:)),
            std::ptr::null_mut(),
        );
    });
}

/// 不經過面板直接印成檔案，給測試檢查印出來的東西。
#[cfg(feature = "selftest")]
pub fn print_to_file(webview: &WKWebView, window: &NSWindow, path: &std::path::Path) {
    use objc2_app_kit::{NSPrintJobSavingURL, NSPrintSaveJob};
    let operation = operation(webview, None).expect("列印工作");
    let info = operation.printInfo();
    let url = objc2_foundation::NSURL::fileURLWithPath(&text(&path.to_string_lossy()));
    unsafe {
        info.setJobDisposition(NSPrintSaveJob);
        let _: () = msg_send![&*info.dictionary(), setObject: &*url, forKey: NSPrintJobSavingURL];
    }
    operation.setShowsPrintPanel(false);
    operation.setShowsProgressPanel(false);
    run(webview, window, operation);
}

#[derive(Clone, Copy, PartialEq, Debug)]
enum Format {
    /// Safari 也能開的網頁封存檔：網頁和裡面的圖片存成一個檔案
    Archive,
    Pdf,
}

fn format_of(path: &std::path::Path) -> Format {
    match path.extension() {
        Some(ext) if ext.eq_ignore_ascii_case("pdf") => Format::Pdf,
        _ => Format::Archive,
    }
}

/// 存檔時建議的檔名，沒有副檔名。
fn file_name(title: &str, url: &str) -> String {
    let name = if title.trim().is_empty() { host_of(url) } else { title.to_string() };
    downloads::clean_name(&name).chars().take(MAX_NAME_CHARS).collect::<String>().trim_end().to_string()
}

/// 這種內容存成封存檔沒有意義，使用者要的是檔案本身。
fn is_file(mime: &str) -> bool {
    mime == "application/pdf"
        || (mime.starts_with("image/") && mime != "image/svg+xml")
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
}

fn mime_type(webview: &WKWebView) -> String {
    if !webview.respondsToSelector(sel!(_MIMEType)) {
        return String::new();
    }
    let mime: Option<Retained<NSString>> = unsafe { msg_send![webview, _MIMEType] };
    mime.map(|m| m.to_string()).unwrap_or_default()
}

/// 產生檔案內容並寫到 `path`，做完送出 [`What::Saved`]。
fn write(webview: &WKWebView, path: PathBuf) {
    let owner = page::address(webview);
    let format = format_of(&path);
    let done = RcBlock::new(move |data: *mut NSData, _error: *mut NSError| {
        let written = match unsafe { data.as_ref() } {
            // 內容用完就丟，沒有別人會改它
            Some(data) => std::fs::write(&path, unsafe { data.as_bytes_unchecked() }).map_err(|e| e.to_string()),
            None => Err("網頁沒有回應".to_string()),
        };
        let what = What::Saved { path: path.clone(), error: written.err() };
        page::emit(page::Source::WebView(owner), what);
    });
    unsafe {
        match format {
            Format::Pdf => webview.createPDFWithConfiguration_completionHandler(None, &done),
            Format::Archive => webview.createWebArchiveDataWithCompletionHandler(&done),
        }
    }
}

impl Browser {
    /// 使用者要列印（⌘P）。
    pub fn print_active(&mut self) {
        self.print(self.active, None);
    }

    /// 網頁自己呼叫了 `print()`。只有正在看的分頁可以，取消太多次就不理它了。
    pub fn page_prints(&mut self, idx: Option<usize>, webview: usize) {
        let frame = FRAMES.with(|f| f.borrow_mut().remove(&webview));
        let Some(idx) = idx.filter(|i| self.can_ask(*i)) else { return };
        if self.tabs[idx].page.output.canceled < MAX_CANCELS && !self.tabs[idx].dialogs_blocked {
            self.tabs[idx].page.output.by_page = self.print(idx, frame.as_deref());
        }
    }

    /// 回傳有沒有開始。
    fn print(&mut self, idx: usize, frame: Option<&AnyObject>) -> bool {
        let Some(webview) = self.tabs[idx].view.as_ref().map(|v| v.webview()) else { return false };
        // 已經在印，或畫面上有別的對話框
        if self.ns_window().attachedSheet().is_some() || is_printing(page::address(&webview)) {
            return false;
        }
        let Some(operation) = operation(&webview, frame) else {
            self.toast("這個網頁不能列印", None);
            return false;
        };
        // 在列印面板選「存成 PDF」時的檔名
        operation.setJobTitle(Some(&text(&file_name(&self.tabs[idx].title, &self.tabs[idx].url))));
        self.tabs[idx].page.output.by_page = false;
        run(&webview, self.ns_window(), operation);
        true
    }

    pub fn print_ended(&mut self, idx: usize, printed: bool) {
        let state = &mut self.tabs[idx].page.output;
        if std::mem::take(&mut state.by_page) && !printed {
            state.canceled += 1;
            if state.canceled == MAX_CANCELS {
                self.toast("之後會忽略這個網頁的列印要求（按重新載入可恢復）", None);
            }
        }
        if std::mem::take(&mut self.tabs[idx].page.output.close_after) {
            self.page_closed(idx);
        }
    }

    /// 另存新檔（⌘S）或儲存為 PDF：先問要存到哪裡，再產生內容。
    pub fn save_page(&mut self, pdf: bool) {
        let tab = &self.tabs[self.active];
        let Some(webview) = tab.view.as_ref().map(|v| v.webview()) else { return };
        if tab.page.failed {
            return self.toast("這個網頁沒有打開，沒有東西可以儲存", None);
        }
        // 正在看的就是一個檔案（PDF、圖片）：下載它
        if is_file(&mime_type(&webview)) {
            return downloads::start(&tab.url, &webview);
        }
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (folder, _) = downloads::folder(self.settings.borrow().download_dir.as_deref());
        let types: &[&str] = if pdf { &["pdf"] } else { &["webarchive", "pdf"] };
        let name = format!("{}.{}", file_name(&tab.title, &tab.url), types[0]);
        let owner = page::address(&webview);
        let window = Some(self.ns_window().retain());
        let panel = panels::save_as(window, &folder, &name, mtm, move |path| {
            if let Some(path) = path {
                page::emit(page::Source::WebView(owner), What::SaveTo { path });
            }
        });
        let Some(panel) = panel else { return };
        // 由面板補上副檔名，同名檔案的確認才會問對檔案
        let types: Vec<_> = types.iter().map(|t| text(t)).collect();
        // 新的寫法要多一個函式庫，舊的在所有版本都還能用
        #[allow(deprecated)]
        panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&types)));
        if !pdf {
            panel.setMessage(Some(&text("會存成網頁封存檔。副檔名改成 .pdf 就存成 PDF。")));
        }
    }

    /// 使用者選好位置了。
    pub fn save_page_to(&mut self, idx: Option<usize>, path: PathBuf) {
        match idx.and_then(|i| self.tabs[i].view.as_ref()) {
            Some(view) => write(&view.webview(), path),
            None => self.toast("沒有儲存：分頁已經關掉了", None),
        }
    }

    pub fn page_saved(&mut self, path: &std::path::Path, error: Option<String>) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        match error {
            Some(error) => self.toast(&format!("沒辦法儲存「{name}」：{error}"), None),
            None => self.toast(&format!("已儲存「{name}」"), Some(&path.to_string_lossy())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    #[test]
    fn names_come_from_the_title() {
        assert_eq!(file_name("新聞/頭條: 今天", "https://a.com/x"), "新聞_頭條_ 今天");
        assert_eq!(file_name("  ", "https://a.com/x"), "a.com");
        assert_eq!(file_name("../../etc", "https://a.com"), "_.._etc");
        assert_eq!(file_name(&"字".repeat(300), "https://a.com").chars().count(), MAX_NAME_CHARS);
    }

    #[test]
    fn format_follows_the_extension() {
        assert_eq!(format_of(Path::new("/a/b.PDF")), Format::Pdf);
        assert_eq!(format_of(Path::new("/a/b.webarchive")), Format::Archive);
        assert_eq!(format_of(Path::new("/a/pdf")), Format::Archive);
    }

    #[test]
    fn files_are_downloaded_instead() {
        assert!(is_file("application/pdf") && is_file("image/png") && is_file("video/mp4"));
        assert!(!is_file("text/html") && !is_file("image/svg+xml") && !is_file(""));
    }
}
