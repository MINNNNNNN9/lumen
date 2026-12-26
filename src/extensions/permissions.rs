//! 擴充功能要的權限，用使用者看得懂的話說出來。只有文字處理，不碰 WebKit。

/// 能讀所有網站的內容。最重要的一項，放在最前面
const ALL_SITES: &str = "讀取和更改你在所有網站上的資料，包括你輸入的內容";

/// 最多列出幾個網站，其他的說個數
const MAX_SITES: usize = 4;

/// 要告訴使用者的權限
const WARNINGS: &[(&str, &str)] = &[
    ("tabs", "知道你開了哪些分頁、去了哪些網站"),
    ("webNavigation", "知道你開了哪些分頁、去了哪些網站"),
    ("history", "讀取和更改你的歷程記錄"),
    ("bookmarks", "讀取和更改你的書籤"),
    ("cookies", "讀取和更改網站的 cookie（登入狀態）"),
    ("clipboardRead", "讀取你拷貝的內容"),
    ("nativeMessaging", "和這台電腦上的其他程式溝通"),
    ("declarativeNetRequest", "擋掉或更改網頁的連線"),
    ("declarativeNetRequestWithHostAccess", "擋掉或更改網頁的連線"),
    ("declarativeNetRequestFeedback", "知道你開了哪些分頁、去了哪些網站"),
    ("webRequest", "查看網頁的連線"),
    ("webRequestBlocking", "查看網頁的連線"),
    ("webRequestAuthProvider", "查看網頁的連線"),
    ("clipboardWrite", "更改你拷貝的內容"),
    ("userScripts", "在網頁上執行你另外加入的程式"),
    ("downloads", "管理你的下載項目"),
    ("geolocation", "知道你的位置"),
    ("notifications", "顯示通知"),
];

/// 不會碰到隱私的，不用說。也不在上面的，會把名稱直接列出來
const HARMLESS: &[&str] = &[
    "activeTab", "alarms", "contextMenus", "favicon", "idle", "menus", "offscreen", "scripting", "sidePanel", "storage",
    "unlimitedStorage",
];

/// 這樣的網址規則包含所有網站嗎？
fn covers_everything(pattern: &str) -> bool {
    if pattern == "<all_urls>" {
        return true;
    }
    let host = pattern.split_once("://").and_then(|(_, rest)| rest.split('/').next());
    host.is_some_and(|h| h == "*" || h == "*.*" || (h.starts_with("*.") && !h[2..].contains('.')))
}

/// 規則分成 (協定, 主機, 路徑)。
fn parts(pattern: &str) -> Option<(&str, &str, &str)> {
    if pattern == "<all_urls>" {
        return Some(("*", "*", "/*"));
    }
    let (scheme, rest) = pattern.split_once("://")?;
    let slash = rest.find('/')?;
    Some((scheme, &rest[..slash], &rest[slash..]))
}

/// 同意過 `old` 的話，`new` 是不是本來就能用。看不懂的規則只有完全一樣才算。
fn covered(new: &str, old: &[String]) -> bool {
    let Some((scheme, host, path)) = parts(new) else { return old.iter().any(|o| o == new) };
    // 「*」是 http 和 https 兩種，要都同意過
    let schemes: &[&str] = if scheme == "*" { &["http", "https"] } else { &[scheme] };
    let same_host = |old: &str| match old.strip_prefix("*.") {
        _ if old == "*" || old == host => true,
        Some(base) => {
            let host = host.strip_prefix("*.").unwrap_or(host);
            host == base || host.strip_suffix(base).is_some_and(|sub| sub.ends_with('.'))
        }
        None => false,
    };
    schemes.iter().all(|scheme| {
        old.iter().filter_map(|o| parts(o)).any(|(s, h, p)| {
            (s == *scheme || (s == "*" && matches!(*scheme, "http" | "https"))) && same_host(h) && (p == "/*" || p == path)
        })
    })
}

/// 規則是哪個網站，給使用者看的。
fn site(pattern: &str) -> String {
    match parts(pattern) {
        Some((_, host, _)) if !host.is_empty() => match host.strip_prefix("*.") {
            Some(base) => format!("{base}（含所有子網域）"),
            None => host.to_string(),
        },
        _ => pattern.to_string(),
    }
}

fn describe_sites(patterns: &[String]) -> Option<String> {
    if patterns.iter().any(|p| covers_everything(p)) {
        return Some(ALL_SITES.to_string());
    }
    let mut sites: Vec<String> = patterns.iter().map(|p| site(p)).collect();
    sites.sort();
    sites.dedup();
    let more = sites.len().saturating_sub(MAX_SITES);
    let shown = sites[..sites.len() - more].join("、");
    let more = if more > 0 { format!(" 和另外 {more} 個網站") } else { String::new() };
    (!sites.is_empty()).then(|| format!("讀取和更改你在 {shown}{more}上的資料"))
}

