//! Netscape 書籤檔（`NETSCAPE-Bookmark-file-1`）的產生與解析，純邏輯。各瀏覽器匯出
//! 匯入都用這個格式，但沒有正式規格，每家寫法都有點不同：Safari 沒有最外層的 `<DL>`，
//! Firefox 夾雜 `<DD>` 說明和 `<HR>`，標籤多半沒有結尾，大小寫不一。
//!
//! 所以解析時不要求結構完整，能認的就收：`<H3>` 是資料夾名稱，緊接的 `<DL>` 是它的
//! 內容，`<A HREF>` 是書籤，其他一律忽略。名稱一律當純文字，不會留下 HTML。
//! 這裡不挑網址，`javascript:` 之類的由併入時（[`Bookmarks::merge`]）擋掉。
//!
//! [`Bookmarks::merge`]: crate::store::Bookmarks::merge

use crate::bookmark_tree::MAX_DEPTH;
use crate::store::{Bookmark, Bookmarks};
use std::fmt::Write;

// ---------- 產生 ----------

/// 產生書籤檔。書籤列和其他書籤用各瀏覽器認得的屬性標出來。
pub fn generate(bookmarks: &Bookmarks) -> String {
    let mut out = String::from(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\
         <!-- This is an automatically generated file.\n     \
         It will be read and overwritten.\n     \
         DO NOT EDIT! -->\n\
         <META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
         <TITLE>Bookmarks</TITLE>\n\
         <H1>Bookmarks</H1>\n\
         <DL><p>\n",
    );
    write_folder(&mut out, 1, "書籤列", " PERSONAL_TOOLBAR_FOLDER=\"true\"", &bookmarks.bar);
    write_folder(&mut out, 1, "其他書籤", " UNFILED_BOOKMARKS_FOLDER=\"true\"", &bookmarks.other);
    out.push_str("</DL><p>\n");
    out
}

fn write_folder(out: &mut String, level: usize, title: &str, attrs: &str, children: &[Bookmark]) {
    let pad = "    ".repeat(level);
    let _ = write!(out, "{pad}<DT><H3{attrs}>{}</H3>\n{pad}<DL><p>\n", escape(title));
    for item in children {
        match item {
            Bookmark::Url { title, url } => {
                let _ = writeln!(out, "{pad}    <DT><A HREF=\"{}\">{}</A>", escape(url), escape(title));
            }
            Bookmark::Folder { title, children } => write_folder(out, level + 1, title, "", children),
        }
    }
    let _ = writeln!(out, "{pad}</DL><p>");
}

/// 除了 HTML 的特殊字元，也把換行和會被合併掉的空白寫成編號：有些瀏覽器一行一行讀，
/// 讀的時候又會把連續空白當成一個。
fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let last = text.chars().count().saturating_sub(1);
    let mut after_space = true; // 開頭的空白也會被去掉
    for (i, c) in text.chars().enumerate() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            ' ' if after_space || i == last => out.push_str("&#32;"),
            '\t' | '\n' | '\r' | '\x0c' => {
                let _ = write!(out, "&#{};", c as u32);
            }
            _ => out.push(c),
        }
        after_space = c == ' ';
    }
    out
}

// ---------- 解析 ----------

