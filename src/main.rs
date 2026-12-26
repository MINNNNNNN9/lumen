//! Lumen：Rust 外殼 + 系統 WebKit 的 macOS 瀏覽器。
//!
//! 架構：一個視窗裡放一個「外框」WebView（分頁列、工具列、書籤列，HTML 畫的），
//! 下面每個分頁各一個 WKWebView，只有作用中的分頁可見。所有 WebView 回呼都透過
//! `EventLoopProxy` 送回主迴圈，由 `Browser` 統一處理狀態。一個 `Browser` 是一個視窗，
//! 外面還有一層 `App` 管理所有視窗和共用的狀態（見 app.rs）。

mod agent;
mod app;
mod audio;
mod bookmark_dialogs;
mod bookmark_tree;
mod bookmarks;
mod context_menu;
mod default_browser;
mod dialogs;
mod downloads;
mod errorpage;
mod extensions;
mod filters;
mod find;
mod frame;
mod history;
mod internal;
mod leaving;
mod login;
mod memory;
mod menu;
mod navigation;
mod netscape;
mod omnibox;
mod output;
mod page;
mod panels;
mod passwords;
mod private;
mod search;
#[cfg(feature = "selftest")]
mod selftest;
mod settings;
mod shields;
mod sitedata;
mod siteprompts;
mod store;
mod suggest;
mod tabs;
mod tabstrip;
mod ui;
mod vault;

use app::{App, Shared};
use block2::RcBlock;
use frame::Frame;
use muda::{ContextMenu, Menu, MenuEvent, MenuId, MenuItem, Submenu};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use objc2_app_kit::NSWindow;
use objc2_foundation::{NSString, NSURL};
use objc2_web_kit::{WKFindConfiguration, WKFindResult, WKWebView, WKWebViewConfiguration};
use serde::Deserialize;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::ptr::NonNull;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};
use private::Private;
use store::{Bookmark, DownloadState, Downloads, SavedTab, Session, Settings};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event::{Event, StartCause, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder, EventLoopProxy};
use tao::platform::macos::WindowExtMacOS;
use tao::window::{Window, WindowId};
use wry::{
    NewWindowResponse, PageLoadEvent, Rect, WebView, WebViewBuilder, WebViewBuilderExtDarwin,
    WebViewBuilderExtMacos, WebViewExtMacOS,
};

const TABSTRIP_H: f64 = 38.0;
const TOOLBAR_H: f64 = 40.0;
const BOOKMARKS_H: f64 = 30.0;
/// 尋找列打開時，外框多出來的高度
const FIND_H: f64 = 36.0;
/// 定期工作的間隔：檢查要不要釋放分頁、存工作階段
const HOUSEKEEPING: Duration = Duration::from_secs(60);
/// 多久檢查一次過濾清單是否需要更新（實際更新與否由 shields 依清單年齡決定）
const SHIELDS_CHECK: Duration = Duration::from_secs(6 * 3600);
/// 有下載在進行時，多久更新一次工具列上的進度
const DOWNLOAD_TICK: Duration = Duration::from_secs(1);

enum UserEvent {
    /// 某個視窗的外框送來的指令
    ChromeIpc { window: WindowId, body: String },
    Menu(MenuId),
    PageLoad { tab: u64, started: bool, url: String },
    Title { tab: u64, title: String },
    /// 網頁用 `window.open` 或 `target=_blank` 開了新視窗，WebView 已經建好，等著放進分頁列
    Adopt,
    Favicon { tab: u64, url: Option<String> },
    MediaCheck { tab: u64, playing: bool },
    /// 網址列要建議，或要搜尋分頁
    Omnibox(omnibox::Ask),
    /// 切到某個分頁，可能在別的視窗
    ShowTab(u64),
    /// 分頁開始或停止播放聲音
    Audio { tab: u64 },
    /// 更新用的程序做完了；true 表示規則庫裡有新的規則
    ShieldsUpdated(Result<bool, String>),
    /// 新的規則載入完了
    ShieldsLoaded(Result<(), String>),
    ShieldsReady,
    /// WebKit 規則庫裡找不到上次編譯的規則，要強制重新下載轉換
    ShieldsMissing,
    Download(downloads::Event),
    Extension(extensions::Event),
    /// AI agent 橋接送來的請求
    Agent(agent::Request),
    /// 隔離環境的密碼腳本送來的訊息（來源已由 WebKit 驗證）
    Password(passwords::Message),
    /// 外框回報某個按鈕的位置，用來在那裡彈出儲存密碼的選單
    SavePromptAt { tab: u64, x: f64, y: f64 },
    /// Touch ID 驗證結果（從背景執行緒送來）
    Auth { ok: bool, tab: u64, host: String, account: String },
    /// 內部頁面（歷程記錄、下載項目）送來的請求（來源已由 WebKit 驗證）
    Internal(internal::Request),
    /// 頁內尋找的結果；`seq` 用來丟掉已經過時的查詢
    FindResult { seq: u64, found: bool },
    /// 找到之後數出來的第幾個／共幾個；數不到是 None
    FindCount { seq: u64, count: Option<find::Count> },
    /// 網頁呼叫了 alert／confirm／prompt
    Dialog(dialogs::Request),
    /// 使用者在對話框勾了「不要讓這個網頁再顯示對話框」
    DialogsBlocked { tab: u64 },
    /// 網頁要用相機、開始使用相機等等，見 page.rs
    Page(page::Event),
    /// 使用者確認要結束（還有下載在進行時會先問）
    Quit,
    /// 書籤的表單、面板有了結果
    Bookmark { window: WindowId, event: bookmarks::Event },
    /// 系統回覆能不能把 Lumen 設成預設瀏覽器
    DefaultBrowser(Result<(), String>),
    NewWindow { private: bool },
    /// 直接關掉，網頁有沒有要問的在送出之前就處理好（見 leaving.rs）
    CloseWindow(WindowId),
    MoveTabToWindow { tab: u64 },
    /// 別的 App 請 Lumen 開的網址
    OpenUrls(Vec<String>),
    /// 使用者在系統面板選了下載資料夾
    DownloadFolder(std::path::PathBuf),
    /// 設定頁要等 WebKit 的工作做完了，把結果附在回覆裡
    SettingsReply { id: u64, extra: serde_json::Value },
    #[cfg(feature = "selftest")]
    SelfTest(selftest::Job),
}

struct Tab {
    id: u64,
    title: String,
    url: String,
    loading: bool,
    favicon: Option<String>,
    zoom: f64,
    /// 抓著下面的 WebView，要比它先放掉，所以排在它前面
    audio: Option<Retained<audio::Observer>>,
    view: Option<WebView>,
    last_active: Instant,
    /// 目前網站在鑰匙圈裡有哪些帳號（快取，避免每次重畫都查鑰匙圈）
    saved_accounts: Vec<String>,
    /// 這次頁面載入是否已經自動彈過儲存提示（之後只把鑰匙圖示標成待儲存）
    auto_prompted: bool,
    /// 分兩步登入時，第一步輸入的帳號：(主機, 帳號)
    pending_username: Option<(String, String)>,
    /// 目前這個網站已經跳過幾個對話框；第二個起提供「不要再顯示」的選項
    dialogs_shown: u32,
    /// 使用者要求這個頁面不要再跳對話框（下次載入頁面時恢復）
    dialogs_blocked: bool,
    pinned: bool,
    muted: bool,
    /// 正在播放聲音（靜音時仍然算）
    playing: bool,
    /// 切過來要還原的瀏覽狀態（上一頁／下一頁）。還原好、第一個頁面出現之後就清掉
    state: Option<tabs::State>,
    /// 上次載入完的網址；又載入同一個就是重新載入，歷程不另外列一筆
    visited: String,
    page: page::TabState,
}

impl Tab {
    fn new(id: u64, url: &str, title: &str, view: Option<WebView>) -> Self {
        Self {
            id,
            title: title.to_string(),
            url: url.to_string(),
            loading: view.is_some(),
            favicon: None,
            zoom: 1.0,
            view,
            last_active: Instant::now(),
            saved_accounts: Vec::new(),
            auto_prompted: false,
            pending_username: None,
            dialogs_shown: 0,
            dialogs_blocked: false,
            pinned: false,
            muted: false,
            playing: false,
            audio: None,
            state: None,
            visited: String::new(),
            page: Default::default(),
        }
    }
}

/// 使用者剛送出、還沒決定要不要儲存的帳號密碼。只存在記憶體裡。
struct PendingSave {
    tab: u64,
    host: String,
    account: String,
    password: String,
    update: bool,
}

/// 只用來比對「同一組密碼」，不保存密碼本身
fn hash(text: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// 驗證通過後，這段時間內再填入不用重新驗證
const AUTH_REUSE: Duration = Duration::from_secs(5 * 60);

#[derive(Deserialize)]
struct Ipc {
    cmd: String,
    #[serde(default)]
    id: u64,
    #[serde(default)]
    text: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    from: usize,
    #[serde(default)]
    to: usize,
    #[serde(default)]
    x: f64,
    #[serde(default)]
    y: f64,
    #[serde(default, rename = "newTab")]
    new_tab: bool,
    #[serde(default)]
    back: bool,
    #[serde(default)]
    incremental: bool,
    #[serde(default)]
    inline: bool,
    /// 外框看到的書籤版本，見 bookmark_tree
    #[serde(default)]
    rev: String,
    #[serde(default)]
    parent: String,
}

// ---------- 小工具 ----------

/// 取主機名稱（去掉 `www.`），給廣告阻擋的「每個網站」設定用。
fn host_of(url: &str) -> String {
    let Some((_, rest)) = url.split_once("://") else { return String::new() };
    let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = host.rsplit_once('@').map(|(_, h)| h).unwrap_or(host);
    let host = if host.starts_with('[') {
        host
    } else {
        host.split(':').next().unwrap_or_default()
    };
    host.trim_start_matches("www.").to_lowercase()
}

fn is_web(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

fn search_url(text: &str) -> String {
    search::url(text)
}

/// 網址列輸入 → 要載入的網址。像網址就補上協定，否則用設定的搜尋引擎搜尋；
/// 開頭是搜尋引擎關鍵字的（`g 貓`）用指定的那個。
fn resolve_input(text: &str) -> String {
    let t = text.trim();
    if t.is_empty() {
        return ui::NEWTAB_URL.to_string();
    }
    if let Some(url) = search::keyword_url(t) {
        return url;
    }
    // 含空白的一律當搜尋字詞，網址不會有空白
    if t.contains(char::is_whitespace) {
        return search_url(t);
    }
    let lower = t.to_lowercase();
    if lower.contains("://") || ["about:", "data:", "file:", "mailto:"].iter().any(|p| lower.starts_with(p)) {
        return t.to_string();
    }
    let first = lower.split(['/', '?', '#']).next().unwrap_or_default();
    let host = first.split(':').next().unwrap_or_default();
    let is_local = host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".test")
        || host.ends_with(".local")
        || host.parse::<std::net::Ipv4Addr>().is_ok();
    let looks_like_host = is_local || (host.contains('.') && !host.ends_with('.') && !host.starts_with('.'));
    if looks_like_host {
        let scheme = if is_local { "http://" } else { "https://" };
        format!("{scheme}{t}")
    } else {
        search_url(t)
    }
}

/// wry 遇到 NSURL 不接受的字串會直接 panic（`NSURL::URLWithString(..).unwrap()`），
/// 所以任何要交給 WebView 的網址都先過這一關；不合法就改成搜尋。
fn loadable(url: &str) -> String {
    let ok = NSURL::URLWithString(&NSString::from_str(url)).is_some();
    if ok { url.to_string() } else { search_url(url) }
}

/// 從 Safari 取版本號組 User-Agent，讓網站把我們當 Safari，不會給降級版頁面。
fn safari_user_agent() -> String {
    let version = std::fs::read_to_string("/Applications/Safari.app/Contents/Info.plist")
        .ok()
        .and_then(|plist| {
            let key = plist.find("<key>CFBundleShortVersionString</key>")?;
            let rest = &plist[key..];
            let start = rest.find("<string>")? + "<string>".len();
            let end = rest[start..].find("</string>")?;
            Some(rest[start..start + end].to_string())
        })
        .unwrap_or_else(|| "26.0".into());
    format!(
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/{version} Safari/605.1.15"
    )
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// 只有沒下載成功、而且來源是一般網址的才能重新下載；`blob:` 離開頁面就失效了。
fn can_retry(d: &store::Download) -> bool {
    matches!(d.state, DownloadState::Failed | DownloadState::Canceled) && is_web(&d.source)
}

/// 在 Finder 裡顯示檔案（不開啟它）。
fn reveal(path: &std::path::Path) {
    let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
}

fn bookmark_at<'a>(items: &'a [Bookmark], path: &str) -> Option<&'a Bookmark> {
    let mut parts = path.split('/').map(|p| p.parse::<usize>().ok());
    let mut current = items.get(parts.next()??)?;
    for idx in parts {
        match current {
            Bookmark::Folder { children, .. } => current = children.get(idx?)?,
            Bookmark::Url { .. } => return None,
        }
    }
    Some(current)
}

