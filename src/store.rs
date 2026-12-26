//! 持久化資料：書籤、下載紀錄、設定與工作階段。全部存成 JSON，放在
//! `~/Library/Application Support/Lumen/`。歷程記錄的格式不同，在 `history.rs`。

use crate::frame::Frame;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

pub fn data_dir() -> PathBuf {
    let dir = dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("Lumen");
    let _ = fs::create_dir_all(&dir);
    dir
}

/// 讀不到檔案就用預設值。檔案在但解析失敗時，先把原檔改名備份再用預設值，
/// 否則之後存檔會用空資料把它蓋掉（書籤就永久遺失了）。
pub(crate) fn load<T: DeserializeOwned + Default>(name: &str) -> T {
    let path = data_dir().join(name);
    let Ok(bytes) = fs::read(&path) else { return T::default() };
    match serde_json::from_slice(&bytes) {
        Ok(value) => value,
        Err(e) => {
            let backup = path.with_extension(format!("json.corrupt-{}", now_secs()));
            eprintln!("[store] {name} 無法解析（{e}），已備份成 {}", backup.display());
            let _ = fs::rename(&path, backup);
            T::default()
        }
    }
}

/// 每存一次檔就加一。所有視窗共用的狀態（書籤、設定、下載）改了一定會存檔，
/// 主迴圈用它判斷要不要更新每個視窗，改狀態的人不用自己通知。
static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(Ordering::Relaxed)
}

/// 共用的狀態改了，但不能寫進磁碟（私密視窗的），一樣要更新每個視窗。
pub fn touch() {
    REVISION.fetch_add(1, Ordering::Relaxed);
}

/// 先寫暫存檔、確實寫進磁碟，再改名取代原檔，避免當機或斷電時把原檔弄壞。
pub(crate) fn save<T: Serialize>(name: &str, value: &T) {
    use std::io::Write;
    REVISION.fetch_add(1, Ordering::Relaxed);
    let Ok(bytes) = serde_json::to_vec_pretty(value) else { return };
    let path = data_dir().join(name);
    let tmp = path.with_extension("tmp");
    let written = fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(&bytes)?;
        f.sync_all()
    });
    match written {
        Ok(()) => {
            let _ = fs::rename(tmp, path);
        }
        Err(e) => eprintln!("[store] 寫入 {name} 失敗：{e}"),
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------- 書籤 ----------

#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Bookmark {
    Url { title: String, url: String },
    Folder { title: String, children: Vec<Bookmark> },
}

#[derive(Serialize, Deserialize, Default, Clone, PartialEq, Debug)]
pub struct Bookmarks {
    /// 書籤列
    pub bar: Vec<Bookmark>,
    /// 其他書籤
    pub other: Vec<Bookmark>,
}

fn contains_url(items: &[Bookmark], target: &str) -> bool {
    items.iter().any(|b| match b {
        Bookmark::Url { url, .. } => url == target,
        Bookmark::Folder { children, .. } => contains_url(children, target),
    })
}

/// 拿掉 `known` 裡已經有的網址，順便移除因此變空的資料夾。
pub fn without_known(items: Vec<Bookmark>, known: &dyn Fn(&str) -> bool) -> Vec<Bookmark> {
    items
        .into_iter()
        .filter_map(|b| match b {
            Bookmark::Url { ref url, .. } if known(url) => None,
            Bookmark::Url { .. } => Some(b),
            Bookmark::Folder { title, children } => {
                let children = without_known(children, known);
                (!children.is_empty()).then_some(Bookmark::Folder { title, children })
            }
        })
        .collect()
}

pub fn count_urls(items: &[Bookmark]) -> usize {
    items
        .iter()
        .map(|b| match b {
            Bookmark::Url { .. } => 1,
            Bookmark::Folder { children, .. } => count_urls(children),
        })
        .sum()
}

impl Bookmarks {
    pub fn load() -> Self {
        load("bookmarks.json")
    }

