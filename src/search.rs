//! 搜尋引擎：網址列與新分頁用哪一個、`g 貓` 這種關鍵字怎麼對應，以及使用者自己輸入的
//! 網址要怎麼檢查。純邏輯，不碰 WebKit。

use std::sync::RwLock;

pub struct Engine {
    pub id: &'static str,
    pub name: &'static str,
    /// 網址列開頭打這個再加空白，就改用這個搜尋引擎
    pub keyword: &'static str,
    /// `%s` 換成搜尋字詞
    pub template: &'static str,
}

/// 第一個是預設。關鍵字避開單獨一個字母（`g`、`d` 除外），因為「b 群」「c 語言」
/// 這種開頭很常見，會被誤認成指定搜尋引擎。
pub const ENGINES: &[Engine] = &[
    Engine { id: "duckduckgo", name: "DuckDuckGo", keyword: "d", template: "https://duckduckgo.com/?q=%s" },
    Engine { id: "google", name: "Google", keyword: "g", template: "https://www.google.com/search?q=%s" },
    Engine { id: "bing", name: "Bing", keyword: "bi", template: "https://www.bing.com/search?q=%s" },
    Engine { id: "startpage", name: "Startpage", keyword: "sp", template: "https://www.startpage.com/do/search?q=%s" },
];
/// 使用者自訂的搜尋引擎，網址範本存在設定裡
pub const CUSTOM: &str = "custom";
pub const CUSTOM_NAME: &str = "自訂搜尋引擎";
pub const CUSTOM_KEYWORD: &str = "cu";

const MAX_URL: usize = 2048;

/// 目前生效的搜尋設定。
struct Config {
    /// [`ENGINES`] 的 id 或 [`CUSTOM`]
    engine: String,
    /// 檢查過的網址範本；沒設定時是空字串
    custom: String,
}

/// 網址列、新分頁、命令列參數都會用到，而且多半是拿不到 `Browser` 的小函式，所以放全域。
static CONFIG: RwLock<Config> = RwLock::new(Config { engine: String::new(), custom: String::new() });

/// 啟動時與設定改變時呼叫。`custom` 檢查不過（例如有人手動改壞設定檔）就當成沒設定。
pub fn configure(engine: &str, custom: &str) {
    if let Ok(mut c) = CONFIG.write() {
        *c = Config { engine: engine.to_string(), custom: check_template(custom).unwrap_or_default() };
    }
}

fn with<R>(f: impl FnOnce(&Config) -> R) -> R {
    // 持有鎖的時候不會 panic，就算中毒了資料也還是完整的
    f(&CONFIG.read().unwrap_or_else(|e| e.into_inner()))
}

/// 用目前的搜尋引擎搜尋。
pub fn url(text: &str) -> String {
    with(|c| fill(c.template(), text.trim()))
}

/// `g 貓` → 用 Google 搜尋「貓」。開頭不是關鍵字時回傳 None。
pub fn keyword_url(text: &str) -> Option<String> {
    with(|c| c.keyword_url(text))
}

/// 這是不是搜尋結果頁。「接著看」不列這種頁面。
pub fn is_results_page(url: &str) -> bool {
    with(|c| c.is_results_page(url))
}

/// 目前搜尋引擎的 (名稱, 網址範本)，給網址列的提示文字與新分頁的搜尋框用。
pub fn current() -> (&'static str, String) {
    with(|c| (c.name(), c.template().to_string()))
}

impl Config {
    fn find(&self) -> Option<&'static Engine> {
        ENGINES.iter().find(|e| e.id == self.engine)
    }

    fn uses_custom(&self) -> bool {
        self.engine == CUSTOM && !self.custom.is_empty()
    }

    fn name(&self) -> &'static str {
        if self.uses_custom() { CUSTOM_NAME } else { self.find().unwrap_or(&ENGINES[0]).name }
    }

    /// 認不得的、或選了自訂卻沒有範本的，用預設的引擎，不會變成不能搜尋。
    fn template(&self) -> &str {
        if self.uses_custom() { &self.custom } else { self.find().unwrap_or(&ENGINES[0]).template }
    }

    fn keyword_url(&self, text: &str) -> Option<String> {
        let (word, query) = text.trim().split_once(char::is_whitespace)?;
        let query = query.trim();
        if query.is_empty() {
            return None;
        }
        // 只認小寫：「D 槽」「G 點」是一般的搜尋字詞
        let template = if word == CUSTOM_KEYWORD && !self.custom.is_empty() {
            &self.custom
        } else {
            ENGINES.iter().find(|e| e.keyword == word)?.template
        };
        Some(fill(template, query))
    }

    /// 不只看目前選的引擎：換過引擎的話，歷程裡還有舊引擎的結果頁。
    fn is_results_page(&self, url: &str) -> bool {
        ENGINES
            .iter()
            .map(|e| e.template)
            .chain((!self.custom.is_empty()).then_some(self.custom.as_str()))
            .filter_map(|t| t.split_once("%s").map(|(before, _)| before))
            // `%s` 在路徑裡的（例如維基百科 `/wiki/%s`）分不出是搜尋還是一般頁面，不算
            .any(|before| before.contains('?') && url.starts_with(before))
    }
}