/// 把書籤資料夾展開成原生選單項目，id 帶網址。`budget` 是還能放幾項，用完就只留一項
/// 通往書籤管理的（系統選單放幾千項會卡住）。
fn append_bookmarks(menu_items: &mut Vec<Box<dyn muda::IsMenuItem>>, items: &[Bookmark], budget: &mut usize) {
    for b in items {
        if *budget == 0 {
            menu_items.push(Box::new(MenuItem::with_id(menu::id::BM_MANAGE, "在書籤管理中檢視全部…", true, None)));
            break;
        }
        *budget -= 1;
        let label = bookmark_tree::menu_label(bookmark_tree::title_of(b));
        match b {
            Bookmark::Url { url, .. } => {
                menu_items.push(Box::new(MenuItem::with_id(
                    format!("{}{url}", menu::id::BOOKMARK),
                    label,
                    true,
                    None,
                )));
            }
            Bookmark::Folder { children, .. } => {
                let sub = Submenu::new(label, true);
                let mut child_items = Vec::new();
                append_bookmarks(&mut child_items, children, budget);
                if child_items.is_empty() {
                    sub.append(&MenuItem::new("（空白）", false, None)).ok();
                }
                for item in &child_items {
                    sub.append(item.as_ref()).ok();
                }
                menu_items.push(Box::new(sub));
            }
        }
    }
}

fn spawn_shields_refresh(proxy: EventLoopProxy<UserEvent>, mode: shields::Mode, extras: Vec<String>) {
    if !shields::begin(mode) {
        return;
    }
    std::thread::spawn(move || {
        let _ = proxy.send_event(UserEvent::ShieldsUpdated(shields::update(mode, &extras)));
    });
}

const FAVICON_JS: &str = r#"(() => {
  const links = [...document.querySelectorAll('link[rel~="icon"], link[rel="apple-touch-icon"]')];
  const pick = links.find(l => (l.sizes && l.sizes.value || '').includes('32')) || links[0];
  return pick ? pick.href : location.origin + '/favicon.ico';
})()"#;

const MEDIA_JS: &str =
    "[...document.querySelectorAll('video,audio')].some(m => !m.paused && !m.muted && m.readyState > 2)";

// ---------- 分頁 WebView 工廠 ----------

/// 建立分頁 WebView。獨立成共用物件，是因為網頁開新視窗時，WebKit 要求在回呼裡
/// 「當場」回傳新的 WebView（這樣 `window.opener` 才接得起來，OAuth 登入彈窗才會動），
/// 那時拿不到 `Browser`。
struct Factory {
    window: Rc<Window>,
    proxy: EventLoopProxy<UserEvent>,
    shared: Rc<Shared>,
    /// 私密視窗才有
    private: Option<Rc<Private>>,
    chrome_h: Cell<f64>,
    /// 網頁開出來、還沒放進分頁列的 WebView：(編號, 開它的分頁, WebView)
    adopted: RefCell<Vec<(u64, u64, WebView)>>,
}

impl Factory {
    fn alloc_id(&self) -> u64 {
        self.shared.alloc_id()
    }

    fn content_rect(&self) -> Rect {
        let size: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        let top = self.chrome_h.get();
        Rect {
            position: LogicalPosition::new(0.0, top).into(),
            size: LogicalSize::new(size.width, (size.height - top).max(0.0)).into(),
        }
    }

    /// `url` 為 None 時建立空白 WebView（給 WebKit 自己載入新視窗的請求）。
    fn build(
        self: &Rc<Self>,
        id: u64,
        url: Option<&str>,
        config: Option<Retained<WKWebViewConfiguration>>,
    ) -> WebView {
        let p_load = self.proxy.clone();
        let p_title = self.proxy.clone();
        let weak: Weak<Factory> = Rc::downgrade(self);
        let shared = self.shared.clone();
        let config = config.or_else(|| match &self.private {
            Some(private) => Some(private.config()),
            None => extensions::config(url, MainThreadMarker::new()?),
        });
        let user_agent = match url.and_then(extensions::owner) {
            Some(_) => extensions::user_agent(&self.shared.user_agent),
            None => self.shared.user_agent.clone(),
        };
        let mut builder = WebViewBuilder::new()
            .with_custom_protocol("lumen".into(), ui::protocol_for(self.private.is_some()))
            .with_bounds(self.content_rect())
            .with_user_agent(&user_agent)
            .with_visible(false)
            .with_devtools(true)
            .with_back_forward_navigation_gestures(true)
            .with_on_page_load_handler(move |event, url| {
                let started = matches!(event, PageLoadEvent::Started);
                let _ = p_load.send_event(UserEvent::PageLoad { tab: id, started, url });
            })
            .with_document_title_changed_handler(move |title| {
                let _ = p_title.send_event(UserEvent::Title { tab: id, title });
            })
            .with_new_window_req_handler(move |_url, features| {
                // 分頁可能已經搬到別的視窗，新視窗要開在它現在的地方
                let home = shared.moved.borrow().get(&id).cloned();
                let Some(factory) = home.unwrap_or_else(|| weak.clone()).upgrade() else {
                    return NewWindowResponse::Deny;
                };
                // 新分頁沿用開啟者的網站資料，不能放進另一種視窗
                if private::is_private_config(&features.opener.target_configuration) != factory.private.is_some() {
                    return NewWindowResponse::Deny;
                }
                let new_id = factory.alloc_id();
                let view = factory.build(new_id, None, Some(features.opener.target_configuration));
                let webview: Retained<WKWebView> = Retained::into_super(view.webview());
                factory.adopted.borrow_mut().push((new_id, id, view));
                let _ = factory.proxy.send_event(UserEvent::Adopt);
                NewWindowResponse::Create { webview }
            })
            .with_navigation_handler(move |url| page::allow_navigation(id, &url))
            .with_on_web_content_process_terminate_handler(move || page::crashed(page::Source::Tab(id)))
            // 有設這個 wry 才會允許下載；實際的下載由 downloads 接手，不會走到這裡
            .with_download_started_handler(|_url, _path| false);
        if let Some(url) = url {
            builder = builder.with_url(url);
        }
        if let Some(config) = config {
            builder = builder.with_webview_configuration(config);
        }
        let view = builder
            .build_as_child(&*self.window)
            .expect("無法建立分頁 WebView");
        debug_assert_eq!(private::is_private(&view.webview()), self.private.is_some());
        if let Some(mtm) = MainThreadMarker::new() {
            passwords::install(&view.manager(), mtm);
            internal::install(&view.manager(), mtm);
            dialogs::install(&view.webview(), mtm);
            downloads::install(&view.webview());
            navigation::install(&view.webview());
        }
        view
    }
}

// ---------- 瀏覽器狀態 ----------

/// 一個視窗。整個程式共用的狀態（書籤、設定…）在 `shared`，可以直接寫 `self.bookmarks`。
struct Browser {
    shared: Rc<Shared>,
    window: Rc<Window>,
    factory: Rc<Factory>,
    chrome: WebView,
    tabs: Vec<Tab>,
    active: usize,
    /// 最近一次成為作用中視窗的時間
    focused_at: Instant,
    /// 不是全螢幕時的位置與大小
    last_frame: Cell<Option<Frame>>,
    pending_save: Option<PendingSave>,
    /// 使用者按「不要儲存」的那一筆 (分頁, 主機, 帳號, 密碼雜湊)，同樣內容不再問
    dismissed: Option<(u64, String, String, u64)>,
    /// 最近一次彈出的密碼選單裡，各項目對應的 (主機, 帳號)
    menu_accounts: Vec<(String, String)>,
    /// 尋找列是否開著（整個視窗共用一條，不分分頁）
    find_open: bool,
    /// 最近一次尋找的字串，給「尋找下一個」用
    find_query: String,
    /// 起點每個視窗不同，所以編號不會和別的視窗撞到
    find_seq: u64,
    /// 外框蓋在網頁上的面板（網址列建議）底部的位置，0 表示沒有打開。見 `omnibox`
    overlay: f64,
    /// 最近一次彈出的書籤選單是針對哪個書籤
    bookmark_popup: bookmarks::Popup,
    /// 外框最近幾次當掉的時間
    chrome_crashes: Vec<Instant>,
    leaving: leaving::WindowState,
    /// 工具列上的擴充功能按鈕是照什麼畫的：(版本, 分頁, 網址)
    extensions_shown: RefCell<Option<(u64, u64, String)>>,
}

impl Browser {
    fn new(window: Window, shared: Rc<Shared>, private: Option<Rc<Private>>) -> Self {
        let window = Rc::new(window);
        let window_id = window.id();
        let proxy = shared.proxy.clone();
        let show_bar = shared.settings.borrow().show_bookmarks_bar;
        let chrome_h = TABSTRIP_H + TOOLBAR_H + if show_bar { BOOKMARKS_H } else { 0.0 };
        let size = window.inner_size().to_logical::<f64>(window.scale_factor());
        let chrome_proxy = proxy.clone();
        let mut builder = WebViewBuilder::new()
            .with_custom_protocol("lumen".into(), ui::protocol_for(private.is_some()))
            .with_url(ui::CHROME_URL)
            .with_bounds(Rect {
                position: LogicalPosition::new(0.0, 0.0).into(),
                size: LogicalSize::new(size.width, chrome_h).into(),
            })
            .with_accept_first_mouse(true)
            // 建議面板旁邊要看得到後面的網頁
            .with_transparent(true)
            // 外框只能顯示自己的頁面。否則拖一個連結進來就會被導走，而那個頁面也會
            // 拿到 window.ipc，能對瀏覽器下任何指令。
            .with_navigation_handler(|url| url.starts_with(ui::CHROME_URL))
            .with_on_web_content_process_terminate_handler(move || page::crashed(page::Source::Chrome(window_id)))
            .with_ipc_handler(move |req| {
                let uri = req.uri();
                if uri.scheme_str() == Some("lumen") && uri.host() == Some("app") {
                    let _ = chrome_proxy.send_event(UserEvent::ChromeIpc { window: window_id, body: req.body().clone() });
                }
            });
        // 外框會載入網站圖示，也不能留在磁碟的快取裡
        if let Some(private) = &private {
            builder = builder.with_webview_configuration(private.config());
        }
        let chrome = builder
            .build_as_child(&*window)
            .expect("無法建立外框 WebView");

        let factory = Rc::new(Factory {
            window: window.clone(),
            proxy,
            shared: shared.clone(),
            private,
            chrome_h: Cell::new(chrome_h),
            adopted: RefCell::new(Vec::new()),
        });

        Self {
            find_seq: shared.alloc_id() << 32,
            shared,
            window,
            factory,
            chrome,
            tabs: Vec::new(),
            active: 0,
            focused_at: Instant::now(),
            last_frame: Cell::new(None),
            pending_save: None,
            dismissed: None,
            menu_accounts: Vec::new(),
            find_open: false,
            find_query: String::new(),
            overlay: 0.0,
            bookmark_popup: Default::default(),
            chrome_crashes: Vec::new(),
            leaving: Default::default(),
            extensions_shown: RefCell::default(),
        }
    }

