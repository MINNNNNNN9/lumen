//! 整個程式：所有視窗、視窗之間共用的狀態，以及把事件分派給所屬的視窗。
//!
//! 一個 [`Browser`] 是一個視窗。書籤、歷程、設定、下載紀錄這些整個程式只有一份的狀態在
//! [`Shared`]，每個 `Browser` 都能用 `self.bookmarks.borrow()` 這樣的寫法直接拿到
//! （`Browser` 會 Deref 成 `Shared`）。借用規則：
//!
//! - 借用只在一個敘述或一個小區塊裡，不要跨過其他 `self` 的方法、`evaluate_script`、
//!   彈出選單或對話框，否則對方也要借用時會在執行中 panic；
//! - 改完就存檔。[`App::handle`] 看到有東西存檔了，就會更新每個視窗的外框，
//!   不用（也沒辦法）自己通知別的視窗。

use crate::frame::{self, Frame};
use crate::history::History;
use crate::private::Private;
use crate::store::{self, Bookmarks, DownloadState, Downloads, Session, Sessions, Settings, Startup};
use crate::{
    Browser, Factory, UserEvent, agent, bookmarks, default_browser, dialogs, downloads, extensions, host_of, is_web, memory, menu, page, shields,
    tabs, ui,
};
use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use serde_json::json;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ops::Deref;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::event_loop::{EventLoopProxy, EventLoopWindowTarget};
use tao::platform::macos::WindowBuilderExtMacOS;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::WebViewExtMacOS;

pub type Target = EventLoopWindowTarget<UserEvent>;

/// 選完彈出選單後，指令最慢這麼久會送到
const POPUP_REPLY: Duration = Duration::from_secs(1);

// ---------- 共用的狀態 ----------

pub struct Shared {
    pub proxy: EventLoopProxy<UserEvent>,
    pub user_agent: String,
    pub app_menu: menu::AppMenu,
    pub bookmarks: RefCell<Bookmarks>,
    /// 書籤的版本與復原，見 bookmarks.rs
    pub bm: bookmarks::State,
    pub history: RefCell<History>,
    pub settings: RefCell<Settings>,
    pub downloads: RefCell<Downloads>,
    /// 這次開啟後有沒有下載過東西；有的話工具列才顯示下載按鈕
    pub downloads_used: Cell<bool>,
    /// 關掉的分頁，給「重新開啟已關閉的分頁」用
    pub closed: RefCell<tabs::ClosedTabs>,
    /// 裝了哪些擴充功能
    pub extensions: extensions::State,
    /// AI agent 橋接（使用者在選單打開時才有）
    pub agent_bridge: RefCell<Option<agent::Bridge>>,
    /// Touch ID 驗證進行中
    pub auth_in_flight: Cell<bool>,
    pub last_auth: Cell<Option<Instant>>,
    /// 主迴圈看到這個就結束
    pub quitting: Cell<bool>,
    /// 剛在哪個視窗的彈出選單選了項目，見 [`Browser::popup`]
    pub popup_from: Cell<Option<(WindowId, Instant)>>,
    /// 搬到別的視窗的分頁，現在屬於哪個視窗。網頁開新視窗時要當場知道
    pub moved: RefCell<HashMap<u64, Weak<Factory>>>,
    next_id: Cell<u64>,
    /// 開著的視窗數
    windows: Cell<usize>,
}

impl Shared {
    pub fn new(
        proxy: EventLoopProxy<UserEvent>,
        user_agent: String,
        app_menu: menu::AppMenu,
        settings: Settings,
        downloads: Downloads,
        extensions: extensions::State,
    ) -> Rc<Self> {
        let bookmarks = Bookmarks::load();
        Rc::new(Self {
            proxy,
            user_agent,
            app_menu,
            bm: bookmarks::State::new(&bookmarks),
            bookmarks: RefCell::new(bookmarks),
            history: RefCell::new(History::load()),
            settings: RefCell::new(settings),
            downloads: RefCell::new(downloads),
            downloads_used: Cell::new(false),
            closed: RefCell::new(tabs::ClosedTabs::new()),
            extensions,
            agent_bridge: RefCell::new(None),
            auth_in_flight: Cell::new(false),
            last_auth: Cell::new(None),
            quitting: Cell::new(false),
            popup_from: Cell::new(None),
            moved: RefCell::default(),
            next_id: Cell::new(1),
            windows: Cell::new(0),
        })
    }

