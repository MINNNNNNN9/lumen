//! 私密視窗的網站資料：cookie、快取、localStorage 都只在記憶體裡，所有私密視窗共用
//! 一份，全部關掉就跟著消失。
//!
//! 不用 wry 的 `with_incognito`：它替每個 WebView 各開一份，同一個視窗的兩個分頁會
//! 互不相通（在一個分頁登入，另一個還是沒登入）。所以自己建立設定交給 wry。
//!
//! 除了網站資料，私密視窗也不寫歷程、不進工作階段、不記關掉的分頁、不提示儲存密碼，
//! AI agent 橋接看不到；這些在各自的地方用 `Browser::is_private` 擋掉。

use crate::store::MediaGrants;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_web_kit::{WKWebView, WKWebViewConfiguration, WKWebsiteDataStore};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

pub struct Private {
    store: Retained<WKWebsiteDataStore>,
    /// 在私密視窗裡切換過廣告阻擋的網站（主機 → 開或關）。不能寫進設定檔，否則磁碟上
    /// 就留下去過哪些網站
    pub shields: RefCell<HashMap<String, bool>>,
    /// 在私密視窗裡改過的縮放比例，同樣不能寫進設定檔
    pub zoom: RefCell<HashMap<String, f64>>,
    /// 在私密視窗裡按了「永遠允許」使用相機、麥克風的網站，私密視窗全部關掉就忘記
    pub media: RefCell<MediaGrants>,
}

impl Private {
    pub fn new() -> Rc<Self> {
        let store = unsafe { WKWebsiteDataStore::nonPersistentDataStore(mtm()) };
        Rc::new(Self { store, shields: RefCell::default(), zoom: RefCell::default(), media: RefCell::default() })
    }

    /// 每個 WebView 要各自一份設定（使用者腳本、過濾規則掛在上面），但網站資料是同一份。
    pub fn config(&self) -> Retained<WKWebViewConfiguration> {
        unsafe {
            let config = WKWebViewConfiguration::new(mtm());
            config.setWebsiteDataStore(&self.store);
            config
        }
    }
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("視窗只在主執行緒建立")
}

/// 用這份設定建立的 WebView，網站資料是不是只在記憶體裡。
pub fn is_private_config(config: &WKWebViewConfiguration) -> bool {
    unsafe { !config.websiteDataStore().isPersistent() }
}

pub fn is_private(webview: &WKWebView) -> bool {
    unsafe { is_private_config(&webview.configuration()) }
}
