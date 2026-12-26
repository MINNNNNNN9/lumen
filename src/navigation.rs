//! 補上 wry 的 navigation delegate 沒有做的事：載入失敗時顯示錯誤頁、網站要求登入（login.rs）、
//! 從右鍵選單下載。
//!
//! 做法是在它的類別加上缺少的方法。不像 dialogs.rs 那樣包一層代理，原因和 downloads.rs
//! 一樣：這個 delegate 抓著 WKWebView，代理再掛回 WebView 身上就成了循環。
//! 外框的 WebView 用的也是同一個類別，所以這裡的方法可能收到外框的事，認不出是哪個分頁
//! 的事件由 page.rs 忽略。

use crate::errorpage::{self, Outcome};
use crate::private::is_private;
use crate::{downloads, login};
use crate::page::{self, What};
use block2::DynBlock;
use objc2::ffi::class_addMethod;
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, MessageReceiver, NSObjectProtocol, Sel};
use objc2::{msg_send, sel};
use objc2_foundation::{NSDictionary, NSError, NSString, NSURL, NSURLAuthenticationChallenge, NSURLCredential};
use objc2_web_kit::{WKDownload, WKWebView};
use std::cell::Cell;
use std::ffi::CStr;

thread_local! {
    static HOOKED: Cell<bool> = const { Cell::new(false) };
}

/// 為分頁的 navigation delegate 加上方法。所有分頁用同一個類別，加一次就夠。
pub fn install(webview: &WKWebView) {
    if HOOKED.with(|h| h.replace(true)) {
        return;
    }
    let Some(delegate) = (unsafe { webview.navigationDelegate() }) else { return };
    let object: &AnyObject = (*delegate).as_ref();
    type Failed = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut WKWebView, *mut AnyObject, *mut NSError);
    let failed: Imp = unsafe { std::mem::transmute::<Failed, Imp>(did_fail) };
    add(object.class(), sel!(webView:didFailProvisionalNavigation:withError:), failed, c"v@:@@@");
    type Challenged = unsafe extern "C-unwind" fn(
        *mut AnyObject,
        Sel,
        *mut WKWebView,
        *mut NSURLAuthenticationChallenge,
        *mut DynBlock<dyn Fn(isize, *mut NSURLCredential)>,
    );
    let challenged: Imp = unsafe { std::mem::transmute::<Challenged, Imp>(login::challenged) };
    add(
        object.class(),
        sel!(webView:didReceiveAuthenticationChallenge:completionHandler:),
        challenged,
        c"v@:@@@?",
    );
    type Created = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut WKWebView, *mut WKDownload);
    let created: Imp = unsafe { std::mem::transmute::<Created, Imp>(menu_download) };
    add(object.class(), sel!(_webView:contextMenuDidCreateDownload:), created, c"v@:@@");
    // WebKit 在設定 delegate 時就問好有哪些方法，第一個 WebView 已經問過了，要再設一次
    unsafe { webview.setNavigationDelegate(Some(&delegate)) };
}

fn add(class: &AnyClass, selector: Sel, imp: Imp, types: &CStr) {
    // 已經有就不動：wry 哪天自己做了，行為由它決定，但要讓人知道這裡沒作用了
    let added = class.instance_method(selector).is_none()
        && unsafe { class_addMethod(class as *const AnyClass as *mut AnyClass, selector, imp, types.as_ptr()) }.as_bool();
    if !added {
        eprintln!("[navigation] wry 已經有 {selector}，這裡的處理不會生效");
    }
}

/// `webView:didFailProvisionalNavigation:withError:`。只有主框架會走到這裡。
unsafe extern "C-unwind" fn did_fail(
    _this: *mut AnyObject,
    _sel: Sel,
    webview: *mut WKWebView,
    _navigation: *mut AnyObject,
    error: *mut NSError,
) {
    if let (Some(webview), Some(error)) = unsafe { (webview.as_ref(), error.as_ref()) } {
        load_failed(webview, error);
    }
}

