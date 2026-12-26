//! `lumen://app/...` 內部頁面：瀏覽器外框（分頁列、工具列、書籤列）、新分頁、歷程記錄與下載項目。

use std::borrow::Cow;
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

/// 私密視窗用的版本：頁面的 `<html>` 多一個 `data-private`，由頁面自己換外觀。
fn private_protocol(id: WebViewId, req: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let mark = |html: &str| Cow::Owned(html.replacen("<html", "<html data-private", 1).into_bytes());
    match req.uri().path() {
        "/chrome" => respond("text/html; charset=utf-8", mark(CHROME_HTML)),
        "/newtab" => respond("text/html; charset=utf-8", mark(NEWTAB_HTML)),
        _ => protocol(id, req),
    }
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
}