    /// 分頁編號，整個程式不重複，事件才能只靠它找到所屬的視窗。
    pub fn alloc_id(&self) -> u64 {
        let id = self.next_id.get();
        self.next_id.set(id + 1);
        id
    }

    pub fn window_count(&self) -> usize {
        self.windows.get()
    }

    /// 沒有私密視窗了：丟掉私密下載的紀錄和續傳資料。還在下載的讓它下載完，之後再丟；
    /// 暫停中的沒有地方可以按「繼續」了，當成取消。
    fn drop_private_downloads(&self) {
        let ended: Vec<(u64, DownloadState)> = self
            .downloads
            .borrow()
            .items
            .iter()
            .filter(|d| d.private && d.state != DownloadState::Active)
            .map(|d| (d.id, d.state))
            .collect();
        if ended.is_empty() {
            return;
        }
        for (id, state) in &ended {
            if *state == DownloadState::Paused {
                downloads::cancel(*id);
            } else {
                downloads::forget(*id);
            }
        }
        self.downloads.borrow_mut().items.retain(|d| !ended.iter().any(|(id, _)| *id == d.id));
        store::touch();
    }
}

impl Deref for Browser {
    type Target = Shared;

    fn deref(&self) -> &Shared {
        &self.shared
    }
}

// ---------- 視窗 ----------

/// 每個螢幕扣掉選單列和 Dock 後可以用的範圍，第一個是主螢幕。
pub fn screens(mtm: MainThreadMarker) -> Vec<Frame> {
    let screens = NSScreen::screens(mtm);
    // AppKit 的原點在主螢幕左下角、往上為正，換成左上角、往下為正
    let top = screens.firstObject().map_or(0.0, |s| s.frame().size.height);
    screens
        .iter()
        .map(|s| {
            let r = s.visibleFrame();
            Frame { x: r.origin.x, y: top - (r.origin.y + r.size.height), w: r.size.width, h: r.size.height }
        })
        .collect()
}

/// `frame` 是 None 時用預設大小、放在螢幕中間。
fn build_window(target: &Target, frame: Option<Frame>) -> Window {
    let frame = frame.map(|f| f.fitted(&MainThreadMarker::new().map(screens).unwrap_or_default()));
    let (w, h) = frame.map_or(frame::DEFAULT_SIZE, |f| (f.w, f.h));
    let mut builder = WindowBuilder::new()
        .with_title("Lumen")
        .with_inner_size(LogicalSize::new(w, h))
        .with_min_inner_size(LogicalSize::new(frame::MIN_SIZE.0, frame::MIN_SIZE.1))
        .with_titlebar_transparent(true)
        .with_title_hidden(true)
        .with_fullsize_content_view(true)
        .with_traffic_light_inset(LogicalPosition::new(14.0, 24.0))
        // 分頁是我們自己畫的，不要讓系統把新視窗併成原生分頁
        .with_automatic_window_tabbing(false);
    if let Some(f) = frame {
        builder = builder.with_position(LogicalPosition::new(f.x, f.y));
    }
    builder.build(target).expect("無法建立視窗")
}

// ---------- 整個程式 ----------

/// 廣告阻擋的狀態：（總開關, 設定裡的例外網站, 私密視窗裡切換過的）
type ShieldsState = (bool, Vec<String>, HashMap<String, bool>);

