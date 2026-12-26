//! 網站要求權限、或要離開網頁時，對話框上要寫什麼、哪些網站可以問。這裡只有純粹的判斷和文字，
//! 不碰 WebKit，可以單獨測試；顯示和回覆在 page.rs。
//!
//! 對話框的文字全部由 Lumen 決定，不放任何網頁提供的內容。網頁能影響的只有自己的主機名稱，
//! 所以主機名稱要完整、不能被截掉後半段：真正決定它是誰的是後半段。

/// 對話框裡主機名稱最多顯示這麼多字；再長就只留後面
const MAX_HOST_CHARS: usize = 60;

/// 網站的來源，例如 `https://meet.example` 或 `http://localhost:3000`。
/// 沒有主機的（沙盒框架、`data:`、`file:`）沒辦法指名是誰，回傳 None。
pub fn origin(scheme: &str, host: &str, port: Option<u16>) -> Option<String> {
    if scheme.is_empty() || host.is_empty() {
        return None;
    }
    let (scheme, host) = (scheme.to_lowercase(), host.to_lowercase());
    // WebKit 給的 IPv6 位址有時有中括號、有時沒有
    let host = if host.contains(':') && !host.starts_with('[') { format!("[{host}]") } else { host };
    let default = match scheme.as_str() {
        "http" => 80,
        "https" => 443,
        _ => 0,
    };
    Some(match port.filter(|p| *p != 0 && *p != default) {
        Some(port) => format!("{scheme}://{host}:{port}"),
        None => format!("{scheme}://{host}"),
    })
}

/// 連線有沒有被竊聽、竄改的可能：https，或根本沒有離開這台電腦。
/// 其他的網站不能用相機和麥克風，不然同一個網路上的人可以假冒它。
pub fn is_secure(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else { return false };
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or_default(),
        None => rest.split(':').next().unwrap_or_default(),
    };
    match scheme {
        "https" => !host.is_empty(),
        "http" => {
            host == "localhost"
                || host.ends_with(".localhost")
                || host == "::1"
                || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}

/// 給使用者看的網站名稱：https 是正常情況，不寫出來；其他的寫清楚。
pub fn display(origin: &str) -> String {
    let (prefix, host) = match origin.split_once("://") {
        Some(("https", host)) => ("", host),
        Some((_, host)) => (&origin[..origin.len() - host.len()], host),
        None => ("", origin),
    };
    let extra = host.chars().count().saturating_sub(MAX_HOST_CHARS);
    if extra == 0 {
        return format!("{prefix}{host}");
    }
    format!("{prefix}…{}", host.chars().skip(extra).collect::<String>())
}

/// 「相機」「麥克風」「相機和麥克風」
pub fn devices(camera: bool, microphone: bool) -> &'static str {
    match (camera, microphone) {
        (true, true) => "相機和麥克風",
        (true, false) => "相機",
        (false, _) => "麥克風",
    }
}

/// 設定頁的清單裡，一筆允許過的網站怎麼稱呼。
pub fn grant_name(origin: &str, top: &str) -> String {
    let name = display(origin);
    if top.is_empty() { name } else { format!("{name}（內嵌在 {}）", display(top)) }
}

/// 使用相機或麥克風的標題。`top` 是外層頁面，不是內嵌的就是空的。
pub fn media_title(origin: &str, top: &str, camera: bool, microphone: bool) -> String {
    let devices = devices(camera, microphone);
    let site = display(origin);
    if top.is_empty() {
        format!("要讓 {site} 使用你的{devices}嗎？")
    } else {
        format!("要讓內嵌在 {} 裡的 {site} 使用你的{devices}嗎？", display(top))
    }
}

/// 離開網頁前的確認的標題。`origin` 是畫面上這一頁的來源。
pub fn leave_title(origin: Option<&str>) -> String {
    format!("要離開{}嗎？", origin.map_or("這個網頁".to_string(), |o| format!(" {} ", display(o))))
}

/// 這次要的包含之前拒絕過的全部裝置，不用再問一次。拒絕「相機和麥克風」之後，網站退一步
/// 只要麥克風是另一個問題，可以再問；拒絕過麥克風、又來要相機和麥克風就不用問了。
pub fn already_refused(denied: (bool, bool), camera: bool, microphone: bool) -> bool {
    (camera || !denied.0) && (microphone || !denied.1)
}

