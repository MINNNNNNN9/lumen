//! 網頁上的右鍵選單。
//!
//! 選單的內容由 WebKit 決定（在連結、圖片、選取的文字上各不相同），動作也由它執行；這裡只在顯示
//! 之前改兩件事：
//! - WebKit 寫的「在新視窗開啟」，在 Lumen 開的是新分頁，字要跟著改；
//! - WebKit 的「搜尋」會交給系統的預設瀏覽器，用的不是 Lumen 選的搜尋引擎，在私密視窗更會
//!   把搜尋的內容帶出去。所以換成我們自己的。

use crate::page::{self, What, text};
use crate::{Browser, loadable, search};
use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSMenu, NSMenuItem};
use objc2_foundation::{NSError, NSString};
use objc2_web_kit::{WKContentWorld, WKFrameInfo, WKWebView};

/// 要改字的項目：(WebKit 的識別碼, 顯示的字)
const TITLES: &[(&str, &str)] = &[
    ("OpenLink", "開啟連結"),
    ("OpenLinkInNewWindow", "在新分頁開啟連結"),
    ("OpenImageInNewWindow", "在新分頁開啟影像"),
    ("OpenMediaInNewWindow", "在新分頁開啟媒體"),
    ("OpenFrameInNewWindow", "在新分頁開啟頁框"),
    ("CopyLink", "拷貝連結"),
    ("CopyImage", "拷貝影像"),
    ("CopyMediaLink", "拷貝媒體網址"),
    ("DownloadLinkedFile", "下載連結的檔案"),
    ("DownloadImage", "下載影像"),
    ("DownloadMedia", "下載媒體"),
    ("GoBack", "上一頁"),
    ("GoForward", "下一頁"),
    ("Reload", "重新載入"),
    ("Copy", "拷貝"),
    ("Paste", "貼上"),
    ("InspectElement", "檢閱元件"),
];
const ID_PREFIX: &str = "WKMenuItemIdentifier";
const SEARCH: &str = "SearchWeb";

/// 搜尋的字最多這麼長，再長的網址搜尋引擎也不收
const MAX_SEARCH_CHARS: usize = 300;

/// 讀出選取的文字。在獨立的環境執行，網頁改不了結果；不讀密碼欄位。別的網站的內嵌框架讀不到，
/// 由 WebKit 告訴我們是哪個框架（macOS 14.4 起），直接在那個框架裡執行。
const SELECTION_JS: &str = r"(() => {
  const read = (w) => {
    try {
      const a = w.document.activeElement;
      if (a && (a.tagName === 'TEXTAREA' || (a.tagName === 'INPUT' && a.type !== 'password')) && a.selectionEnd > a.selectionStart)
        return a.value.slice(a.selectionStart, a.selectionEnd);
      const text = String(w.getSelection() || '');
      if (text.trim()) return text;
      for (let i = 0; i < w.frames.length; i++) { const t = read(w.frames[i]); if (t) return t; }
    } catch (_) {}
    return '';
  };
  return read(window);
})()";

pub struct Place {
    /// 用弱引用：WebKit 會留著最近一次的選單，抓著 WebView 的話關掉的分頁就不會釋放
    webview: Weak<WKWebView>,
    /// 在哪個框架按的；不知道時是 None，從最外層找
    frame: Option<Retained<WKFrameInfo>>,
}

define_class!(
    /// 「搜尋選取的文字」的動作。選單項目不會保留它的 target，所以掛在 representedObject 上
    #[unsafe(super(NSObject))]
    #[name = "LumenSearchAction"]
    #[ivars = Place]
    struct SearchAction;

    unsafe impl NSObjectProtocol for SearchAction {}

    impl SearchAction {
        #[unsafe(method(searchSelection:))]
        fn search(&self, _sender: Option<&AnyObject>) {
            let Place { webview, frame } = self.ivars();
            if let Some(webview) = webview.load() {
                search_selection(&webview, frame.as_deref());
            }
        }
    }
);

fn search_selection(webview: &Retained<WKWebView>, frame: Option<&WKFrameInfo>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let owner = webview.clone();
    let done = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
        let value = unsafe { value.as_ref() }.and_then(|v| v.downcast_ref::<NSString>());
        page::send(&owner, What::Search { text: value.map(|v| v.to_string()).unwrap_or_default() });
    });
    unsafe {
        let world = WKContentWorld::worldWithName(&text("lumen-menu"), mtm);
        webview.evaluateJavaScript_inFrame_inContentWorld_completionHandler(&text(SELECTION_JS), frame, &world, Some(&done));
    }
}

/// 在哪個框架按下右鍵。`element` 是 WebKit 的 `_WKContextMenuElementInfo`，舊的系統沒有這些資訊。
fn frame_of(element: &AnyObject) -> Option<Retained<WKFrameInfo>> {
    let has = |object: &AnyObject, selector| -> bool { unsafe { msg_send![object, respondsToSelector: selector] } };
    if !has(element, sel!(hitTestResult)) {
        return None;
    }
    let hit: Option<Retained<AnyObject>> = unsafe { msg_send![element, hitTestResult] };
    let hit = hit.filter(|h| has(h, sel!(frameInfo)))?;
    unsafe { msg_send![&*hit, frameInfo] }
}

/// 由 UI delegate 呼叫，選單顯示之前。
pub fn adjust(webview: &WKWebView, menu: &NSMenu, element: &AnyObject) {
    for item in menu.itemArray() {
        let id: Option<Retained<NSString>> = unsafe { msg_send![&*item, identifier] };
        let id = id.map(|id| id.to_string()).unwrap_or_default();
        let Some(id) = id.strip_prefix(ID_PREFIX) else { continue };
        if id == SEARCH {
            search_with_ours(webview, &item, element);
        } else if let Some((_, title)) = TITLES.iter().find(|(known, _)| *known == id) {
            item.setTitle(&text(title));
        }
    }
}

fn search_with_ours(webview: &WKWebView, item: &NSMenuItem, element: &AnyObject) {
    let place = Place { webview: Weak::from_retained(&webview.retain()), frame: frame_of(element) };
    let action: Retained<SearchAction> = unsafe { msg_send![super(SearchAction::alloc().set_ivars(place)), init] };
    item.setTitle(&text(&format!("用 {} 搜尋選取的文字", search::current().0)));
    unsafe {
        item.setTarget(Some(&action));
        item.setAction(Some(sel!(searchSelection:)));
        item.setRepresentedObject(Some(&action));
    }
}

/// 選取的文字 → 要搜尋的字。換行和連續的空白併成一個空格。
fn query(selected: &str) -> String {
    let words = selected.split_whitespace().collect::<Vec<_>>().join(" ");
    words.chars().take(MAX_SEARCH_CHARS).collect()
}

impl Browser {
    /// 開在同一個視窗的新分頁，所以私密視窗裡的搜尋也留在私密視窗。
    pub fn search_selected(&mut self, selected: &str) {
        let query = query(selected);
        if query.is_empty() {
            return self.toast("讀不到選取的文字", None);
        }
        self.new_tab(&loadable(&search::url(&query)), true);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queries_are_one_short_line() {
        assert_eq!(query("  hello\n\n  world\t!"), "hello world !");
        assert_eq!(query(" \n "), "");
        assert_eq!(query(&"字".repeat(1000)).chars().count(), MAX_SEARCH_CHARS);
    }
}