pub struct App {
    pub shared: Rc<Shared>,
    /// 照建立順序。執行期間至少有一個：關最後一個等於結束程式
    pub windows: Vec<Browser>,
    /// 上次套用到所有分頁的廣告阻擋狀態
    shields: ShieldsState,
    /// 選單列與管理頁目前顯示的書籤版本
    bookmarks_shown: String,
    agent_last_hello: Option<Instant>,
    /// agent 用 open_url 開的分頁
    agent_tabs: Vec<u64>,
    memory: memory::Trimmer,
}

impl App {
    /// 還原上次的視窗；`urls` 是命令列帶的網址，各開一個分頁。
    pub fn new(target: &Target, shared: Rc<Shared>, urls: &[String]) -> Self {
        let restore = shared.settings.borrow().startup == Startup::Restore;
        let mut app = Self {
            shields: Default::default(),
            bookmarks_shown: String::new(),
            shared,
            windows: Vec::new(),
            agent_last_hello: None,
            agent_tabs: Vec::new(),
            memory: Default::default(),
        };
        let mut saved = Sessions::load();
        if !restore {
            // 只沿用上次那個視窗的位置和大小
            let frame = saved.windows.get(saved.active).and_then(|s| s.frame);
            saved = Sessions { windows: vec![Session { frame, ..Default::default() }], active: 0 };
        }
        if saved.windows.is_empty() {
            saved.windows.push(Default::default());
        }
        let active = saved.active.min(saved.windows.len() - 1);
        for (i, session) in saved.windows.iter().enumerate() {
            let urls = if i == active { urls } else { &[] };
            app.open_window(target, session.frame, false).restore(session, urls);
        }
        app.shields = app.shields_state();
        app.windows[active].focused_at = Instant::now();
        app.show_bookmarks();
        app.sync_extensions();
        app
    }

    /// 開一個還沒有分頁的視窗；呼叫的人要馬上放分頁進去。
    pub fn open_window(&mut self, target: &Target, frame: Option<Frame>, private: bool) -> &mut Browser {
        let window = build_window(target, frame);
        let private = private.then(|| self.private().unwrap_or_else(Private::new));
        let browser = Browser::new(window, self.shared.clone(), private);
        if browser.is_private() {
            // 系統會把可還原視窗的標題（也就是網頁標題）寫進磁碟
            browser.ns_window().setRestorable(false);
        }
        self.windows.push(browser);
        self.shared.windows.set(self.windows.len());
        self.windows.last_mut().expect("剛放進去")
    }

    /// 使用者按了視窗的關閉按鈕。有網頁要先問使用者時，都同意之後會收到 `CloseWindow`。
    pub fn request_close_window(&mut self, id: WindowId) {
        if self.window_index(id).is_some_and(|i| self.windows[i].may_close_window()) {
            self.close_window(id);
            self.sync_extensions();
        }
    }

    pub fn close_window(&mut self, id: WindowId) {
        let Some(i) = self.window_index(id) else { return };
        if self.windows.len() == 1 {
            // 關最後一個視窗就是結束程式。視窗留到最後，分頁才會存進工作階段
            self.windows[i].request_quit();
            return;
        }
        // 正在這個視窗上問要不要結束，先回答它
        if dialogs::confirming_quit_on(self.windows[i].ns_window()) {
            return;
        }
        // 只剩私密視窗時不會再存工作階段，趁最後一個一般視窗還在時存好，下次才能還原
        let private = self.windows[i].is_private();
        if !private && self.windows.iter().filter(|w| !w.is_private()).count() == 1 {
            self.save_session();
        }
        let browser = self.windows.remove(i);
        self.shared.windows.set(self.windows.len());
        browser.close();
        if private && self.private().is_none() {
            self.shared.drop_private_downloads();
            self.shared_changed();
        }
    }

    /// 新視窗和原本的同一種（一般或私密），網站資料才會是同一份。
    fn move_tab_to_window(&mut self, tab: u64, target: &Target) {
        let Some(from) = self.windows.iter_mut().find(|w| w.tab_index(tab).is_some()) else { return };
        let Some((tab, pending)) = from.detach_tab(tab) else { return };
        let (frame, private) = (from.frame().cascade(), from.is_private());
        self.open_window(target, Some(frame), private).attach_tab(tab, pending);
        self.shared.moved.borrow_mut().retain(|_, home| home.strong_count() > 0);
    }

