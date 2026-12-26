//! 網址列建議與「搜尋分頁」的比對、排序。純邏輯，不碰瀏覽器狀態，也不連網路。

use serde::Serialize;
use std::collections::HashMap;

/// 網址列最多列幾筆
pub const MAX_ROWS: usize = 8;
/// 「搜尋分頁」最多列幾筆（面板可以捲動）
pub const MAX_TAB_ROWS: usize = 100;

const DAY: u64 = 24 * 3600;

/// 一個看過或加了書籤的網頁
pub struct Page<'a> {
    pub url: &'a str,
    pub title: &'a str,
    /// 沒看過、只是書籤時是 0
    pub visits: u32,
    pub last: u64,
    /// 加了書籤時是書籤的標題（使用者可能改過，和網頁標題不同）
    pub bookmark: Option<&'a str>,
}

impl Page<'_> {
    fn label(&self) -> &str {
        if self.title.is_empty() { self.bookmark.unwrap_or_default() } else { self.title }
    }
}

/// 開著的分頁，或最近關閉的分頁
pub struct OpenTab<'a> {
    pub id: u64,
    pub url: &'a str,
    pub title: &'a str,
}

/// 使用者輸入的文字本身會去哪裡
pub struct Direct {
    pub url: String,
    /// `url` 是搜尋結果頁，不是使用者打的網址
    pub search: bool,
}

#[derive(Serialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Go,
    Search,
    History,
    Bookmark,
    Tab,
    Closed,
}

#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct Row {
    pub kind: Kind,
    pub url: String,
    pub title: String,
    /// 給人看的網址
    pub shown: String,
    /// `Tab`／`Closed` 的編號
    pub id: u64,
    pub bookmarked: bool,
    /// 有歷程記錄，可以單獨刪掉
    pub removable: bool,
}

/// 內嵌自動完成：把輸入補成 `text`，直接按 Enter 就開 `url`
#[derive(Serialize, Clone, PartialEq, Debug)]
pub struct Completion {
    pub text: String,
    pub url: String,
}

#[derive(Serialize, Default)]
pub struct Answer {
    pub rows: Vec<Row>,
    pub complete: Option<Completion>,
}

// ---------- 網址 ----------

/// 去掉協定和 `www.`：沒有人會在意這兩個，比對和顯示都用這個。
pub fn bare(url: &str) -> &str {
    let rest = url.strip_prefix("https://").or_else(|| url.strip_prefix("http://")).unwrap_or(url);
    rest.strip_prefix("www.").unwrap_or(rest)
}

/// 同一頁的不同寫法（http／https、有沒有 `www.`、結尾的斜線）視為同一筆。
fn key(url: &str) -> &str {
    bare(url).trim_end_matches('/')
}

/// 把網址裡的 `%E6%95%99` 還原成「教」。只還原文字：控制字元、雙向文字控制碼、空白和
/// 標點都照原樣留著，網址看起來是什麼就是什麼。
pub fn readable(url: &str) -> String {
    let bytes = url.as_bytes();
    let hex = |i: usize| {
        let pair = bytes.get(i + 1..i + 3).filter(|_| bytes.get(i) == Some(&b'%'))?;
        u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()
    };
    let mut out = String::with_capacity(url.len());
    let mut i = 0;
    while i < bytes.len() {
        let len = match hex(i) {
            Some(0xC2..=0xDF) => 2,
            Some(0xE0..=0xEF) => 3,
            Some(0xF0..=0xF4) => 4,
            _ => 0,
        };
        let raw: Vec<u8> = (0..len).map_while(|n| hex(i + n * 3)).collect();
        match std::str::from_utf8(&raw).ok().and_then(|s| s.chars().next()) {
            Some(c) if raw.len() == len && c.is_alphanumeric() => {
                out.push(c);
                i += len * 3;
            }
            _ => {
                let c = url[i..].chars().next().unwrap_or_default();
                out.push(c);
                i += c.len_utf8();
            }
        }
    }
    out
}

