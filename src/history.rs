//! 歷程記錄：每次造訪各一筆，存在 `history.jsonl`。
//!
//! 檔案是只往後加的紀錄檔，一行一個 JSON：造訪一頁只多寫一行，不用整份重寫。只有刪除
//! （使用者要它真的從磁碟消失）、超過上限，或累積太多沒用的行時才重寫。每行的欄位見 [`Line`]：
//!
//! ```text
//! {"v":1,"since":1766600000}                          開頭；開始用這個格式的時間
//! {"t":1766600001,"u":"https://a.com/","n":"標題"}    造訪一次（標題和上次相同就省略）
//! {"u":"https://a.com/","n":"新標題","c":3}           更新這一頁的標題與沒有列出的造訪次數
//! ```
//!
//! 0.7 以前的 `history.json` 每個網址只有「次數」和「最後一次的時間」，載入時自動轉換。

use crate::store::{data_dir, now_secs};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

const FILE: &str = "history.jsonl";
const OLD_FILE: &str = "history.json";

const DAY: u64 = 86_400;
/// 每筆造訪留多久
const MAX_AGE: u64 = 90 * DAY;
/// 最多留幾筆造訪；超過的部分累積到 `SLACK` 才一起丟，不然滿了以後每次造訪都要重寫整個檔案
const MAX_VISITS: usize = 50_000;
const SLACK: usize = 2_000;
/// 這段時間內又回到同一頁（例如在搜尋結果和文章之間來回）不另外列一筆
const REPEAT: u64 = 10 * 60;
/// 重新載入不算新的造訪，自動更新的頁面才不會洗版；但開著好幾天的頁面，每天還是看得到
const RELOAD: u64 = 6 * 3600;
/// 更長的網址通常是登入轉址帶的一大串資料，記下來只會讓檔案變大
const MAX_URL: usize = 8 << 10;
const MAX_TITLE: usize = 500;
/// 歷程記錄頁一次最多要幾筆
const MAX_PAGE: u64 = 2_000;

/// 一個網址的彙總，給網址列建議和常用網站用。
#[derive(Clone, Debug)]
pub struct Visit {
    pub title: String,
    /// 載入過幾次，包含沒有列出的（重新載入、短時間內重複造訪、超過期限的）
    pub visits: u32,
    /// 最近一筆造訪的時間
    pub last: u64,
    /// `History::visits` 裡有幾筆是這個網址
    listed: u32,
    /// 網址，和每一筆造訪共用同一份
    url: Rc<str>,
}

/// 一次造訪。
#[derive(Debug)]
struct Record {
    /// 只在這次執行期間有效，不存檔
    id: u64,
    at: u64,
    url: Rc<str>,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(default)]
struct Line<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    v: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    since: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    t: Option<u64>,
    #[serde(borrow, skip_serializing_if = "Option::is_none")]
    u: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, skip_serializing_if = "Option::is_none")]
    n: Option<std::borrow::Cow<'a, str>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    c: Option<u32>,
}

#[derive(Default)]
pub struct History {
    pub entries: HashMap<String, Visit>,
    /// 依時間排序，舊的在前
    visits: Vec<Record>,
    next_id: u64,
    /// None 時只留在記憶體
    dir: Option<PathBuf>,
    /// 開始用這個格式的時間，見 [`History::prune`]
    since: u64,
    /// 標題或次數改了、還沒寫進檔案的網址
    dirty: HashSet<String>,
    /// 檔案裡有幾行
    lines: usize,
    /// 檔案內容和記憶體對不起來，下次要整份重寫
    stale: bool,
    /// 舊格式的檔案已經讀進來，新檔案寫好後就刪掉它
    converted: bool,
}

/// 刪除的結果
#[derive(Default)]
struct Removed {
    count: usize,
    /// 已經沒有任何造訪的網址
    gone: Vec<String>,
}

/// 歷程記錄頁一個指令的結果
pub struct Outcome {
    pub reply: Value,
    /// 刪掉了東西
    pub changed: bool,
    /// 已經沒有任何造訪的網址
    pub gone: Vec<String>,
}

impl History {
    pub fn load() -> Self {
        Self::open(&data_dir(), now_secs())
    }

    fn open(dir: &Path, now: u64) -> Self {
        let mut history = Self { dir: Some(dir.to_path_buf()), since: now, ..Self::default() };
        history.read(now);
        history.convert(now);
        history.stale |= history.prune(now);
        history.save();
        history
    }

    // ---------- 記錄 ----------