    // ---------- 找視窗 ----------

    fn window_index(&self, id: WindowId) -> Option<usize> {
        self.windows.iter().position(|w| w.window.id() == id)
    }

    /// 最近一次成為作用中的視窗。對話框開著或切到別的 App 時沒有任何視窗是 key，
    /// 所以用時間判斷，而不是問系統。
    pub fn active_index(&self) -> usize {
        self.windows.iter().enumerate().max_by_key(|(_, w)| w.focused_at).map_or(0, |(i, _)| i)
    }

    /// 最近使用的一般視窗；只剩私密視窗時是 None。
    pub fn normal_index(&self) -> Option<usize> {
        let normal = self.windows.iter().enumerate().filter(|(_, w)| !w.is_private());
        normal.max_by_key(|(_, w)| w.focused_at).map(|(i, _)| i)
    }

    /// 開著的私密視窗共用的網站資料。
    fn private(&self) -> Option<Rc<Private>> {
        self.windows.iter().find_map(|w| w.factory.private.clone())
    }

    pub fn active(&mut self) -> &mut Browser {
        let i = self.active_index();
        &mut self.windows[i]
    }

    /// 事件屬於哪個視窗。分頁剛關掉而找不到時交給作用中的視窗，它會發現沒有這個分頁。
    fn owner(&self, event: &UserEvent) -> usize {
        let tab = |id: u64| self.windows.iter().position(|w| w.tab_index(id).is_some());
        let webview = |ptr: usize| self.windows.iter().position(|w| w.tab_by_webview(ptr).is_some());
        let found = match event {
            UserEvent::ChromeIpc { window, .. } | UserEvent::Bookmark { window, .. } => self.window_index(*window),
            UserEvent::Menu(_) => self
                .shared
                .popup_from
                .take()
                .filter(|(_, at)| at.elapsed() < POPUP_REPLY)
                .and_then(|(window, _)| self.window_index(window)),
            UserEvent::PageLoad { tab: id, .. }
            | UserEvent::Title { tab: id, .. }
            | UserEvent::Favicon { tab: id, .. }
            | UserEvent::MediaCheck { tab: id, .. }
            | UserEvent::SavePromptAt { tab: id, .. }
            | UserEvent::Auth { tab: id, .. }
            | UserEvent::Audio { tab: id }
            | UserEvent::DialogsBlocked { tab: id } => tab(*id),
            UserEvent::Password(msg) => webview(msg.webview),
            UserEvent::Dialog(req) => webview(req.webview),
            UserEvent::Internal(req) => webview(req.webview),
            UserEvent::Page(event) => match event.source {
                page::Source::Tab(id) => tab(id),
                page::Source::WebView(ptr) => webview(ptr),
                page::Source::Chrome(window) => self.window_index(window),
            },
            // 和特定視窗無關，提示訊息顯示在作用中的視窗
            UserEvent::Download(_)
            | UserEvent::DefaultBrowser(_)
            | UserEvent::DownloadFolder(_)
            | UserEvent::SettingsReply { .. }
            | UserEvent::Quit => None,
            // 由 `dispatch` 處理，不會走到這裡
            UserEvent::Adopt
            | UserEvent::ShieldsReady
            | UserEvent::ShieldsUpdated(_)
            | UserEvent::ShieldsLoaded(_)
            | UserEvent::ShieldsMissing
            | UserEvent::FindResult { .. }
            | UserEvent::FindCount { .. }
            | UserEvent::NewWindow { .. }
            | UserEvent::CloseWindow(_)
            | UserEvent::MoveTabToWindow { .. }
            | UserEvent::OpenUrls(_)
            | UserEvent::Omnibox(_)
            | UserEvent::ShowTab(_)
            | UserEvent::Weight(_)
            | UserEvent::Extension(_)
            | UserEvent::Agent(_) => None,
            #[cfg(feature = "selftest")]
            UserEvent::SelfTest(_) => None,
        };
        found.unwrap_or_else(|| self.active_index())
    }

