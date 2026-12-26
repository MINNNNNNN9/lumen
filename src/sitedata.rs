//! 網站存在這台電腦上的資料（cookie、本機儲存、快取…）：列出、移除、依時間清除。
//! 分頁都用 WebKit 預設的資料庫（WKWebsiteDataStore），所以只處理那一個。

use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSDate, NSSet, NSString};
use objc2_web_kit::{
    WKWebsiteDataRecord, WKWebsiteDataStore, WKWebsiteDataTypeCookies, WKWebsiteDataTypeDiskCache,
    WKWebsiteDataTypeFetchCache, WKWebsiteDataTypeMemoryCache, WKWebsiteDataTypeOfflineWebApplicationCache,
};
use std::ptr::NonNull;

/// 刪掉也不會影響登入或網站功能，只是下次要重新下載的
fn is_cache(kind: &NSString) -> bool {
    let caches = unsafe {
        [
            WKWebsiteDataTypeDiskCache,
            WKWebsiteDataTypeMemoryCache,
            WKWebsiteDataTypeFetchCache,
            WKWebsiteDataTypeOfflineWebApplicationCache,
        ]
    };
    caches.contains(&kind)
}

fn store(mtm: MainThreadMarker) -> Retained<WKWebsiteDataStore> {
    unsafe { WKWebsiteDataStore::defaultDataStore(mtm) }
}

fn all_types(mtm: MainThreadMarker) -> Retained<NSSet<NSString>> {
    unsafe { WKWebsiteDataStore::allWebsiteDataTypes(mtm) }
}

#[derive(serde::Serialize)]
pub struct Site {
    /// 網站的主網域，由 WebKit 決定
    pub name: String,
    pub kinds: Vec<&'static str>,
}

fn kinds(record: &WKWebsiteDataRecord) -> Vec<&'static str> {
    let types = unsafe { record.dataTypes() }.to_vec();
    let has = |f: &dyn Fn(&NSString) -> bool| types.iter().any(|t| f(t));
    let is_cookie = |t: &NSString| t == unsafe { WKWebsiteDataTypeCookies };
    let mut kinds = Vec::new();
    if has(&is_cookie) {
        kinds.push("cookie");
    }
    if has(&|t| !is_cookie(t) && !is_cache(t)) {
        kinds.push("本機儲存");
    }
    if has(&is_cache) {
        kinds.push("快取");
    }
    kinds
}

/// 哪些網站存了資料，依名稱排序。
pub fn list(mtm: MainThreadMarker, done: impl Fn(Vec<Site>) + 'static) {
    let fetched = RcBlock::new(move |records: NonNull<NSArray<WKWebsiteDataRecord>>| {
        let mut sites: Vec<Site> = unsafe { records.as_ref() }
            .to_vec()
            .iter()
            .map(|r| Site { name: unsafe { r.displayName() }.to_string(), kinds: kinds(r) })
            .collect();
        sites.sort_by(|a, b| a.name.cmp(&b.name));
        done(sites);
    });
    unsafe { store(mtm).fetchDataRecordsOfTypes_completionHandler(&all_types(mtm), &fetched) };
}

/// 移除一個網站的全部資料。`name` 要和 [`list`] 給的一樣，不符合就什麼都不做。
pub fn remove(name: String, mtm: MainThreadMarker, done: impl Fn() + 'static) {
    let done = RcBlock::new(done);
    let fetched = RcBlock::new(move |records: NonNull<NSArray<WKWebsiteDataRecord>>| {
        let matched: Vec<_> = unsafe { records.as_ref() }
            .to_vec()
            .into_iter()
            .filter(|r| unsafe { r.displayName() }.to_string() == name)
            .collect();
        let matched = NSArray::from_retained_slice(&matched);
        unsafe { store(mtm).removeDataOfTypes_forDataRecords_completionHandler(&all_types(mtm), &matched, &done) };
    });
    unsafe { store(mtm).fetchDataRecordsOfTypes_completionHandler(&all_types(mtm), &fetched) };
}

/// 清除 `since`（Unix 秒）之後存的資料。`site` 是 cookie 與網站資料，`cache` 是快取。
/// 種類用「全部扣掉快取」來算，系統以後新增的種類也會清到。
pub fn clear(site: bool, cache: bool, since: u64, mtm: MainThreadMarker, done: impl Fn() + 'static) {
    let types: Vec<_> =
        all_types(mtm).to_vec().into_iter().filter(|t| if is_cache(t) { cache } else { site }).collect();
    let types = NSSet::from_retained_slice(&types);
    let date = NSDate::dateWithTimeIntervalSince1970(since as f64);
    unsafe { store(mtm).removeDataOfTypes_modifiedSince_completionHandler(&types, &date, &RcBlock::new(done)) };
}