    /// 載入完一頁。`reloaded` 是同一個分頁又載入了同一個網址。
    pub fn record(&mut self, url: &str, title: &str, reloaded: bool) {
        self.record_at(url, title, reloaded, now_secs());
    }

    fn record_at(&mut self, url: &str, title: &str, reloaded: bool, now: u64) {
        if !(url.starts_with("http://") || url.starts_with("https://")) || url.len() > MAX_URL {
            return;
        }
        let window = if reloaded { RELOAD } else { REPEAT };
        if let Some(entry) = self.entries.get_mut(url).filter(|e| now.saturating_sub(e.last) < window) {
            entry.visits += 1;
            self.dirty.insert(url.to_string());
            self.set_title(url, title);
            return;
        }
        self.push(url, now);
        self.set_title(url, title);
        let changed = self.dirty.remove(url);
        // 其他頁累積的標題與次數趁這次一起寫
        let mut out = self.dirty_lines();
        let mut line = Line { t: Some(now), u: Some(url.into()), ..Line::default() };
        if changed {
            let entry = &self.entries[url];
            line.n = Some(entry.title.as_str().into());
            line.c = Some(entry.visits - entry.listed);
        }
        put(&mut out, &line);
        self.append(&out);
        if self.overdue(now) {
            self.prune(now);
            self.stale = true;
        }
        if self.stale || self.wasteful() {
            self.rewrite();
        }
    }

    pub fn set_title(&mut self, url: &str, title: &str) {
        if title.is_empty() {
            return;
        }
        let title = shorten(title);
        if let Some(entry) = self.entries.get_mut(url).filter(|e| e.title != title) {
            // 有些網頁一直改標題（未讀數、倒數計時），所以先記著，等下次有新的造訪再一起寫
            entry.title = title.to_string();
            self.dirty.insert(url.to_string());
        }
    }

    /// 放進一筆造訪。時鐘可能被調回去，所以要找位置插入。
    fn push(&mut self, url: &str, at: u64) {
        let entry = self.entries.entry(url.to_string()).or_insert_with(|| Visit {
            title: String::new(),
            visits: 0,
            last: 0,
            listed: 0,
            url: url.into(),
        });
        entry.visits += 1;
        entry.listed += 1;
        entry.last = entry.last.max(at);
        let url = entry.url.clone();
        self.next_id += 1;
        let pos = if self.visits.last().is_none_or(|v| v.at <= at) {
            self.visits.len()
        } else {
            self.visits.partition_point(|v| v.at <= at)
        };
        self.visits.insert(pos, Record { id: self.next_id, at, url });
    }

    // ---------- 查詢 ----------

    /// 依造訪次數排序，給網址列自動完成與新分頁的常用網站用。
    pub fn top(&self, limit: usize) -> Vec<(&String, &Visit)> {
        let order = |a: &(&String, &Visit), b: &(&String, &Visit)| {
            b.1.visits.cmp(&a.1.visits).then(b.1.last.cmp(&a.1.last)).then(a.0.cmp(b.0))
        };
        let mut all: Vec<_> = self.entries.iter().collect();
        // 每載入一頁都會呼叫，只排要用到的部分
        if limit < all.len() {
            all.select_nth_unstable_by(limit, order);
            all.truncate(limit);
        }
        all.sort_unstable_by(order);
        all
    }

    /// 新的在前。`query` 以空白分成多個字詞，標題或網址要全部包含才算符合（不分大小寫）。
    /// `before` 是上一批最後一筆的（時間, 編號），只要比它舊的。回傳（最多 `limit` 筆,
    /// 後面還有沒有, 符合的總筆數）。
    fn list(&self, query: &str, before: Option<(u64, u64)>, limit: usize) -> (Vec<&Record>, bool, usize) {
        let terms: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
        // 同一個網址可能有很多筆，先挑出符合的網址，每個只比對一次
        let matched: Option<HashSet<&str>> = (!terms.is_empty()).then(|| {
            self.entries
                .iter()
                .filter(|(url, v)| {
                    let text = format!("{}\n{}", v.title, url).to_lowercase();
                    terms.iter().all(|t| text.contains(t))
                })
                .map(|(url, _)| url.as_str())
                .collect()
        });
        let hit = |v: &&Record| matched.as_ref().is_none_or(|m| m.contains(&*v.url));
        let total = self.visits.iter().filter(hit).count();
        let end = before.map_or(self.visits.len(), |b| self.visits.partition_point(|v| (v.at, v.id) < b));
        let mut items: Vec<_> = self.visits[..end].iter().rev().filter(hit).take(limit + 1).collect();
        let more = items.len() > limit;
        items.truncate(limit);
        (items, more, total)
    }