fn percent_encode(text: &str) -> String {
    let mut out = String::new();
    for b in text.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            b' ' => out.push('+'),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

fn fill(template: &str, text: &str) -> String {
    let query = percent_encode(text);
    // 「+ 代表空白」只在問號後面成立，放在路徑裡要寫成 %20（文字本身的 + 已經編成 %2B）
    let in_path = template.split_once("%s").is_some_and(|(before, _)| !before.contains('?'));
    template.replace("%s", &if in_path { query.replace('+', "%20") } else { query })
}

/// 檢查自訂的網址範本，回傳整理過的；錯誤訊息直接給使用者看。
/// `%s` 不能在主機名稱裡，否則打什麼字就會連到什麼網站。
pub fn check_template(text: &str) -> Result<String, &'static str> {
    let t = text.trim();
    let rest = t
        .strip_prefix("https://")
        .or_else(|| t.strip_prefix("http://"))
        .ok_or("網址要以 https:// 或 http:// 開頭")?;
    if t.len() > MAX_URL {
        return Err("網址太長");
    }
    if t.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("網址裡不能有空白");
    }
    if !t.contains("%s") {
        return Err("網址裡要有 %s，代表搜尋字詞的位置");
    }
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if host.contains("%s") {
        return Err("%s 不能放在網站名稱裡");
    }
    if !valid_host(host) {
        return Err("網站名稱不正確");
    }
    Ok(t.to_string())
}

/// 首頁、啟動頁：使用者輸入的文字 → 完整的 http(s) 網址。沒寫協定的補上 https。
/// 其他協定（`javascript:`、`file:`…）一律不接受。
pub fn web_url(text: &str) -> Option<String> {
    let t = text.trim();
    if t.is_empty() || t.len() > MAX_URL || t.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let lower = t.to_lowercase();
    let full = if lower.starts_with("https://") || lower.starts_with("http://") {
        t.to_string()
    } else if t.contains("://") {
        return None;
    } else {
        let scheme = if lower.starts_with("localhost") || lower.starts_with("127.0.0.1") { "http" } else { "https" };
        format!("{scheme}://{t}")
    };
    let host = full.split_once("://")?.1.split(['/', '?', '#']).next()?;
    valid_host(host).then_some(full)
}