/// 檔案內容轉成文字。匯出檔都是 UTF-8，少數舊工具會寫成帶 BOM 的 UTF-16。
pub fn decode(bytes: &[u8]) -> String {
    let utf16 = |bytes: &[u8], unit: fn([u8; 2]) -> u16| {
        let units: Vec<u16> = bytes.as_chunks::<2>().0.iter().copied().map(unit).collect();
        String::from_utf16_lossy(&units)
    };
    match bytes {
        [0xEF, 0xBB, 0xBF, rest @ ..] => String::from_utf8_lossy(rest).into_owned(),
        [0xFF, 0xFE, rest @ ..] => utf16(rest, u16::from_le_bytes),
        [0xFE, 0xFF, rest @ ..] => utf16(rest, u16::from_be_bytes),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

/// 資料夾會放到哪裡
#[derive(Clone, Copy, PartialEq)]
enum Place {
    /// 一般資料夾
    Here,
    Bar,
    Other,
}

struct Folder {
    title: String,
    place: Place,
    children: Vec<Bookmark>,
}

/// 正在收集文字的標籤
enum Capture {
    Nothing,
    Title { place: Place, text: String },
    Link { url: String, text: String },
}

struct Parser {
    bar: Vec<Bookmark>,
    other: Vec<Bookmark>,
    /// 還沒結束的資料夾，第 0 個是整份檔案
    open: Vec<Folder>,
    /// 每個還沒結束的 `<DL>` 是不是資料夾的內容（最外層的、多出來的不是）
    lists: Vec<bool>,
    /// 看到了資料夾名稱，還沒看到它的 `<DL>`
    pending: Option<(String, Place)>,
    capture: Capture,
}

/// 解析書籤檔。看不出屬於書籤列的都放其他書籤。
pub fn parse(html: &str) -> Bookmarks {
    let mut p = Parser {
        bar: Vec::new(),
        other: Vec::new(),
        open: vec![Folder { title: String::new(), place: Place::Other, children: Vec::new() }],
        lists: Vec::new(),
        pending: None,
        capture: Capture::Nothing,
    };
    let mut rest = html;
    while !rest.is_empty() {
        let Some(at) = rest.find('<') else {
            p.text(rest);
            break;
        };
        p.text(&rest[..at]);
        rest = &rest[at..];
        rest = match read_markup(rest) {
            Markup::Tag { name, attrs, rest: after } => {
                p.tag(&name, &attrs);
                // 裡面的文字不是 HTML，要整段跳過
                if name == "script" || name == "style" { skip_raw(after, &name) } else { after }
            }
            Markup::Ignored(after) => after,
            Markup::Text => {
                p.text("<");
                &rest[1..]
            }
        };
    }
    p.finish()
}

impl Parser {
    fn text(&mut self, raw: &str) {
        match &mut self.capture {
            Capture::Nothing => {}
            Capture::Title { text, .. } | Capture::Link { text, .. } => text.push_str(raw),
        }
    }

    fn tag(&mut self, name: &str, attrs: &[(String, String)]) {
        let attr = |key: &str| attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
        match name {
            "h3" => {
                self.end_capture();
                self.empty_folder();
                let yes = |key| attr(key).is_some_and(|v| v.trim().eq_ignore_ascii_case("true"));
                let place = if yes("personal_toolbar_folder") {
                    Place::Bar
                } else if yes("unfiled_bookmarks_folder") {
                    Place::Other
                } else {
                    Place::Here
                };
                self.capture = Capture::Title { place, text: String::new() };
            }
            "a" => {
                self.end_capture();
                self.empty_folder();
                if let Some(href) = attr("href") {
                    self.capture = Capture::Link { url: clean_attr(href), text: String::new() };
                }
            }
            "dl" => {
                self.end_capture();
                // 太深的資料夾不再往下開，內容留在上一層
                let folder = self.pending.take().filter(|_| self.open.len() <= MAX_DEPTH);
                self.lists.push(folder.is_some());
                if let Some((title, place)) = folder {
                    self.open.push(Folder { title, place, children: Vec::new() });
                }
            }
            "/dl" => {
                self.end_capture();
                self.empty_folder();
                if self.lists.pop() == Some(true) {
                    self.close_folder();
                }
            }
            // `</H3>`、`</A>` 漏掉時，看到下一個項目就當成結束。說明（DD）不是名稱的一部分
            "/h3" | "/a" | "dt" | "dd" | "hr" => self.end_capture(),
            _ => {}
        }
    }

    fn end_capture(&mut self) {
        match std::mem::replace(&mut self.capture, Capture::Nothing) {
            Capture::Nothing => {}
            Capture::Title { place, text } => self.pending = Some((clean_text(&text), place)),
            Capture::Link { url, text } => self.push(Bookmark::Url { title: clean_text(&text), url }),
        }
    }

    /// 名稱後面沒有跟著 `<DL>` 的資料夾：當成空的
    fn empty_folder(&mut self) {
        if let Some((title, place)) = self.pending.take()
            && place == Place::Here
        {
            self.push(Bookmark::Folder { title, children: Vec::new() });
        }
    }

    fn push(&mut self, item: Bookmark) {
        self.open.last_mut().expect("整份檔案那層一直都在").children.push(item);
    }

    fn close_folder(&mut self) {
        if self.open.len() < 2 {
            return;
        }
        let Folder { title, place, mut children } = self.open.pop().expect("上面檢查過");
        match place {
            Place::Bar => self.bar.append(&mut children),
            Place::Other => self.other.append(&mut children),
            Place::Here => self.push(Bookmark::Folder { title, children }),
        }
    }

    fn finish(mut self) -> Bookmarks {
        self.end_capture();
        self.empty_folder();
        // 檔案不完整（少了 `</DL>`）時，把還開著的都收起來
        while self.open.len() > 1 {
            self.close_folder();
        }
        let mut top = self.open.pop().expect("整份檔案那層一直都在").children;
        if self.bar.is_empty()
            && let Some(i) = top.iter().position(is_safari_bar)
            && let Bookmark::Folder { children, .. } = top.remove(i)
        {
            self.bar = children;
        }
        top.append(&mut self.other);
        Bookmarks { bar: self.bar, other: top }
    }
}

/// Safari 不標書籤列，只能靠最上層資料夾的名稱認
fn is_safari_bar(item: &Bookmark) -> bool {
    const NAMES: [&str; 7] =
        ["Favorites", "Favourites", "喜好項目", "個人收藏", "个人收藏", "BookmarksBar", "Bookmarks Bar"];
    matches!(item, Bookmark::Folder { title, .. } if NAMES.contains(&title.as_str()))
}

enum Markup<'a> {
    /// 名稱是小寫，結尾標籤帶開頭的 `/`；屬性值還沒解碼
    Tag { name: String, attrs: Vec<(String, String)>, rest: &'a str },
    /// 註解、`<!DOCTYPE>` 之類
    Ignored(&'a str),
    /// 不是標籤，`<` 就是普通文字（例如「a < b」）
    Text,
}

fn after_or_end<'a>(text: &'a str, end: &str) -> &'a str {
    text.find(end).map_or("", |i| &text[i + end.len()..])
}

/// `text` 開頭是 `<`。
fn read_markup(text: &str) -> Markup<'_> {
    if let Some(comment) = text.strip_prefix("<!--") {
        return Markup::Ignored(after_or_end(comment, "-->"));
    }
    let body = &text[1..];
    let (slash, body) = match body.strip_prefix('/') {
        Some(rest) => ("/", rest),
        None => ("", body),
    };
    if body.starts_with(['!', '?']) {
        return Markup::Ignored(after_or_end(body, ">"));
    }
    if !body.starts_with(|c: char| c.is_ascii_alphabetic()) {
        return Markup::Text;
    }
    let ends_name = |c: char| c.is_ascii_whitespace() || c == '/' || c == '>';
    let name_end = body.find(ends_name).unwrap_or(body.len());
    let name = format!("{slash}{}", body[..name_end].to_ascii_lowercase());
    let mut rest = &body[name_end..];
    let mut attrs = Vec::new();
    loop {
        rest = rest.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        if rest.is_empty() {
            // 檔案斷在標籤中間，內容不可信
            return Markup::Ignored("");
        }
        if let Some(after) = rest.strip_prefix('>') {
            rest = after;
            break;
        }
        // 第一個字一定算在名稱裡，`=` 開頭這種寫壞的也才會往前走
        let first = rest.chars().next().map_or(1, char::len_utf8);
        let end = rest[first..].find(|c| ends_name(c) || c == '=').map_or(rest.len(), |i| i + first);
        let key = rest[..end].to_ascii_lowercase();
        rest = rest[end..].trim_start_matches(|c: char| c.is_ascii_whitespace());
        let mut value = "";
        if let Some(after) = rest.strip_prefix('=') {
            rest = after.trim_start_matches(|c: char| c.is_ascii_whitespace());
            (value, rest) = match rest.chars().next() {
                Some(quote @ ('"' | '\'')) => rest[1..].split_once(quote).unwrap_or((&rest[1..], "")),
                _ => rest.split_at(rest.find(|c: char| c.is_ascii_whitespace() || c == '>').unwrap_or(rest.len())),
            };
        }
        // 只留用得到的：每個書籤都可能帶一張 base64 圖示
        if ["href", "personal_toolbar_folder", "unfiled_bookmarks_folder"].contains(&key.as_str())
            && attrs.iter().all(|(k, _)| *k != key)
        {
            attrs.push((key, value.to_string()));
        }
    }
    Markup::Tag { name, attrs, rest }
}