    fn is_private(&self) -> bool {
        self.factory.private.is_some()
    }

    /// 還原上次的分頁：只建立作用中的分頁，其他的等切過去才載入。`urls` 另外各開一個分頁。
    fn restore(&mut self, session: &Session, urls: &[String]) {
        let order = tabstrip::pinned_first(&session.tabs.iter().map(|t| t.pinned).collect::<Vec<_>>());
        for saved in order.iter().map(|i| &session.tabs[*i]) {
            let id = self.factory.alloc_id();
            let mut tab = Tab::new(id, &saved.url, &saved.title, None);
            tab.pinned = saved.pinned;
            tab.muted = saved.muted;
            self.tabs.push(tab);
        }
        if self.tabs.is_empty() && urls.is_empty() {
            let url = self.settings.borrow().startup_page().to_string();
            self.new_tab(&url, true);
        } else if !self.tabs.is_empty() {
            let active = order.iter().position(|i| *i == session.active).unwrap_or(self.tabs.len() - 1);
            self.select(active);
        }
        for url in urls {
            self.new_tab(url, true);
        }
        self.update_newtab_data();
    }

    /// 視窗要關了。先放掉裡面的 WebView，最後才放掉視窗（tao 在那時關閉它）。
    fn close(self) {
        bookmark_dialogs::cancel(self.ns_window());
        // 要在藏起視窗之前：一藏起來，面板就脫離視窗了
        downloads::window_closing(self.ns_window());
        panels::window_closing(self.ns_window());
        for view in self.tabs.iter().filter_map(|t| t.view.as_ref()) {
            dialogs::window_closing(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
        }
        // 先藏起來，免得看到裡面的東西一個一個消失
        self.window.set_visible(false);
        for (i, tab) in self.tabs.iter().enumerate() {
            self.remember_closed(tab, i);
            if let Some(view) = &tab.view {
                extensions::close_page(&tab.url, &view.webview());
            }
        }
        let Self { window, factory, chrome, tabs, .. } = self;
        drop(tabs);
        drop(chrome);
        drop(factory);
        debug_assert_eq!(Rc::strong_count(&window), 1, "還有別人拿著視窗，視窗不會關掉");
        drop(window);
    }

    /// 給工作階段記的位置與大小。全螢幕時用進入全螢幕前的，還原後才不會是一個蓋滿螢幕的視窗。
    fn frame(&self) -> Frame {
        let current = || {
            let scale = self.window.scale_factor();
            let position = self.window.outer_position().ok()?.to_logical::<f64>(scale);
            let size = self.window.inner_size().to_logical::<f64>(scale);
            Some(Frame { x: position.x, y: position.y, w: size.width, h: size.height })
        };
        if self.window.fullscreen().is_none() {
            self.last_frame.set(current());
        }
        self.last_frame.get().unwrap_or(Frame { x: 0.0, y: 0.0, w: frame::DEFAULT_SIZE.0, h: frame::DEFAULT_SIZE.1 })
    }

    // ---------- 版面 ----------

    fn chrome_height(&self) -> f64 {
        TABSTRIP_H
            + TOOLBAR_H
            + if self.settings.borrow().show_bookmarks_bar { BOOKMARKS_H } else { 0.0 }
            + if self.find_open { FIND_H } else { 0.0 }
    }

    fn layout(&self) {
        self.factory.chrome_h.set(self.chrome_height());
        self.layout_chrome();
        let rect = self.factory.content_rect();
        for tab in &self.tabs {
            if let Some(view) = &tab.view {
                let _ = view.set_bounds(rect);
            }
        }
    }

    // ---------- 分頁 ----------

    fn new_tab(&mut self, url: &str, activate: bool) {
        self.open_tab(url, activate);
    }

    /// 回傳新分頁的編號。
    fn open_tab(&mut self, url: &str, activate: bool) -> u64 {
        let url = loadable(url);
        let id = self.factory.alloc_id();
        let view = self.factory.build(id, Some(&url), None);
        self.apply_shields_to(&view, &url);
        self.insert_tab(id, view, &url, activate);
        if activate && url == ui::NEWTAB_URL {
            self.focus_omnibox();
        }
        id
    }

    /// 新分頁一定插在作用中分頁之後（作用中的是釘選分頁時，放在所有釘選分頁之後），
    /// 所以作用中分頁的索引不變。
    fn insert_tab(&mut self, id: u64, view: WebView, url: &str, activate: bool) {
        let insert_at = tabstrip::slot(&self.pinned_flags(), self.active + 1, false);
        let title = if url == ui::NEWTAB_URL { "新分頁" } else { "" };
        self.tabs.insert(insert_at, Tab::new(id, url, title, Some(view)));
        self.refresh_zoom(insert_at, false);
        self.watch_audio(insert_at);
        if activate || self.tabs.len() == 1 {
            self.select(insert_at);
        } else {
            self.sync();
        }
    }

    fn adopt_pending(&mut self) {
        let pending: Vec<_> = self.factory.adopted.borrow_mut().drain(..).collect();
        for (id, opener, view) in pending {
            if self.settings.borrow().shields && shields::is_ready() {
                shields::attach(&view.manager());
            }
            self.insert_tab(id, view, "", true);
            if let Some(i) = self.tab_index(id) {
                self.tabs[i].page.leaving.opener = Some(opener);
            }
        }
    }

    fn ensure_view(&mut self, idx: usize) {
        if self.tabs[idx].view.is_none() {
            let id = self.tabs[idx].id;
            let url = loadable(&self.tabs[idx].url);
            if extensions::owner(&url).is_some() {
                // 還原瀏覽狀態要用沒有網址的一般設定建立，那種 WebView 打不開擴充功能的頁面
                self.tabs[idx].state = None;
            }
            let state = self.tabs[idx].state.clone();
            let view = self.factory.build(id, state.is_none().then_some(url.as_str()), None);
            self.apply_shields_to(&view, &url);
            if let Some(state) = state {
                tabs::restore(&view, &state, &url);
            }
            self.tabs[idx].view = Some(view);
            self.tabs[idx].loading = true;
            self.refresh_zoom(idx, false);
            self.watch_audio(idx);
        }
    }

    fn select(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.close_overlay();
        // 對話框只屬於正在看的分頁：切走就當成取消，不讓它蓋在別的分頁上面
        if idx != self.active
            && let Some(view) = self.tabs.get(self.active).and_then(|t| t.view.as_ref())
        {
            dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
        }
        self.ensure_view(idx);
        for (i, tab) in self.tabs.iter().enumerate() {
            if let Some(view) = &tab.view {
                let _ = view.set_visible(i == idx);
            }
        }
        self.active = idx;
        self.ask_missed_login(idx);
        self.tabs[idx].last_active = Instant::now();
        if let Some(view) = &self.tabs[idx].view {
            let _ = view.focus();
            let _ = self.chrome.evaluate_script("window.lumen && lumen.pageFocused()");
        }
        if self.find_open {
            // 「找不到」是上一個分頁的結果，換分頁後不適用
            self.find_seq += 1;
            self.show_find_result(true, None);
        }
        self.sync();
    }

    /// 記進「最近關閉的分頁」，要在放掉 WebView 之前。`index` 是它原本的位置。內部頁面
    /// 和私密視窗的不記。
    fn remember_closed(&self, tab: &Tab, index: usize) {
        if is_web(&tab.url) && !self.is_private() {
            self.closed.borrow_mut().push(&tab.url, &tab.title, tab.pinned, index, tabs::state_of(tab));
            self.refresh_closed_menu();
        }
    }

    fn close_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        // 還有別的視窗時，關掉最後一個分頁就是關掉這個視窗
        if self.tabs.len() == 1 && self.window_count() > 1 {
            let _ = self.proxy.send_event(UserEvent::CloseWindow(self.window.id()));
            return;
        }
        let tab = self.tabs.remove(idx);
        if self.pending_save.as_ref().is_some_and(|p| p.tab == tab.id) {
            self.pending_save = None;
        }
        if let Some(view) = &tab.view {
            dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
        }
        self.remember_closed(&tab, idx);
        if let Some(view) = &tab.view {
            extensions::close_page(&tab.url, &view.webview());
        }
        drop(tab); // WebView 的 Drop 會把它從視窗移除
        if self.tabs.is_empty() {
            self.new_tab(ui::NEWTAB_URL, true);
            return;
        }
        // 關掉作用中分頁時跳到右邊那個（沒有就左邊）
        let next = match idx.cmp(&self.active) {
            std::cmp::Ordering::Less => self.active - 1,
            std::cmp::Ordering::Equal => idx.min(self.tabs.len() - 1),
            std::cmp::Ordering::Greater => self.active,
        };
        self.select(next);
    }

    /// 把分頁交給另一個視窗。WebView 原封不動，網頁不會重新載入。
    fn detach_tab(&mut self, id: u64) -> Option<(Tab, Option<PendingSave>)> {
        let idx = self.tab_index(id)?;
        // 視窗不能沒有分頁；只有一個分頁時搬出去也沒有意義
        if self.tabs.len() == 1 {
            return None;
        }
        self.cancel_leaving(idx);
        if let Some(view) = &self.tabs[idx].view {
            // 影片全螢幕時，WebKit 暫時把 WebView 搬到它自己的視窗，這時搬走會弄亂
            if view.webview().window().is_none_or(|w| !std::ptr::eq(&*w, self.ns_window())) {
                self.toast("先離開全螢幕，才能移動分頁", None);
                return None;
            }
            dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
            // 停靠在網頁旁邊的開發者工具不會跟著走，會留在原本的視窗
            if view.is_devtools_open() {
                view.close_devtools();
            }
        }
        let tab = self.tabs.remove(idx);
        let pending = self.pending_save.take_if(|p| p.tab == id);
        let next = if idx < self.active { self.active - 1 } else { self.active.min(self.tabs.len() - 1) };
        self.select(next);
        Some((tab, pending))
    }

    /// 接收 [`Self::detach_tab`] 拆下來的分頁。
    fn attach_tab(&mut self, tab: Tab, pending: Option<PendingSave>) {
        if let Some(view) = &tab.view {
            let _ = view.reparent(self.ns_window() as *const NSWindow as *mut NSWindow);
            let _ = view.set_bounds(self.factory.content_rect());
        }
        self.moved.borrow_mut().insert(tab.id, Rc::downgrade(&self.factory));
        if pending.is_some() {
            self.pending_save = pending;
        }
        let at = if self.tabs.is_empty() { 0 } else { self.active + 1 };
        self.tabs.insert(at, tab);
        self.select(at);
    }

    fn move_tab(&mut self, id: u64, to: usize) {
        let Some(from) = self.tab_index(id) else { return };
        let to = tabstrip::move_target(&self.pinned_flags(), from, to);
        if from == to {
            return;
        }
        let active_id = self.tabs[self.active].id;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = self.tab_index(active_id).unwrap_or(0);
        self.sync();
    }