    // ---------- 刪除 ----------
    // 使用者要它消失，所以立刻重寫檔案，不能只加一行「已刪除」、把內容留在磁碟上。

    /// 移除這個網址的每一次造訪。
    pub fn remove(&mut self, url: &str) -> bool {
        self.entries.contains_key(url) && self.forget(|v| &*v.url == url).count > 0
    }

    /// 清除 `since`（Unix 秒）以後的造訪，None 是全部。回傳清掉幾筆。
    pub fn clear_since(&mut self, since: Option<u64>) -> usize {
        let Some(since) = since else {
            let count = self.visits.len();
            self.clear();
            return count;
        };
        self.forget(|v| v.at >= since).count
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.visits.clear();
        self.dirty.clear();
        self.rewrite();
        // 讀不懂而備份起來的檔案裡也有瀏覽紀錄
        let Some(files) = self.dir.as_ref().and_then(|d| fs::read_dir(d).ok()) else { return };
        for file in files.flatten() {
            let name = file.file_name();
            if name.to_string_lossy().starts_with("history.json") && name.to_string_lossy().contains(".corrupt-") {
                let _ = fs::remove_file(file.path());
            }
        }
    }

    fn forget(&mut self, matches: impl Fn(&Record) -> bool) -> Removed {
        let removed = self.take(matches, false);
        if removed.count > 0 {
            self.rewrite();
        }
        removed
    }

    /// 從記憶體拿掉。`keep_count` 時次數不變（只是太舊而不再列出，不是使用者要刪的）。
    fn take(&mut self, matches: impl Fn(&Record) -> bool, keep_count: bool) -> Removed {
        let Self { entries, visits, dirty, .. } = self;
        let mut removed = Removed::default();
        let mut touched = HashSet::new();
        visits.retain(|v| {
            if !matches(v) {
                return true;
            }
            removed.count += 1;
            if let Some(entry) = entries.get_mut(&*v.url) {
                entry.listed -= 1;
                if !keep_count {
                    entry.visits -= 1;
                }
                if entry.listed == 0 {
                    entries.remove(&*v.url);
                    dirty.remove(&*v.url);
                    touched.remove(&v.url);
                    removed.gone.push(v.url.to_string());
                } else {
                    touched.insert(v.url.clone());
                }
            }
            false
        });
        if !touched.is_empty() {
            for v in visits.iter().filter(|v| touched.contains(&v.url)) {
                if let Some(entry) = entries.get_mut(&*v.url) {
                    entry.last = v.at;
                }
            }
        }
        removed
    }

    /// 丟掉太舊和超過上限的。從舊格式轉換過來的紀錄可能早就超過期限，為了不讓升級當下
    /// 就少一截，期限從轉換時才開始算（那之後的紀錄在這段時間內本來就不會過期）。
    fn prune(&mut self, now: u64) -> bool {
        let cutoff = if now.saturating_sub(self.since) < MAX_AGE { 0 } else { now - MAX_AGE };
        let old = self.visits.partition_point(|v| v.at < cutoff);
        let extra = self.visits.len().saturating_sub(MAX_VISITS);
        let Some(last) = old.max(extra).checked_sub(1).map(|i| (self.visits[i].at, self.visits[i].id)) else {
            return false;
        };
        self.take(|v| (v.at, v.id) <= last, true).count > 0
    }

    /// 該整理了嗎。留一點餘裕，過期的一天最多整理一次。
    fn overdue(&self, now: u64) -> bool {
        self.visits.len() > MAX_VISITS + SLACK
            || (now.saturating_sub(self.since) >= MAX_AGE
                && self.visits.first().is_some_and(|v| v.at + MAX_AGE + DAY < now))
    }

    // ---------- 歷程記錄頁 ----------