/// 跳到 `</name` 為止。
fn skip_raw<'a>(text: &'a str, name: &str) -> &'a str {
    let mut from = 0;
    while let Some(i) = text[from..].find("</") {
        let at = from + i;
        if text.as_bytes()[at + 2..].get(..name.len()).is_some_and(|t| t.eq_ignore_ascii_case(name.as_bytes())) {
            return &text[at..];
        }
        from = at + 2;
    }
    ""
}

/// 標籤之間的文字：和瀏覽器一樣，換行與連續空白合成一個、去掉頭尾，最後才解碼，
/// 所以寫成編號的空白會留著。
fn clean_text(raw: &str) -> String {
    let words: Vec<&str> = raw.split_ascii_whitespace().collect();
    unescape(&words.join(" "), false)
}

/// 網址裡不會有換行，出現的話是排版折行。
fn clean_attr(raw: &str) -> String {
    unescape(&raw.trim_ascii().replace(['\n', '\r', '\t'], ""), true)
}

fn unescape(text: &str, in_attr: bool) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        match entity(&rest[1..], in_attr) {
            Some((c, len)) => {
                out.push(c);
                rest = &rest[1 + len..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// `&` 之後的實體，回傳（字元, 長度）。認不得的就照原樣留著。
fn entity(text: &str, in_attr: bool) -> Option<(char, usize)> {
    if let Some(number) = text.strip_prefix('#') {
        let hex = number.starts_with(['x', 'X']);
        let digits = &number[usize::from(hex)..];
        let end = digits.find(|c: char| !c.is_digit(if hex { 16 } else { 10 })).unwrap_or(digits.len());
        if end == 0 {
            return None;
        }
        let semicolon = usize::from(digits[end..].starts_with(';'));
        // 位數多到放不下的，和超出範圍的一樣當成無效字元
        let code = u32::from_str_radix(&digits[..end], if hex { 16 } else { 10 }).unwrap_or(u32::MAX);
        return Some((from_code(code), 1 + usize::from(hex) + end + semicolon));
    }
    let end = text.find(|c: char| !c.is_ascii_alphanumeric()).unwrap_or(text.len());
    let name = &text[..end];
    if text[end..].starts_with(';') {
        return Some((named(name)?, end + 1));
    }
    // 少了分號的：網址參數常有 `&lt=1` 這種，屬性裡不猜
    let bare = ["amp", "lt", "gt", "quot"].into_iter().find(|n| *n == name)?;
    if in_attr { None } else { Some((named(bare)?, end)) }
}

fn from_code(code: u32) -> char {
    // 舊工具把 Windows-1252 的位元組直接當編號寫，瀏覽器都照這張表解讀
    const WIN1252: [u16; 32] = [
        0x20AC, 0x81, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021, 0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0x8D,
        0x017D, 0x8F, 0x90, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014, 0x02DC, 0x2122, 0x0161, 0x203A,
        0x0153, 0x9D, 0x017E, 0x0178,
    ];
    let code = match code {
        0 => 0xFFFD,
        0x80..=0x9F => WIN1252[code as usize - 0x80] as u32,
        _ => code,
    };
    char::from_u32(code).unwrap_or('\u{FFFD}')
}

/// 具名實體：基本的幾個、常見標點，加上完整的 Latin-1（重音字母）。
fn named(name: &str) -> Option<char> {
    /// U+00A0 到 U+00FF，照順序
    const LATIN1: &str = "nbsp iexcl cent pound curren yen brvbar sect uml copy ordf laquo not shy reg macr deg plusmn \
        sup2 sup3 acute micro para middot cedil sup1 ordm raquo frac14 frac12 frac34 iquest Agrave Aacute Acirc \
        Atilde Auml Aring AElig Ccedil Egrave Eacute Ecirc Euml Igrave Iacute Icirc Iuml ETH Ntilde Ograve Oacute \
        Ocirc Otilde Ouml times Oslash Ugrave Uacute Ucirc Uuml Yacute THORN szlig agrave aacute acirc atilde auml \
        aring aelig ccedil egrave eacute ecirc euml igrave iacute icirc iuml eth ntilde ograve oacute ocirc otilde \
        ouml divide oslash ugrave uacute ucirc uuml yacute thorn yuml";
    Some(match name {
        "amp" | "AMP" => '&',
        "lt" | "LT" => '<',
        "gt" | "GT" => '>',
        "quot" | "QUOT" => '"',
        "apos" => '\'',
        "ndash" => '–',
        "mdash" => '—',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "hellip" => '…',
        "bull" => '•',
        "trade" => '™',
        "euro" => '€',
        "lsaquo" => '‹',
        "rsaquo" => '›',
        "larr" => '←',
        "rarr" => '→',
        "uarr" => '↑',
        "darr" => '↓',
        "ensp" => '\u{2002}',
        "emsp" => '\u{2003}',
        "thinsp" => '\u{2009}',
        "OElig" => 'Œ',
        "oelig" => 'œ',
        _ => {
            let i = LATIN1.split_ascii_whitespace().position(|n| n == name)?;
            char::from_u32(0xA0 + i as u32)?
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(title: &str, url: &str) -> Bookmark {
        Bookmark::Url { title: title.into(), url: url.into() }
    }
    fn folder(title: &str, children: Vec<Bookmark>) -> Bookmark {
        Bookmark::Folder { title: title.into(), children }
    }
    /// 只有一個書籤時的名稱與網址
    fn single(html: &str) -> (String, String) {
        let b = parse(html);
        match (&b.bar[..], &b.other[..]) {
            ([], [Bookmark::Url { title, url }]) => (title.clone(), url.clone()),
            _ => panic!("不是剛好一個書籤：{b:?}"),
        }
    }
    fn title(html: &str) -> String {
        single(&format!("<DT><A HREF=\"https://a.com\">{html}</A>")).0
    }

    #[test]
    fn round_trip_keeps_everything() {
        let tricky = [
            "", " ", "  前後空白  ", "兩個  空白", "換\n行\r\n\t", "<b>粗體</b>", "</A></DL>", "a < b > c", "&amp; &lt; &#60;",
            "\"引號\" '單引號'", "AT&T &copy=1", "🦀 表情", "\u{a0}\u{3000}\u{85}\u{9f}", "<!-- 註解", "\0", "]]>", "é ñ ü",
        ];
        let mut bar: Vec<Bookmark> = tricky.iter().map(|t| url(t, "https://a.com/")).collect();
        bar.extend(tricky.iter().map(|t| folder(t, vec![url(t, &format!("https://a.com/?q={t}"))])));
        let nested = folder("外", vec![folder("空的", vec![]), folder("中", vec![folder("內", vec![url("x", "http://x/")]), url("y", "file:///y")])]);
        let b = Bookmarks {
            bar,
            other: vec![nested, folder("Favorites", vec![url("z", "https://z/?a=1&copy=2&lt=3#'\"")]), url("js", "javascript:alert('<1>')")],
        };
        let html = generate(&b);
        assert_eq!(parse(&html), b);
        // 存成檔案再讀回來也一樣，再匯出一次的結果相同
        assert_eq!(generate(&parse(&decode(html.as_bytes()))), html);
        assert_eq!(parse(&generate(&Bookmarks::default())), Bookmarks::default());
        // 一個書籤一行：有的瀏覽器一行一行讀
        assert_eq!(html.lines().filter(|l| l.contains("<A ")).count(), html.matches("</A>").count());
    }

    /// 用隨機的字拼出名稱與結構，來回都要一樣
    #[test]
    fn round_trip_random() {
        const PIECES: [&str; 20] = [
            "<", ">", "&", "\"", "'", " ", "\n", "\t", "=", "/", "#", ";", "amp", "x41", "A HREF", "DL", "<!--", "-->", "書", "🦀",
        ];
        let mut seed = 1u64;
        let mut rand = move |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        fn items(rand: &mut dyn FnMut(usize) -> usize, depth: usize) -> Vec<Bookmark> {
            (0..rand(4))
                .map(|_| {
                    let title: String = (0..rand(8)).map(|_| PIECES[rand(PIECES.len())]).collect();
                    if depth < 4 && rand(2) == 0 {
                        folder(&title, items(rand, depth + 1))
                    } else {
                        let tail: String = (0..rand(8)).map(|_| PIECES[rand(PIECES.len())]).collect();
                        url(&title, &format!("https://{tail}"))
                    }
                })
                .collect()
        }
        for _ in 0..2000 {
            let b = Bookmarks { bar: items(&mut rand, 0), other: items(&mut rand, 0) };
            assert_eq!(parse(&generate(&b)), b);
        }
    }

    #[test]
    fn chrome_export() {
        let b = parse(
            r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<!-- This is an automatically generated file.
     It will be read and overwritten.
     DO NOT EDIT! -->
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks</H1>
<DL><p>
    <DT><H3 ADD_DATE="1700000000" LAST_MODIFIED="1700000001" PERSONAL_TOOLBAR_FOLDER="true">書籤列</H3>
    <DL><p>
        <DT><A HREF="https://github.com/" ADD_DATE="1700000000" ICON="data:image/png;base64,iVBORw0KGgo=">GitHub</A>
        <DT><H3 ADD_DATE="1" LAST_MODIFIED="0">開發 &amp; 工具</H3>
        <DL><p>
            <DT><A HREF="https://doc.rust-lang.org/std/?search=a&amp;b=1" ADD_DATE="1">Rust &lt;std&gt;</A>
            <DT><H3 ADD_DATE="1">空</H3>
            <DL><p>
            </DL><p>
        </DL><p>
    </DL><p>
    <DT><A HREF="https://example.com/" ADD_DATE="1">It&#39;s</A>
    <DT><A HREF="javascript:(function(){alert(1)})()" ADD_DATE="1">小書籤</A>
</DL><p>
"#,
        );
        assert_eq!(
            b.bar,
            [
                url("GitHub", "https://github.com/"),
                folder("開發 & 工具", vec![url("Rust <std>", "https://doc.rust-lang.org/std/?search=a&b=1"), folder("空", vec![])]),
            ]
        );
        assert_eq!(b.other, [url("It's", "https://example.com/"), url("小書籤", "javascript:(function(){alert(1)})()")]);
        // 併入時不收 javascript:
        let mut mine = Bookmarks::default();
        assert_eq!(mine.merge(b.bar, b.other, "匯入").unsupported, 1);
        assert!(!generate(&mine).contains("javascript"));
    }

    #[test]
    fn safari_export() {
        // 沒有最外層的 DL，書籤列只看得出名稱
        let html = |bar: &str| {
            format!(
                "<!DOCTYPE NETSCAPE-Bookmark-file-1>\n\t<HTML>\n\t<META HTTP-EQUIV=\"Content-Type\" CONTENT=\"text/html; charset=UTF-8\">\n\
                 \t<Title>Bookmarks</Title>\n\t<H1>Bookmarks</H1>\n\t<DT><H3 FOLDED>{bar}</H3>\n\t<DL><p>\n\
                 \t\t<DT><A HREF=\"https://www.apple.com/tw\">Apple</A>\n\t</DL><p>\n\t<DT><H3 FOLDED>Bookmarks Menu</H3>\n\t<DL><p>\n\t</DL><p>\n\
                 \t<DT><A HREF=\"https://a.com/\">A</A>\n\
                 \t<DT><H3 FOLDED id=\"com.apple.ReadingList\">Reading List</H3>\n\t<DL><p>\n\t\t<DT><A HREF=\"https://b.com/\">B</A>\n\t</DL><p>\n</HTML>\n"
            )
        };
        for name in ["Favorites", "喜好項目"] {
            let b = parse(&html(name));
            assert_eq!(b.bar, [url("Apple", "https://www.apple.com/tw")]);
            let rest = [folder("Bookmarks Menu", vec![]), url("A", "https://a.com/"), folder("Reading List", vec![url("B", "https://b.com/")])];
            assert_eq!(b.other, rest);
        }
        // 有標書籤列的檔案，同名資料夾只是普通資料夾
        let b = parse(
            "<DL><DT><H3 PERSONAL_TOOLBAR_FOLDER=\"true\">Bar</H3><DL><DT><A HREF=\"https://a.com\">A</A></DL>\
             <DT><H3>Favorites</H3><DL></DL></DL>",
        );
        assert_eq!((b.bar.len(), b.other), (1, vec![folder("Favorites", vec![])]));
    }

    #[test]
    fn firefox_export() {
        let b = parse(
            r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<META HTTP-EQUIV="Content-Type" CONTENT="text/html; charset=UTF-8">
<meta http-equiv="Content-Security-Policy"
      content="default-src 'self'; script-src 'none'; img-src data: *; object-src 'none'"></meta>
<TITLE>Bookmarks</TITLE>
<H1>Bookmarks Menu</H1>

<DL><p>
    <DT><A HREF="https://a.com/" ADD_DATE="1" LAST_CHARSET="UTF-8" TAGS="x,y">選單</A>
    <DD>這是 <b>說明</b>，不是名稱
    <HR>    <DT><H3 ADD_DATE="1" LAST_MODIFIED="2">資料夾</H3>
    <DD>資料夾的說明
    <DL><p>
        <DT><A HREF="https://b.com/" SHORTCUTURL="b">B</A>
    </DL><p>
    <DT><H3 ADD_DATE="1" PERSONAL_TOOLBAR_FOLDER="true">Bookmarks Toolbar</H3>
    <DL><p>
        <DT><A HREF="place:sort=8&maxResults=10">Most Visited</A>
        <DT><A HREF="https://c.com/">C</A>
    </DL><p>
    <DT><H3 ADD_DATE="1" UNFILED_BOOKMARKS_FOLDER="true">Other Bookmarks</H3>
    <DL><p>
        <DT><A HREF="https://d.com/">D</A>
    </DL><p>
</DL>
"#,
        );
        assert_eq!(b.bar, [url("Most Visited", "place:sort=8&maxResults=10"), url("C", "https://c.com/")]);
        assert_eq!(
            b.other,
            [url("選單", "https://a.com/"), folder("資料夾", vec![url("B", "https://b.com/")]), url("D", "https://d.com/")]
        );
    }

    #[test]
    fn sloppy_html() {
        // 小寫、單引號、沒有引號、屬性裡有 `>`、名稱裡有標籤和換行
        let got = parse(
            "<dl><dt><h3 personal_toolbar_folder = 'TRUE' >bar</h3><dl>\n\
             <dt><a add_date=1 href=https://a.com/x?y=1>無引號</a>\n\
             <dt><a title='>' href='https://b.com/\"q\"'>第一行\n   第二<br><i>行</i></a>\n\
             <dt><a HREF = \"\n https://c.com/long\n/path \" / >折行</a></dl></dl>",
        );
        assert_eq!(
            got.bar,
            [url("無引號", "https://a.com/x?y=1"), url("第一行 第二行", "https://b.com/\"q\""), url("折行", "https://c.com/long/path")]
        );
        // 少了結尾標籤：遇到下一個項目就算結束
        let got = parse("<DL><DT><H3>F<DL><DT><A HREF=http://a>A<DT><A HREF=http://b>B<DT><H3>G</H3><DT><H3>H</H3></DL><DT><A HREF=http://c>C");
        assert_eq!(
            got.other,
            [folder("F", vec![url("A", "http://a"), url("B", "http://b"), folder("G", vec![]), folder("H", vec![])]), url("C", "http://c")]
        );
        // 多出來的 </DL> 不會把後面的東西弄丟
        let got = parse("</DL></DL><DL><DT><A HREF=http://a>A</A></DL></DL></DL><DT><A HREF=http://b>B</A>");
        assert_eq!(got.other, [url("A", "http://a"), url("B", "http://b")]);
        // 檔案中途斷掉
        assert_eq!(parse("<DL><DT><H3>F</H3><DL><DT><A HREF=\"http://a\">A").other, [folder("F", vec![url("A", "http://a")])]);
        assert_eq!(parse("<DL><DT><A HREF=\"http://a\">A</A><DT><A HREF=\"http://b").other, [url("A", "http://a")]);
        // 註解和腳本裡的東西不算；沒有網址的不算；重複的屬性以第一個為準
        let got = parse(
            "<!-- <A HREF=http://no>no</A> --><script>'<A HREF=http://no>no</A>'</script><style><a href=x></STYLE>\
             <A NAME=x>no</A><A HREF=http://a HREF=http://no>A</A><!-- <A HREF=http://no>",
        );
        assert_eq!(got.other, [url("A", "http://a")]);
        // 根本不是書籤檔
        for junk in ["", "hello", "<html><body><p>hi", "<", "<<<", "</", "<a", "<a =", "<a href", "<a href=", "<a href=\"", "&", "<!"] {
            assert_eq!(parse(junk), Bookmarks::default(), "{junk:?}");
        }
    }

    #[test]
    fn entities() {
        assert_eq!(title("&lt;b&gt; &quot;x&quot; &apos;y&#39; &amp;amp;"), "<b> \"x\" 'y' &amp;");
        assert_eq!(title("caf&eacute; &Ntilde; &yuml; &nbsp;|&copy;&reg;&trade;"), "café Ñ ÿ \u{a0}|©®™");
        assert_eq!(title("&ldquo;引&rdquo;&mdash;&hellip;&euro;"), "“引”—…€");
        assert_eq!(title("&#20013;&#x6587;&#X1F980;&#65 &#x42"), "中文🦀A B");
        // Windows-1252 編號、無效編號
        assert_eq!(title("&#147;x&#148;&#0;&#xD800;&#99999999999;"), "“x”\u{fffd}\u{fffd}\u{fffd}");
        // 認不得的照原樣；少了分號的基本實體在文字裡照瀏覽器的作法解
        assert_eq!(title("R&D &foo; &#; &#x; & &; AT&amp T"), "R&D &foo; &#; &#x; & &; AT& T");
        assert_eq!(title("a < b, 1<2, <3"), "a < b, 1<2, <3");
        // 網址裡不猜少了分號的
        let (_, href) = single("<A HREF=\"https://a.com/?a=1&amp;b=2&lt=3&copy=4&amp=5\">x</A>");
        assert_eq!(href, "https://a.com/?a=1&b=2&lt=3&copy=4&amp=5");
        // 解碼後才組成的 javascript: 看得到真正的網址，併入時才擋得掉
        assert_eq!(single("<A HREF=\"&#106;avascript&colon;x\">x</A>").1, "javascript&colon;x");
        assert_eq!(single("<A HREF=\"&#106;ava\nscript&#58;x\">x</A>").1, "javascript:x");
    }

    #[test]
    fn encodings() {
        let html = "<A HREF=\"https://a.com/\">書籤🦀</A>";
        let utf16 = |to: fn(u16) -> [u8; 2], bom: [u8; 2]| {
            bom.into_iter().chain(html.encode_utf16().flat_map(to)).collect::<Vec<u8>>()
        };
        let files = [
            html.as_bytes().to_vec(),
            [&[0xEF, 0xBB, 0xBF], html.as_bytes()].concat(),
            utf16(u16::to_le_bytes, [0xFF, 0xFE]),
            utf16(u16::to_be_bytes, [0xFE, 0xFF]),
        ];
        for bytes in files {
            assert_eq!(single(&decode(&bytes)).0, "書籤🦀");
        }
        // 壞掉的位元組不會讓整份讀不了
        assert_eq!(single(&decode(b"<A HREF=\"https://a.com/\">a\xFFb</A>")).0, "a\u{fffd}b");
    }

    /// 惡意或壞掉的檔案：不會爆堆疊，也不會慢到像當掉
    #[test]
    fn hostile_files() {
        let start = std::time::Instant::now();
        let deep = "<DT><H3>F</H3><DL>".repeat(200_000) + "<DT><A HREF=http://a>A</A>";
        let b = parse(&deep);
        let mut items = &b.other;
        let mut levels = 0;
        while let Some(Bookmark::Folder { children, .. }) = items.first() {
            items = children;
            levels += 1;
        }
        assert_eq!((levels, items.last()), (MAX_DEPTH, Some(&url("A", "http://a"))));
        for piece in ["<DL>", "</DL>", "<!--", "<a href=\"", "<a href='>", "&#", "<", "<script>", "</", "<H3>", "<a x="] {
            drop(parse(&piece.repeat(300_000)));
        }
        assert!(start.elapsed().as_secs() < 10, "花了 {:?}", start.elapsed());
    }
}