    fn tab_index(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    fn active_view(&self) -> Option<&WebView> {
        self.tabs.get(self.active).and_then(|t| t.view.as_ref())
    }

    fn navigate(&mut self, text: &str, new_tab: bool) {
        let url = loadable(&resolve_input(text));
        if new_tab {
            self.new_tab(&url, true);
            return;
        }
        self.load_in_tab(self.active, &url);
        if let Some(view) = self.active_view() {
            let _ = view.focus();
        }
    }

    /// 使用者自己按的重新載入（按鈕、⌘R、⇧⌘R）。
    fn reload(&mut self, from_origin: bool) {
        self.reload_tab(self.active, from_origin);
    }

    fn reload_tab(&mut self, idx: usize, from_origin: bool) {
        let Some(tab) = self.tabs.get_mut(idx) else { return };
        // 使用者主動重來一次，之前勾的「不要再顯示對話框」跟著解除
        tab.dialogs_blocked = false;
        self.forget_refusals(idx);
        if self.revive(idx) {
            return;
        }
        if let Some(view) = &self.tabs[idx].view {
            if from_origin {
                unsafe { view.webview().reloadFromOrigin() };
            } else {
                let _ = view.reload();
            }
        } else {
            self.ensure_view(idx); // 還沒載入的分頁，載入就是重新載入
            self.sync();
        }
    }

    fn focus_omnibox(&self) {
        let _ = self.chrome.focus();
        let _ = self.chrome.evaluate_script("window.lumen && lumen.focusOmnibox()");
    }

    /// WKWebView 自己知道是否還在載入；按停止或載入失敗時 wry 不會通知，所以以它為準。
    fn refresh_loading(&mut self) -> bool {
        let mut changed = false;
        for tab in &mut self.tabs {
            let now = tab.view.as_ref().is_some_and(|v| unsafe { v.webview().isLoading() });
            if now != tab.loading {
                tab.loading = now;
                changed = true;
            }
        }
        changed
    }

    fn any_loading(&self) -> bool {
        self.tabs.iter().any(|t| t.loading)
    }

    // ---------- 廣告阻擋 ----------

    fn shields_on_for(&self, url: &str) -> bool {
        let host = host_of(url);
        let settings = self.settings.borrow();
        let private = self.factory.private.as_ref().and_then(|p| p.shields.borrow().get(&host).copied());
        settings.shields && private.unwrap_or_else(|| !settings.shields_off_sites.contains(&host))
    }

    fn apply_shields_to(&self, view: &WebView, url: &str) {
        // 擴充功能自己的頁面不擋
        if extensions::owner(url).is_some() {
            return;
        }
        let manager = view.manager();
        if !self.settings.borrow().shields || (is_web(url) && !self.shields_on_for(url)) {
            shields::detach(&manager);
        } else if shields::is_ready() {
            shields::attach(&manager);
        }
    }

    fn reapply_shields_all(&self) {
        for tab in &self.tabs {
            if let Some(view) = &tab.view {
                self.apply_shields_to(view, &tab.url);
            }
        }
    }

    fn toggle_shields_for_active(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let host = host_of(&tab.url);
        if host.is_empty() {
            return;
        }
        if let Some(private) = &self.factory.private {
            let on = self.shields_on_for(&tab.url);
            private.shields.borrow_mut().insert(host, !on);
            store::touch(); // 其他私密視窗也要套用
        } else {
            let mut settings = self.settings.borrow_mut();
            if let Some(pos) = settings.shields_off_sites.iter().position(|h| *h == host) {
                settings.shields_off_sites.remove(pos);
            } else {
                settings.shields_off_sites.push(host);
            }
            settings.save();
        }
        self.reapply_shields_all();
        if let Some(view) = self.active_view() {
            let _ = view.reload();
        }
        self.sync();
    }

    // ---------- 書籤 ----------

    /// 用網址而不是位置：外框畫好之後書籤可能變了，按到什麼就開什麼。
    fn open_bookmark(&mut self, url: &str, new_tab: bool) {
        if bookmark_tree::openable(url) {
            self.navigate(url, new_tab);
        } else {
            self.toast("不能從書籤開啟這種網址（例如 javascript:）", None);
        }
    }

    fn popup(&self, menu: &Menu, x: f64, y: f64) {
        let picked = unsafe {
            menu.show_context_menu_for_nsview(
                self.window.ns_view() as _,
                Some(LogicalPosition::new(x, y).into()),
            )
        };
        // 在背景視窗按右鍵不會讓它變成作用中的視窗，所以記下選單是誰的，指令才會送回這裡
        if picked {
            self.popup_from.set(Some((self.window.id(), Instant::now())));
        }
    }

    fn show_bookmark_folder(&self, path: &str, x: f64, y: f64) {
        let menu = Menu::new();
        let mut items = Vec::new();
        match bookmark_at(&self.bookmarks.borrow().bar, path) {
            Some(Bookmark::Folder { children, .. }) => {
                append_bookmarks(&mut items, children, &mut { bookmarks::MAX_POPUP });
            }
            _ => return,
        }
        if items.is_empty() {
            menu.append(&MenuItem::new("（空白）", false, None)).ok();
        }
        for item in &items {
            menu.append(item.as_ref()).ok();
        }
        self.popup(&menu, x, y);
    }

    /// 書籤列放不下的項目，收進「»」選單。
    fn show_bookmark_overflow(&self, from: usize, x: f64, y: f64) {
        let menu = Menu::new();
        let bookmarks = self.bookmarks.borrow();
        let mut items = Vec::new();
        let mut budget = bookmarks::MAX_POPUP;
        append_bookmarks(&mut items, bookmarks.bar.get(from..).unwrap_or_default(), &mut budget);
        for item in &items {
            menu.append(item.as_ref()).ok();
        }
        if !bookmarks.other.is_empty() {
            menu.append(&muda::PredefinedMenuItem::separator()).ok();
            let sub = Submenu::new("其他書籤", true);
            let mut other = Vec::new();
            append_bookmarks(&mut other, &bookmarks.other, &mut budget);
            for item in &other {
                sub.append(item.as_ref()).ok();
            }
            menu.append(&sub).ok();
        }
        drop(bookmarks);
        self.popup(&menu, x, y);
    }

    fn set_bookmarks_bar(&mut self, show: bool) {
        self.settings.borrow_mut().show_bookmarks_bar = show;
        self.settings.borrow().save();
        self.app_menu.bookmarks_bar.set_checked(show);
        self.layout();
        self.sync();
    }

    // ---------- 密碼 ----------

    fn tab_by_webview(&self, ptr: usize) -> Option<usize> {
        self.tabs.iter().position(|t| {
            t.view
                .as_ref()
                .is_some_and(|v| Retained::as_ptr(&v.webview()) as usize == ptr)
        })
    }

    fn handle_password(&mut self, msg: passwords::Message) {
        let Some(i) = self.tab_by_webview(msg.webview) else { return };
        // 只在 HTTPS（或本機開發用的 http://localhost）提供密碼功能
        if !msg.secure {
            return;
        }
        let host = vault::normalize_host(&msg.host);
        match msg.kind {
            passwords::Kind::FormFound => {
                let accounts = vault::accounts(&host);
                let had = !self.tabs[i].saved_accounts.is_empty();
                self.tabs[i].saved_accounts = accounts;
                if !had && !self.tabs[i].saved_accounts.is_empty() && i == self.active {
                    self.toast(&format!("按網址列的鑰匙圖示，填入 {host} 的密碼"), None);
                }
                self.sync();
            }
            passwords::Kind::Username { account } => {
                if !account.is_empty() {
                    self.tabs[i].pending_username = Some((host, account));
                }
            }
            passwords::Kind::Submit { account, password } => {
                let ask = {
                    let settings = self.settings.borrow();
                    settings.offer_save_passwords && !settings.never_save_passwords.contains(&host)
                };
                if self.is_private() || password.is_empty() || !ask {
                    return;
                }
                // 分兩步登入：密碼頁沒有帳號欄位時，沿用上一步輸入的帳號
                let account = if account.is_empty() {
                    match &self.tabs[i].pending_username {
                        Some((h, a)) if *h == host => a.clone(),
                        _ => String::new(),
                    }
                } else {
                    account
                };
                let tab = self.tabs[i].id;
                // 同一次送出常會觸發好幾次（submit、Enter、click），內容一樣就不重複問；
                // 這個判斷要在讀鑰匙圈之前，免得一直跳授權視窗
                if let Some(p) = &self.pending_save {
                    if p.host == host && p.account == account && p.password == password {
                        return;
                    }
                }
                if self.dismissed == Some((tab, host.clone(), account.clone(), hash(&password))) {
                    return;
                }
                let update = match vault::compare(&host, &account, &password) {
                    vault::Known::Same => return,
                    vault::Known::New => false,
                    vault::Known::Changed => true,
                };
                self.pending_save = Some(PendingSave { tab, host, account, password, update });
                self.sync();
                if i == self.active && !self.tabs[i].auto_prompted {
                    self.tabs[i].auto_prompted = true;
                    self.prompt_save(tab);
                }
            }
        }
    }

    /// 請外框回報鑰匙圖示的位置，再在那裡彈出「儲存密碼」選單。
    fn prompt_save(&self, tab: u64) {
        let proxy = self.proxy.clone();
        let _ = self.chrome.evaluate_script_with_callback(
            "window.lumen ? lumen.anchor('key') : null",
            move |result| {
                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&result) {
                    if let (Some(x), Some(y)) = (v["x"].as_f64(), v["y"].as_f64()) {
                        let _ = proxy.send_event(UserEvent::SavePromptAt { tab, x, y });
                    }
                }
            },
        );
    }

    fn show_password_menu(&mut self, x: f64, y: f64) {
        use menu::id;
        let Some(tab) = self.tabs.get(self.active) else { return };
        let host = vault::normalize_host(&host_of(&tab.url));
        let menu = Menu::new();
        self.menu_accounts.clear();

        if let Some(p) = self.pending_save.as_ref().filter(|p| p.tab == tab.id) {
            let who = if p.account.is_empty() { "（沒有帳號名稱）".to_string() } else { p.account.clone() };
            let verb = if p.update { "更新" } else { "儲存" };
            menu.append(&MenuItem::new(format!("要{verb} {} 的密碼嗎？", p.host), false, None)).ok();
            menu.append(&MenuItem::with_id(id::PW_SAVE, format!("{verb}密碼：{who}"), true, None)).ok();
            menu.append(&MenuItem::with_id(id::PW_NEVER, "永不為此網站儲存", true, None)).ok();
            menu.append(&MenuItem::with_id(id::PW_DISMISS, "不要儲存", true, None)).ok();
            menu.append(&muda::PredefinedMenuItem::separator()).ok();
        }

        if tab.url.starts_with("https://") && !tab.saved_accounts.is_empty() {
            for account in &tab.saved_accounts {
                let i = self.menu_accounts.len();
                self.menu_accounts.push((host.clone(), account.clone()));
                let label = if account.is_empty() { "（沒有帳號名稱）" } else { account };
                menu.append(&MenuItem::with_id(format!("{}{i}", id::PW_FILL), format!("填入 {label}"), true, None)).ok();
            }
            menu.append(&muda::PredefinedMenuItem::separator()).ok();
        }

        let manage = Submenu::new("管理已儲存的密碼", true);
        let all = vault::all();
        if all.is_empty() {
            manage.append(&MenuItem::new("（還沒有儲存任何密碼）", false, None)).ok();
        }
        for entry in all {
            let i = self.menu_accounts.len();
            let label = format!("{} — {}", entry.host, if entry.account.is_empty() { "（無帳號）" } else { &entry.account });
            self.menu_accounts.push((entry.host, entry.account));
            // 刪除放在第二層，避免誤點就刪掉
            let item = Submenu::new(label, true);
            item.append(&MenuItem::with_id(format!("{}{i}", id::PW_DELETE), "刪除這組密碼", true, None)).ok();
            manage.append(&item).ok();
        }
        manage.append(&muda::PredefinedMenuItem::separator()).ok();
        manage.append(&MenuItem::with_id(id::PW_KEYCHAIN, "在「鑰匙圈存取」中查看", true, None)).ok();
        menu.append(&manage).ok();
        self.popup(&menu, x, y);
    }