fn describe_permissions(permissions: &[String]) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for (name, text) in WARNINGS {
        if permissions.iter().any(|p| p == name) && !lines.iter().any(|l| l == text) {
            lines.push(text.to_string());
        }
    }
    let known = |p: &str| HARMLESS.contains(&p) || WARNINGS.iter().any(|(name, _)| *name == p);
    lines.extend(permissions.iter().filter(|p| !known(p)).map(|p| format!("使用「{p}」（Lumen 不認得的權限）")));
    lines
}

/// 給使用者看的權限說明，最重要的在前面。空的表示不需要什麼特別的權限。
pub fn describe(permissions: &[String], patterns: &[String]) -> Vec<String> {
    describe_sites(patterns).into_iter().chain(describe_permissions(permissions)).collect()
}

/// 新版比使用者同意過的多要了什麼。空的就可以直接更新。
///
/// 網站要比規則，不能比說明：說明會省略，換成別的網站也可能是同一句話。
pub fn added(old: (&[String], &[String]), new: (&[String], &[String])) -> Vec<String> {
    let known = describe_permissions(old.0);
    let sites: Vec<String> = new.1.iter().filter(|p| !covered(p, old.1)).cloned().collect();
    let permissions = describe_permissions(new.0).into_iter().filter(|l| !known.contains(l));
    describe_sites(&sites).into_iter().chain(permissions).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn describes_what_matters() {
        let all = describe(&list(&["storage", "tabs", "webNavigation"]), &list(&["*://*/*", "https://a.com/*"]));
        assert_eq!(all, [ALL_SITES, "知道你開了哪些分頁、去了哪些網站"]);
        assert_eq!(describe(&list(&["storage", "alarms"]), &[]), Vec::<String>::new());
        for everything in ["<all_urls>", "http://*/*", "https://*.com/*"] {
            assert_eq!(describe(&[], &list(&[everything])), [ALL_SITES], "{everything}");
        }
        assert_eq!(
            describe(&[], &list(&["https://*.b.com/*", "https://a.com/x", "http://a.com/*"])),
            ["讀取和更改你在 a.com、b.com（含所有子網域）上的資料"]
        );
        let many: Vec<String> = (0..9).map(|i| format!("https://s{i}.com/*")).collect();
        assert!(describe(&[], &many)[0].contains("另外 5 個網站"));
    }

    #[test]
    fn updates_only_ask_about_new_things() {
        let (old, all) = (list(&["storage", "tabs"]), list(&["<all_urls>"]));
        assert!(added((&old, &all), (&list(&["tabs", "alarms", "webNavigation"]), &list(&["*://*/*", "https://a.com/*"]))).is_empty());
        assert_eq!(added((&old, &all), (&list(&["tabs", "cookies"]), &all)), ["讀取和更改網站的 cookie（登入狀態）"]);
        let a = list(&["https://a.com/*"]);
        assert_eq!(added((&old, &a), (&old, &all)), [ALL_SITES]);
        assert_eq!(added((&old, &a), (&old, &list(&["https://a.com/*", "https://b.com/*"]))), ["讀取和更改你在 b.com上的資料"]);
        assert!(added((&old, &a), (&old, &a)).is_empty());
        assert_eq!(added((&old, &a), (&list(&["privacy"]), &a)), ["使用「privacy」（Lumen 不認得的權限）"]);
    }

    /// 說明一樣，但其實多了網站
    #[test]
    fn wider_sites_are_never_silent() {
        let widened = |old: &[&str], new: &[&str]| !added((&[], &list(old)), (&[], &list(new))).is_empty();
        assert!(widened(&["https://a.com/*"], &["https://*.a.com/*"]));
        assert!(widened(&["https://a.com/x"], &["https://a.com/*"]));
        assert!(widened(&["https://a.com/*"], &["*://a.com/*"]));
        assert!(widened(&["https://*.a.com/*"], &["https://evila.com/*"]));
        assert!(widened(&["https://*.a.com/*"], &["https://*/*"]));
        assert!(widened(&["https://a.com/*"], &["file:///*"]));
        let six = |last: &str| ["1", "2", "3", "4", "5", last].map(|n| format!("https://{n}.com/*"));
        assert!(!added((&[], &six("6")), (&[], &six("7"))).is_empty());

        assert!(!widened(&["*://*.a.com/*"], &["https://a.com/x", "http://b.a.com/*", "https://*.b.a.com/*"]));
        assert!(!widened(&["http://*/*", "https://*/*"], &["*://*/*", "<all_urls>", "https://*.a.com/*"]));
    }
}