    // ---------- 事件 ----------

    pub fn handle(&mut self, event: UserEvent, target: &Target) {
        let before = store::revision();
        self.dispatch(event, target);
        if store::revision() != before {
            self.shared_changed();
        }
        self.sync_extensions();
    }

    fn dispatch(&mut self, event: UserEvent, target: &Target) {
        match event {
            // 每個視窗都要處理的
            UserEvent::Adopt => self.windows.iter_mut().for_each(|w| w.handle(UserEvent::Adopt)),
            UserEvent::ShieldsReady => self.windows.iter_mut().for_each(|w| w.handle(UserEvent::ShieldsReady)),
            UserEvent::ShieldsUpdated(result) => self.shields_updated(result),
            UserEvent::ShieldsLoaded(result) => {
                if result.is_ok() {
                    self.windows.iter_mut().for_each(|w| w.handle(UserEvent::ShieldsReady));
                }
                self.shields_refreshed(result);
            }
            UserEvent::ShieldsMissing => self.shared.refresh_shields(shields::Mode::Rebuild),
            // 查詢編號整個程式不重複，只有發出查詢的那個視窗會理它
            UserEvent::FindResult { seq, found } => {
                self.windows.iter_mut().for_each(|w| w.handle(UserEvent::FindResult { seq, found }))
            }
            UserEvent::FindCount { seq, count } => {
                self.windows.iter_mut().for_each(|w| w.handle(UserEvent::FindCount { seq, count }))
            }
            // 要開關視窗，或要看到所有視窗的
            UserEvent::NewWindow { private } => {
                let frame = self.active().frame().cascade();
                self.open_window(target, Some(frame), private).new_tab(ui::NEWTAB_URL, true);
            }
            UserEvent::CloseWindow(id) => self.close_window(id),
            UserEvent::MoveTabToWindow { tab } => self.move_tab_to_window(tab, target),
            UserEvent::OpenUrls(urls) => {
                if urls.iter().any(|u| default_browser::accepts(u)) {
                    // 別的 App 開的連結不放進私密視窗，否則會和正在私密瀏覽的東西混在一起
                    let browser = match self.normal_index() {
                        Some(i) => &mut self.windows[i],
                        None => {
                            let frame = self.active().frame().cascade();
                            self.open_window(target, Some(frame), false)
                        }
                    };
                    browser.open_external(&urls);
                }
            }
            UserEvent::Omnibox(ask) => self.answer(&ask),
            UserEvent::ShowTab(id) => self.show_tab(id),
            UserEvent::Weight(event) => self.handle_weight(event),
            UserEvent::Internal(req) if req.page == "/newtab" => self.handle_newtab(req),
            UserEvent::Agent(req) => self.handle_agent(req),
            UserEvent::Extension(event) => self.handle_extension(event, target),
            #[cfg(feature = "selftest")]
            UserEvent::SelfTest(job) => job(self),
            // 其他的交給所屬的視窗
            event => {
                let i = self.owner(&event);
                let download = matches!(event, UserEvent::Download(_));
                self.windows[i].handle(event);
                if download && self.private().is_none() {
                    self.shared.drop_private_downloads();
                }
            }
        }
    }

    /// 共用的狀態存檔了：更新每個視窗的外框和設定頁。廣告阻擋的總開關或例外名單改了的話，
    /// 每個視窗已經開著的分頁也要重新套用。
    fn shared_changed(&mut self) {
        let shields = self.shields_state();
        let reapply = shields != self.shields;
        self.shields = shields;
        for w in &mut self.windows {
            if reapply {
                w.reapply_shields_all();
            }
            w.sync_zoom();
            w.layout();
            w.sync();
            w.push_downloads();
            w.refresh_settings_page();
        }
        self.show_bookmarks();
    }