    fn handle_password_menu(&mut self, menu_id: &str) {
        use menu::id;
        let account_at = |s: &Self, rest: &str| rest.parse::<usize>().ok().and_then(|i| s.menu_accounts.get(i).cloned());
        if let Some(rest) = menu_id.strip_prefix(id::PW_FILL) {
            if let Some((host, account)) = account_at(self, rest) {
                self.request_fill(&host, &account);
            }
            return;
        }
        if let Some(rest) = menu_id.strip_prefix(id::PW_DELETE) {
            if let Some((host, account)) = account_at(self, rest) {
                match vault::delete(&host, &account) {
                    Ok(()) => self.toast(&format!("已刪除 {host} 的 {account}"), None),
                    Err(e) => self.toast(&format!("刪除失敗：{e}"), None),
                }
                self.refresh_saved_accounts();
            }
            return;
        }
        match menu_id {
            id::PW_SAVE => {
                if let Some(p) = self.pending_save.take() {
                    match vault::set(&p.host, &p.account, &p.password) {
                        Ok(()) => self.toast(&format!("已把 {} 的密碼存進鑰匙圈", p.host), None),
                        Err(e) => self.toast(&format!("儲存失敗：{e}"), None),
                    }
                    self.refresh_saved_accounts();
                }
            }
            id::PW_NEVER => {
                if let Some(p) = self.pending_save.take() {
                    let mut settings = self.settings.borrow_mut();
                    if !settings.never_save_passwords.contains(&p.host) {
                        settings.never_save_passwords.push(p.host);
                        settings.save();
                    }
                }
                self.sync();
            }
            id::PW_DISMISS => {
                if let Some(p) = self.pending_save.take() {
                    self.dismissed = Some((p.tab, p.host, p.account, hash(&p.password)));
                }
                self.sync();
            }
            id::PW_KEYCHAIN => {
                let _ = std::process::Command::new("open").arg("-b").arg("com.apple.keychainaccess").spawn();
            }
            _ => {}
        }
    }

    fn refresh_saved_accounts(&mut self) {
        for tab in &mut self.tabs {
            if tab.url.starts_with("https://") && tab.view.is_some() {
                tab.saved_accounts = vault::accounts(&host_of(&tab.url));
            }
        }
        self.sync();
    }