    pub fn save(&self) {
        save("bookmarks.json", self)
    }

    pub fn contains(&self, url: &str) -> bool {
        contains_url(&self.bar, url) || contains_url(&self.other, url)
    }
}

// ---------- 下載紀錄 ----------

/// 最多留幾筆，超過時從最舊的開始丟
const MAX_DOWNLOADS: usize = 200;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug)]
#[serde(rename_all = "lowercase")]
pub enum DownloadState {
    Active,
    Paused,
    Done,
    Failed,
    Canceled,
}

impl DownloadState {
    /// 還沒有結果的（進行中、暫停中）。要先取消才能移除，否則會留下沒人管的半成品。
    pub fn is_open(self) -> bool {
        matches!(self, Self::Active | Self::Paused)
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Download {
    pub id: u64,
    /// 來源，見 [`download_source`]
    pub source: String,
    pub path: PathBuf,
    pub state: DownloadState,
    /// 開始時間（Unix 秒）
    pub started: u64,
    /// 完成後的檔案大小
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub error: String,
    /// 在私密視窗下載的：只留在記憶體，最後一個私密視窗關掉就移除
    #[serde(skip)]
    pub private: bool,
}

/// 下載清單。只是紀錄，移除紀錄不會刪除檔案。
#[derive(Serialize, Deserialize, Default)]
pub struct Downloads {
    /// 新的在後面
    pub items: Vec<Download>,
}

/// 紀錄裡只留有意義的來源：`data:` 網址就是檔案內容本身，可能很大，不存；
/// `blob:` 網址離開頁面就失效，只留它的網站。
fn download_source(url: &str) -> String {
    if url.starts_with("http://") || url.starts_with("https://") {
        return url.to_string();
    }
    let Some(inner) = url.strip_prefix("blob:").filter(|u| u.starts_with("http")) else {
        return String::new();
    };
    inner.rsplit_once('/').map(|(site, _)| site.to_string()).unwrap_or_default()
}

impl Downloads {
    pub fn load() -> Self {
        let mut all: Self = load("downloads.json");
        all.mark_interrupted();
        all
    }

    /// 下載撐不過程式結束（續傳資料只在記憶體裡），所以剛載入時還沒有結果的，
    /// 都是上次結束或閃退時斷掉的。
    fn mark_interrupted(&mut self) {
        for d in self.items.iter_mut().filter(|d| d.state.is_open()) {
            d.state = DownloadState::Failed;
            d.error = "Lumen 結束時中斷".into();
        }
    }

    pub fn save(&self) {
        save("downloads.json", &self.saved())
    }

    /// 要寫進磁碟的部分。
    fn saved(&self) -> Self {
        Self { items: self.items.iter().filter(|d| !d.private).cloned().collect() }
    }

    pub fn next_id(&self) -> u64 {
        self.items.iter().map(|d| d.id).max().unwrap_or(0) + 1
    }

    pub fn get(&self, id: u64) -> Option<&Download> {
        self.items.iter().find(|d| d.id == id)
    }

    pub fn start(&mut self, id: u64, url: &str, path: PathBuf, private: bool) {
        self.items.push(Download {
            id,
            source: download_source(url),
            path,
            state: DownloadState::Active,
            started: now_secs(),
            size: 0,
            error: String::new(),
            private,
        });
        while self.items.len() > MAX_DOWNLOADS {
            // 還沒有結果的不能丟，否則會在清單上消失、沒辦法取消
            let Some(oldest) = self.items.iter().position(|d| !d.state.is_open()) else { break };
            self.items.remove(oldest);
        }
    }

    pub fn update(&mut self, id: u64, state: DownloadState, size: u64, error: &str) {
        if let Some(d) = self.items.iter_mut().find(|d| d.id == id) {
            d.state = state;
            d.size = size;
            d.error = error.to_string();
        }
    }

    /// 移除一筆紀錄；還沒有結果的要先取消才能移除。
    pub fn remove(&mut self, id: u64) -> bool {
        let before = self.items.len();
        self.items.retain(|d| d.id != id || d.state.is_open());
        self.items.len() != before
    }

    /// 清空紀錄，留下還沒有結果的。
    pub fn clear(&mut self) {
        self.items.retain(|d| d.state.is_open());
    }
}

// ---------- 設定 ----------

fn yes() -> bool {
    true
}

fn default_memory_saver_minutes() -> u32 {
    30
}

/// 啟動時要開什麼
#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Startup {
    /// 還原上次的分頁
    #[default]
    Restore,
    NewTab,
    /// 開 [`Settings::startup_url`]
    Url,
}

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Debug, Default)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "yes")]
    pub show_bookmarks_bar: bool,
    /// 使用者關掉廣告阻擋的網站（主機名稱）
    #[serde(default)]
    pub shields_off_sites: Vec<String>,
    /// 使用者選了「永不為此網站儲存密碼」的主機
    #[serde(default)]
    pub never_save_passwords: Vec<String>,
    /// 允許本機的 AI agent 透過 MCP 讀取分頁（預設關閉）
    #[serde(default)]
    pub agent_bridge: bool,
    /// 每個網站的縮放比例（主機名稱 → 比例），100% 的不記
    #[serde(default)]
    pub zoom: BTreeMap<String, f64>,
    #[serde(default)]
    pub startup: Startup,
    #[serde(default)]
    pub startup_url: String,
    /// 首頁；空的是新分頁
    #[serde(default)]
    pub home_url: String,
    #[serde(default)]
    pub appearance: Appearance,
    /// `search::ENGINES` 的 id 或 `search::CUSTOM`；空的或認不得的用預設引擎
    #[serde(default)]
    pub search_engine: String,
    /// 自訂搜尋引擎的網址範本，含 `%s`
    #[serde(default)]
    pub custom_search: String,
    /// 使用者選的下載資料夾；None 是系統的「下載項目」
    #[serde(default)]
    pub download_dir: Option<PathBuf>,
    /// 每次下載都問要存到哪裡
    #[serde(default)]
    pub ask_download_location: bool,
    /// 廣告阻擋的總開關
    #[serde(default = "yes")]
    pub shields: bool,
    /// 預設清單以外，使用者另外勾選的過濾清單（`filters::SOURCES` 的 id）
    #[serde(default)]
    pub filter_lists: Vec<String>,
    /// 登入後提示儲存密碼
    #[serde(default = "yes")]
    pub offer_save_passwords: bool,
    /// 自動釋放久未使用的分頁
    #[serde(default = "yes")]
    pub memory_saver: bool,
    #[serde(default = "default_memory_saver_minutes")]
    pub memory_saver_minutes: u32,
    /// 使用者按了「永遠允許」使用相機或麥克風的網站
    #[serde(default)]
    pub media_grants: MediaGrants,
}