    /// 書籤變了的話，更新選單列的「書籤」選單和開著的管理頁。
    fn show_bookmarks(&mut self) {
        let rev = self.shared.bm.rev.borrow().clone();
        if rev != self.bookmarks_shown {
            self.bookmarks_shown = rev;
            self.shared.fill_bookmarks_menu();
            self.windows.iter().for_each(Browser::notify_bookmark_pages);
        }
    }

    fn shields_state(&self) -> ShieldsState {
        let private = self.private().map(|p| p.shields.borrow().clone()).unwrap_or_default();
        let settings = self.shared.settings.borrow();
        (settings.shields, settings.shields_off_sites.clone(), private)
    }

    pub fn resized(&mut self, id: WindowId) {
        if let Some(i) = self.window_index(id) {
            self.windows[i].layout();
            self.windows[i].sync();
            self.windows[i].frame(); // 記下進入全螢幕前的大小
        }
    }

    pub fn focused(&mut self, id: WindowId) {
        if let Some(i) = self.window_index(id) {
            self.windows[i].focused_at = Instant::now();
            self.sync_extensions();
        }
    }

    // ---------- AI agent 橋接 ----------

    fn handle_agent(&mut self, req: agent::Request) {
        // 請求可能在使用者關掉橋接的前一刻送出，這裡再擋一次
        if self.shared.agent_bridge.borrow().is_none() {
            let _ = req.reply.send(json!({ "error": "使用者已關閉 AI agent 橋接" }));
            return;
        }
        self.answer_agent(req);
    }