    fn request_fill(&mut self, host: &str, account: &str) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let tab_id = tab.id;
        if self.last_auth.get().is_some_and(|t| t.elapsed() < AUTH_REUSE) {
            self.fill_now(tab_id, host, account);
            return;
        }
        if self.auth_in_flight.get() {
            return;
        }
        self.auth_in_flight.set(true);
        let proxy = self.proxy.clone();
        let (host, account) = (host.to_string(), account.to_string());
        let reason = format!("填入 {host} 的密碼");
        passwords::authenticate(&reason, move |ok| {
            let _ = proxy.send_event(UserEvent::Auth { ok, tab: tab_id, host: host.clone(), account: account.clone() });
        });
    }

    /// 驗證通過後才真的取密碼。填入前再確認分頁還停在同一個網站，
    /// 避免驗證期間頁面跳到別的網站，把密碼填給錯的人。
    fn fill_now(&mut self, tab_id: u64, host: &str, account: &str) {
        let Some(i) = self.tab_index(tab_id) else { return };
        let url = self.tabs[i].url.clone();
        if !url.starts_with("https://") || vault::normalize_host(&host_of(&url)) != vault::normalize_host(host) {
            self.toast("頁面已經換到別的網站，沒有填入", None);
            return;
        }
        let Some(password) = vault::get(host, account) else {
            self.toast("讀不到鑰匙圈裡的密碼（可能沒有允許存取）", None);
            return;
        };
        // 讀鑰匙圈可能卡住好幾秒（授權視窗），讀完再檢查一次；
        // 真正的把關在 passwords::fill 的 JS 裡，和填入在同一份文件裡完成。
        let Some(i) = self.tab_index(tab_id) else { return };
        if vault::normalize_host(&host_of(&self.tabs[i].url)) != vault::normalize_host(host) {
            return;
        }
        let (Some(view), Some(mtm)) = (self.tabs[i].view.as_ref(), MainThreadMarker::new()) else { return };
        passwords::fill(&view.webview(), host, account, &password, mtm);
    }

    // ---------- 頁內尋找 ----------

    fn open_find(&mut self) {
        if !self.find_open {
            self.find_open = true;
            self.layout();
        }
        let _ = self.chrome.focus();
        let _ = self.chrome.evaluate_script("window.lumen && lumen.openFind()");
    }

    fn close_find(&mut self) {
        if !self.find_open {
            return;
        }
        self.find_open = false;
        self.find_seq += 1; // 還在路上的結果不用再顯示
        self.layout();
        let _ = self.chrome.evaluate_script("window.lumen && lumen.closeFind()");
        if let Some(view) = self.active_view() {
            let _ = view.focus();
        }
    }

    /// 在作用中分頁尋找，找到的文字會被選取並捲到看得見的地方。`incremental` 是
    /// 邊打字邊找：WebKit 預設從目前選取範圍「之後」找起，所以先把選取範圍收到開頭，
    /// 多打一個字時才會留在同一處，而不是跳到下一個符合的地方。
    fn find(&mut self, text: &str, backwards: bool, incremental: bool) {
        self.find_query = text.to_string();
        self.find_seq += 1;
        let seq = self.find_seq;
        if text.is_empty() {
            self.show_find_result(true, None);
            return;
        }
        let (Some(view), Some(mtm)) = (self.active_view(), MainThreadMarker::new()) else {
            self.show_find_result(true, None);
            return;
        };
        if incremental {
            let _ = view.evaluate_script("try { getSelection().collapseToStart() } catch (_) {}");
        }
        let proxy = self.proxy.clone();
        let done = RcBlock::new(move |result: NonNull<WKFindResult>| {
            let found = unsafe { result.as_ref().matchFound() };
            let _ = proxy.send_event(UserEvent::FindResult { seq, found });
        });
        unsafe {
            let config = WKFindConfiguration::new(mtm);
            config.setBackwards(backwards);
            config.setWraps(true);
            view.webview()
                .findString_withConfiguration_completionHandler(&NSString::from_str(text), Some(&config), &done);
        }
    }

    fn find_again(&mut self, backwards: bool) {
        if self.find_query.is_empty() {
            self.open_find();
        } else {
            let query = self.find_query.clone();
            self.find(&query, backwards, false);
        }
    }

    fn show_find_result(&self, found: bool, count: Option<find::Count>) {
        let _ = self
            .chrome
            .evaluate_script(&format!("window.lumen && lumen.findResult({found}, {})", json!(count)));
    }

    /// WebKit 找到了，接著數第幾個／共幾個。
    fn count_matches(&self) {
        // 先不給數字，外框會留著舊的一小段時間等新的，連續按下一個時才不會閃
        let _ = self.chrome.evaluate_script("window.lumen && lumen.findResult(true)");
        let (Some(view), Some(mtm)) = (self.active_view(), MainThreadMarker::new()) else { return };
        let (seq, proxy) = (self.find_seq, self.proxy.clone());
        find::count(&view.webview(), seq, &self.find_query, mtm, move |count| {
            let _ = proxy.send_event(UserEvent::FindCount { seq, count });
        });
    }

    // ---------- 網頁對話框 ----------

    fn ns_window(&self) -> &NSWindow {
        unsafe { &*(self.window.ns_window() as *const NSWindow) }
    }

    /// 只有使用者正在看的分頁可以跳對話框，而且一個視窗一次一個。背景分頁、使用者已經選了
    /// 不要再顯示的、或畫面上已經有對話框時，直接當成按了取消（和沒有對話框時的
    /// 行為一樣），不讓網頁搶走畫面。
    fn handle_dialog(&mut self, req: dialogs::Request) {
        let busy = dialogs::is_open_for(|webview| self.tab_by_webview(webview).is_some())
            || bookmark_dialogs::is_open(self.ns_window());
        let shown_in = self
            .tab_by_webview(req.webview)
            .filter(|i| *i == self.active && !self.tabs[*i].dialogs_blocked && !busy);
        let (Some(i), Some(mtm)) = (shown_in, MainThreadMarker::new()) else {
            dialogs::answer(req.id, false, None);
            return;
        };
        self.tabs[i].dialogs_shown += 1;
        let offer_block = self.tabs[i].dialogs_shown > 1;
        let tab = self.tabs[i].id;
        let proxy = self.proxy.clone();
        dialogs::present(self.ns_window(), req, offer_block, mtm, move |block| {
            if block {
                let _ = proxy.send_event(UserEvent::DialogsBlocked { tab });
            }
        });
    }

    // ---------- 內部頁面（歷程記錄、下載項目） ----------

    /// 內部頁面已經開著就切過去，否則開新分頁。
    fn show_page(&mut self, url: &str) {
        match self.tabs.iter().position(|t| t.url == url) {
            Some(i) => self.select(i),
            None => self.new_tab(url, true),
        }
    }

    fn handle_internal(&mut self, req: internal::Request) {
        if req.page == "/settings" {
            return self.handle_settings(req);
        }
        if req.page == "/extensions" {
            return self.handle_extensions_page(req);
        }
        let cmd = req.body["cmd"].as_str().unwrap_or_default();
        let reply = match (req.page.as_str(), cmd) {
            ("/history", _) => {
                let out = self.history.borrow_mut().handle(cmd, &req.body, host_of);
                if out.changed {
                    // 「重新開啟已關閉的分頁」也是瀏覽紀錄的一部分。它沒有記時間，依時間清除時全部清掉
                    if cmd == "clear" {
                        self.closed.borrow_mut().forget(None);
                    }
                    out.gone.iter().for_each(|url| self.closed.borrow_mut().forget(Some(url)));
                    self.refresh_closed_menu();
                    self.update_newtab_data();
                }
                out.reply
            }
            ("/downloads", "list") => self.download_list(),
            // 頁面只給編號，路徑一律用我們自己的紀錄
            ("/downloads", "cancel") => {
                let id = req.body["id"].as_u64().unwrap_or_default();
                let canceled = downloads::cancel(id);
                if canceled {
                    self.downloads.borrow_mut().update(id, DownloadState::Canceled, 0, "");
                    self.downloads.borrow().save();
                    self.push_downloads();
                }
                json!({ "ok": canceled })
            }
            ("/downloads", "pause") => {
                downloads::pause(req.body["id"].as_u64().unwrap_or_default());
                json!({ "ok": true })
            }
            ("/downloads", "resume") => {
                let id = req.body["id"].as_u64().unwrap_or_default();
                let ours = self.downloads.borrow().get(id).is_some_and(|d| d.private == self.is_private());
                if let (true, Some(view)) = (ours, self.active_view()) {
                    downloads::resume(id, &view.webview());
                }
                json!({ "ok": true })
            }
            ("/downloads", "retry") => {
                let id = req.body["id"].as_u64().unwrap_or_default();
                let source = self
                    .downloads
                    .borrow()
                    .get(id)
                    .filter(|d| can_retry(d) && d.private == self.is_private())
                    .map(|d| d.source.clone());
                if let (Some(source), Some(view)) = (source, self.active_view()) {
                    downloads::retry(id, &source, &view.webview());
                }
                json!({ "ok": true })
            }
            ("/downloads", "reveal") => {
                let id = req.body["id"].as_u64().unwrap_or_default();
                let path = self.downloads.borrow().get(id).map(|d| d.path.clone());
                if let Some(path) = &path {
                    reveal(path);
                }
                json!({ "ok": path.is_some() })
            }
            ("/downloads", "remove") => {
                let id = req.body["id"].as_u64().unwrap_or_default();
                let removed = self.downloads.borrow_mut().remove(id);
                if removed {
                    downloads::forget(id);
                    self.downloads.borrow().save();
                }
                json!({ "ok": removed })
            }
            ("/downloads", "clear") => {
                let mut downloads = self.downloads.borrow_mut();
                for d in downloads.items.iter().filter(|d| !d.state.is_open()) {
                    downloads::forget(d.id);
                }
                downloads.clear();
                downloads.save();
                json!({ "ok": true })
            }
            ("/bookmarks", _) => self.bookmarks_request(&req.body),
            _ => serde_json::Value::Null,
        };
        internal::reply(req.id, &reply.to_string());
    }

    // ---------- 下載 ----------

    /// 給下載項目頁的清單，新的在前。
    fn download_list(&self) -> serde_json::Value {
        let items: Vec<_> = self
            .downloads
            .borrow()
            .items
            .iter()
            .rev()
            .map(|d| {
                let (received, total) = downloads::progress(d.id).unwrap_or((d.size, None));
                // 另一種視窗的下載不能在這裡繼續，cookie 會混在一起
                let ours = d.private == self.is_private();
                json!({
                    "id": d.id,
                    "name": file_name(&d.path),
                    "source": if d.private && !ours { "" } else { &d.source },
                    "private": d.private,
                    "state": d.state,
                    "started": d.started,
                    "received": received,
                    "total": total,
                    "error": d.error,
                    "exists": d.path.exists(),
                    "canPause": downloads::can_pause_now(d.id),
                    "canResume": ours && downloads::can_resume(d.id),
                    "canRetry": ours && can_retry(d),
                })
            })
            .collect();
        json!({ "items": items })
    }

    /// 更新工具列的下載按鈕。
    fn push_downloads(&self) {
        let state = json!({
            "show": self.downloads_used.get(),
            "active": downloads::active_count(),
            "fraction": downloads::overall(),
        });
        let _ = self.chrome.evaluate_script(&format!("window.lumen && lumen.downloads({state})"));
    }

    fn handle_download(&mut self, event: downloads::Event) {
        match event {
            downloads::Event::Started { id, url, path, replaces, moved, private } => {
                let note = if moved { "找不到你選的資料夾，改存到系統的下載資料夾" } else { "開始下載" };
                self.toast(&format!("{note}：{}", file_name(&path)), None);
                // 重新下載：新的取代原本失敗或取消的那筆
                let mut downloads = self.downloads.borrow_mut();
                if let Some(old) = replaces
                    && downloads.remove(old)
                {
                    downloads::forget(old);
                }
                downloads.start(id, &url, path, private);
                self.downloads_used.set(true);
            }
            downloads::Event::Paused { id } => {
                self.downloads.borrow_mut().update(id, DownloadState::Paused, 0, "");
            }
            downloads::Event::Resumed { id } => {
                self.downloads.borrow_mut().update(id, DownloadState::Active, 0, "");
            }
            downloads::Event::Finished { id } => {
                let path = self.downloads.borrow().get(id).map(|d| d.path.clone());
                let Some(path) = path else { return };
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                self.downloads.borrow_mut().update(id, DownloadState::Done, size, "");
                self.toast(
                    &format!("下載完成：{}（按一下顯示）", file_name(&path)),
                    Some(&path.to_string_lossy()),
                );
            }
            downloads::Event::Failed { id, error } => {
                let name = id.and_then(|id| self.downloads.borrow().get(id).map(|d| file_name(&d.path)));
                self.toast(&format!("下載失敗：{}", name.as_deref().unwrap_or(&error)), None);
                if let Some(id) = id {
                    self.downloads.borrow_mut().update(id, DownloadState::Failed, 0, &error);
                }
            }
        }
        self.downloads.borrow().save();
        self.push_downloads();
    }

    // ---------- 預設瀏覽器 ----------

    /// 別的 App 請 Lumen 開的網址，每個開一個新分頁。
    fn open_external(&mut self, urls: &[String]) {
        for url in urls.iter().filter(|u| default_browser::accepts(u)) {
            self.new_tab(url, true);
        }
        self.window.set_focus();
    }

    fn make_default_browser(&self) {
        if !default_browser::in_bundle() {
            self.toast("要先打包成 Lumen.app 才能設為預設瀏覽器（scripts/bundle.sh --install）", None);
        } else if default_browser::is_default() {
            self.toast("Lumen 已經是預設瀏覽器", None);
        } else {
            let proxy = self.proxy.clone();
            default_browser::set_default(move |result| {
                let _ = proxy.send_event(UserEvent::DefaultBrowser(result));
            });
        }
    }

    /// 使用者要結束（⌘Q、選單、關視窗）。還有下載沒完成就先問。
    fn request_quit(&mut self) {
        // 詢問儲存位置的面板開著時，確認視窗會排在它後面，看起來就像按了沒反應
        downloads::dismiss_asking();
        let open = self.downloads.borrow().items.iter().filter(|d| d.state.is_open()).count();
        let (true, Some(mtm)) = (open > 0, MainThreadMarker::new()) else {
            self.quitting.set(true);
            return;
        };
        // 網頁的對話框開著時，確認視窗會排在它後面，等於網頁能擋住結束，所以先收掉
        if let Some(view) = self.active_view() {
            dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
        }
        bookmark_dialogs::cancel(self.ns_window());
        let proxy = self.proxy.clone();
        dialogs::confirm_quit(self.ns_window(), open, mtm, move || {
            let _ = proxy.send_event(UserEvent::Quit);
        });
    }

    // ---------- AI agent 橋接 ----------

    fn set_agent_bridge(&mut self, on: bool) {
        if on {
            let proxy = self.proxy.clone();
            match agent::Bridge::start(move |req| proxy.send_event(UserEvent::Agent(req)).is_ok()) {
                Ok(bridge) => {
                    *self.agent_bridge.borrow_mut() = Some(bridge);
                    self.toast("已允許 AI agent 讀取分頁內容", None);
                }
                Err(e) => {
                    self.toast(&format!("無法開啟 AI agent 橋接：{e}"), None);
                    return;
                }
            }
        } else if self.agent_bridge.take().is_some() {
            self.toast("已關閉 AI agent 橋接", None);
        }
        let mut settings = self.settings.borrow_mut();
        if settings.agent_bridge != on {
            settings.agent_bridge = on;
            settings.save();
        }
    }

    // ---------- 和外框溝通 ----------

    fn toast(&self, text: &str, reveal: Option<&str>) {
        let payload = json!({ "text": text, "reveal": reveal });
        let _ = self.chrome.evaluate_script(&format!("window.lumen && lumen.toast({payload})"));
    }

    fn sync(&self) {
        let tabs: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .map(|(i, t)| {
                json!({
                    "id": t.id,
                    "title": if t.title.is_empty() { t.url.clone() } else { t.title.clone() },
                    "loading": t.loading,
                    "favicon": t.favicon,
                    "newtab": t.url == ui::NEWTAB_URL,
                    "pinned": t.pinned,
                    "muted": t.muted,
                    "playing": t.playing,
                    "capture": self.capture_state(i) != (false, false),
                })
            })
            .collect();
        let bar: Vec<_> = self
            .bookmarks
            .borrow()
            .bar
            .iter()
            .take(bookmarks::MAX_BAR)
            .map(|b| match b {
                Bookmark::Url { title, url } => json!({ "type": "url", "title": title, "url": url }),
                Bookmark::Folder { title, .. } => json!({ "type": "folder", "title": title }),
            })
            .collect();
        let tab = self.tabs.get(self.active);
        let url = tab.map(|t| t.url.clone()).unwrap_or_default();
        let view = self.active_view();
        let (camera, microphone) = self.capture_state(self.active);
        let state = json!({
            "tabs": tabs,
            "active": self.active,
            "url": if url == ui::NEWTAB_URL { String::new() } else { url.clone() },
            "secure": url.starts_with("https://") && !tab.is_some_and(|t| t.page.failed),
            "canBack": view.and_then(|v| v.can_go_back().ok()).unwrap_or(false),
            "canForward": view.and_then(|v| v.can_go_forward().ok()).unwrap_or(false),
            "loading": tab.map(|t| t.loading).unwrap_or(false),
            "bookmarked": self.bookmarks.borrow().contains(&url),
            "bookmarkable": is_web(&url),
            "bar": bar,
            "bookmarksRev": *self.bm.rev.borrow(),
            "engine": search::current().0,
            "hasOther": !self.bookmarks.borrow().other.is_empty(),
            "showBar": self.settings.borrow().show_bookmarks_bar,
            "zoom": tab.map_or(100.0, |t| (t.zoom * 100.0).round()),
            "shields": {
                "on": self.shields_on_for(&url),
                "ready": shields::is_ready(),
                "applicable": is_web(&url),
            },
            "passwords": {
                "available": tab.is_some_and(|t| !t.saved_accounts.is_empty() && url.starts_with("https://")),
                "pending": tab.is_some_and(|t| self.pending_save.as_ref().is_some_and(|p| p.tab == t.id)),
            },
            "capture": { "camera": camera, "microphone": microphone },
            "fullscreen": self.window.fullscreen().is_some(),
            "store": self.store_state(),
        });
        let _ = self.chrome.evaluate_script(&format!("window.lumen && lumen.update({state})"));
        let title = tab
            .map(|t| if t.title.is_empty() { "Lumen".to_string() } else { t.title.clone() })
            .unwrap_or_else(|| "Lumen".into());
        self.window.set_title(&title);
    }

    fn update_newtab_data(&self) {
        // 同一個網站只留造訪最多的那一頁
        let mut seen = std::collections::HashSet::new();
        let history = self.history.borrow();
        let top: Vec<_> = history
            .top(40)
            .into_iter()
            .filter(|(url, _)| !search::is_results_page(url))
            .filter(|(url, _)| seen.insert(host_of(url)))
            .take(8)
            .map(|(url, v)| json!({ "url": url, "title": v.title }))
            .collect();
        let (engine, template) = search::current();
        let data = json!({
            "search": { "name": engine, "template": template },
            "topSites": top,
            "rules": shields::rule_count(),
            "shieldsReady": shields::is_ready(),
            "shieldsOn": self.settings.borrow().shields,
            "sites": history.entries.len(),
        });
        if let Ok(mut d) = ui::NEWTAB_DATA.lock() {
            *d = data.to_string();
        }
    }

    /// 這個視窗要存進工作階段的內容。
    fn session(&self) -> Session {
        let mut session = Session { frame: Some(self.frame()), ..Session::default() };
        for (i, t) in self.tabs.iter().enumerate() {
            // 內部頁面平常不還原，但使用者特地釘選的要留著
            if !(is_web(&t.url) || t.url == ui::NEWTAB_URL || (t.pinned && t.url.starts_with("lumen://app/"))) {
                continue;
            }
            // 作用中分頁的索引要對應「過濾後」的清單
            if i == self.active {
                session.active = session.tabs.len();
            }
            session.tabs.push(SavedTab {
                url: t.url.clone(),
                title: t.title.clone(),
                pinned: t.pinned,
                muted: t.muted,
            });
        }
        session
    }

    /// 定期工作：釋放太久沒用的分頁。
    fn housekeeping(&self) {
        let discard_after = self.settings.borrow().discard_after();
        for (i, tab) in self.tabs.iter().enumerate() {
            if i == self.active || tab.view.is_none() || tab.playing || tab.last_active.elapsed() < discard_after {
                continue;
            }
            let proxy = self.proxy.clone();
            let id = tab.id;
            if let Some(view) = &tab.view {
                page::run_quietly(&view.webview(), MEDIA_JS, move |result| {
                    let _ = proxy.send_event(UserEvent::MediaCheck {
                        tab: id,
                        playing: result.trim() == "true",
                    });
                });
            }
        }
    }

    // ---------- 事件處理 ----------

    fn handle_ipc(&mut self, raw: &str) {
        let Ok(msg) = serde_json::from_str::<Ipc>(raw) else { return };
        match msg.cmd.as_str() {
            "ready" => {
                self.extensions_shown.take();
                self.sync();
                self.push_downloads();
                if self.tabs.get(self.active).is_some_and(|t| t.url == ui::NEWTAB_URL) {
                    self.focus_omnibox();
                }
            }
            "newTab" => self.new_tab(ui::NEWTAB_URL, true),
            "selectTab" => {
                if let Some(i) = self.tab_index(msg.id) {
                    self.select(i);
                }
            }
            "closeTab" => {
                if let Some(i) = self.tab_index(msg.id) {
                    self.request_close(i);
                }
            }
            "moveTab" => self.move_tab(msg.id, msg.to),
            "navigate" => self.navigate(&msg.text, msg.new_tab),
            "back" => {
                if let Some(v) = self.active_view() {
                    let _ = v.go_back();
                }
            }
            "forward" => {
                if let Some(v) = self.active_view() {
                    let _ = v.go_forward();
                }
            }
            "reload" => self.reload(false),
            "stop" => {
                if let Some(v) = self.active_view() {
                    unsafe { v.webview().stopLoading() };
                }
                self.refresh_loading();
                self.sync();
            }
            "focusPage" => {
                if let Some(v) = self.active_view() {
                    let _ = v.focus();
                }
            }
            "bookmarkStar" => self.bookmark_star(msg.x, msg.y),
            "bookmarkContext" => self.show_bookmark_context(&msg.rev, &msg.path, msg.x, msg.y),
            "bookmarkMove" => self.move_on_bar(&msg.rev, &msg.path, &msg.parent, msg.to),
            "bookmarkDrop" => self.drop_on_bar(&msg.rev, &msg.text, &msg.parent, msg.to),
            "bookmarkUndo" => self.undo_bookmarks(),
            "bookmarkImport" => self.handle_bookmark_menu(menu::id::BM_IMPORT),
            "passwords" => self.show_password_menu(msg.x, msg.y),
            "capture" => self.show_capture_menu(msg.x, msg.y),
            "find" => self.find(&msg.text, msg.back, msg.incremental),
            "findClose" => self.close_find(),
            "openBookmark" => self.open_bookmark(&msg.text, msg.new_tab),
            "bookmarkFolder" => self.show_bookmark_folder(&msg.path, msg.x, msg.y),
            "bookmarkOverflow" => self.show_bookmark_overflow(msg.from, msg.x, msg.y),
            "shields" => {
                let url = self.tabs.get(self.active).map(|t| t.url.clone()).unwrap_or_default();
                let host = if is_web(&url) { host_of(&url) } else { String::new() };
                let m = if self.settings.borrow().shields {
                    let on = self.shields_on_for(&url);
                    menu::build_shields_menu(&host, on, shields::rule_count(), shields::is_ready())
                } else {
                    menu::build_shields_off_menu()
                };
                self.popup(&m, msg.x, msg.y);
            }
            "menu" => {
                let m = menu::build_main_menu(self.settings.borrow().show_bookmarks_bar, self.agent_bridge.borrow().is_some());
                self.popup(&m, msg.x, msg.y);
            }
            "extension" => self.press_extension(&msg.text),
            "extensionMenu" => self.show_extension_menu(&msg.text, msg.x, msg.y),
            "extensions" => self.show_extensions_menu(msg.x, msg.y),
            "extensionInstall" => self.install_from_store(),
            "drag" => {
                let _ = self.window.drag_window();
            }
            "zoomWindow" => {
                self.window.set_maximized(!self.window.is_maximized());
            }
            "downloads" => self.show_page(ui::DOWNLOADS_URL),
            "reveal" => reveal(std::path::Path::new(&msg.path)),
            _ => drop(self.handle_omnibox_ipc(&msg) || self.handle_tab_ipc(&msg)),
        }
    }

    fn handle_menu(&mut self, id: &str) {
        use menu::id;
        if let Some(url) = id.strip_prefix(id::BOOKMARK) {
            self.open_bookmark(url, false);
            return;
        }
        if id.starts_with(id::BM_PREFIX) {
            self.handle_bookmark_menu(id);
            return;
        }
        if id.starts_with(id::EXT_PREFIX) {
            self.handle_extension_menu(id);
            return;
        }
        if id.starts_with(id::PW_PREFIX) {
            self.handle_password_menu(id);
            return;
        }
        if self.handle_tab_menu(id) {
            return;
        }
        if id.starts_with(id::CAPTURE_PREFIX) {
            self.handle_capture_menu(id);
            return;
        }
        if let Some(n) = id.strip_prefix(id::SELECT_TAB).and_then(|n| n.parse::<usize>().ok()) {
            let idx = if n == 9 { self.tabs.len() - 1 } else { n - 1 };
            self.select(idx);
            return;
        }
        let count = self.tabs.len();
        match id {
            id::NEW_TAB => self.new_tab(ui::NEWTAB_URL, true),
            id::NEW_WINDOW => {
                let _ = self.proxy.send_event(UserEvent::NewWindow { private: false });
            }
            id::NEW_PRIVATE_WINDOW => {
                let _ = self.proxy.send_event(UserEvent::NewWindow { private: true });
            }
            id::CLOSE_WINDOW if !self.may_close_window() => {}
            id::CLOSE_WINDOW => {
                let _ = self.proxy.send_event(UserEvent::CloseWindow(self.window.id()));
            }
            id::MOVE_TAB => {
                if let (true, Some(tab)) = (count > 1, self.tabs.get(self.active)) {
                    let _ = self.proxy.send_event(UserEvent::MoveTabToWindow { tab: tab.id });
                } else {
                    self.toast("這個視窗只有這個分頁", None);
                }
            }
            id::REOPEN_TAB => self.reopen_closed(None),
            id::CLOSE_TAB => self.request_close(self.active),
            id::OPEN_LOCATION => self.focus_omnibox(),
            id::SEARCH_TABS => self.open_tab_search(),
            id::FIND => self.open_find(),
            id::FIND_NEXT => self.find_again(false),
            id::FIND_PREV => self.find_again(true),
            id::HISTORY => self.show_page(ui::HISTORY_URL),
            id::DOWNLOADS => self.show_page(ui::DOWNLOADS_URL),
            id::SETTINGS => self.open_settings(""),
            id::SHIELDS_SETTINGS => self.open_settings("shields"),
            id::QUIT => self.request_quit(),
            id::DEFAULT_BROWSER => self.make_default_browser(),
            id::PRINT => self.print_active(),
            id::SAVE_AS => self.save_page(false),
            id::SAVE_PDF => self.save_page(true),
            id::RELOAD => self.reload(false),
            id::HARD_RELOAD => self.reload(true),
            id::ZOOM_IN => self.set_zoom(None, 0.1),
            id::ZOOM_OUT => self.set_zoom(None, -0.1),
            id::ZOOM_RESET => self.set_zoom(Some(1.0), 0.0),
            id::TOGGLE_BAR => {
                let show = !self.settings.borrow().show_bookmarks_bar;
                self.set_bookmarks_bar(show)
            }
            id::AGENT_BRIDGE => {
                let on = self.agent_bridge.borrow().is_none();
                self.set_agent_bridge(on)
            }
            id::DEVTOOLS => {
                if let Some(v) = self.active_view() {
                    v.open_devtools();
                }
            }
            id::BACK => {
                if let Some(v) = self.active_view() {
                    let _ = v.go_back();
                }
            }
            id::FORWARD => {
                if let Some(v) = self.active_view() {
                    let _ = v.go_forward();
                }
            }
            id::HOME => {
                let url = self.settings.borrow().home_page().to_string();
                self.navigate(&url, false);
            }
            // 選單要彈在星號下面，所以請外框代按
            id::BOOKMARK_PAGE => drop(self.chrome.evaluate_script("window.lumen && lumen.star()")),
            id::NEXT_TAB | id::NEXT_TAB_ALT => self.select((self.active + 1) % count),
            id::PREV_TAB | id::PREV_TAB_ALT => self.select((self.active + count - 1) % count),
            id::SHIELDS_TOGGLE => self.toggle_shields_for_active(),
            _ => {}
        }
    }

    fn handle(&mut self, event: UserEvent) {
        match event {
            UserEvent::ChromeIpc { body, .. } => self.handle_ipc(&body),
            UserEvent::Menu(id) => self.handle_menu(id.as_ref()),
            UserEvent::PageLoad { tab, started, url } => {
                let Some(i) = self.tab_index(tab) else { return };
                let shown = self.tabs[i].view.as_ref().and_then(|v| navigation::shown(&v.webview()));
                let failed = shown.as_ref().is_some_and(|s| s.failed);
                let real_url = shown.map_or(url, |s| s.url);
                self.tabs[i].page.failed = failed;
                if !failed {
                    self.tabs[i].page.crashed = None;
                }
                if started {
                    self.tabs[i].state = None;
                    let new_site = host_of(&real_url) != host_of(&self.tabs[i].url);
                    if new_site {
                        self.tabs[i].favicon = None;
                        self.tabs[i].saved_accounts.clear();
                        // 「不要再顯示」只在換網站時解除；網頁自己重新載入不算，
                        // 否則它重載一次就能繼續跳
                        self.tabs[i].dialogs_shown = 0;
                        self.tabs[i].dialogs_blocked = false;
                        self.site_changed(i);
                    }
                    self.tabs[i].auto_prompted = false;
                    let tab_id = self.tabs[i].id;
                    let new_host = vault::normalize_host(&host_of(&real_url));
                    if self.pending_save.as_ref().is_some_and(|p| p.tab == tab_id && p.host != new_host) {
                        self.pending_save = None;
                    }
                    if i == self.active && self.find_open {
                        // 換頁了，上一頁的結果不適用
                        self.find_seq += 1;
                        self.show_find_result(true, None);
                    }
                    self.tabs[i].loading = true;
                    self.tabs[i].url = real_url.clone();
                    self.refresh_zoom(i, new_site);
                    if let Some(view) = &self.tabs[i].view {
                        self.apply_shields_to(view, &real_url);
                    }
                } else {
                    self.tabs[i].loading = false;
                    self.tabs[i].url = real_url.clone();
                    let title = self.tabs[i].title.clone();
                    // 沒打開的網頁不算去過，也沒有圖示和密碼欄位
                    if failed {
                        self.tabs[i].favicon = None;
                        self.tabs[i].saved_accounts.clear();
                    } else {
                        let reloaded = self.tabs[i].visited == real_url;
                        self.tabs[i].visited = real_url.clone();
                        if !self.is_private() {
                            self.history.borrow_mut().record(&real_url, &title, reloaded);
                        }
                    }
                    if is_web(&real_url) && !failed {
                        let proxy = self.proxy.clone();
                        if let Some(view) = &self.tabs[i].view {
                            page::run_quietly(&view.webview(), FAVICON_JS, move |result| {
                                let url = serde_json::from_str::<String>(&result).ok();
                                let _ = proxy.send_event(UserEvent::Favicon { tab, url });
                            });
                        }
                    }
                    self.update_newtab_data();
                }
                self.sync();
            }
            UserEvent::Title { tab, title } => {
                let Some(i) = self.tab_index(tab) else { return };
                // 單頁應用程式換頁不會觸發 page load，靠標題變化順便更新網址
                if let Some(shown) = self.tabs[i].view.as_ref().and_then(|v| navigation::shown(&v.webview())) {
                    self.tabs[i].url = shown.url;
                    self.tabs[i].page.failed = shown.failed;
                }
                self.tabs[i].title = title.clone();
                let url = self.tabs[i].url.clone();
                if !self.is_private() && !self.tabs[i].page.failed {
                    self.history.borrow_mut().set_title(&url, &title);
                }
                self.sync();
            }
            UserEvent::Adopt => self.adopt_pending(),
            UserEvent::Favicon { tab, url } => {
                if let Some(i) = self.tab_index(tab) {
                    self.tabs[i].favicon = url;
                    self.sync();
                }
            }
            UserEvent::MediaCheck { tab, playing } => {
                if playing {
                    return;
                }
                if let Some(i) = self.tab_index(tab) {
                    let discard_after = self.settings.borrow().discard_after();
                    if i != self.active && self.tabs[i].last_active.elapsed() >= discard_after {
                        self.discard_tab(i);
                    }
                }
            }
            UserEvent::Audio { tab } => self.refresh_audio(tab),
            UserEvent::ShieldsReady => {
                self.reapply_shields_all();
                self.update_newtab_data();
                self.sync();
            }
            UserEvent::Password(msg) => self.handle_password(msg),
            UserEvent::Internal(req) => self.handle_internal(req),
            UserEvent::Dialog(req) => self.handle_dialog(req),
            UserEvent::DialogsBlocked { tab } => {
                if let Some(i) = self.tab_index(tab) {
                    self.tabs[i].dialogs_blocked = true;
                    self.toast("已停止顯示這個網頁的對話框（按重新載入可恢復）", None);
                }
            }
            UserEvent::FindResult { seq, found } => {
                if seq != self.find_seq {
                    return;
                }
                if self.find_open && found {
                    self.count_matches();
                } else if self.find_open {
                    self.show_find_result(false, None);
                } else if !found {
                    // 尋找列關著時按 ⌘G：沒有地方顯示結果，改用提示訊息
                    self.toast(&format!("找不到「{}」", self.find_query), None);
                }
            }
            UserEvent::FindCount { seq, count } => {
                if seq == self.find_seq && self.find_open {
                    self.show_find_result(true, count);
                }
            }
            UserEvent::SavePromptAt { tab, x, y } => {
                if self.tabs.get(self.active).is_some_and(|t| t.id == tab) {
                    self.show_password_menu(x, y);
                }
            }
            UserEvent::Auth { ok, tab, host, account } => {
                self.auth_in_flight.set(false);
                if ok {
                    self.last_auth.set(Some(Instant::now()));
                    self.fill_now(tab, &host, &account);
                } else {
                    self.toast("驗證未通過，沒有填入密碼", None);
                }
            }
            UserEvent::Page(event) => self.handle_page(event),
            UserEvent::Download(event) => self.handle_download(event),
            UserEvent::Bookmark { event, .. } => self.handle_bookmark_event(event),
            UserEvent::Quit => self.quitting.set(true),
            UserEvent::DefaultBrowser(Ok(())) => {
                self.toast("Lumen 現在是預設瀏覽器", None);
                self.refresh_settings_page();
            }
            UserEvent::DefaultBrowser(Err(e)) => self.toast(&format!("沒有設為預設瀏覽器：{e}"), None),
            UserEvent::DownloadFolder(path) => self.set_download_folder(Some(path)),
            UserEvent::SettingsReply { id, extra } => self.reply_settings(id, Ok(extra)),
            // App 自己處理，不會送到視窗
            UserEvent::NewWindow { .. }
            | UserEvent::CloseWindow(_)
            | UserEvent::MoveTabToWindow { .. }
            | UserEvent::OpenUrls(_)
            | UserEvent::Omnibox(_)
            | UserEvent::ShowTab(_)
            | UserEvent::Extension(_)
            | UserEvent::Agent(_) => {}
            UserEvent::ShieldsUpdated(_) | UserEvent::ShieldsLoaded(_) | UserEvent::ShieldsMissing => {}
            #[cfg(feature = "selftest")]
            UserEvent::SelfTest(_) => {}
        }
    }
}

