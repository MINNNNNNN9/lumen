//! 廣告阻擋：用 `adblock-rust` 把 EasyList／EasyPrivacy（和使用者另外勾選的清單）
//! 轉成 WebKit 的內容封鎖規則（WKContentRuleList）。規則由 WebKit 在網路層直接比對，
//! 不需要在每個請求上跑 Rust 或 JavaScript。清單有哪些、怎麼拆成幾份在 `filters`。
//!
//! 流程：
//! 1. 啟動時先從 WebKit 的規則庫查已編譯好的規則（快，不用重新轉換）。
//! 2. 另外開一個程序（`lumen --update-filters`）檢查清單是否超過 4 天、勾選的清單有沒有變；
//!    需要時才下載、轉換、交給 WebKit 編譯，結果放進 WebKit 的規則庫和 manifest。
//! 3. 那個程序結束後，從規則庫載入新的規則，套用到所有分頁。
//!
//! 更新放在另一個程序，是因為轉換和編譯十幾萬條規則尖峰要五百多 MB，做完 WebKit 和
//! 配置器還會留著一百多 MB 不還；程序結束就全部還給系統，瀏覽器本身不受影響。
//!
//! 每次編譯都用新的識別碼，全部編好、寫進 manifest 之後才刪掉舊的：中途結束或編譯失敗時，
//! 舊的那一批仍然完整可用。

use crate::filters::{self, Source};
use crate::store::data_dir;
use block2::RcBlock;
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_foundation::{NSArray, NSDate, NSError, NSRunLoop, NSString};
use objc2_web_kit::{WKContentRuleList, WKContentRuleListStore, WKUserContentController};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 3600);
/// 下載失敗的清單，這麼久之後再試一次
const RETRY_AFTER: Duration = Duration::from_secs(6 * 3600);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// WebKit 的規則庫不跟著測試用的家目錄走，所以測試用另一個名稱，才不會刪到真的規則
const ID_PREFIX: &str = if cfg!(feature = "selftest") { "lumen-selftest-" } else { "lumen-shields-" };

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Mode {
    /// 定期檢查、勾選的清單改了：只下載過期或還沒有的
    Check,
    /// WebKit 規則庫裡的不見了：用手上的清單重新編譯
    Rebuild,
    /// 使用者按「立即更新」：全部重新下載
    Force,
}

/// 上次編譯的結果。
#[derive(Serialize, Deserialize, Default, Clone)]
struct Manifest {
    /// WebKit 規則庫裡有幾份
    lists: usize,
    rules: usize,
    /// 0.7.0 以前用這個判斷過期；現在看清單檔案的時間，仍然寫入，舊版才讀得懂
    updated: u64,
    /// 每一份在規則庫裡的識別碼。0.7.0 以前沒有這欄，固定是 `lumen-shields-0`、`-1`…
    #[serde(default)]
    ids: Vec<String>,
    #[serde(default)]
    sources: Vec<SourceState>,
}

#[derive(Serialize, Deserialize, Default, Clone)]
struct SourceState {
    id: String,
    rules: usize,
    /// 上次下載或編譯的問題；沒問題時是空字串
    #[serde(default)]
    error: String,
    /// 上次下載失敗的時間；沒失敗過是 0
    #[serde(default)]
    failed: u64,
}

impl Manifest {
    fn ids(&self) -> Vec<String> {
        if self.ids.is_empty() {
            (0..self.lists).map(|i| format!("{ID_PREFIX}{i}")).collect()
        } else {
            self.ids.clone()
        }
    }

    fn source(&self, id: &str) -> Option<&SourceState> {
        self.sources.iter().find(|s| s.id == id)
    }

    /// 上次編譯用的是不是就是這些清單。舊格式沒有記，一定只有預設的兩份。
    fn covers(&self, wanted: &[&Source]) -> bool {
        if self.sources.is_empty() {
            return wanted.iter().all(|s| s.base);
        }
        self.sources.len() == wanted.len() && wanted.iter().all(|s| self.source(s.id).is_some())
    }
}

fn manifest_path() -> PathBuf {
    data_dir().join("filters").join("manifest.json")
}

fn list_path(id: &str) -> PathBuf {
    data_dir().join("filters").join(format!("{id}.txt"))
}

