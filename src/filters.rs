//! 廣告阻擋的過濾清單有哪些，以及怎麼轉成 WebKit 的內容封鎖規則並拆成幾份。
//! 只做文字處理，不碰網路和 WebKit（那些在 `shields`）。
//!
//! 為什麼要拆：WebKit 單一份規則最多 150,000 條，預設清單就用掉約 13.9 萬條；而且只要
//! 有一條規則 WebKit 不接受，整份都編不起來。所以預設清單放一份，額外勾選的清單各自
//! 一份，某一份出問題時其他的照樣能用。
//!
//! 例外規則（`ignore-previous-rules`）只對同一份裡、排在它前面的規則有效，所以每一份
//! 的最後都附上全部清單的例外規則（約 2,700 條）。這樣不管怎麼拆，結果都和放在同一份
//! 一樣，少了哪一份也不會變成誤擋。

use adblock::content_blocking::{CbRule, CbType, ignore_previous_fp_documents};
use adblock::lists::{FilterSet, ParseOptions};

pub struct Source {
    pub id: &'static str,
    pub name: &'static str,
    pub about: &'static str,
    pub url: &'static str,
    /// 預設清單，一定會用
    pub base: bool,
}

/// 網址都是清單作者公布的訂閱網址。
pub const SOURCES: &[Source] = &[
    Source {
        id: "easylist",
        name: "EasyList",
        about: "一般網站的廣告",
        url: "https://easylist.to/easylist/easylist.txt",
        base: true,
    },
    Source {
        id: "easyprivacy",
        name: "EasyPrivacy",
        about: "追蹤器",
        url: "https://easylist.to/easylist/easyprivacy.txt",
        base: true,
    },
    Source {
        id: "easylistchina",
        name: "EasyList China",
        about: "中文網站的廣告，補充 EasyList",
        url: "https://easylist-downloads.adblockplus.org/easylistchina.txt",
        base: false,
    },
    Source {
        id: "cjx-annoyance",
        name: "CJX's Annoyance List",
        about: "中文網站的自我推廣與干擾內容，補充 EasyList China",
        url: "https://raw.githubusercontent.com/cjx82630/cjxlist/master/cjx-annoyance.txt",
        base: false,
    },
    Source {
        id: "fanboy-annoyance",
        name: "Fanboy's Annoyance List",
        about: "cookie 同意視窗、訂閱電子報、社群按鈕等干擾內容",
        url: "https://secure.fanboy.co.nz/fanboy-annoyance.txt",
        base: false,
    },
];

/// WebKit 單一份規則的上限。測試時調小，用幾十條規則就能走到拆開的流程。
pub const MAX_RULES: usize = if cfg!(feature = "selftest") { 40 } else { 150_000 };

/// 使用者可以另外勾選的清單。
pub fn optional(id: &str) -> Option<&'static Source> {
    SOURCES.iter().find(|s| !s.base && s.id == id)
}

/// 要用的清單：預設的加上勾選的。認不得的 id 不理會。
pub fn wanted(extras: &[String]) -> Vec<&'static Source> {
    SOURCES.iter().filter(|s| s.base || extras.iter().any(|e| e == s.id)).collect()
}

/// 下載到的是不是過濾清單。被導到錯誤頁或登入頁時會拿到 HTML，不能蓋掉原本好的清單。
pub fn looks_like_list(text: &str) -> bool {
    text.trim_start_matches(['\u{feff}', ' ', '\r', '\n', '\t']).starts_with(['[', '!'])
}

/// 要交給 WebKit 編譯的一份規則。
pub struct Part {
    /// 裡面有哪些清單的規則
    pub sources: Vec<&'static str>,
    pub json: String,
}

