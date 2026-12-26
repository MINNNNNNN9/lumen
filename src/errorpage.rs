//! 網頁打不開時顯示的頁面：把 WebKit 的錯誤代碼翻成看得懂的原因，組成 HTML。
//! 這裡只有純粹的文字處理，可以單獨測試；攔截錯誤和載入頁面在 navigation.rs。
//!
//! 頁面本身沒有腳本，也沒有任何權限。它的來源是一個沒有人能載入的協定（[`BASE_URL`]），
//! 不是 `lumen://`，所以碰不到內部頁面的功能；也不能用 `about:blank`，那會繼承開啟者的來源，
//! 惡意網頁就能用 `window.open` 開一個打不開的銀行網址，再改寫裡面的內容，而網址列上寫著銀行。

const TEMPLATE: &str = include_str!("../ui/error.html");

/// 錯誤頁自己的網址。網頁沒辦法載入這個協定，所以看到它就知道是我們的錯誤頁
pub const BASE_URL: &str = "lumen-error://page/";
/// 「重試」連到這裡，由 WebView 的導覽處理函式攔下來重新載入
pub const RETRY_URL: &str = "lumen-error://retry/";

/// 太長的網址顯示前面這麼多字就好
const MAX_URL_CHARS: usize = 400;

#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// 不是錯誤：使用者按了停止、變成下載、又去了別的地方
    Ignore,
    /// 這種網址 Lumen 不會開（`mailto:` 等等）。原本的頁面還好好的，留在原地
    Unsupported,
    Show(Reason),
}

#[derive(Debug, PartialEq)]
pub struct Reason {
    pub title: &'static str,
    pub detail: &'static str,
}

const LOCAL_NETWORK: &str = "如果是同一個網路上的裝置，請到「系統設定 > 隱私權與安全性 > 區域網路」確認 Lumen 可以使用區域網路，也確認這台 Mac 已經連上網路。";

/// 錯誤是什麼意思。`url` 是沒有打開的網址。
pub fn classify(domain: &str, code: isize, url: &str) -> Outcome {
    let web = url.starts_with("http://") || url.starts_with("https://");
    let show = |title, detail| Outcome::Show(Reason { title, detail });
    if domain.starts_with("WebKit") {
        return match code {
            // 102：被取消或變成下載。204：由外掛或系統接手
            102 | 204 => Outcome::Ignore,
            101 if !web => Outcome::Unsupported,
            103 => show("這個連接埠不能使用", "為了安全，瀏覽器不會連到這個連接埠。"),
            104 => show("這是廣告或追蹤器的網址", "Lumen 沒有載入它。如果你信任這個網站，可以按網址列右邊的重量，取消「不載入廣告」。"),
            _ => unknown(),
        };
    }
    if domain == "NSPOSIXErrorDomain" {
        return match code {
            54 | 57 | 60 => show("連線中斷了", "和網站之間的連線突然斷掉，請再試一次。"),
            61 => refused(),
            _ => unknown(),
        };
    }
    if domain != "NSURLErrorDomain" {
        return unknown();
    }
    match code {
        -999 => Outcome::Ignore,
        -1000 | -1002 if !web => Outcome::Unsupported,
        -1000 => show("網址不正確", "請檢查網址有沒有打錯。"),
        -1001 => show("等太久沒有回應", "網站可能太忙，或網路不太穩定，請稍後再試。"),
        -1003 | -1006 => show("找不到這個網站", "請檢查網址有沒有打錯，或網路是否正常。"),
        -1004 => refused(),
        -1005 => show("連線中斷了", "和網站之間的連線突然斷掉，請再試一次。"),
        -1007 | -1010 => show("網站一直轉來轉去", "這個網站把網址轉到別處，又轉回來，沒有盡頭，可能是網站的設定有問題。"),
        -1009 | -1020 if is_local(url) => show("連不上區域網路", LOCAL_NETWORK),
        -1009 | -1018 | -1020 => show("沒有網路連線", "請檢查 Wi-Fi 或網路線，連上之後再試一次。"),
        -1011 | -1014 | -1015 | -1016 | -1017 => show("網站的回應有問題", "網站傳回的內容不完整或看不懂，可能是它暫時故障。"),
        -1022 => show("這個連線沒有加密", "系統不允許用沒有加密的方式開啟這個網址。"),
        -1100 => show("找不到檔案", "檔案可能被移動或刪除了。"),
        -1101 => show("這是資料夾", "Lumen 不能顯示資料夾的內容。"),
        -1102 => show("沒有權限打開", "你沒有讀取這個檔案的權限。"),
        -1200 => show("沒辦法建立安全連線", "網站的加密設定有問題，或連線被竄改，所以沒有打開。"),
        // 憑證有問題就是不開，也不提供「仍要繼續」：分不出是網站忘了更新，還是有人在中間假冒
        -1201 => show("網站的憑證過期了", "沒辦法確認對方是不是真的網站，為了保護你的資料，所以沒有打開。也請檢查這台 Mac 的日期和時間是否正確。"),
        -1204 => show("網站的憑證還沒生效", "沒辦法確認對方是不是真的網站，為了保護你的資料，所以沒有打開。也請檢查這台 Mac 的日期和時間是否正確。"),
        -1202 | -1203 => show("沒辦法確認網站的身分", "網站的憑證不是由可信任的單位發出，或不是發給這個網址的，可能有人假冒它。為了保護你的資料，所以沒有打開。"),
        -1205 | -1206 => show("網站要求你的憑證", "這個網站要用憑證確認你的身分，Lumen 目前不支援。"),
        _ => unknown(),
    }
}