fn read_manifest() -> Manifest {
    fs::read(manifest_path())
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn write_manifest(manifest: &Manifest) {
    if let Ok(bytes) = serde_json::to_vec(manifest) {
        let _ = fs::write(manifest_path(), bytes);
    }
}

fn unix(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn now_secs() -> u64 {
    unix(SystemTime::now())
}

/// 清單是什麼時候下載的；還沒有就是 0。檔案只在下載成功時寫入，所以看檔案時間就知道。
fn fetched(id: &str) -> u64 {
    fs::metadata(list_path(id)).and_then(|m| m.modified()).map(unix).unwrap_or(0)
}

/// 該不該重新下載。`now < fetched` 是系統時間往回調過，不處理的話會很久都不更新。
fn is_stale(fetched: u64, failed: u64, now: u64) -> bool {
    let expired = now < fetched || now - fetched >= MAX_AGE.as_secs();
    expired && now.saturating_sub(failed) >= RETRY_AFTER.as_secs()
}

const UPDATE_ARG: &str = "--update-filters";
/// 更新用的程序結束時的代碼：有新的規則、不需要更新。其他的都是失敗，原因在標準輸出
const EXIT_UPDATED: i32 = 0;
const EXIT_UNCHANGED: i32 = 3;
/// WebKit 編譯最多等這麼久
const COMPILE_TIMEOUT: Duration = Duration::from_secs(180);

impl Mode {
    const ALL: [(Mode, &str); 3] = [(Mode::Check, "check"), (Mode::Rebuild, "rebuild"), (Mode::Force, "force")];

    fn name(self) -> &'static str {
        Self::ALL.iter().find(|(m, _)| *m == self).map_or("check", |(_, n)| n)
    }
}

/// 開另一個程序更新規則，等它做完。在背景執行緒呼叫。回傳有沒有新的規則。
pub fn update(mode: Mode, extras: &[String]) -> Result<bool, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command.arg(UPDATE_ARG).arg(mode.name()).args(extras).stderr(std::process::Stdio::inherit());
    #[cfg(feature = "selftest")]
    if let Some(server) = TEST_SERVER.lock().unwrap().as_ref() {
        command.env(TEST_SERVER_ENV, server);
    }
    let output = command.output().map_err(|e| format!("無法更新過濾規則：{e}"))?;
    match output.status.code() {
        Some(EXIT_UPDATED) => Ok(true),
        Some(EXIT_UNCHANGED) => Ok(false),
        _ => {
            let why = String::from_utf8_lossy(&output.stdout).trim().to_string();
            Err(if why.is_empty() { "過濾規則更新到一半中斷了".into() } else { why })
        }
    }
}

/// `lumen --update-filters`：在這個程序裡更新規則。不是這個指令時回傳 None，否則回傳結束代碼。
pub fn run_update(args: &[String]) -> Option<i32> {
    let (first, rest) = args.get(1..)?.split_first()?;
    if first != UPDATE_ARG {
        return None;
    }
    let (name, extras) = rest.split_first()?;
    let mode = Mode::ALL.iter().find(|(_, n)| n == name).map(|(m, _)| *m)?;
    #[cfg(feature = "selftest")]
    {
        *TEST_SERVER.lock().unwrap() = std::env::var(TEST_SERVER_ENV).ok();
    }
    let result = refresh(mode, extras).and_then(|converted| match converted {
        None => Ok(EXIT_UNCHANGED),
        Some(converted) => compile_and_wait(converted).map(|()| EXIT_UPDATED),
    });
    Some(result.unwrap_or_else(|e| {
        println!("{e}");
        1
    }))
}

fn compile_and_wait(converted: Converted) -> Result<(), String> {
    let mtm = MainThreadMarker::new().ok_or("要在主執行緒編譯")?;
    let result: Rc<RefCell<Option<Result<(), String>>>> = Rc::default();
    let slot = result.clone();
    compile(mtm, converted, move |r| *slot.borrow_mut() = Some(r));
    let deadline = SystemTime::now() + COMPILE_TIMEOUT;
    // 刪除舊規則也要等 WebKit 做完，太早結束會留在磁碟上
    while result.borrow().is_none() || REMOVING.with(|r| r.get()) > 0 {
        if SystemTime::now() > deadline {
            break;
        }
        NSRunLoop::currentRunLoop().runUntilDate(&NSDate::dateWithTimeIntervalSinceNow(0.05));
    }
    result.take().unwrap_or_else(|| Err("WebKit 編譯過濾規則太久沒有回應".into()))
}