    /// 處理歷程記錄頁的指令。`site_of` 把網址變成網站名稱。頁面只給編號、時間和搜尋字詞。
    pub fn handle(&mut self, cmd: &str, body: &Value, site_of: fn(&str) -> String) -> Outcome {
        // 編號是頁面給的，可能已經被別的視窗刪掉了
        let site = |h: &Self| {
            let id = body["id"].as_u64()?;
            let url = &h.visits.iter().find(|v| v.id == id)?.url;
            Some(site_of(url)).filter(|s| !s.is_empty())
        };
        let removed = match cmd {
            "list" => {
                let query = body["query"].as_str().unwrap_or_default();
                let limit = body["limit"].as_u64().unwrap_or(200).min(MAX_PAGE) as usize;
                let before = body["before"]["at"].as_u64().zip(body["before"]["id"].as_u64());
                let (items, more, total) = self.list(query, before, limit);
                let items: Vec<_> = items
                    .into_iter()
                    .map(|v| json!({ "id": v.id, "at": v.at, "url": &*v.url, "title": self.entries[&*v.url].title }))
                    .collect();
                return Outcome::reply(json!({ "items": items, "more": more, "total": total }));
            }
            // 移除整個網站前先讓使用者知道會刪掉幾筆
            "site" => {
                let Some(site) = site(self) else { return Outcome::reply(Value::Null) };
                let count = self.visits.iter().filter(|v| site_of(&v.url) == site).count();
                return Outcome::reply(json!({ "site": site, "count": count }));
            }
            "remove" => {
                let ids: HashSet<u64> = body["ids"].as_array().into_iter().flatten().filter_map(Value::as_u64).collect();
                self.forget(|v| ids.contains(&v.id))
            }
            "removeSite" => match site(self) {
                Some(site) => self.forget(|v| site_of(&v.url) == site),
                None => Removed::default(),
            },
            // 「今天」從幾點開始要看時區，由頁面算好給時間。要全部清除得明說，時間算錯時才不會全部不見
            "clear" if body["all"] == true => Removed { count: self.clear_since(None), gone: Vec::new() },
            "clear" => match body["since"].as_u64() {
                Some(since) => self.forget(|v| v.at >= since),
                None => Removed::default(),
            },
            _ => return Outcome::reply(Value::Null),
        };
        Outcome {
            // 寫不進磁碟時要老實說，不然重新開啟後又會出現
            reply: json!({ "removed": removed.count, "saved": !self.stale }),
            changed: removed.count > 0,
            gone: removed.gone,
        }
    }

    // ---------- 檔案 ----------

    /// 結束前、定期存檔：把還沒寫的標題與次數寫進去。
    pub fn save(&mut self) {
        if self.stale || self.wasteful() {
            self.rewrite();
        } else if !self.dirty.is_empty() {
            let out = self.dirty_lines();
            self.append(&out);
        }
    }