fn refused() -> Outcome {
    Outcome::Show(Reason {
        title: "連不上這個網站",
        detail: "伺服器沒有接受連線，可能暫時關閉，或網址的連接埠不對。",
    })
}

fn unknown() -> Outcome {
    Outcome::Show(Reason { title: "沒辦法開啟這個網頁", detail: "發生沒有預期到的錯誤，請再試一次。" })
}

/// 是不是同一個網路上的裝置
fn is_local(url: &str) -> bool {
    let rest = url.split_once("://").map_or("", |(_, r)| r);
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once(':').map_or(host, |(h, _)| h);
    host.ends_with(".local") || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_private() || ip.is_link_local())
}

/// 錯誤頁的 HTML。
pub fn html(reason: &Reason, url: &str, domain: &str, code: isize) -> String {
    page(reason.title, reason.detail, url, "重試", &format!("{domain} {code}"))
}

/// 網頁當掉時的說明。
pub fn crashed(url: &str) -> String {
    page(
        "這個網頁當掉了",
        "其他分頁不受影響。重新載入通常就會恢復；如果一直當掉，可能是網頁本身的問題。",
        url,
        "重新載入",
        "網頁行程意外結束",
    )
}

fn page(title: &str, detail: &str, url: &str, button: &str, code: &str) -> String {
    let mut shown: String = url.chars().take(MAX_URL_CHARS).collect();
    if shown.len() < url.len() {
        shown.push('…');
    }
    fill(TEMPLATE, &[
        ("title", title),
        ("detail", detail),
        ("url", &shown),
        ("retry", RETRY_URL),
        ("button", button),
        ("code", code),
    ])
}

/// 把 `{{名稱}}` 換成跳脫過的文字。只掃一遍，所以網址裡剛好有 `{{…}}` 也不會再被代換。
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(template.len() + 512);
    let mut rest = template;
    while let Some((before, after)) = rest.split_once("{{") {
        out.push_str(before);
        let Some((name, after)) = after.split_once("}}") else { break };
        let value = values.iter().find(|(n, _)| *n == name).map_or("", |(_, v)| v);
        escape_into(value, &mut out);
        rest = after;
    }
    out.push_str(rest);
    out
}

fn escape_into(text: &str, out: &mut String) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
}

/// 網址的協定，給「不能開啟」的提示用。網頁可以自己取名，所以只留合法的字、限制長度。
pub fn scheme(url: &str) -> String {
    let name = url.split(':').next().unwrap_or_default();
    name.chars().filter(|c| c.is_ascii_alphanumeric() || "+-.".contains(*c)).take(20).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn title(code: isize) -> &'static str {
        match classify("NSURLErrorDomain", code, "https://a.com/") {
            Outcome::Show(r) => r.title,
            other => panic!("{code}: {other:?}"),
        }
    }

    #[test]
    fn stopping_and_downloading_are_not_errors() {
        assert_eq!(classify("NSURLErrorDomain", -999, "https://a.com/"), Outcome::Ignore);
        assert_eq!(classify("WebKitErrorDomain", 102, "https://a.com/x.zip"), Outcome::Ignore);
        assert_eq!(classify("WebKitErrorDomain", 204, "https://a.com/x.mov"), Outcome::Ignore);
    }

    #[test]
    fn links_for_other_apps_leave_the_page_alone() {
        assert_eq!(classify("NSURLErrorDomain", -1002, "mailto:a@b.c"), Outcome::Unsupported);
        assert_eq!(classify("WebKitErrorDomain", 101, "zoommtg://x"), Outcome::Unsupported);
        assert_eq!(scheme("mailto:a@b.c"), "mailto");
        assert_eq!(scheme("<b>x\u{202e}</b>:y"), "bxb");
    }

    #[test]
    fn common_failures_say_what_went_wrong() {
        assert_eq!(title(-1003), "找不到這個網站");
        assert_eq!(title(-1009), "沒有網路連線");
        assert_eq!(title(-1004), "連不上這個網站");
        assert_eq!(title(-1001), "等太久沒有回應");
        assert_eq!(title(-1202), "沒辦法確認網站的身分");
        assert_eq!(title(-98765), "沒辦法開啟這個網頁");
        // 區域網路被系統擋住時看起來也是「離線」，要講到重點
        let local = classify("NSURLErrorDomain", -1009, "http://192.168.1.1:8080/");
        assert!(matches!(local, Outcome::Show(Reason { title: "連不上區域網路", .. })), "{local:?}");
    }

    #[test]
    fn page_shows_the_url_as_text() {
        let reason = Reason { title: "T", detail: "D" };
        let html = html(&reason, "https://a.com/\"><script>x</script>?{{code}}&'", "NSURLErrorDomain", -1003);
        assert!(!html.contains("<script"), "{html}");
        assert!(html.contains("https://a.com/&quot;&gt;&lt;script&gt;x&lt;/script&gt;?{{code}}&amp;&#39;"), "{html}");
        assert!(html.contains("NSURLErrorDomain -1003"));
        assert!(html.contains(&format!("href=\"{RETRY_URL}\"")));
        // 樣板裡每個欄位都有填到
        for name in ["title", "detail", "url", "retry", "button"] {
            assert!(!html.contains(&format!("{{{{{name}}}}}")), "{name} 沒有填");
        }
    }

    #[test]
    fn long_urls_are_clipped() {
        let html = crashed(&format!("https://a.com/{}", "字".repeat(1000)));
        assert!(html.contains('…'));
        assert!(html.matches('字').count() < MAX_URL_CHARS + 10);
    }
}