#[cfg(feature = "selftest")]
const TEST_SERVER_ENV: &str = "LUMEN_TEST_FILTERS";

/// 測試時改從本機伺服器下載清單，不連外部網路。
#[cfg(feature = "selftest")]
pub static TEST_SERVER: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

#[cfg(feature = "selftest")]
fn list_url(source: &Source) -> Option<String> {
    let file = source.url.rsplit('/').next().unwrap_or_default();
    TEST_SERVER.lock().unwrap().as_ref().map(|base| format!("{base}/{file}"))
}

#[cfg(not(feature = "selftest"))]
fn list_url(source: &Source) -> Option<String> {
    Some(source.url.to_string())
}

fn download(source: &Source) -> Result<String, String> {
    let url = list_url(source).ok_or("測試不連外部網路")?;
    let text = ureq::get(&url)
        .config()
        // 清單決定要擋什麼，不能讓中途的人改；轉址到 http 也不行
        .https_only(!cfg!(feature = "selftest"))
        .timeout_global(Some(DOWNLOAD_TIMEOUT))
        .build()
        .call()
        .map_err(|e| e.to_string())?
        .body_mut()
        .with_config()
        .limit(64 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| e.to_string())?;
    if filters::looks_like_list(&text) { Ok(text) } else { Err("下載到的不是過濾清單".into()) }
}

/// 轉換好、等著交給 WebKit 編譯的規則。
struct Converted {
    parts: Vec<filters::Part>,
    sources: Vec<SourceState>,
}

/// `extras` 是使用者另外勾選的清單。不需要重新編譯時回傳 `Ok(None)`。
/// 個別清單下載失敗時改用上次的，連上次的都沒有就先不用那一份，原因記在 manifest 裡。
fn refresh(mode: Mode, extras: &[String]) -> Result<Option<Converted>, String> {
    let mut manifest = read_manifest();
    let wanted = filters::wanted(extras);
    let now = now_secs();
    let mut changed = mode != Mode::Check || manifest.lists == 0 || !manifest.covers(&wanted);

    fs::create_dir_all(data_dir().join("filters")).map_err(|e| e.to_string())?;
    let mut sources = Vec::new();
    for source in &wanted {
        let before = manifest.source(source.id).cloned().unwrap_or_default();
        let mut state = SourceState { id: source.id.to_string(), ..before };
        let path = list_path(source.id);
        // 失敗後不久又剛好要重新編譯時，沒有舊檔的還是再試一次
        let missing = changed && !path.exists();
        if mode == Mode::Force || missing || is_stale(fetched(source.id), state.failed, now) {
            match download(source) {
                Ok(text) => {
                    fs::write(&path, text).map_err(|e| format!("無法儲存過濾清單：{e}"))?;
                    (state.error, state.failed) = (String::new(), 0);
                    changed = true;
                }
                Err(e) => {
                    eprintln!("[shields] 下載 {} 失敗：{e}", source.name);
                    (state.error, state.failed) = (format!("下載失敗：{e}"), now);
                }
            }
        }
        sources.push(state);
    }
    if !changed {
        // 沒有新的內容，不用重新編譯；有新的下載失敗才要記下來
        if sources.iter().any(|s| s.failed != manifest.source(&s.id).map_or(0, |old| old.failed)) {
            manifest.sources = sources;
            write_manifest(&manifest);
        }
        return Ok(None);
    }
    let texts: Vec<_> =
        wanted.into_iter().filter_map(|s| Some((s, fs::read_to_string(list_path(s.id)).ok()?))).collect();
    if !texts.iter().any(|(s, _)| s.base) {
        let why = sources.first().map(|s| s.error.as_str()).unwrap_or_default();
        return Err(format!("還沒有任何過濾清單可用。{why}"));
    }
    let built = filters::build(texts, filters::MAX_RULES)?;
    for state in &mut sources {
        // 上次編譯的錯誤不算數了，這次會重新編譯
        if state.failed == 0 {
            state.error.clear();
        }
        state.rules = built.counts.iter().find(|(id, _)| *id == state.id).map_or(0, |(_, n)| *n);
    }
    Ok(Some(Converted { parts: built.parts, sources }))
}