/// `_webView:contextMenuDidCreateDownload:`：右鍵選單的「下載連結的檔案」「下載影像」。沒有接手的話
/// 選了沒有反應。
unsafe extern "C-unwind" fn menu_download(
    _this: *mut AnyObject,
    _sel: Sel,
    webview: *mut WKWebView,
    download: *mut WKDownload,
) {
    if let (Some(webview), Some(download)) = unsafe { (webview.as_ref(), download.as_ref()) } {
        downloads::adopt(download, is_private(webview));
    }
}

/// 沒有打開的是哪個網址
fn failing_url(error: &NSError) -> Option<Retained<NSURL>> {
    let info: Retained<NSDictionary<NSString, AnyObject>> = error.userInfo();
    info.objectForKey(&NSString::from_str("NSErrorFailingURLKey"))?.downcast::<NSURL>().ok()
}

fn load_failed(webview: &WKWebView, error: &NSError) {
    let Some(url) = failing_url(error).or_else(|| unsafe { webview.URL() }) else { return };
    let text = url.absoluteString().map(|s| s.to_string()).unwrap_or_default();
    let (domain, code) = (error.domain().to_string(), error.code());
    let shown = match errorpage::classify(&domain, code, &text) {
        Outcome::Ignore => return,
        Outcome::Unsupported => {
            page::send(webview, What::Unsupported { scheme: errorpage::scheme(&text) });
            return;
        }
        // 要在這個回呼裡當場載入，WebKit 才會把它當成同一次導覽：上一頁、下一頁的順序不會亂，
        // 重新載入時重試的是原本的網址
        Outcome::Show(reason) => {
            let html = errorpage::html(&reason, &text, &domain, code);
            show(webview, &html, &url).then_some(()).ok_or(reason.title)
        }
    };
    if let Err(title) = shown {
        page::send(webview, What::LoadFailed { url: text, title });
    }
}

/// 顯示我們自己的頁面，但網址列維持 `url`。回傳有沒有做到。
pub fn show(webview: &WKWebView, html: &str, url: &NSURL) -> bool {
    let selector = sel!(_loadAlternateHTMLString:baseURL:forUnreachableURL:);
    if !webview.respondsToSelector(selector) {
        return false;
    }
    let Some(base) = NSURL::URLWithString(&NSString::from_str(errorpage::BASE_URL)) else { return false };
    let html = NSString::from_str(html);
    unsafe {
        let _: () = msg_send![webview, _loadAlternateHTMLString: &*html, baseURL: &*base, forUnreachableURL: url];
    }
    true
}

fn private_url(webview: &WKWebView, selector: Sel) -> Option<String> {
    if !webview.respondsToSelector(selector) {
        return None;
    }
    let url: *mut NSURL = unsafe { MessageReceiver::send_message(webview, selector, ()) };
    let url = unsafe { Retained::retain(url) };
    url?.absoluteString().map(|s| s.to_string()).filter(|s| !s.is_empty())
}

/// 畫面上顯示的是哪個網址
pub struct Shown {
    pub url: String,
    /// 是我們的錯誤頁（`url` 是沒有打開的那個網址）
    pub failed: bool,
}

/// 畫面上實際顯示的網頁。`WKWebView.URL` 在載入新網頁時就先變成新的網址，畫面卻還是舊的；
/// 網址列照著顯示的話，網頁可以導向一個很慢的銀行網址，趁還沒換頁時假冒它。
pub fn shown(webview: &WKWebView) -> Option<Shown> {
    let Some(committed) = private_url(webview, sel!(_committedURL)) else {
        let url = unsafe { webview.URL() }?.absoluteString()?.to_string();
        return (!url.is_empty()).then_some(Shown { url, failed: false });
    };
    if !committed.starts_with(errorpage::BASE_URL) {
        return Some(Shown { url: committed, failed: false });
    }
    // 錯誤頁正要換成別的頁面時，WebKit 已經不記得它代表哪個網址：回傳 None，維持原樣
    private_url(webview, sel!(_unreachableURL)).map(|url| Shown { url, failed: true })
}