/// 給人看的網址。內部頁面的網址對使用者沒有意義，不顯示。
fn shown(url: &str) -> String {
    if url.starts_with("lumen:") {
        return String::new();
    }
    let text = readable(bare(url));
    match text.strip_suffix('/') {
        Some(host) if !host.contains('/') => host.to_string(),
        _ => text,
    }
}

// ---------- 比對 ----------

/// 以空白分成多個字詞；貼上完整網址時，協定和 `www.` 不參與比對。
fn terms(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|t| bare(&t.to_lowercase()).to_string())
        .filter(|t| !t.is_empty())
        .collect()
}

/// 每個字詞都要出現在標題或網址裡，否則是 None。回傳符合的程度：
/// 網域開頭 > 每個字詞都在某個詞的開頭 > 其他。
fn quality(terms: &[String], url: &str, titles: [&str; 2]) -> Option<f64> {
    let Some(first) = terms.first() else { return Some(1.0) };
    // 內部頁面的網址使用者看不到，不比對（否則打「lumen」會列出所有內部頁面）
    let address = if url.starts_with("lumen:") { "" } else { bare(url) };
    let mut text = format!("{address}\n{}\n{}", titles[0], titles[1]);
    if address.contains('%') {
        text.push('\n');
        text += &readable(address);
    }
    let text = text.to_lowercase();
    let mut at_word_start = true;
    for term in terms {
        text.find(term.as_str())?;
        // 中文沒有詞界，前一個字不是英數字就算開頭
        at_word_start &= text.match_indices(term.as_str()).any(|(i, _)| {
            !text[..i].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric())
        });
    }
    Some(match () {
        _ if text.starts_with(first.as_str()) => 4.0,
        _ if at_word_start => 2.0,
        _ => 1.0,
    })
}

/// 造訪越多、越近期的分數越高。次數取對數，免得以前常去、現在不去的網站一直佔著前面。
fn frecency(p: &Page, now: u64) -> f64 {
    let recency = match now.saturating_sub(p.last) / DAY {
        0 => 1.0,
        1..=6 => 0.8,
        7..=29 => 0.6,
        30..=89 => 0.35,
        _ => 0.2,
    };
    f64::from(p.visits).ln_1p() * recency + if p.bookmark.is_some() { 0.5 } else { 0.05 }
}

struct Match<'a> {
    page: Page<'a>,
    score: f64,
}

/// 找出符合的網頁，同一頁合併成一筆，分數高的在前。
fn matching<'a>(terms: &[String], pages: impl Iterator<Item = Page<'a>>, now: u64) -> Vec<Match<'a>> {
    let mut found: HashMap<&str, (Page, f64)> = HashMap::new();
    for p in pages {
        let Some(q) = quality(terms, p.url, [p.title, p.bookmark.unwrap_or_default()]) else { continue };
        match found.get_mut(key(p.url)) {
            None => drop(found.insert(key(p.url), (p, q))),
            Some((kept, best)) => {
                *best = best.max(q);
                let bookmark = kept.bookmark.or(p.bookmark);
                // 看過的那筆優先：刪除歷程要用它的網址
                if p.visits > kept.visits {
                    *kept = p;
                }
                kept.bookmark = bookmark;
            }
        }
    }
    let mut all: Vec<_> = found
        .into_values()
        .map(|(page, q)| Match { score: frecency(&page, now) * q, page })
        .collect();
    all.sort_by(|a, b| {
        b.score.total_cmp(&a.score).then(b.page.last.cmp(&a.page.last)).then(a.page.url.cmp(b.page.url))
    });
    all
}