thread_local! {
    static COMPILED: RefCell<Vec<Retained<WKContentRuleList>>> = const { RefCell::new(Vec::new()) };
    /// 更新前的那一批，分頁上可能還掛著，要用它們才拿得下來
    static PREVIOUS: RefCell<Vec<Retained<WKContentRuleList>>> = const { RefCell::new(Vec::new()) };
    static RULES: Cell<usize> = const { Cell::new(0) };
    /// 第幾次從規則庫載入
    static LOADS: Cell<usize> = const { Cell::new(0) };
    /// 正在更新；同時只跑一次，免得兩邊互相蓋掉
    static BUSY: Cell<bool> = const { Cell::new(false) };
    /// 更新途中又有人要求更新，做完再跑一次
    static AGAIN: Cell<Option<Mode>> = const { Cell::new(None) };
    /// 還有幾件刪除舊規則的工作沒做完
    static REMOVING: Cell<usize> = const { Cell::new(0) };
    static LAST_ERROR: RefCell<String> = const { RefCell::new(String::new()) };
}

/// 開始更新前呼叫；回傳 false 表示已經在更新，做完會自動再跑一次。
pub fn begin(mode: Mode) -> bool {
    #[cfg(feature = "selftest")]
    if TEST_SERVER.lock().unwrap().is_none() {
        return false; // 測試不連外部網路
    }
    if BUSY.with(|b| b.replace(true)) {
        AGAIN.with(|a| {
            // 「全部重新下載」包含其他兩種要做的事，不能被蓋掉
            if a.get() != Some(Mode::Force) {
                a.set(Some(mode));
            }
        });
        return false;
    }
    true
}

/// 更新結束（成功、失敗、不需要更新）時呼叫。回傳接著要再跑的更新。
pub fn finish(error: &str) -> Option<Mode> {
    BUSY.with(|b| b.set(false));
    LAST_ERROR.with(|e| *e.borrow_mut() = error.to_string());
    AGAIN.with(|a| a.take())
}

/// 給設定頁的狀態。
pub fn status(extras: &[String]) -> serde_json::Value {
    let manifest = read_manifest();
    let wanted = filters::wanted(extras);
    let lists: Vec<_> = filters::SOURCES
        .iter()
        .map(|s| {
            let on = wanted.iter().any(|w| w.id == s.id);
            let state = manifest.source(s.id).cloned().unwrap_or_default();
            serde_json::json!({
                "id": s.id,
                "name": s.name,
                "about": s.about,
                "base": s.base,
                "on": on,
                "rules": state.rules,
                "error": if on { state.error } else { String::new() },
            })
        })
        .collect();
    // 有好幾份時以最舊的為準，不讓人以為全部都是新的
    let updated = wanted.iter().map(|s| fetched(s.id)).filter(|t| *t > 0).min().unwrap_or(0);
    serde_json::json!({
        "lists": lists,
        "rules": rule_count(),
        "updated": updated,
        "updating": BUSY.with(|b| b.get()),
        "error": LAST_ERROR.with(|e| e.borrow().clone()),
    })
}

fn store(mtm: MainThreadMarker) -> Option<Retained<WKContentRuleListStore>> {
    unsafe { WKContentRuleListStore::defaultStore(mtm) }
}