/// `主機` 或 `主機:連接埠`。不接受帳號密碼（`user@host`）：容易看錯實際連到哪裡。
fn valid_host(host: &str) -> bool {
    let (name, port) = match host.rsplit_once(':') {
        Some((name, port)) if !host.ends_with(']') => (name, port),
        _ => (host, "0"),
    };
    let ip6 = name.strip_prefix('[').and_then(|n| n.strip_suffix(']'));
    let name_ok = match ip6 {
        Some(ip) => ip.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            name.split('.').all(|label| {
                !label.is_empty() && label.chars().all(|c| c.is_alphanumeric() || c == '-' || c == '_')
            })
        }
    };
    name_ok && port.parse::<u16>().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(engine: &str, custom: &str) -> Config {
        Config { engine: engine.into(), custom: custom.into() }
    }

    #[test]
    fn default_and_fallback_engine() {
        for (engine, custom) in [("", ""), ("duckduckgo", ""), ("沒有這個", ""), (CUSTOM, "")] {
            assert_eq!(config(engine, custom).name(), "DuckDuckGo");
            assert_eq!(config(engine, custom).template(), "https://duckduckgo.com/?q=%s");
        }
        assert_eq!(config("google", "").template(), "https://www.google.com/search?q=%s");
        let c = config(CUSTOM, "https://a.com/?q=%s");
        assert_eq!((c.name(), c.template()), (CUSTOM_NAME, "https://a.com/?q=%s"));
    }

    #[test]
    fn keywords_pick_the_engine() {
        let c = config("duckduckgo", "");
        assert_eq!(c.keyword_url("g 貓").unwrap(), "https://www.google.com/search?q=%E8%B2%93");
        assert_eq!(c.keyword_url(" d  cats and dogs ").unwrap(), "https://duckduckgo.com/?q=cats+and+dogs");
        // 全形空白也算
        assert_eq!(c.keyword_url("bi　雨").unwrap(), "https://www.bing.com/search?q=%E9%9B%A8");
        // 沒有搜尋字詞、不是關鍵字、大寫、還沒設定自訂引擎
        for text in ["g", "g ", "google 貓", "D 槽", "c 語言", "cu 貓", ""] {
            assert!(c.keyword_url(text).is_none(), "{text}");
        }
        let c = config("duckduckgo", "https://a.com/?q=%s");
        assert_eq!(c.keyword_url("cu 1+1").unwrap(), "https://a.com/?q=1%2B1");
    }

    #[test]
    fn engine_table_is_consistent() {
        for (i, e) in ENGINES.iter().enumerate() {
            assert_eq!(check_template(e.template).as_deref(), Ok(e.template));
            assert!(ENGINES[..i].iter().all(|o| o.id != e.id && o.keyword != e.keyword));
            assert!(e.id != CUSTOM && e.keyword != CUSTOM_KEYWORD);
        }
    }

    #[test]
    fn spaces_depend_on_where_the_query_goes() {
        assert_eq!(fill("https://a.com/?q=%s", "a b+c&d"), "https://a.com/?q=a+b%2Bc%26d");
        assert_eq!(fill("https://a.com/wiki/%s?x=1", "a b"), "https://a.com/wiki/a%20b?x=1");
        assert_eq!(fill("https://a.com/?q=%s&again=%s", "x"), "https://a.com/?q=x&again=x");
        // 搜尋字詞裡的 %s 不會再被代換一次
        assert_eq!(fill("https://a.com/?q=%s", "%s"), "https://a.com/?q=%25s");
    }

    #[test]
    fn results_pages_of_every_engine() {
        let c = config("google", "https://my.com/find?q=%s");
        for url in ["https://www.startpage.com/do/search?q=x", "https://duckduckgo.com/?q=x&t=1", "https://my.com/find?q=x"] {
            assert!(c.is_results_page(url), "{url}");
        }
        for url in ["https://www.google.com/maps", "https://duckduckgo.com/", "https://my.com/"] {
            assert!(!c.is_results_page(url), "{url}");
        }
        // 維基百科當自訂引擎時，條目頁不算搜尋結果
        assert!(!config(CUSTOM, "https://zh.wikipedia.org/wiki/%s").is_results_page("https://zh.wikipedia.org/wiki/貓"));
    }

    #[test]
    fn templates_must_be_web_urls() {
        assert_eq!(check_template(" https://a.com/?q=%s ").unwrap(), "https://a.com/?q=%s");
        assert!(check_template("http://localhost:8080/s?q=%s").is_ok());
        for bad in [
            "", "a.com/?q=%s", "javascript:alert('%s')", "data:text/html,%s", "file:///%s", "https://a.com/",
            "https://%s/", "https://%s.com/", "https:///?q=%s", "https://a.com/ ?q=%s", "https://me@a.com/?q=%s",
            "https://a.com:99999/?q=%s", "https://a..com/?q=%s",
        ] {
            assert!(check_template(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn typed_urls_are_completed_and_checked() {
        let url = |t: &str| web_url(t).unwrap_or_default();
        assert_eq!(url(" example.com "), "https://example.com");
        assert_eq!(url("example.com/a?b=c:d"), "https://example.com/a?b=c:d");
        assert_eq!(url("HTTP://a.com"), "HTTP://a.com");
        assert_eq!(url("localhost:3000/x"), "http://localhost:3000/x");
        assert_eq!(url("https://[::1]:80/"), "https://[::1]:80/");
        for bad in [
            "", "  ", "a b", "javascript:alert(1)", "javascript://a.com/%0aalert(1)", "data:text/html,x", "file:///etc",
            "about:blank", "https://", "https://a@b.com", "http://[::1",
        ] {
            assert!(web_url(bad).is_none(), "{bad}");
        }
    }
}