/// 輸入「you」補成「youtube.com」。還沒打完網域就只補到網域，不會一次補出整串路徑。
fn complete(typed: &str, found: &[Match]) -> Option<Completion> {
    let lower = typed.to_lowercase();
    let q = bare(&lower);
    // 路徑可能有 %XX，補字只處理 ASCII，位元組位置才對得上
    if q.is_empty() || !typed.is_ascii() || typed.contains(char::is_whitespace) {
        return None;
    }
    // 明確打了協定就照使用者的，不換成另一個
    let scheme = lower.split_once("://").map(|(s, _)| s);
    found.iter().find_map(|m| {
        let url = m.page.url;
        let full = bare(url);
        if !full.is_ascii()
            || !full.to_ascii_lowercase().starts_with(q)
            || scheme.is_some_and(|s| !url.starts_with(&format!("{s}://")))
        {
            return None;
        }
        let host_len = full.find(['/', '?', '#']).unwrap_or(full.len());
        // 打到「網域/」表示要的就是首頁，不要補成底下的某一頁
        let host_only = q.len() <= host_len || (q.len() == host_len + 1 && q.ends_with('/'));
        let target = if host_only { &full[..host_len] } else { full };
        // 沿用原本的協定和 `www.`，否則只有 http 的網站會打不開
        let prefix = &url[..url.len() - full.len()];
        let slash = if target.len() == host_len { "/" } else { "" };
        Some(Completion {
            text: format!("{typed}{}", target.get(q.len()..).unwrap_or_default()),
            url: format!("{prefix}{target}{slash}"),
        })
    })
}

// ---------- 組成清單 ----------

fn page_row(p: &Page) -> Row {
    Row {
        kind: if p.bookmark.is_some() { Kind::Bookmark } else { Kind::History },
        url: p.url.to_string(),
        title: p.label().to_string(),
        shown: shown(p.url),
        id: 0,
        bookmarked: p.bookmark.is_some(),
        removable: p.visits > 0,
    }
}

fn tab_row(t: &OpenTab, kind: Kind) -> Row {
    Row {
        kind,
        url: t.url.to_string(),
        title: t.title.to_string(),
        shown: shown(t.url),
        id: t.id,
        bookmarked: false,
        removable: false,
    }
}

/// 網址列的建議。第一筆永遠是直接按 Enter 會去的地方。`tabs` 是其他開著的分頁（不含目前這個）；
/// `direct` 是 None 表示還沒輸入，只列常去的網頁；`inline` 是 false（例如正在刪字）時不補字。
pub fn suggest<'a>(
    query: &str,
    direct: Option<Direct>,
    pages: impl Iterator<Item = Page<'a>>,
    tabs: &[OpenTab],
    inline: bool,
    now: u64,
) -> Answer {
    let words = terms(query);
    let found = matching(&words, pages, now);
    let complete = direct.as_ref().filter(|_| inline).and_then(|_| complete(query, &found));

    let mut rows: Vec<Row> = Vec::new();
    let mut first_key = String::new();
    if let Some(direct) = direct {
        let typed = Row {
            kind: if direct.search { Kind::Search } else { Kind::Go },
            title: if direct.search { query.trim().to_string() } else { String::new() },
            shown: if direct.search { String::new() } else { shown(&direct.url) },
            url: direct.url,
            id: 0,
            bookmarked: false,
            removable: false,
        };
        // 第一筆是「前往某個網址」時，補上已知的標題，也讓它可以從歷程刪掉
        let known = |url: &str| found.iter().find(|m| key(m.page.url) == key(url)).map(|m| page_row(&m.page));
        let go = complete.as_ref().map(|c| c.url.clone()).or_else(|| (!direct.search).then(|| typed.url.clone()));
        if let Some(url) = go {
            first_key = key(&url).to_string();
            rows.push(match known(&url) {
                Some(row) => Row { kind: Kind::Go, ..row },
                None => Row { kind: Kind::Go, title: String::new(), shown: shown(&url), url, ..typed.clone() },
            });
        }
        if direct.search {
            rows.push(typed);
        }
    }

    // 開著的分頁：同一頁的歷程或書籤就不另外列
    let mut ranked: Vec<(f64, Row)> = Vec::new();
    let mut open: Vec<&str> = Vec::new();
    for t in tabs {
        let Some(q) = quality(&words, t.url, [t.title, ""]) else { continue };
        if open.contains(&key(t.url)) {
            continue;
        }
        open.push(key(t.url));
        let page = found.iter().find(|m| key(m.page.url) == key(t.url));
        let score = page.map_or(q, |m| m.score + q);
        let mut row = tab_row(t, Kind::Tab);
        row.bookmarked = page.is_some_and(|m| m.page.bookmark.is_some());
        ranked.push((score, row));
    }
    for m in &found {
        let k = key(m.page.url);
        if k != first_key && !open.contains(&k) {
            ranked.push((m.score, page_row(&m.page)));
        }
    }
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0)); // 穩定排序，同分照原本的順序
    rows.extend(ranked.into_iter().map(|(_, row)| row));
    rows.truncate(MAX_ROWS);
    Answer { rows, complete }
}