/// 啟動時、更新完之後，載入規則庫裡編譯好的規則。全部找到就呼叫 `on_done`；只要有一份找不到
/// （例如使用者清除了網站資料），就呼叫 `on_missing` 讓外面重新編譯，
/// 不套用不完整的規則（0.7.0 以前的規則，例外只在其中一份，缺了可能誤擋）。
pub fn load_cached(mtm: MainThreadMarker, on_done: impl Fn() + 'static, on_missing: impl Fn() + 'static) {
    let manifest = read_manifest();
    let Some(store) = store(mtm) else { return };
    let ids = manifest.ids();
    if ids.is_empty() {
        return;
    }
    let batch = LOADS.with(|l| l.replace(l.get() + 1)) + 1;
    let total = ids.len();
    let pending = Rc::new(Cell::new(total));
    let found: Rc<RefCell<Vec<Retained<WKContentRuleList>>>> = Rc::default();
    let on_done = Rc::new(on_done);
    let on_missing = Rc::new(on_missing);
    let rules = manifest.rules;
    for id in ids {
        let (pending, found, on_done, on_missing) =
            (pending.clone(), found.clone(), on_done.clone(), on_missing.clone());
        let block = RcBlock::new(move |list: *mut WKContentRuleList, _err: *mut NSError| {
            if let Some(list) = unsafe { Retained::retain(list) } {
                found.borrow_mut().push(list);
            }
            pending.set(pending.get() - 1);
            if pending.get() == 0 {
                if found.borrow().len() == total {
                    // 查詢期間可能又開始載入更新的，不要用舊的蓋掉新的
                    if LOADS.with(|l| l.get()) == batch {
                        let old = COMPILED.with(|c| c.replace(found.take()));
                        PREVIOUS.with(|p| *p.borrow_mut() = old);
                        RULES.with(|r| r.set(rules));
                    }
                    on_done();
                } else {
                    eprintln!("[shields] 規則庫缺少已編譯的清單，重新建立");
                    on_missing();
                }
            }
        });
        let id = NSString::from_str(&id);
        unsafe { store.lookUpContentRuleListForIdentifier_completionHandler(Some(&id), Some(&block)) };
    }
}

/// 把背景轉換好的規則交給 WebKit 編譯，全部有結果後呼叫 `on_done`。
/// 額外的清單編不起來時先不用那一份；預設清單編不起來時整批放棄，繼續用原本的。
fn compile(mtm: MainThreadMarker, converted: Converted, on_done: impl Fn(Result<(), String>) + 'static) {
    let Some(store) = store(mtm) else { return on_done(Err("WebKit 沒有提供規則庫".into())) };
    let batch = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    let Converted { parts, sources } = converted;
    let total = parts.len();
    let on_done = Rc::new(on_done);
    let pending = Rc::new(Cell::new(total));
    let results: Rc<RefCell<Vec<PartResult>>> = Rc::default();
    let sources = Rc::new(RefCell::new(sources));
    for (i, part) in parts.into_iter().enumerate() {
        let id = format!("{ID_PREFIX}{batch}-{i}");
        let (pending, results, sources, on_done) =
            (pending.clone(), results.clone(), sources.clone(), on_done.clone());
        let (part_id, part_sources) = (id.clone(), part.sources);
        let block = RcBlock::new(move |list: *mut WKContentRuleList, err: *mut NSError| {
            let list = unsafe { Retained::retain(list) }.ok_or_else(|| {
                unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default()
            });
            results.borrow_mut().push(PartResult { id: part_id.clone(), sources: part_sources.clone(), list });
            pending.set(pending.get() - 1);
            if pending.get() == 0 {
                on_done(adopt(results.take(), sources.take()));
            }
        });
        let json = NSString::from_str(&part.json);
        unsafe {
            store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                Some(&NSString::from_str(&id)),
                Some(&json),
                Some(&block),
            )
        };
    }
}

struct PartResult {
    id: String,
    sources: Vec<&'static str>,
    list: Result<Retained<WKContentRuleList>, String>,
}

/// 全部編譯完：把新的一批寫進 manifest，再刪掉規則庫裡不用的。
fn adopt(results: Vec<PartResult>, mut sources: Vec<SourceState>) -> Result<(), String> {
    // 同一份清單拆成好幾份時，只要有一份失敗就整份清單不用，免得只擋一半卻看不出來
    let mut failed: Vec<&str> = Vec::new();
    for r in &results {
        if let Err(e) = &r.list {
            eprintln!("[shields] {:?} 編譯失敗：{e}", r.sources);
            failed.extend(&r.sources);
            for s in sources.iter_mut().filter(|s| r.sources.contains(&s.id.as_str())) {
                s.error = format!("WebKit 無法使用這份清單：{e}");
                s.rules = 0;
            }
        }
    }
    let base_failed = failed.iter().any(|id| filters::optional(id).is_none());
    let ids: Vec<String> = results
        .into_iter()
        .filter(|r| !base_failed && !r.sources.iter().any(|s| failed.contains(s)))
        .filter(|r| r.list.is_ok())
        .map(|r| r.id)
        .collect();
    if ids.is_empty() {
        remove_unused(&read_manifest().ids());
        return Err("WebKit 無法編譯過濾規則，繼續使用原本的".into());
    }
    let rules = sources.iter().map(|s| s.rules).sum();
    eprintln!("[shields] 已編譯 {rules} 條規則（{} 份清單）", ids.len());
    write_manifest(&Manifest { lists: ids.len(), rules, updated: now_secs(), ids: ids.clone(), sources });
    remove_unused(&ids);
    Ok(())
}