    fn read(&mut self, now: u64) {
        let Some(path) = self.dir.as_ref().map(|d| d.join(FILE)) else { return };
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.stale = true;
                return;
            }
            Err(e) => {
                // 檔案在但讀不到：這次只記在記憶體，不要用空資料蓋掉它
                eprintln!("[history] 讀不到 {FILE}：{e}");
                self.dir = None;
                return;
            }
        };
        let mut bad = 0;
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            self.lines += 1;
            match serde_json::from_slice::<Line>(line) {
                Ok(line) => self.apply(line),
                Err(_) => bad += 1,
            }
        }
        // 最後一行寫到一半就斷電很正常，不算損壞；但要重寫，否則下一筆會接在它後面
        let cut = !bytes.is_empty() && !bytes.ends_with(b"\n");
        if bad > usize::from(cut) {
            let backup = path.with_extension(format!("jsonl.corrupt-{now}"));
            eprintln!("[history] {FILE} 有 {bad} 行無法解析，已備份成 {}", backup.display());
            let _ = fs::copy(&path, backup);
        }
        self.stale = cut || bad > 0 || bytes.is_empty();
    }

    fn apply(&mut self, line: Line) {
        if let Some(since) = line.since {
            self.since = since;
        }
        let Some(url) = line.u else { return };
        if let Some(at) = line.t {
            self.push(&url, at);
        }
        let Some(entry) = self.entries.get_mut(&*url) else { return };
        if let Some(title) = line.n {
            entry.title = title.into_owned();
        }
        if let Some(count) = line.c {
            entry.visits = entry.listed.saturating_add(count);
        }
    }

    /// 併入 0.7 以前的紀錄。已經有同一時間那筆的就略過：上次可能剛寫好新檔案、還沒刪掉
    /// 舊檔案就中斷了。
    fn convert(&mut self, now: u64) {
        #[derive(Deserialize)]
        struct Old {
            entries: HashMap<String, OldVisit>,
        }
        #[derive(Deserialize)]
        struct OldVisit {
            title: String,
            visits: u32,
            last: u64,
        }
        let Some(path) = self.dir.as_ref().map(|d| d.join(OLD_FILE)) else { return };
        let Ok(bytes) = fs::read(&path) else { return };
        let old: Old = match serde_json::from_slice(&bytes) {
            Ok(old) => old,
            Err(e) => {
                let backup = path.with_extension(format!("json.corrupt-{now}"));
                eprintln!("[history] {OLD_FILE} 無法解析（{e}），已備份成 {}", backup.display());
                let _ = fs::rename(&path, backup);
                return;
            }
        };
        let known: HashSet<(Rc<str>, u64)> = self.visits.iter().map(|v| (v.url.clone(), v.at)).collect();
        let mut items: Vec<_> = old
            .entries
            .into_iter()
            .filter(|(url, v)| !known.contains(&(url.as_str().into(), v.last)))
            .collect();
        items.sort_by(|a, b| a.1.last.cmp(&b.1.last).then(a.0.cmp(&b.0)));
        for (url, v) in items {
            self.push(&url, v.last);
            if let Some(entry) = self.entries.get_mut(&url) {
                entry.visits = entry.visits.saturating_add(v.visits.saturating_sub(1));
                if entry.title.is_empty() {
                    entry.title = v.title;
                }
            }
        }
        self.converted = true;
        self.stale = true;
    }

    /// 標題更新之類的行太多，重寫比較划算
    fn wasteful(&self) -> bool {
        self.lines > self.visits.len() + self.visits.len() / 2 + 2_000
    }

    fn dirty_lines(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for url in std::mem::take(&mut self.dirty) {
            if let Some(entry) = self.entries.get(&url) {
                put(&mut out, &Line {
                    u: Some(url.as_str().into()),
                    n: Some(entry.title.as_str().into()),
                    c: Some(entry.visits - entry.listed),
                    ..Line::default()
                });
            }
        }
        out
    }

    fn append(&mut self, out: &[u8]) {
        let Some(dir) = &self.dir else { return };
        // 檔案內容不對的時候，接在後面也沒用，等重寫
        if self.stale || out.is_empty() {
            return;
        }
        // 不加 create：檔案不見時要重寫一份完整的，不能只有這一行
        match fs::OpenOptions::new().append(true).open(dir.join(FILE)).and_then(|mut f| f.write_all(out)) {
            Ok(()) => self.lines += out.iter().filter(|b| **b == b'\n').count(),
            Err(e) => {
                eprintln!("[history] 寫入 {FILE} 失敗：{e}");
                self.stale = true;
            }
        }
    }

    fn rewrite(&mut self) {
        self.dirty.clear();
        let Some(dir) = self.dir.clone() else { return };
        let mut out = Vec::new();
        put(&mut out, &Line { v: Some(1), since: Some(self.since), ..Line::default() });
        let mut seen = HashSet::new();
        for v in &self.visits {
            let mut line = Line { t: Some(v.at), u: Some((&*v.url).into()), ..Line::default() };
            if seen.insert(&*v.url) {
                let entry = &self.entries[&*v.url];
                line.n = (!entry.title.is_empty()).then(|| entry.title.as_str().into());
                line.c = Some(entry.visits - entry.listed).filter(|c| *c > 0);
            }
            put(&mut out, &line);
        }
        match replace(&dir.join(FILE), &out) {
            Ok(()) => {
                self.stale = false;
                self.lines = self.visits.len() + 1;
                if std::mem::take(&mut self.converted) {
                    let _ = fs::remove_file(dir.join(OLD_FILE));
                }
            }
            Err(e) => {
                eprintln!("[history] 寫入 {FILE} 失敗：{e}");
                self.stale = true;
            }
        }
    }
}

impl Outcome {
    fn reply(reply: Value) -> Self {
        Self { reply, changed: false, gone: Vec::new() }
    }
}

fn put(out: &mut Vec<u8>, line: &Line) {
    if serde_json::to_writer(&mut *out, line).is_ok() {
        out.push(b'\n');
    }
}

fn shorten(title: &str) -> &str {
    title.char_indices().nth(MAX_TITLE).map_or(title, |(i, _)| &title[..i])
}