    /// 只給 agent 看一般視窗：私密視窗的分頁不列出、讀不到，也不會在裡面開分頁。
    pub fn answer_agent(&mut self, req: agent::Request) {
        // 讓使用者知道有 agent 在用（每分鐘最多提示一次；開分頁另外每次都提示）
        if !matches!(req.cmd, agent::Cmd::OpenUrl { .. })
            && self.agent_last_hello.is_none_or(|t| t.elapsed() > Duration::from_secs(60))
        {
            self.active().toast("AI agent 正在讀取 Lumen 的分頁", None);
        }
        self.agent_last_hello = Some(Instant::now());
        let front = self.normal_index();
        let reply = match req.cmd {
            agent::Cmd::ListTabs => {
                let agent_tabs = &self.agent_tabs;
                json!({
                    "tabs": self.windows.iter().enumerate().filter(|(_, w)| !w.is_private()).flat_map(|(n, w)| {
                        w.tabs.iter().enumerate().map(move |(i, t)| json!({
                            "id": t.id,
                            "title": t.title,
                            "url": t.url,
                            "active": Some(n) == front && i == w.active,
                            "loaded": t.view.is_some(),
                            "agent_opened": agent_tabs.contains(&t.id),
                        }))
                    }).collect::<Vec<_>>(),
                })
            }
            agent::Cmd::OpenUrl { url } => {
                let before: Vec<u64> = self.windows.iter().flat_map(|w| &w.tabs).map(|t| t.id).collect();
                self.agent_tabs.retain(|id| before.contains(id));
                let Some(front) = front else {
                    let _ = req.reply.send(json!({ "error": "Lumen 目前沒有可以開分頁的視窗" }));
                    return;
                };
                if self.agent_tabs.len() >= agent::MAX_AGENT_TABS {
                    json!({ "error": format!("AI agent 開的分頁已達上限 {} 個，請使用者先關掉一些", agent::MAX_AGENT_TABS) })
                } else {
                    let browser = &mut self.windows[front];
                    browser.new_tab(&url, false);
                    match browser.tabs.iter().find(|t| !before.contains(&t.id)).map(|t| (t.id, t.url.clone())) {
                        Some((id, url)) => {
                            self.agent_tabs.push(id);
                            browser.toast(&format!("AI agent 開了分頁：{}", host_of(&url)), None);
                            json!({ "tab": id, "url": url })
                        }
                        None => json!({ "error": "開不了分頁" }),
                    }
                }
            }
            agent::Cmd::CloseTab { tab } => {
                let existing: Vec<u64> = self.windows.iter().flat_map(|w| &w.tabs).map(|t| t.id).collect();
                self.agent_tabs.retain(|id| existing.contains(id));
                if !self.agent_tabs.contains(&tab) {
                    json!({ "error": "只能關閉 AI agent 透過 open_url 開啟的分頁" })
                } else {
                    let found = self
                        .windows
                        .iter()
                        .enumerate()
                        .filter(|(_, w)| !w.is_private())
                        .find_map(|(n, w)| Some((n, w.tab_index(tab)?)));
                    self.agent_tabs.retain(|&id| id != tab);
                    match found {
                        Some((n, idx)) => {
                            self.windows[n].close_tab(idx);
                            json!({ "closed": tab })
                        }
                        None => json!({ "error": "找不到這個分頁，可能已經關閉" }),
                    }
                }
            }
            agent::Cmd::CloseLocalhostTabs { dry_run } => {
                let mut targets: Vec<(usize, usize, u64, String, String)> = Vec::new();
                for (n, w) in self.windows.iter().enumerate() {
                    if w.is_private() {
                        continue;
                    }
                    for (idx, t) in w.tabs.iter().enumerate() {
                        if agent::is_localhost_url(&t.url) {
                            targets.push((n, idx, t.id, t.title.clone(), t.url.clone()));
                        }
                    }
                }
                let matched: Vec<serde_json::Value> = targets
                    .iter()
                    .map(|(_, _, id, title, url)| json!({ "id": id, "title": title, "url": url }))
                    .collect();
                if dry_run {
                    json!({ "dry_run": true, "count": matched.len(), "tabs": matched })
                } else {
                    for &(n, idx, id, _, _) in targets.iter().rev() {
                        self.agent_tabs.retain(|&aid| aid != id);
                        self.windows[n].close_tab(idx);
                    }
                    json!({ "dry_run": false, "closed_count": matched.len(), "closed": matched })
                }
            }
                        agent::Cmd::ReadDiagnostics { tab, slow_ms, max_items } => {
                let found = match tab {
                    Some(id) => {
                        let mut normal = self.windows.iter().enumerate().filter(|(_, w)| !w.is_private());
                        normal.find_map(|(n, w)| Some((n, w.tab_index(id)?)))
                    }
                    None => front.map(|n| (n, self.windows[n].active)),
                };
                let Some((browser, idx)) = found.map(|(n, idx)| (&mut self.windows[n], idx)) else {
                    let _ = req.reply.send(json!({ "error": "找不到這個分頁，請先用 list_tabs" }));
                    return;
                };
                if !is_web(&browser.tabs[idx].url) {
                    json!({ "error": "這個分頁不是網頁（Lumen 內部頁面）" })
                } else if browser.tabs[idx].view.is_none() {
                    browser.ensure_view(idx);
                    json!({ "error": "分頁原本在休眠，已開始重新載入，請幾秒後再讀一次" })
                } else {
                    let (Some(view), Some(mtm)) = (browser.tabs[idx].view.as_ref(), MainThreadMarker::new()) else { return };
                    let reply = req.reply;
                    agent::read_diagnostics(&view.webview(), slow_ms, max_items, mtm, move |value| {
                        let _ = reply.send(value);
                    });
                    return;
                }
            }
            agent::Cmd::ReadSnapshot { tab, max_items } => {
                let found = match tab {
                    Some(id) => {
                        let mut normal = self.windows.iter().enumerate().filter(|(_, w)| !w.is_private());
                        normal.find_map(|(n, w)| Some((n, w.tab_index(id)?)))
                    }
                    None => front.map(|n| (n, self.windows[n].active)),
                };
                let Some((browser, idx)) = found.map(|(n, idx)| (&mut self.windows[n], idx)) else {
                    let _ = req.reply.send(json!({ "error": "找不到這個分頁，請先用 list_tabs" }));
                    return;
                };
                if !is_web(&browser.tabs[idx].url) {
                    json!({ "error": "這個分頁不是網頁（Lumen 內部頁面）" })
                } else if browser.tabs[idx].view.is_none() {
                    browser.ensure_view(idx);
                    json!({ "error": "分頁原本在休眠，已開始重新載入，請幾秒後再讀一次" })
                } else {
                    let (Some(view), Some(mtm)) = (browser.tabs[idx].view.as_ref(), MainThreadMarker::new()) else { return };
                    let reply = req.reply;
                    agent::read_snapshot(&view.webview(), max_items, mtm, move |value| {
                        let _ = reply.send(value);
                    });
                    return;
                }
            }
            agent::Cmd::ReadPage { tab, max_chars, offset } => {
                let found = match tab {
                    Some(id) => {
                        let mut normal = self.windows.iter().enumerate().filter(|(_, w)| !w.is_private());
                        normal.find_map(|(n, w)| Some((n, w.tab_index(id)?)))
                    }
                    None => front.map(|n| (n, self.windows[n].active)),
                };
                let Some((browser, idx)) = found.map(|(n, idx)| (&mut self.windows[n], idx)) else {
                    let _ = req.reply.send(json!({ "error": "找不到這個分頁，請先用 list_tabs" }));
                    return;
                };
                if !is_web(&browser.tabs[idx].url) {
                    json!({ "error": "這個分頁不是網頁（Lumen 內部頁面）" })
                } else if browser.tabs[idx].view.is_none() {
                    browser.ensure_view(idx);
                    json!({ "error": "分頁原本在休眠，已開始重新載入，請幾秒後再讀一次" })
                } else {
                    let (Some(view), Some(mtm)) = (browser.tabs[idx].view.as_ref(), MainThreadMarker::new()) else { return };
                    let reply = req.reply;
                    agent::read_text(&view.webview(), max_chars, offset, mtm, move |value| {
                        let _ = reply.send(value);
                    });
                    return;
                }
            }
        };
        let _ = req.reply.send(reply);
    }