/// 刪掉規則庫裡我們建立、但已經不用的規則。
fn remove_unused(keep: &[String]) {
    let Some(store) = MainThreadMarker::new().and_then(store) else { return };
    let keep = keep.to_vec();
    let owner = store.clone();
    let removing = |change: isize| REMOVING.with(|r| r.set(r.get().saturating_add_signed(change)));
    removing(1);
    let block = RcBlock::new(move |ids: *mut NSArray<NSString>| {
        removing(-1);
        let Some(ids) = (unsafe { ids.as_ref() }) else { return };
        for id in ids.to_vec() {
            let name = id.to_string();
            if name.starts_with(ID_PREFIX) && !keep.contains(&name) {
                removing(1);
                let ignore = RcBlock::new(move |_: *mut NSError| removing(-1));
                unsafe { owner.removeContentRuleListForIdentifier_completionHandler(Some(&id), Some(&ignore)) };
            }
        }
    });
    unsafe { store.getAvailableContentRuleListIdentifiers(Some(&block)) };
}

/// 套用到一個分頁。會先清掉舊規則，所以重複呼叫是安全的。
pub fn attach(manager: &WKUserContentController) {
    detach(manager);
    COMPILED.with(|c| {
        for list in c.borrow().iter() {
            unsafe { manager.addContentRuleList(list) };
        }
    });
}

/// 只拿掉我們自己的：擴充功能的規則也掛在同一個地方，全部清掉的話它們就失效了。
pub fn detach(manager: &WKUserContentController) {
    for lists in [&COMPILED, &PREVIOUS] {
        lists.with(|l| l.borrow().iter().for_each(|list| unsafe { manager.removeContentRuleList(list) }));
    }
}

pub fn is_ready() -> bool {
    COMPILED.with(|c| !c.borrow().is_empty())
}

pub fn rule_count() -> usize {
    RULES.with(|r| r.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_manifest_still_works() {
        let m: Manifest = serde_json::from_str(r#"{ "lists": 2, "rules": 9, "updated": 5 }"#).unwrap();
        assert_eq!(m.ids(), ["lumen-shields-0", "lumen-shields-1"]);
        assert!(m.covers(&filters::wanted(&[])));
        assert!(!m.covers(&filters::wanted(&["cjx-annoyance".into()])));
    }

    #[test]
    fn manifest_notices_changed_choices() {
        let sources = ["easylist", "easyprivacy", "cjx-annoyance"]
            .map(|id| SourceState { id: id.into(), ..Default::default() })
            .to_vec();
        let m = Manifest { lists: 1, ids: vec!["lumen-shields-7-0".into()], sources, ..Default::default() };
        assert_eq!(m.ids(), ["lumen-shields-7-0"]);
        assert!(m.covers(&filters::wanted(&["cjx-annoyance".into()])));
        assert!(!m.covers(&filters::wanted(&[])), "取消勾選也要重新編譯");
        assert!(!m.covers(&filters::wanted(&["easylistchina".into()])));
    }

    #[test]
    fn when_to_download_again() {
        let (age, retry, now) = (MAX_AGE.as_secs(), RETRY_AFTER.as_secs(), 10_000_000);
        assert!(!is_stale(now - 10, 0, now));
        assert!(is_stale(now - age, 0, now));
        assert!(is_stale(0, 0, now), "還沒下載過");
        // 剛失敗過的先等一等
        assert!(!is_stale(now - age, now - 10, now));
        assert!(is_stale(now - age, now - retry, now));
        assert!(is_stale(now + 100, 0, now), "檔案時間在未來");
    }
}
