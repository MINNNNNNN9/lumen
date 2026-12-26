//! `lumen://app/...` 內部頁面：瀏覽器外框（分頁列、工具列、書籤列）、新分頁、歷程記錄與下載項目。

use std::borrow::Cow;
use std::sync::Mutex;
use wry::WebViewId;
use wry::http::{Request, Response, header::CONTENT_TYPE};

/// 所有內部頁面的網址開頭
pub const ORIGIN: &str = "lumen://app/";
pub const CHROME_URL: &str = "lumen://app/chrome";
pub const NEWTAB_URL: &str = "lumen://app/newtab";
pub const HISTORY_URL: &str = "lumen://app/history";
pub const DOWNLOADS_URL: &str = "lumen://app/downloads";
pub const BOOKMARKS_URL: &str = "lumen://app/bookmarks";
pub const SETTINGS_URL: &str = "lumen://app/settings";
pub const EXTENSIONS_URL: &str = "lumen://app/extensions";

const CHROME_HTML: &str = include_str!("../ui/chrome.html");
const NEWTAB_HTML: &str = include_str!("../ui/newtab.html");
const HISTORY_HTML: &str = include_str!("../ui/history.html");
const DOWNLOADS_HTML: &str = include_str!("../ui/downloads.html");
const BOOKMARKS_HTML: &str = include_str!("../ui/bookmarks.html");
const SETTINGS_HTML: &str = include_str!("../ui/settings.html");
const EXTENSIONS_HTML: &str = include_str!("../ui/extensions.html");

/// 新分頁顯示的資料（常用網站、廣告阻擋狀態），由主執行緒更新。
pub static NEWTAB_DATA: Mutex<String> = Mutex::new(String::new());

type Handler = fn(WebViewId, Request<Vec<u8>>) -> Response<Cow<'static, [u8]>>;

/// 一般視窗或私密視窗的 `lumen://` 處理函式。
pub fn protocol_for(private: bool) -> Handler {
    if private { private_protocol } else { protocol }
}

fn respond(mime: &str, body: Cow<'static, [u8]>) -> Response<Cow<'static, [u8]>> {
    Response::builder()
        .header(CONTENT_TYPE, mime)
        .header("Cache-Control", "no-store")
        .body(body)
        .unwrap()
}

/// 私密視窗用的版本：頁面的 `<html>` 多一個 `data-private`，由頁面自己換外觀；
/// 也拿不到常用網站和造訪數。
fn private_protocol(id: WebViewId, req: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let mark = |html: &str| Cow::Owned(html.replacen("<html", "<html data-private", 1).into_bytes());
    match req.uri().path() {
        "/chrome" => respond("text/html; charset=utf-8", mark(CHROME_HTML)),
        "/newtab" => respond("text/html; charset=utf-8", mark(NEWTAB_HTML)),
        "/data.json" => {
            let data = NEWTAB_DATA.lock().map(|d| d.clone()).unwrap_or_default();
            respond("application/json", Cow::Owned(without_history(&data).into_bytes()))
        }
        _ => protocol(id, req),
    }
}

/// 只挑和瀏覽紀錄無關的欄位，之後 `NEWTAB_DATA` 加了新東西也不會不小心帶進來。
fn without_history(data: &str) -> String {
    let data: serde_json::Value = serde_json::from_str(data).unwrap_or_default();
    let keep = ["search", "rules", "shieldsReady", "shieldsOn"].map(|key| (key.to_string(), data[key].clone()));
    serde_json::Value::Object(keep.into_iter().collect()).to_string()
}

fn protocol(_id: WebViewId, req: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    match req.uri().path() {
        "/chrome" => respond("text/html; charset=utf-8", Cow::Borrowed(CHROME_HTML.as_bytes())),
        "/newtab" => respond("text/html; charset=utf-8", Cow::Borrowed(NEWTAB_HTML.as_bytes())),
        "/history" => respond("text/html; charset=utf-8", Cow::Borrowed(HISTORY_HTML.as_bytes())),
        "/downloads" => respond("text/html; charset=utf-8", Cow::Borrowed(DOWNLOADS_HTML.as_bytes())),
        "/bookmarks" => respond("text/html; charset=utf-8", Cow::Borrowed(BOOKMARKS_HTML.as_bytes())),
        "/settings" => respond("text/html; charset=utf-8", Cow::Borrowed(SETTINGS_HTML.as_bytes())),
        "/extensions" => respond("text/html; charset=utf-8", Cow::Borrowed(EXTENSIONS_HTML.as_bytes())),
        "/data.json" => {
            let data = NEWTAB_DATA.lock().map(|d| d.clone()).unwrap_or_default();
            let data = if data.is_empty() { "{}".to_string() } else { data };
            respond("application/json", Cow::Owned(data.into_bytes()))
        }
        _ => Response::builder()
            .status(404)
            .body(Cow::Borrowed(&b"not found"[..]))
            .unwrap(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn private(path: &str) -> String {
        let req = Request::builder().uri(format!("lumen://app{path}")).body(Vec::new()).unwrap();
        String::from_utf8(private_protocol("t", req).into_body().into_owned()).unwrap()
    }

    #[test]
    fn private_pages_are_marked() {
        for path in ["/chrome", "/newtab"] {
            assert!(private(path).contains("<html data-private lang="), "{path}");
        }
        assert!(!CHROME_HTML.contains("<html data-private"));
    }

    #[test]
    fn private_newtab_gets_no_history() {
        let data = r#"{"topSites":[{"url":"https://a.com/"}],"sites":5,"rules":7,"shieldsReady":true,"search":{"name":"G"}}"#;
        let kept: serde_json::Value = serde_json::from_str(&without_history(data)).unwrap();
        assert_eq!((&kept["rules"], &kept["search"]["name"]), (&7.into(), &"G".into()));
        assert!(kept.get("topSites").is_none() && kept.get("sites").is_none());
        assert!(without_history("").starts_with('{'));
    }
}