/// 一個可以不用再問就使用相機或麥克風的網站。來源的寫法是 `https://meet.example`，
/// 包含協定和不是預設值的連接埠；同一個主機的 http 和 https 是不同的網站。
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MediaGrant {
    pub origin: String,
    /// 內嵌在別的網站裡用的時候，外層是哪個網站；空的表示它就是頁面本身。
    /// 分開記，是因為允許 A 自己用，不表示 B 把 A 嵌進去時也可以用。
    #[serde(default)]
    pub top: String,
    #[serde(default)]
    pub camera: bool,
    #[serde(default)]
    pub microphone: bool,
}

/// 允許過的網站。設定檔裡一份；每個私密視窗階段另有一份，只在記憶體裡。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(transparent)]
pub struct MediaGrants(Vec<MediaGrant>);

impl MediaGrants {
    /// 要用的裝置是不是全部都允許過了。
    pub fn allowed(&self, origin: &str, top: &str, camera: bool, microphone: bool) -> bool {
        self.0
            .iter()
            .any(|g| g.origin == origin && g.top == top && (g.camera || !camera) && (g.microphone || !microphone))
    }

    /// 永遠允許。之前允許過的裝置不會因此取消。
    pub fn allow(&mut self, origin: &str, top: &str, camera: bool, microphone: bool) {
        match self.0.iter_mut().find(|g| g.origin == origin && g.top == top) {
            Some(g) => {
                g.camera |= camera;
                g.microphone |= microphone;
            }
            None => self.0.push(MediaGrant { origin: origin.into(), top: top.into(), camera, microphone }),
        }
    }

