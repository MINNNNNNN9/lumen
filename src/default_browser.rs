//! 設為 macOS 的預設瀏覽器，以及接收別的 App 開過來的連結。
//!
//! 系統用 App 的 Info.plist 認得誰能開網頁，所以只有打包成 `Lumen.app` 才能設；
//! 直接執行編譯出來的執行檔時沒有 Info.plist，這裡一律回報不支援。

use block2::RcBlock;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSBundle, NSError, NSString, NSURL};

/// 要和 `packaging/Info.plist` 一致
const BUNDLE_ID: &str = "dev.lumen.browser";

/// 是不是從 `Lumen.app` 執行的。
pub fn in_bundle() -> bool {
    NSBundle::mainBundle().bundleIdentifier().is_some_and(|id| id.to_string() == BUNDLE_ID)
}

/// 目前的預設瀏覽器是不是這一份 Lumen。
pub fn is_default() -> bool {
    let Some(url) = NSURL::URLWithString(&NSString::from_str("https://example.com")) else { return false };
    let path = |url: &NSURL| url.path().map(|p| p.to_string());
    in_bundle()
        && NSWorkspace::sharedWorkspace()
            .URLForApplicationToOpenURL(&url)
            .is_some_and(|app| path(&app) == path(&NSBundle::mainBundle().bundleURL()))
}

/// 請系統把 Lumen 設成預設瀏覽器。macOS 會自己跳視窗問使用者，回答後呼叫 `done`；
/// `Err` 是系統給的原因（使用者拒絕也算）。`done` 可能在背景執行緒被呼叫。
pub fn set_default(done: impl Fn(Result<(), String>) + Send + 'static) {
    let finished = RcBlock::new(move |error: *mut NSError| {
        done(match unsafe { error.as_ref() } {
            None => Ok(()),
            Some(e) => Err(e.localizedDescription().to_string()),
        });
    });
    // 指定 http 時系統會連 https 一起換，也只問一次
    NSWorkspace::sharedWorkspace().setDefaultApplicationAtURL_toOpenURLsWithScheme_completionHandler(
        &NSBundle::mainBundle().bundleURL(),
        &NSString::from_str("http"),
        Some(&finished),
    );
}

/// 別的 App 交過來的網址能不能開。Info.plist 只登記了網頁和 HTML 檔，這裡再確認一次，
/// 不讓外部程式開 Lumen 的內部頁面或執行 `javascript:`。
pub fn accepts(url: &str) -> bool {
    ["http://", "https://", "file:///"].iter().any(|p| url.starts_with(p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_web_pages_from_outside() {
        assert!(accepts("https://example.com/a?b=1"));
        assert!(accepts("http://192.168.1.1/"));
        assert!(accepts("file:///Users/me/a.html"));
        for bad in ["lumen://app/history", "javascript:alert(1)", "data:text/html,x", "about:blank", "ftp://x/", ""] {
            assert!(!accepts(bad), "{bad}");
        }
    }

    #[test]
    fn bundle_id_matches_info_plist() {
        let plist = include_str!("../packaging/Info.plist");
        assert!(plist.contains(&format!("<string>{BUNDLE_ID}</string>")));
    }
}