fn main() {
    // 更新擋廣告規則用的程序，見 shields.rs。要在測試換掉家目錄之前：它用的是測試給的那個
    if let Some(code) = shields::run_update(&std::env::args().collect::<Vec<_>>()) {
        std::process::exit(code);
    }

    #[cfg(feature = "selftest")]
    selftest::isolate_home();

    // `lumen --mcp`：給 AI agent 用的 stdio MCP 伺服器，把請求轉給開著的 Lumen。
    if std::env::args().any(|a| a == "--mcp") {
        agent::run_mcp_stdio();
        return;
    }
    // `lumen --import-passwords 檔案.csv`：把「密碼」App 或其他瀏覽器匯出的 CSV 存進鑰匙圈。
    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--import-passwords") {
        let Some(path) = args.get(pos + 1) else {
            eprintln!("用法：lumen --import-passwords <匯出的 CSV 檔>");
            std::process::exit(2);
        };
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("讀不到 {path}：{e}");
            std::process::exit(1);
        });
        let logins = vault::logins_from_csv(&text).unwrap_or_else(|e| {
            eprintln!("CSV 格式不符：{e}");
            std::process::exit(1);
        });
        let (mut ok, mut failed) = (0, 0);
        for login in &logins {
            match vault::set(&login.host, &login.account, &login.password) {
                Ok(()) => ok += 1,
                Err(e) => {
                    failed += 1;
                    eprintln!("{} 的 {} 存不進去：{e}", login.host, login.account);
                }
            }
        }
        println!("已存進鑰匙圈：{ok} 組帳號密碼{}", if failed > 0 { format!("，失敗 {failed} 組") } else { String::new() });
        println!("提醒：{path} 裡的密碼是明文，請立刻刪除並清空垃圾桶。");
        return;
    }

    let event_loop = EventLoopBuilder::<UserEvent>::with_user_event().build();
    let proxy = event_loop.create_proxy();

    let pw_proxy = proxy.clone();
    passwords::init(MainThreadMarker::new().expect("主執行緒"), move |msg| {
        let _ = pw_proxy.send_event(UserEvent::Password(msg));
    });

    let dialog_proxy = proxy.clone();
    dialogs::init(move |req| dialog_proxy.send_event(UserEvent::Dialog(req)).is_ok());

    let page_proxy = proxy.clone();
    page::init(move |event| page_proxy.send_event(UserEvent::Page(event)).is_ok());

    let internal_proxy = proxy.clone();
    internal::init(MainThreadMarker::new().expect("主執行緒"), move |req| {
        internal_proxy.send_event(UserEvent::Internal(req)).is_ok()
    });

    let saved_downloads = Downloads::load();
    let download_proxy = proxy.clone();
    downloads::init(MainThreadMarker::new().expect("主執行緒"), saved_downloads.next_id(), move |event| {
        let _ = download_proxy.send_event(UserEvent::Download(event));
    });

    let settings = Settings::load();
    // 開視窗之前就套用外觀，才不會先閃一下另一種顏色
    settings::apply(&settings);
    let app_menu = menu::build_app_menu(settings.show_bookmarks_bar);
    app_menu.menu.init_for_nsapp();
    // 要在選單列就位之後，系統才認得；它會在這個選單列出所有視窗
    app_menu.window.set_as_windows_menu_for_nsapp();
    let menu_proxy = proxy.clone();
    MenuEvent::set_event_handler(Some(std::sync::Arc::new(move |e: MenuEvent| {
        let _ = menu_proxy.send_event(UserEvent::Menu(e.id));
    })));

    // 命令列帶的網址（例如 `lumen example.com`）各開一個分頁
    let urls: Vec<String> =
        std::env::args().skip(1).filter(|a| !a.starts_with('-')).map(|a| resolve_input(&a)).collect();
    let agent_bridge = settings.agent_bridge;
    let user_agent = safari_user_agent();
    let mtm = MainThreadMarker::new().expect("主執行緒");
    extensions::init(proxy.clone(), mtm);
    let installed = extensions::State::start(mtm);
    let shared = Shared::new(proxy.clone(), user_agent, app_menu, settings, saved_downloads, installed);
    let mut app = App::new(&event_loop, shared, &urls);
    if agent_bridge {
        app.active().set_agent_bridge(true);
    }

    // 廣告阻擋：先載入快取的規則，背景再檢查是否需要更新
    let ready_proxy = proxy.clone();
    let missing_proxy = proxy.clone();
    shields::load_cached(
        mtm,
        move || {
            let _ = ready_proxy.send_event(UserEvent::ShieldsReady);
        },
        move || {
            let _ = missing_proxy.send_event(UserEvent::ShieldsMissing);
        },
    );
    app.shared.refresh_shields(shields::Mode::Check);

    #[cfg(feature = "selftest")]
    selftest::start(proxy.clone());

    let mut next_housekeeping = Instant::now() + HOUSEKEEPING;
    let mut next_shields_check = Instant::now() + SHIELDS_CHECK;
    let mut next_memory_check = Instant::now() + memory::CHECK;
    let mut next_download_tick = Instant::now();
    event_loop.run(move |event, target, control_flow| {
        let now = Instant::now();
        if now >= next_housekeeping {
            app.housekeeping();
            next_housekeeping = now + HOUSEKEEPING;
        }
        if now >= next_shields_check {
            app.shared.refresh_shields(shields::Mode::Check);
            next_shields_check = now + SHIELDS_CHECK;
        }
        if now >= next_memory_check {
            app.trim_memory();
            extensions::keep_awake();
            next_memory_check = now + memory::CHECK;
        }
        // 有分頁在載入時每秒確認一次狀態（停止、載入失敗都不會有事件）
        let mut wake = next_housekeeping.min(next_memory_check);
        if app.refresh_loading() {
            wake = wake.min(now + Duration::from_secs(1));
        }
        if downloads::active_count() > 0 {
            if now >= next_download_tick {
                app.push_downloads();
                next_download_tick = now + DOWNLOAD_TICK;
            }
            wake = wake.min(next_download_tick);
        }
        *control_flow = ControlFlow::WaitUntil(wake);
        match event {
            Event::NewEvents(StartCause::Init) => app.active().window.set_focus(),
            Event::WindowEvent { event: WindowEvent::CloseRequested, window_id, .. } => {
                app.request_close_window(window_id);
            }
            Event::WindowEvent { event: WindowEvent::Resized(_), window_id, .. } => {
                app.resized(window_id);
            }
            Event::WindowEvent { event: WindowEvent::Focused(true), window_id, .. } => {
                app.focused(window_id);
            }
            Event::UserEvent(e) => app.handle(e, target),
            // tao 送這個事件時沒有防重入（不像其他事件），所以轉成一般的事件再處理
            Event::Opened { urls } => {
                let urls = urls.iter().map(|u| u.to_string()).collect();
                let _ = proxy.send_event(UserEvent::OpenUrls(urls));
            }
            Event::LoopDestroyed => {
                dialogs::dismiss_all();
                downloads::dismiss_asking();
                app.shared.agent_bridge.take(); // 關掉 socket
                app.save_all();
            }
            _ => {}
        }
        if app.shared.quitting.get() {
            *control_flow = ControlFlow::Exit; // 存檔在 LoopDestroyed
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_urls_and_searches() {
        assert_eq!(resolve_input("example.com"), "https://example.com");
        assert_eq!(resolve_input("localhost:3000"), "http://localhost:3000");
        assert_eq!(resolve_input("192.168.1.1/admin"), "http://192.168.1.1/admin");
        assert_eq!(resolve_input("https://a.com/x"), "https://a.com/x");
        assert_eq!(resolve_input("rust 教學"), search_url("rust 教學"));
        assert_eq!(resolve_input("hello"), "https://duckduckgo.com/?q=hello");
        assert_eq!(resolve_input("a b://x"), "https://duckduckgo.com/?q=a+b%3A%2F%2Fx");
        assert_eq!(resolve_input("g cats"), "https://www.google.com/search?q=cats");
        assert_eq!(resolve_input(""), ui::NEWTAB_URL);
    }

    #[test]
    fn rejects_urls_webkit_cannot_parse() {
        // 這些會讓 wry 的 NSURL unwrap panic，必須被改成搜尋
        assert!(loadable("http://[::1").starts_with(&search_url("")));
        assert!(loadable("ht tp://x").starts_with(&search_url("")));
        assert_eq!(loadable("https://example.com/a?b=1"), "https://example.com/a?b=1");
        assert_eq!(loadable(ui::NEWTAB_URL), ui::NEWTAB_URL);
    }

    #[test]
    fn host_extraction() {
        assert_eq!(host_of("https://www.YouTube.com/watch?v=1"), "youtube.com");
        assert_eq!(host_of("http://user:pw@a.b.com:8080/x"), "a.b.com");
        assert_eq!(host_of("lumen://app/newtab"), "app");
        assert_eq!(host_of("about:blank"), "");
    }

    #[test]
    fn bookmark_paths() {
        let items = vec![
            Bookmark::Url { title: "A".into(), url: "https://a.com".into() },
            Bookmark::Folder {
                title: "F".into(),
                children: vec![Bookmark::Url { title: "B".into(), url: "https://b.com".into() }],
            },
        ];
        assert!(matches!(bookmark_at(&items, "1/0"), Some(Bookmark::Url { url, .. }) if url == "https://b.com"));
        assert!(bookmark_at(&items, "0/0").is_none());
        assert!(bookmark_at(&items, "5").is_none());
    }
}