    pub fn list(&self) -> &[MediaGrant] {
        &self.0
    }

    /// 收回允許，之後要再問。回傳本來有沒有這一筆。
    pub fn remove(&mut self, origin: &str, top: &str) -> bool {
        let before = self.0.len();
        self.0.retain(|g| g.origin != origin || g.top != top);
        self.0.len() != before
    }
}

impl Default for Settings {
    fn default() -> Self {
        // 每個欄位都有預設值，所以空的 JSON 就是預設設定，不用在這裡再寫一份
        serde_json::from_str("{}").expect("每個設定都有預設值")
    }
}

impl Settings {
    pub fn load() -> Self {
        load("settings.json")
    }

    pub fn save(&self) {
        save("settings.json", self)
    }
}

// ---------- 工作階段（重新開啟時還原分頁） ----------

#[derive(Serialize, Deserialize, Default)]
pub struct SavedTab {
    pub url: String,
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub muted: bool,
}

/// 一個視窗
#[derive(Serialize, Deserialize, Default)]
pub struct Session {
    pub tabs: Vec<SavedTab>,
    pub active: usize,
    #[serde(default)]
    pub frame: Option<Frame>,
}

/// 所有的一般視窗（私密視窗不存）
#[derive(Serialize, Deserialize, Default)]
#[serde(from = "SessionFile")]
pub struct Sessions {
    pub windows: Vec<Session>,
    /// 最後在用的是哪一個視窗
    pub active: usize,
}

/// 0.7 以前只有一個視窗，檔案內容就是那個視窗。
#[derive(Deserialize)]
#[serde(untagged)]
enum SessionFile {
    Windows {
        windows: Vec<Session>,
        #[serde(default)]
        active: usize,
    },
    Single(Session),
}

impl From<SessionFile> for Sessions {
    fn from(file: SessionFile) -> Self {
        match file {
            SessionFile::Windows { windows, active } => Self { windows, active },
            SessionFile::Single(window) => Self { windows: vec![window], active: 0 },
        }
    }
}

impl Sessions {
    pub fn load() -> Self {
        load("session.json")
    }