    // ---------- 定期工作 ----------

    /// 按停止或載入失敗都不會有事件，所以有分頁在載入時定期確認。回傳還有沒有在載入的。
    pub fn refresh_loading(&mut self) -> bool {
        let mut loading = false;
        for w in &mut self.windows {
            if w.any_loading() && w.refresh_loading() {
                w.sync();
            }
            loading |= w.any_loading();
        }
        loading
    }

    pub fn push_downloads(&self) {
        self.windows.iter().for_each(Browser::push_downloads);
    }

    /// 存工作階段與歷程（閃退也不會整個丟失）、釋放太久沒用的分頁。
    pub fn housekeeping(&self) {
        self.save_all();
        self.windows.iter().for_each(Browser::housekeeping);
        self.check_extension_updates();
    }

    /// 有分頁用掉太多記憶體時，請 WebKit 把用不到的還給系統。
    pub fn trim_memory(&mut self) {
        if !self.shared.settings.borrow().memory_saver {
            return;
        }
        let views = self.windows.iter().flat_map(|w| &w.tabs).filter_map(|t| t.view.as_ref());
        let usage = views.filter_map(|v| memory::usage(&v.webview())).collect();
        if self.memory.check(Instant::now(), &usage) {
            memory::trim();
        }
    }

    /// 私密視窗不進工作階段。只剩私密視窗時不動檔案，留著關掉最後一個一般視窗時存的。
    fn save_session(&self) {
        let Some(front) = self.normal_index() else { return };
        let normal: Vec<_> = self.windows.iter().enumerate().filter(|(_, w)| !w.is_private()).collect();
        Sessions {
            active: normal.iter().position(|(i, _)| *i == front).unwrap_or(0),
            windows: normal.iter().map(|(_, w)| w.session()).collect(),
        }
        .save();
    }

    /// 書籤和設定在變動當下就存了，這裡只存工作階段和歷程記錄。
    pub fn save_all(&self) {
        self.save_session();
        self.shared.history.borrow_mut().save();
    }
}