/// 「搜尋分頁」的清單。`open` 和 `closed` 都是最近用過的在前；沒有輸入時照這個順序全部列出，
/// 有輸入時符合程度高的在前，已關閉的永遠排在開著的後面。
pub fn search_tabs(query: &str, open: &[OpenTab], closed: &[OpenTab]) -> Answer {
    let words = terms(query);
    let ranked = |tabs: &[OpenTab], kind| {
        let mut rows: Vec<(f64, Row)> = tabs
            .iter()
            .filter_map(|t| Some((quality(&words, t.url, [t.title, ""])?, tab_row(t, kind))))
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>()
    };
    let mut rows = ranked(open, Kind::Tab);
    rows.extend(ranked(closed, Kind::Closed));
    rows.truncate(MAX_TAB_ROWS);
    Answer { rows, complete: None }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_000 * DAY;

    fn page<'a>(url: &'a str, title: &'a str, visits: u32, days_ago: u64) -> Page<'a> {
        Page { url, title, visits, last: NOW - days_ago * DAY, bookmark: None }
    }

    fn search(q: &str) -> Option<Direct> {
        Some(Direct { url: format!("https://search/?q={q}"), search: true })
    }

    fn go(url: &str) -> Option<Direct> {
        Some(Direct { url: url.into(), search: false })
    }

    fn sample() -> Vec<Page<'static>> {
        vec![
            page("https://www.youtube.com/", "YouTube", 40, 0),
            page("https://www.youtube.com/watch?v=abc", "貓咪影片 - YouTube", 2, 1),
            page("https://github.com/Lumen/lumen", "Lumen 原始碼", 10, 2),
            page("https://zh.wikipedia.org/wiki/%E5%8F%B0%E7%81%A3", "臺灣 - 維基百科", 3, 5),
            page("http://nas.local/", "家裡的 NAS", 5, 3),
        ]
    }

    fn urls(a: &Answer) -> Vec<&str> {
        a.rows.iter().map(|r| r.url.as_str()).collect()
    }

    #[test]
    fn first_row_is_what_enter_does() {
        // 有補字：第一筆是補完的網址，第二筆才是搜尋
        let a = suggest("you", search("you"), sample().into_iter(), &[], true, NOW);
        assert_eq!(a.complete, Some(Completion { text: "youtube.com".into(), url: "https://www.youtube.com/".into() }));
        assert_eq!((a.rows[0].kind, a.rows[0].title.as_str()), (Kind::Go, "YouTube"));
        assert!(a.rows[0].removable, "補出來的網址也要能從歷程刪掉");
        assert_eq!((a.rows[1].kind, a.rows[1].title.as_str()), (Kind::Search, "you"));
        assert_eq!(urls(&a)[2..], ["https://www.youtube.com/watch?v=abc"], "第一筆那頁不重複列");

        // 正在刪字：不補，第一筆就是搜尋
        let a = suggest("you", search("you"), sample().into_iter(), &[], false, NOW);
        assert_eq!(a.complete, None);
        assert_eq!(a.rows[0].kind, Kind::Search);
        assert_eq!(a.rows[1].url, "https://www.youtube.com/");

        // 打的是網址
        let a = suggest("example.org", go("https://example.org"), sample().into_iter(), &[], true, NOW);
        assert_eq!(a.rows.len(), 1);
        assert_eq!((a.rows[0].kind, a.rows[0].shown.as_str()), (Kind::Go, "example.org"));
        assert!(!a.rows[0].removable);
    }

    #[test]
    fn completion_details() {
        let done = |q: &str| {
            suggest(q, search(q), sample().into_iter(), &[], true, NOW).complete.map(|c| (c.text, c.url))
        };
        let some = |t: &str, u: &str| Some((t.to_string(), u.to_string()));
        // 保留使用者打的大小寫、協定和 www.
        assert_eq!(done("YouT"), some("YouTube.com", "https://www.youtube.com/"));
        assert_eq!(done("https://www.yo"), some("https://www.youtube.com", "https://www.youtube.com/"));
        // 使用者指定了 http，就不補成 https 的
        assert_eq!(done("http://yo"), None);
        // 只有 http 的網站沿用 http
        assert_eq!(done("nas.local"), some("nas.local", "http://nas.local/"));
        // 超過網域才補路徑，路徑的大小寫用原本的
        assert_eq!(done("github"), some("github.com", "https://github.com/"));
        assert_eq!(done("github.com/"), some("github.com/", "https://github.com/"));
        assert_eq!(done("github.com/lu"), some("github.com/lumen/lumen", "https://github.com/Lumen/lumen"));
        // 有空白、中文，或在標題裡才符合的不補
        assert_eq!(done("you "), None);
        assert_eq!(done("臺灣"), None);
        assert_eq!(done("tube"), None);
    }

    #[test]
    fn every_term_must_match_title_or_url() {
        let hits = |q: &str| {
            let a = suggest(q, search(q), sample().into_iter(), &[], false, NOW);
            a.rows[1..].iter().map(|r| r.url.clone()).collect::<Vec<_>>()
        };
        assert_eq!(hits("貓咪 youtube"), ["https://www.youtube.com/watch?v=abc"]);
        assert_eq!(hits("貓咪 github"), [""; 0]);
        // 標題寫「臺灣」，網址是編碼過的「台灣」，兩種都找得到
        assert_eq!(hits("臺灣").len(), 1);
        assert_eq!(hits("台灣").len(), 1);
        // 協定不算，否則打「http」什麼都符合
        assert_eq!(hits("http"), [""; 0]);
    }

    #[test]
    fn ranks_by_visits_recency_and_match() {
        let order = |q: &str, pages: Vec<Page<'static>>| {
            let a = suggest(q, search(q), pages.into_iter(), &[], false, NOW);
            a.rows[1..].iter().map(|r| r.title.clone()).collect::<Vec<_>>()
        };
        // 次數多的在前；很久沒去的往後
        assert_eq!(
            order("news", vec![
                page("https://a.com/news1", "少", 1, 0),
                page("https://a.com/news2", "多", 9, 0),
                page("https://a.com/news3", "以前很多", 60, 400),
            ]),
            ["多", "以前很多", "少"]
        );
        assert_eq!(
            order("news", vec![page("https://a.com/news1", "舊", 3, 60), page("https://a.com/news2", "新", 3, 0)]),
            ["新", "舊"]
        );
        // 網域開頭符合的贏過夾在字中間的
        assert_eq!(
            order("rust", vec![page("https://thrust.com/", "夾在中間", 6, 0), page("https://rust-lang.org/", "開頭", 3, 0)]),
            ["開頭", "夾在中間"]
        );
    }

    #[test]
    fn same_page_is_listed_once() {
        let tabs = [
            OpenTab { id: 7, url: "https://www.youtube.com/", title: "YouTube" },
            OpenTab { id: 8, url: "https://youtube.com", title: "YouTube" },
            OpenTab { id: 9, url: "lumen://app/history", title: "歷程記錄" },
        ];
        // 書籤的網址結尾多一個斜線，仍然是同一頁
        let starred = || Page { bookmark: Some("我的專案 lumen"), last: 0, ..page("https://github.com/Lumen/lumen/", "", 0, 0) };
        let all = || sample().into_iter().chain([starred()]);
        let a = suggest("lumen", search("x"), all(), &tabs, false, NOW);
        // 書籤和歷程合成一筆：標題用看過的、可以刪歷程、有書籤標記
        assert_eq!(a.rows.len(), 2);
        assert_eq!((a.rows[1].kind, a.rows[1].title.as_str()), (Kind::Bookmark, "Lumen 原始碼"));
        assert!(a.rows[1].removable && a.rows[1].bookmarked);
        assert_eq!(a.rows[1].url, "https://github.com/Lumen/lumen");

        // 書籤標題也能比對；沒看過的書籤不能「刪除歷程」
        let a = suggest("專案", search("x"), [starred()].into_iter(), &tabs, false, NOW);
        assert_eq!((a.rows[1].title.as_str(), a.rows[1].removable), ("我的專案 lumen", false));

        let a = suggest("youtube", search("youtube"), all(), &tabs, false, NOW);
        let kinds: Vec<_> = a.rows.iter().map(|r| (r.kind, r.id)).collect();
        assert_eq!(kinds, [(Kind::Search, 0), (Kind::Tab, 7), (Kind::History, 0)]);

        // 內部頁面也能切過去，但不顯示內部網址
        let a = suggest("歷程", search("x"), all(), &tabs, false, NOW);
        assert_eq!((a.rows[1].id, a.rows[1].shown.as_str()), (9, ""));
    }

    #[test]
    fn empty_query_lists_frequent_pages() {
        let a = suggest("", None, sample().into_iter(), &[], true, NOW);
        assert_eq!(a.rows.len(), 5);
        assert_eq!(a.rows[0].title, "YouTube");
        let many: Vec<String> = (0..30).map(|i| format!("https://a.com/{i}")).collect();
        let a = suggest("a.com", go("https://a.com"), many.iter().map(|u| page(u, "", 1, 0)), &[], true, NOW);
        assert_eq!(a.rows.len(), MAX_ROWS);
    }

    #[test]
    fn readable_urls_only_decode_letters() {
        assert_eq!(readable("a.com/%E6%95%99%E5%AD%B8/x"), "a.com/教學/x");
        // 斜線、空白、換行、雙向文字控制碼都留著編碼
        assert_eq!(readable("a.com/%2F%20%0A"), "a.com/%2F%20%0A");
        assert_eq!(readable("a.com/%E2%80%AEmoc"), "a.com/%E2%80%AEmoc");
        // 壞掉的編碼不會當掉
        assert_eq!(readable("a.com/%E6%95"), "a.com/%E6%95");
        assert_eq!(readable("%E6%9"), "%E6%9");
        assert_eq!(readable("%"), "%");
        assert_eq!(readable("a%zz教%E6教"), "a%zz教%E6教");
        assert_eq!(shown("https://www.example.com/"), "example.com");
        assert_eq!(shown("https://example.com/a/"), "example.com/a/");
    }

    #[test]
    fn tab_search_keeps_recent_order_and_open_first() {
        let open = [
            OpenTab { id: 1, url: "https://b.com/", title: "Beta" },
            OpenTab { id: 2, url: "https://a.com/", title: "Alpha" },
        ];
        let closed = [OpenTab { id: 5, url: "https://alphabet.com/", title: "Alphabet" }];
        let ids = |q: &str| search_tabs(q, &open, &closed).rows.iter().map(|r| (r.kind, r.id)).collect::<Vec<_>>();
        assert_eq!(ids(""), [(Kind::Tab, 1), (Kind::Tab, 2), (Kind::Closed, 5)]);
        assert_eq!(ids("alpha"), [(Kind::Tab, 2), (Kind::Closed, 5)]);
        assert!(ids("沒有這個").is_empty());
    }
}