    pub fn save(&self) {
        save("session.json", self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contains_looks_inside_folders() {
        let mut b = Bookmarks::default();
        assert!(!b.contains("https://a.com/"));
        b.other.push(Bookmark::Url { title: "A".into(), url: "https://a.com/".into() });
        assert!(b.contains("https://a.com/"));
        b.bar.push(Bookmark::Folder {
            title: "F".into(),
            children: vec![Bookmark::Url {
                title: "B".into(),
                url: "https://b.com/".into(),
            }],
        });
        assert!(b.contains("https://b.com/"));
        assert!(!b.contains("https://b.com"));
    }

    #[test]
    fn reimport_skips_known_urls() {
        let mut b = Bookmarks::default();
        b.bar.push(Bookmark::Url { title: "A".into(), url: "https://a.com/".into() });
        let incoming = vec![
            Bookmark::Url { title: "A".into(), url: "https://a.com/".into() },
            Bookmark::Folder {
                title: "F".into(),
                children: vec![Bookmark::Url { title: "A".into(), url: "https://a.com/".into() }],
            },
            Bookmark::Url { title: "C".into(), url: "https://c.com/".into() },
        ];
        let known = |u: &str| b.contains(u);
        let left = without_known(incoming, &known);
        // A 被略過、只剩 A 的資料夾整個移除，只留 C
        assert_eq!(left.len(), 1);
        assert_eq!(count_urls(&left), 1);
    }

    #[test]
    fn corrupt_file_is_backed_up_not_overwritten() {
        let name = format!("test-corrupt-{}.json", std::process::id());
        let path = data_dir().join(&name);
        fs::write(&path, b"{ not json").unwrap();
        let loaded: Settings = load(&name);
        assert!(loaded.show_bookmarks_bar);
        assert!(!path.exists(), "原檔應該被改名備份");
        let backups: Vec<_> = fs::read_dir(data_dir())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(&name))
            .collect();
        assert_eq!(backups.len(), 1);
        for e in backups {
            let _ = fs::remove_file(e.path());
        }
    }

    #[test]
    fn old_settings_files_still_load() {
        // 0.7.0 寫出來的設定檔，沒有後來新增的欄位
        let old = r#"{ "show_bookmarks_bar": false, "shields_off_sites": ["a.com"],
            "never_save_passwords": [], "agent_bridge": true }"#;
        let s: Settings = serde_json::from_str(old).unwrap();
        assert!(!s.show_bookmarks_bar && s.agent_bridge);
        assert_eq!(s.shields_off_sites, ["a.com"]);
        assert!(s.shields && s.offer_save_passwords && s.memory_saver);
        assert_eq!((s.startup, s.appearance, s.memory_saver_minutes), (Startup::Restore, Appearance::System, 30));
        assert!(Settings::default().show_bookmarks_bar && !Settings::default().agent_bridge);
        // 存檔再讀回來不變
        let again: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(again.shields_off_sites, ["a.com"]);
    }

    #[test]
    fn sessions_keep_every_window() {
        let tab = |url: &str| SavedTab { url: url.into(), title: String::new(), pinned: true, muted: false };
        let frame = Frame { x: 10.0, y: 50.0, w: 900.0, h: 600.0 };
        let saved = Sessions {
            windows: vec![
                Session { tabs: vec![tab("https://a.com/"), tab("https://b.com/")], active: 1, frame: Some(frame) },
                Session { tabs: vec![tab("https://c.com/")], active: 0, frame: None },
            ],
            active: 1,
        };
        let loaded: Sessions = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!((loaded.windows.len(), loaded.active), (2, 1));
        assert_eq!((loaded.windows[0].active, loaded.windows[0].frame), (1, Some(frame)));
        assert_eq!(loaded.windows[0].tabs[1].url, "https://b.com/");
        assert!(loaded.windows[0].tabs[1].pinned);
        assert_eq!(loaded.windows[1].frame, None);
    }

    #[test]
    fn single_window_sessions_still_load() {
        // 0.7 以前的格式
        let old = r#"{ "tabs": [{ "url": "https://a.com/", "title": "A" }, { "url": "https://b.com/", "title": "B" }], "active": 1 }"#;
        let loaded: Sessions = serde_json::from_str(old).unwrap();
        assert_eq!((loaded.windows.len(), loaded.active), (1, 0));
        assert_eq!((loaded.windows[0].tabs.len(), loaded.windows[0].active), (2, 1));
        assert!(loaded.windows[0].tabs.iter().all(|t| !t.pinned && !t.muted));
        // 兩種都不是的要報錯，load 才會備份原檔
        assert!(serde_json::from_str::<Sessions>("{}").is_err());
    }

    #[test]
    fn saving_bumps_the_revision() {
        let name = format!("test-revision-{}.json", std::process::id());
        let before = revision();
        save(&name, &Bookmarks::default());
        assert!(revision() > before);
        let _ = fs::remove_file(data_dir().join(&name));
    }

