//! 頁內尋找的「第幾個／共幾個」。
//!
//! WebKit 公開的 API 只回報有沒有找到，所以找到之後在網頁裡執行 `ui/find.js` 數。它放在
//! 獨立的 JavaScript 環境（WKContentWorld `lumen-find`），網頁看不到要找的字，也改不了
//! 計數的函式；送回來的只當成數字，數不到時就只顯示有沒有找到。

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::runtime::AnyObject;
use objc2_foundation::{NSError, NSString};
use objc2_web_kit::{WKContentWorld, WKWebView};
use serde::{Deserialize, Serialize};

const WORLD: &str = "lumen-find";
const SCRIPT: &str = include_str!("../ui/find.js");

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
pub struct Count {
    /// 目前選取的是第幾個，從 1 開始；0 是不知道
    pub index: u32,
    pub total: u32,
    /// 頁面太大，沒有全部數完
    pub more: bool,
}

/// 數 `query` 在主框架裡有幾個、目前選取的是第幾個。要在 WebKit 找到並選取之後呼叫；
/// `seq` 是查詢編號，網頁裡還沒數完的舊查詢會因此放棄。
pub fn count(webview: &WKWebView, seq: u64, query: &str, mtm: MainThreadMarker, done: impl Fn(Option<Count>) + 'static) {
    // 編號可能超過 JavaScript 整數的範圍，所以用字串；它只用來比對是不是同一個
    let js = format!(
        "{SCRIPT}\nreturn JSON.stringify(await globalThis[Symbol.for('lumen.find')].count('{seq}', {}));",
        serde_json::Value::from(query)
    );
    let handler = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
        let text = unsafe { value.as_ref() }.and_then(|v| v.downcast_ref::<NSString>()).map(|s| s.to_string());
        done(text.and_then(|t| serde_json::from_str(&t).ok()).flatten());
    });
    unsafe {
        let world = WKContentWorld::worldWithName(&NSString::from_str(WORLD), mtm);
        webview.callAsyncJavaScript_arguments_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(&js),
            None,
            None,
            &world,
            Some(&handler),
        );
    }
}