pub struct Built {
    pub parts: Vec<Part>,
    /// 每份清單轉出幾條規則
    pub counts: Vec<(&'static str, usize)>,
}

/// 轉換並拆分。`max` 是單一份的上限。
pub fn build(texts: Vec<(&'static Source, String)>, max: usize) -> Result<Built, String> {
    let mut counts = Vec::new();
    // (這一組包含哪些清單, 規則)：預設清單合成一組，其他各自一組
    let mut groups: Vec<(Vec<&'static str>, Vec<CbRule>)> = vec![(Vec::new(), Vec::new())];
    let mut exceptions: Vec<CbRule> = Vec::new();
    let documents = ignore_previous_fp_documents();
    for (source, text) in texts {
        let mut set = FilterSet::new(true);
        set.add_filter_list(text, ParseOptions::default());
        let (rules, _) =
            set.into_content_blocking().map_err(|_| format!("{} 轉換失敗", source.name))?;
        counts.push((source.id, rules.len()));
        let (ignore, block): (Vec<_>, Vec<_>) =
            rules.into_iter().partition(|r| r.action.typ == CbType::IgnorePreviousRules);
        // 每份清單的最後都有同一條「不擋網頁本身」，先拿掉，全部收集完再放一條在最後
        exceptions.extend(ignore.into_iter().filter(|r| *r != documents));
        if source.base {
            groups[0].0.push(source.id);
            groups[0].1.extend(block);
        } else {
            groups.push((vec![source.id], block));
        }
    }
    exceptions.push(documents);
    let room = max.checked_sub(exceptions.len()).filter(|r| *r > 0).ok_or("例外規則太多，放不進一份清單")?;
    let mut parts = Vec::new();
    for (sources, rules) in groups {
        for chunk in rules.chunks(room) {
            let all: Vec<&CbRule> = chunk.iter().chain(&exceptions).collect();
            let json = serde_json::to_string(&all).map_err(|e| e.to_string())?;
            parts.push(Part { sources: sources.clone(), json });
        }
    }
    Ok(Built { parts, counts })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(id: &str) -> &'static Source {
        SOURCES.iter().find(|s| s.id == id).unwrap()
    }

    fn rules(part: &Part) -> Vec<CbRule> {
        serde_json::from_str(&part.json).unwrap()
    }

    fn is_exception(rule: &CbRule) -> bool {
        rule.action.typ == CbType::IgnorePreviousRules
    }

    #[test]
    fn source_table() {
        assert!(SOURCES.iter().all(|s| s.url.starts_with("https://")));
        assert!(optional("easylist").is_none(), "預設清單不能關");
        let ids = |extras: &[&str]| {
            let extras: Vec<String> = extras.iter().map(|e| e.to_string()).collect();
            wanted(&extras).iter().map(|s| s.id).collect::<Vec<_>>()
        };
        assert_eq!(ids(&[]), ["easylist", "easyprivacy"]);
        assert_eq!(ids(&["沒有這個", "cjx-annoyance", "easylist"]), ["easylist", "easyprivacy", "cjx-annoyance"]);
    }

    #[test]
    fn error_pages_are_not_lists() {
        assert!(looks_like_list("[Adblock Plus 2.0]\n! Title: x"));
        assert!(looks_like_list("\u{feff}! Title: x"));
        assert!(!looks_like_list("<!DOCTYPE html><title>登入</title>"));
        assert!(!looks_like_list(""));
    }

    #[test]
    fn exceptions_apply_across_lists() {
        let built = build(
            vec![
                (source("easylist"), "||ads.example^\n@@||cdn.example^$script".into()),
                (source("easyprivacy"), "||track.example^".into()),
                (source("easylistchina"), "||cdn.example^\nshop.example##.ad\n@@||ads.example^$image".into()),
            ],
            150_000,
        )
        .unwrap();
        let sources: Vec<_> = built.parts.iter().map(|p| p.sources.clone()).collect();
        assert_eq!(sources, [vec!["easylist", "easyprivacy"], vec!["easylistchina"]]);
        for part in &built.parts {
            let rules = rules(part);
            // 例外一定在最後面，而且每一份都有全部的例外
            let first = rules.iter().position(is_exception).unwrap();
            assert!(rules[first..].iter().all(is_exception));
            let text: String = rules[first..].iter().map(|r| r.trigger.url_filter.as_str()).collect();
            assert!(text.contains("cdn") && text.contains("ads"), "{text}");
        }
        assert!(built.counts.iter().all(|(_, n)| *n > 0));
    }

    #[test]
    fn big_lists_are_split_without_losing_rules() {
        let text: String = (0..100).map(|i| format!("||ad{i}.example^\n")).collect::<String>() + "@@||ok.example^";
        let built = build(vec![(source("easylist"), text)], 40).unwrap();
        assert!(built.parts.len() > 2);
        let mut blocked = 0;
        for part in &built.parts {
            let rules = rules(part);
            assert!(rules.len() <= 40, "{}", rules.len());
            assert!(rules.last().is_some_and(is_exception));
            blocked += rules.iter().filter(|r| !is_exception(r)).count();
        }
        assert_eq!(blocked, 100);
        assert!(build(vec![(source("easylist"), "||a.example^\n@@||b.example^".into())], 2).is_err());
    }

    #[test]
    fn empty_extra_list_makes_no_part() {
        let built = build(
            vec![(source("easylist"), "||a.example^".into()), (source("cjx-annoyance"), "! 沒有規則".into())],
            150_000,
        )
        .unwrap();
        assert_eq!(built.parts.len(), 1);
        assert_eq!(built.counts[1], ("cjx-annoyance", 0));
    }
}