    #[test]
    fn old_settings_still_load() {
        let settings: Settings = serde_json::from_str(r#"{"show_bookmarks_bar":false}"#).unwrap();
        assert!(!settings.show_bookmarks_bar && settings.zoom.is_empty());
    }

    #[test]
    fn download_records() {
        use DownloadState::*;
        let mut d = Downloads::default();
        assert_eq!(d.next_id(), 1);
        d.start(1, "https://a.com/a.zip", "/d/a.zip".into(), false);
        d.start(2, "https://a.com/b.zip", "/d/b.zip".into(), false);
        assert_eq!(d.next_id(), 3);
        d.update(1, Done, 42, "");
        assert_eq!((d.get(1).unwrap().state, d.get(1).unwrap().size), (Done, 42));
        // 進行中和暫停中的不能移除，也不會被清空
        assert!(!d.remove(2));
        d.update(2, Paused, 0, "");
        assert!(!d.remove(2));
        d.clear();
        assert_eq!(d.items.iter().map(|d| d.id).collect::<Vec<_>>(), vec![2]);
        // 重新啟動後，還沒有結果的變成失敗，就可以移除了
        d.mark_interrupted();
        assert_eq!(d.get(2).unwrap().state, Failed);
        assert!(d.remove(2));
    }

    #[test]
    fn private_downloads_stay_out_of_the_file() {
        let mut d = Downloads::default();
        d.start(1, "https://a.com/a.zip", "/d/a.zip".into(), false);
        d.start(2, "https://secret.example/b.zip", "/d/b.zip".into(), true);
        let json = serde_json::to_string(&d.saved()).unwrap();
        assert!(json.contains("a.zip") && !json.contains("secret") && !json.contains("b.zip"), "{json}");
        assert_eq!(d.items.len(), 2);
    }

    #[test]
    fn download_list_is_capped_but_keeps_active() {
        let mut d = Downloads::default();
        d.start(1, "", "/d/slow".into(), false);
        for id in 2..=(MAX_DOWNLOADS as u64 + 5) {
            d.start(id, "", format!("/d/{id}").into(), false);
            d.update(id, DownloadState::Done, 1, "");
        }
        assert_eq!(d.items.len(), MAX_DOWNLOADS);
        assert!(d.get(1).is_some(), "進行中的不能被擠掉");
        assert!(d.get(2).is_none(), "最舊的已結束紀錄先丟");
    }

    #[test]
    fn download_sources_are_trimmed() {
        assert_eq!(download_source("https://a.com/x.zip?t=1"), "https://a.com/x.zip?t=1");
        assert_eq!(download_source("blob:https://a.com/1234-5678"), "https://a.com");
        assert_eq!(download_source("data:text/plain;base64,AAAA"), "");
        assert_eq!(download_source("blob:null/1234"), "");
    }

    #[test]
    fn media_grants_are_per_site_device_and_embedder() {
        // 舊的設定檔沒有這個欄位
        let mut s: Settings = serde_json::from_str(r#"{"show_bookmarks_bar":true}"#).unwrap();
        assert!(!s.media_grants.allowed("https://meet.example", "", true, false));
        s.media_grants.allow("https://meet.example", "", false, true);
        assert!(s.media_grants.allowed("https://meet.example", "", false, true));
        // 只允許過麥克風，要相機（或兩個都要）得再問
        assert!(!s.media_grants.allowed("https://meet.example", "", true, false));
        assert!(!s.media_grants.allowed("https://meet.example", "", true, true));
        // 不同協定、被別的網站嵌進去，都不算
        assert!(!s.media_grants.allowed("http://meet.example", "", false, true));
        assert!(!s.media_grants.allowed("https://meet.example", "https://news.example", false, true));
        // 加上相機不會取消麥克風，也不會多一筆
        s.media_grants.allow("https://meet.example", "", true, false);
        assert!(s.media_grants.allowed("https://meet.example", "", true, true));
        assert_eq!(s.media_grants.list().len(), 1);
        let s2: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(s2.media_grants, s.media_grants);
        assert!(!s.media_grants.remove("https://meet.example", "https://news.example"));
        assert!(s.media_grants.remove("https://meet.example", ""));
        assert!(!s.media_grants.allowed("https://meet.example", "", false, true));
    }
}