/// 網站要求登入的標題。連線沒有加密時要在標題就看得到，不能只寫在下面的小字。
pub fn login_title(origin: &str) -> String {
    let warning = if is_secure(origin) { "" } else { "（連線沒有加密）" };
    format!("{} 要求登入{warning}", display(origin))
}

pub fn login_detail(origin: &str, failed: bool) -> String {
    let retry = if failed { "使用者名稱或密碼不正確，請再試一次。" } else { "" };
    let connection = match (is_secure(origin), origin.starts_with("https://")) {
        (true, true) => "密碼會經過加密的連線傳給這個網站。",
        (true, false) => "這個網站在你的電腦上，密碼不會離開這台電腦。",
        (false, _) => "同一個網路上的人可能看得到你輸入的密碼，不要用你在別的地方用的密碼。",
    };
    format!("{retry}{connection}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_says_when_the_connection_is_not_encrypted() {
        assert_eq!(login_title("https://nas.example:5001"), "nas.example:5001 要求登入");
        assert_eq!(login_title("http://192.168.1.1"), "http://192.168.1.1 要求登入（連線沒有加密）");
        assert_eq!(login_title("http://localhost:3000"), "http://localhost:3000 要求登入");
        assert!(login_detail("http://192.168.1.1", false).contains("看得到"));
        assert!(!login_detail("https://nas.example", false).contains("看得到"));
        assert!(login_detail("https://nas.example", true).contains("不正確"));
    }

    #[test]
    fn origins_keep_scheme_and_unusual_ports() {
        assert_eq!(origin("https", "Meet.Example", Some(443)).unwrap(), "https://meet.example");
        assert_eq!(origin("https", "meet.example", Some(0)).unwrap(), "https://meet.example");
        assert_eq!(origin("https", "meet.example", Some(8443)).unwrap(), "https://meet.example:8443");
        assert_eq!(origin("http", "localhost", Some(3000)).unwrap(), "http://localhost:3000");
        assert_eq!(origin("http", "::1", Some(80)).unwrap(), "http://[::1]");
        assert_eq!(origin("https", "", None), None);
        assert_eq!(origin("", "a.com", None), None);
    }

    #[test]
    fn only_https_and_this_computer_are_secure() {
        for ok in ["https://a.com", "https://a.com:8443", "http://localhost:3000", "http://app.localhost", "http://127.0.0.1:80", "http://[::1]:9"] {
            assert!(is_secure(ok), "{ok}");
        }
        for bad in ["http://a.com", "http://192.168.1.5", "http://localhost.evil.com", "http://127.0.0.1.evil.com", "file://x", "lumen://app", "https://", "", "localhost"] {
            assert!(!is_secure(bad), "{bad}");
        }
    }

    #[test]
    fn media_titles_name_the_site_and_the_page_around_it() {
        assert_eq!(media_title("https://meet.example", "", true, true), "要讓 meet.example 使用你的相機和麥克風嗎？");
        assert_eq!(media_title("http://localhost:3000", "", false, true), "要讓 http://localhost:3000 使用你的麥克風嗎？");
        assert_eq!(
            media_title("https://ads.net", "https://news.example", true, false),
            "要讓內嵌在 news.example 裡的 ads.net 使用你的相機嗎？"
        );
    }

    #[test]
    fn leaving_names_the_page() {
        assert_eq!(leave_title(Some("https://docs.example")), "要離開 docs.example 嗎？");
        assert_eq!(leave_title(None), "要離開這個網頁嗎？");
    }

    #[test]
    fn long_hosts_keep_the_end_that_matters() {
        let host = format!("https://accounts.bank.com.{}.evil.example", "a".repeat(200));
        let shown = display(&host);
        assert!(shown.starts_with('…') && shown.ends_with(".evil.example"), "{shown}");
        assert_eq!(shown.chars().count(), MAX_HOST_CHARS + 1);
    }

    #[test]
    fn refusing_both_still_lets_a_site_ask_for_one() {
        assert!(!already_refused((true, true), false, true));
        assert!(already_refused((true, true), true, true));
        assert!(already_refused((false, true), true, true));
        assert!(!already_refused((true, false), false, true));
    }
}