/// 先寫暫存檔、確實寫進磁碟，再改名取代原檔，避免當機或斷電時把原檔弄壞。
fn replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;
    const A: &str = "https://a.com/";
    const B: &str = "https://b.com/";

    /// 每個測試各自的資料夾，結束時刪掉
    struct Dir(PathBuf);

    impl Dir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("lumen-history-{}-{name}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn open(&self) -> History {
            History::open(&self.0, NOW)
        }

        fn text(&self) -> String {
            fs::read_to_string(self.0.join(FILE)).unwrap()
        }

        fn files(&self) -> Vec<String> {
            let mut names: Vec<_> =
                fs::read_dir(&self.0).unwrap().map(|f| f.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn list(h: &History, query: &str) -> Vec<(u64, String)> {
        h.list(query, None, 1000).0.into_iter().map(|v| (v.at, v.url.to_string())).collect()
    }

    fn at(h: &History) -> Vec<u64> {
        h.list("", None, 100_000).0.iter().map(|v| v.at).collect()
    }

    fn site(url: &str) -> String {
        url.split('/').nth(2).unwrap_or_default().trim_start_matches("www.").to_string()
    }

    #[test]
    fn every_visit_is_listed_but_repeats_and_reloads_are_not() {
        let mut h = History::default();
        h.record_at("lumen://app/newtab", "新分頁", false, NOW);
        h.record_at("file:///etc/passwd", "", false, NOW);
        h.record_at(A, "A", false, NOW);
        h.record_at(B, "B", false, NOW + 60);
        h.record_at(A, "A", false, NOW + 120); // 看完 B 又回到 A
        assert_eq!(list(&h, ""), [(NOW + 60, B.into()), (NOW, A.into())]);
        // 之後再來就是新的一筆，同一頁各有各的時間
        h.record_at(A, "A", false, NOW + 3600);
        assert_eq!(at(&h), [NOW + 3600, NOW + 60, NOW]);
        // 開著的頁面每 15 分鐘自己重新載入，只有隔了夠久才多一筆
        for i in 1..=100 {
            h.record_at(B, "B", true, NOW + 60 + i * 900);
        }
        assert_eq!(list(&h, "b.com").len(), 5);
        // 次數和以前一樣，每次載入都算
        assert_eq!((h.entries[A].visits, h.entries[B].visits), (3, 101));
        assert_eq!(h.top(1)[0].0, B);
        assert_eq!(h.top(10).iter().map(|(u, _)| u.as_str()).collect::<Vec<_>>(), [B, A]);
    }

    #[test]
    fn a_visit_appends_one_line_and_survives_reopening() {
        let dir = Dir::new("append");
        let mut h = dir.open();
        h.record_at(A, "A", false, NOW);
        let before = dir.text();
        h.record_at(B, "B", false, NOW + 1);
        h.set_title(B, "新的 \"B\"\n第二行");
        h.record_at(A, "A", false, NOW + 7200);
        assert!(dir.text().starts_with(&before), "只能往後加，不能重寫");
        assert_eq!(dir.text().lines().count(), 5, "{}", dir.text());
        h.record_at(A, "A", true, NOW + 7201);
        h.save();
        drop(h);

        let h = dir.open();
        assert_eq!(list(&h, ""), [(NOW + 7200, A.into()), (NOW + 1, B.into()), (NOW, A.into())]);
        assert_eq!((h.entries[A].visits, h.entries[A].last), (3, NOW + 7200));
        assert_eq!(h.entries[B].title, "新的 \"B\"\n第二行");
        assert_eq!(dir.files(), [FILE]);
    }

    #[test]
    fn old_file_is_converted_without_losing_anything() {
        let dir = Dir::new("convert");
        let old = json!({ "entries": {
            A: { "title": "A 頁", "visits": 37, "last": NOW - 10 },
            B: { "title": "", "visits": 1, "last": 100 }, // 早就超過期限
        }});
        fs::write(dir.0.join(OLD_FILE), old.to_string()).unwrap();
        let h = dir.open();
        assert_eq!(list(&h, ""), [(NOW - 10, A.into()), (100, B.into())]);
        assert_eq!((h.entries[A].title.as_str(), h.entries[A].visits), ("A 頁", 37));
        assert_eq!(dir.files(), [FILE], "寫好新檔案後才刪掉舊的");
        drop(h);
        let h = dir.open();
        assert_eq!((h.visits.len(), h.entries[A].visits), (2, 37));
        drop(h);

        // 寫好新檔案、還沒刪掉舊的就中斷：再轉換一次不會重複，但會併入新的
        let old = json!({ "entries": {
            A: { "title": "A 頁", "visits": 37, "last": NOW - 10 },
            "https://c.com/": { "title": "C", "visits": 2, "last": NOW - 5 },
        }});
        fs::write(dir.0.join(OLD_FILE), old.to_string()).unwrap();
        let h = dir.open();
        assert_eq!(at(&h), [NOW - 5, NOW - 10, 100]);
        assert_eq!((h.entries[A].visits, h.entries["https://c.com/"].visits), (37, 2));
        drop(h);

        // 轉換後滿 90 天，舊的才過期
        let h = History::open(&dir.0, NOW + MAX_AGE - 20);
        assert_eq!(h.visits.len(), 3);
        drop(h);
        let h = History::open(&dir.0, NOW + MAX_AGE - 6);
        assert_eq!(h.visits.len(), 3);
        drop(h);
        let h = History::open(&dir.0, NOW + MAX_AGE);
        assert_eq!(h.visits.len(), 0);
        assert!(h.entries.is_empty());
    }

    #[test]
    fn damaged_files_keep_what_can_be_read() {
        let dir = Dir::new("damaged");
        fs::write(dir.0.join(OLD_FILE), "{ not json").unwrap();
        let mut h = dir.open();
        h.record_at(A, "A", false, NOW);
        h.record_at(B, "B", false, NOW + 1);
        drop(h);
        assert_eq!(dir.files(), ["history.json.corrupt-1800000000", FILE]);

        // 最後一行寫到一半：前面的都在，之後照樣能往後加
        let text = dir.text();
        fs::write(dir.0.join(FILE), &text[..text.len() - 5]).unwrap();
        let mut h = dir.open();
        assert_eq!(at(&h), [NOW]);
        h.record_at(B, "B", false, NOW + 2);
        drop(h);
        assert_eq!(at(&dir.open()), [NOW + 2, NOW]);
        assert_eq!(dir.files().len(), 2, "寫到一半不算損壞，不用備份");

        // 中間壞掉：備份原檔，其他的照樣留著
        let text = dir.text().replacen("{\"t\"", "{\"t", 1);
        fs::write(dir.0.join(FILE), text).unwrap();
        let mut h = dir.open();
        assert_eq!(at(&h), [NOW + 2]);
        assert_eq!(dir.files().len(), 3);

        // 清除全部時，備份也要消失
        h.clear();
        assert_eq!(dir.files(), [FILE]);
        assert!(!dir.text().contains("a.com") && !dir.text().contains("b.com"));
    }

    #[test]
    fn removing_deletes_from_disk() {
        let dir = Dir::new("remove");
        let mut h = dir.open();
        for (i, url) in [A, B, "https://www.a.com/x", A, "http://c.com/"].into_iter().enumerate() {
            h.record_at(url, "標題", false, NOW + i as u64 * 3600);
        }
        let ids: Vec<u64> = h.visits.iter().map(|v| v.id).collect();

        // 只移除那一次，同一頁的其他次還在
        let out = h.handle("remove", &json!({ "ids": [ids[3], 999, "x"] }), site);
        assert_eq!(out.reply, json!({ "removed": 1, "saved": true }));
        assert!(out.changed && out.gone.is_empty());
        assert_eq!((h.entries[A].visits, h.entries[A].last), (1, NOW));
        assert_eq!(at(&dir.open()), [NOW + 4 * 3600, NOW + 2 * 3600, NOW + 3600, NOW]);

        // 整個網站（www. 算同一個）
        assert_eq!(h.handle("site", &json!({ "id": ids[2] }), site).reply, json!({ "site": "a.com", "count": 2 }));
        let mut out = h.handle("removeSite", &json!({ "id": ids[2] }), site);
        out.gone.sort();
        assert_eq!(out.gone, [A, "https://www.a.com/x"]);
        assert!(!dir.text().contains("a.com"));
        assert!(!h.handle("removeSite", &json!({ "id": ids[2] }), site).changed, "編號已經不在了");

        // 依時間；給錯的值不能變成全部清除
        for bad in [json!("1"), json!(-1), json!(1.5), Value::Null] {
            assert!(!h.handle("clear", &json!({ "since": bad }), site).changed);
        }
        let out = h.handle("clear", &json!({ "since": NOW + 4 * 3600 }), site);
        assert_eq!((out.reply["removed"].as_u64(), out.gone), (Some(1), vec!["http://c.com/".to_string()]));
        assert_eq!(h.clear_since(Some(NOW + 3601)), 0);
        assert_eq!(at(&h), [NOW + 3600]);
        assert!(h.remove(B) && !h.remove(B));
        h.record_at(A, "A", false, NOW);
        assert_eq!(h.clear_since(None), 1);
        assert!(h.entries.is_empty() && dir.open().entries.is_empty());
        assert!(h.handle("nope", &json!({}), site).reply.is_null());
    }

    #[test]
    fn list_filters_and_pages() {
        let mut h = History::default();
        h.record_at("https://a.com/rust", "Rust 教學", false, NOW);
        h.record_at("https://c.com/rust-book", "The Book", false, NOW + 1000);
        h.record_at(B, "Python Guide", false, NOW + 1000); // 同一秒
        h.record_at("https://a.com/rust", "", false, NOW + 2000);
        assert_eq!(list(&h, "RUST").len(), 3);
        assert_eq!(list(&h, "rust 教學").iter().map(|v| v.0).collect::<Vec<_>>(), [NOW + 2000, NOW]);
        assert!(list(&h, "沒有這個").is_empty());

        // 一批一批拿，不重複也不遺漏，中途刪掉幾筆也一樣
        let mut seen = Vec::new();
        let mut before = Value::Null;
        loop {
            let page = h.handle("list", &json!({ "query": "", "limit": 1, "before": before }), site).reply;
            let item = &page["items"][0];
            seen.push(item["url"].as_str().unwrap().to_string());
            before = json!({ "at": item["at"], "id": item["id"] });
            if seen.len() == 2 {
                h.handle("remove", &json!({ "ids": [item["id"]] }), site);
            }
            if !page["more"].as_bool().unwrap() {
                break;
            }
        }
        assert_eq!(seen, ["https://a.com/rust", B, "https://c.com/rust-book", "https://a.com/rust"]);
    }

    #[test]
    fn titles_from_noisy_pages_do_not_grow_the_file() {
        let dir = Dir::new("noisy");
        let mut h = dir.open();
        h.record_at(A, "", false, NOW);
        let size = dir.text().len();
        for i in 0..1000 {
            h.set_title(A, &format!("({i}) 收件匣"));
            h.record_at(A, "", true, NOW + i);
        }
        assert_eq!(dir.text().len(), size);
        h.save();
        assert_eq!(dir.text().lines().count(), 3);
        h.set_title(A, &"長".repeat(5000));
        assert_eq!(h.entries[A].title.chars().count(), MAX_TITLE);
        h.record_at(&format!("https://a.com/?{}", "x".repeat(MAX_URL)), "", false, NOW + 1);
        assert_eq!(h.entries.len(), 1);
        // 一直更新標題，檔案也不會無限長大
        for i in 0..10_000 {
            h.set_title(A, &i.to_string());
            h.save();
        }
        assert!(dir.text().lines().count() < 3_000);
        assert_eq!(dir.open().entries[A].title, "9999");
    }

    #[test]
    fn limits_keep_the_newest_and_the_counts() {
        let dir = Dir::new("limits");
        let mut lines = String::from("{\"v\":1,\"since\":0}\n");
        // A 有一筆太舊的、一筆還在期限內的
        lines += &format!("{{\"t\":{},\"u\":\"{A}\",\"n\":\"A\"}}\n{{\"t\":{},\"u\":\"{A}\"}}\n", NOW - MAX_AGE - 1, NOW - MAX_AGE + 1);
        for i in 0..MAX_VISITS - 1 {
            lines += &format!("{{\"t\":{},\"u\":\"https://x.com/{}\"}}\n", NOW - 60_000 + i as u64, i % 20_000);
        }
        fs::write(dir.0.join(FILE), lines).unwrap();
        let start = std::time::Instant::now();
        let mut h = dir.open();
        assert_eq!(h.visits.len(), MAX_VISITS);
        assert_eq!((h.entries[A].visits, h.entries[A].listed), (2, 1), "過期的不列出，但次數留著");
        eprintln!("載入 {} 筆並重寫：{:?}", h.visits.len(), start.elapsed());

        let start = std::time::Instant::now();
        for i in 0..=SLACK {
            h.record_at(&format!("https://new.com/{i}"), "新", false, NOW);
        }
        eprintln!("新增 {SLACK} 筆：{:?}", start.elapsed());
        assert_eq!(h.visits.len(), MAX_VISITS);
        assert!(!h.entries.contains_key(A));
        assert!(h.entries.contains_key("https://new.com/0"));
        assert_eq!(h.visits.len(), dir.open().visits.len());
        let start = std::time::Instant::now();
        h.top(40);
        h.list("x.com 19", None, 200);
        eprintln!("常用網站與搜尋：{:?}", start.elapsed());
    }

    #[test]
    fn unwritable_disk_is_reported() {
        let dir = Dir::new("unwritable");
        let mut h = dir.open();
        h.record_at(A, "A", false, NOW);
        // 用同名的資料夾擋住暫存檔，重寫就會失敗
        fs::create_dir(dir.0.join("history.tmp")).unwrap();
        let out = h.handle("clear", &json!({ "all": true }), site);
        assert_eq!(out.reply, json!({ "removed": 1, "saved": false }));
        fs::remove_dir(dir.0.join("history.tmp")).unwrap();
        h.save();
        assert!(!dir.text().contains("a.com"), "下次存檔時補寫");
    }
}
