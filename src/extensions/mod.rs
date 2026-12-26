//! Chrome 擴充功能：從 Chrome 線上應用程式商店安裝、管理，由 WebKit 執行。
//!
//! - crx.rs：下載、驗證簽章、解開（背景執行緒）；
//! - permissions.rs：權限用人看得懂的話怎麼說；
//! - host.rs：WebKit 的部分，和擴充功能看到的視窗、分頁；
//! - 這裡：裝了哪些、使用者同意過什麼，以及安裝、更新、移除的流程。
//!
//! 安全上的原則：安裝和多要權限一定由 Lumen 自己的對話框問使用者，網頁和擴充功能都不能代答；
//! 私密視窗完全不接擴充功能；內部頁面和商店的網頁不讓擴充功能碰。

mod crx;
mod host;
mod permissions;

#[cfg(feature = "selftest")]
pub use crx::{Signer, TEST_STORE, real_store};
#[cfg(feature = "selftest")]
pub use host::{allows, storage};
pub use host::{available, close_page, config, init, keep_awake, owner, processes, user_agent};

use crate::app::{App, Target};
use crate::page::{ESC, text};
use crate::{Browser, UserEvent, dialogs, internal, menu, store, ui};
use host::Info;
use muda::{Menu, MenuItem, PredefinedMenuItem};
use objc2::MainThreadMarker;
use objc2::rc::{Retained, Weak};
use objc2_app_kit::{NSAlert, NSAlertStyle};
use objc2_foundation::NSRunLoop;
use objc2_foundation::{NSDate, NSRect};
use objc2_web_kit::{WKWebExtensionWindowState as WindowMode, WKWebView};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::{Duration, Instant};
use tao::window::WindowId;
use wry::WebViewExtMacOS;

const FILE: &str = "extensions.json";
pub const STORE_URL: &str = "https://chromewebstore.google.com/category/extensions";
/// 多久問一次商店有沒有新版
const UPDATE_EVERY: u64 = 24 * 3600;
/// 開視窗前最多等擴充功能載入這麼久。先載入好，還原的分頁才會有它們的作用
const START_WAIT: Duration = Duration::from_millis(1500);
/// 名稱由擴充功能自己取，太長的截掉，免得把對話框裡重要的話擠走
const MAX_NAME: usize = 60;

pub enum Event {
    /// host.rs 有事情要在主迴圈做
    Jobs,
    /// 下載好、驗證過、解開了
    Fetched { id: String, result: Result<PathBuf, String>, source: Source },
    /// 商店回答了哪些有新版。`reply` 是等著結果的管理頁
    Updates { result: Result<Vec<(String, String)>, String>, reply: Option<u64> },
}

/// 誰要安裝的
#[derive(Clone, Copy, PartialEq)]
pub enum Source {
    /// 使用者在這個視窗按的，安裝前要確認
    User(WindowId),
    /// 自動更新，不打擾使用者
    Auto,
}

// ---------- 裝了哪些 ----------

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
struct Installed {
    id: String,
    name: String,
    version: String,
    description: String,
    icon: String,
    /// 檔案在 `extensions/<編號>/` 底下的哪個資料夾
    dir: String,
    enabled: bool,
    /// 在工具列上有自己的按鈕
    shown: bool,
    /// 使用者同意過的。更新後多要的不在裡面
    permissions: Vec<String>,
    hosts: Vec<String>,
    /// 有新版，但要更多權限，等使用者同意
    waiting: Option<String>,
}

impl Installed {
    fn path(&self) -> PathBuf {
        folder().join(&self.id).join(&self.dir)
    }

    fn remove_other_versions(&self) {
        for version in std::fs::read_dir(folder().join(&self.id)).into_iter().flatten().flatten() {
            if version.file_name().to_string_lossy() != self.dir {
                let path = version.path();
                let _ = if path.is_dir() { std::fs::remove_dir_all(path) } else { std::fs::remove_file(path) };
            }
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Registry {
    items: Vec<Installed>,
    /// 上次問商店有沒有新版的時間
    checked: u64,
    /// 這次執行時移除的，下次啟動再清一次：WebKit 可能在清完後又寫回一些檔案，也可能清到一半就結束
    leftovers: Vec<String>,
}

fn folder() -> PathBuf {
    store::data_dir().join("extensions")
}

/// 整個程式共用一份，在 `Shared` 裡。
pub struct State {
    registry: RefCell<Registry>,
    /// 正在下載、等使用者確認或移除的，和各有幾件事在做
    busy: RefCell<HashMap<String, usize>>,
    /// 載入失敗的原因
    errors: RefCell<HashMap<String, String>>,
    /// 換成新版了，但還在執行舊版，下次開啟才換
    later: RefCell<HashSet<String>>,
}

impl State {
    /// 讀出裝了哪些，並開始載入。要在 [`init`] 之後、開視窗之前呼叫。
    pub fn start(mtm: MainThreadMarker) -> Self {
        let registry: Registry = store::load(FILE);
        let state = Self { registry: RefCell::new(registry), busy: RefCell::default(), errors: RefCell::default(), later: RefCell::default() };
        if !available() {
            return state;
        }
        state.clean_up();
        let leftovers = std::mem::take(&mut state.registry.borrow_mut().leftovers);
        if !leftovers.is_empty() {
            leftovers.iter().for_each(|id| state.forget(id));
            store::save(FILE, &*state.registry.borrow());
        }
        let (total, finished) = (Cell::new(0), Rc::new(RefCell::new(Vec::new())));
        for item in state.registry.borrow().items.iter().filter(|i| i.enabled) {
            total.set(total.get() + 1);
            let (id, finished) = (item.id.clone(), finished.clone());
            host::load(&item.id, &item.path(), item.permissions.clone(), item.hosts.clone(), mtm, move |result| {
                if let Err(reason) = &result {
                    eprintln!("[extensions] 載入 {id} 失敗：{reason}");
                    let (id, reason) = (id.clone(), reason.clone());
                    host::later(move |app, _| drop(app.shared.extensions.errors.borrow_mut().insert(id, reason)));
                }
                finished.borrow_mut().push(());
            });
        }
        let deadline = Instant::now() + START_WAIT;
        while finished.borrow().len() < total.get() && Instant::now() < deadline {
            NSRunLoop::currentRunLoop().runMode_beforeDate(
                unsafe { objc2_foundation::NSDefaultRunLoopMode },
                &NSDate::dateWithTimeIntervalSinceNow(0.05),
            );
        }
        state
    }

    /// 刪掉沒有在用的檔案：更新前的舊版，和上次下載到一半留下的。
    fn clean_up(&self) {
        let registry = self.registry.borrow();
        if registry.items.is_empty() {
            return; // 可能是登記檔壞了，檔案先留著
        }
        for entry in std::fs::read_dir(folder()).into_iter().flatten().flatten() {
            let id = entry.file_name().to_string_lossy().to_string();
            let Some(item) = registry.items.iter().find(|i| i.id == id) else {
                let _ = std::fs::remove_dir_all(entry.path());
                continue;
            };
            item.remove_other_versions();
        }
    }

    fn get(&self, id: &str) -> Option<Installed> {
        self.registry.borrow().items.iter().find(|i| i.id == id).cloned()
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Installed)) {
        let mut registry = self.registry.borrow_mut();
        if let Some(item) = registry.items.iter_mut().find(|i| i.id == id) {
            change(item);
            store::save(FILE, &*registry);
            host::touch();
        }
    }

    fn is_empty(&self) -> bool {
        self.registry.borrow().items.is_empty()
    }

    /// 清掉移除的擴充功能的檔案和資料。它不能還在執行。
    fn forget(&self, id: &str) {
        host::erase_files(id);
        let _ = std::fs::remove_dir_all(folder().join(id));
    }

    /// 要開始下載。已經有事在做就不行。
    fn begin(&self, id: &str) -> bool {
        let mut busy = self.busy.borrow_mut();
        let free = !busy.contains_key(id);
        if free {
            busy.insert(id.to_string(), 1);
        }
        free
    }

    fn finish(&self, id: &str) {
        let mut busy = self.busy.borrow_mut();
        if let Some(count) = busy.get_mut(id) {
            *count -= 1;
            if *count == 0 {
                busy.remove(id);
            }
        }
        store::touch(); // 每個視窗的安裝按鈕都要更新
    }
}

/// 名稱是外來的文字：去掉會讓畫面錯亂的控制字元，太長的截掉。
fn clean(name: &str) -> String {
    let odd = |c: char| c.is_control() || matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{2069}');
    let name: String = name.chars().filter(|c| !odd(*c)).collect();
    let name = name.trim();
    if name.chars().count() <= MAX_NAME { name.to_string() } else { format!("{}…", name.chars().take(MAX_NAME).collect::<String>()) }
}

fn fetch(proxy: &tao::event_loop::EventLoopProxy<UserEvent>, id: &str, source: Source) {
    let (proxy, id) = (proxy.clone(), id.to_string());
    std::thread::spawn(move || {
        let result = crx::fetch(&id, &folder().join(&id));
        let _ = proxy.send_event(UserEvent::Extension(Event::Fetched { id, result, source }));
    });
}

fn mtm() -> MainThreadMarker {
    MainThreadMarker::new().expect("擴充功能只在主執行緒管理")
}

// ---------- 整個程式 ----------

impl App {
    pub fn handle_extension(&mut self, event: Event, target: &Target) {
        match event {
            Event::Jobs => {
                while let Some(job) = host::next_job() {
                    job(self, target);
                }
            }
            Event::Fetched { id, result, source } => match result {
                Ok(dir) => host::read(&dir.clone(), mtm(), move |info| {
                    host::later(move |app, _| app.extension_read(id, dir, info, source));
                }),
                Err(reason) => self.install_failed(&id, &reason, source),
            },
            Event::Updates { result, reply } => self.updates_found(result, reply),
        }
    }

    /// 擴充功能能用的視窗：最近使用的，但不能是私密的。
    pub fn front_normal(&mut self) -> Option<&mut Browser> {
        self.normal_index().map(|i| &mut self.windows[i])
    }

    fn asker(&mut self, source: Source) -> Option<&mut Browser> {
        let Source::User(id) = source else { return None };
        self.windows.iter_mut().find(|w| w.window.id() == id)
    }

    fn install_failed(&mut self, id: &str, reason: &str, source: Source) {
        self.shared.extensions.finish(id);
        match self.asker(source) {
            Some(browser) => browser.toast(&format!("沒有安裝擴充功能：{reason}"), None),
            None => eprintln!("[extensions] 更新 {id} 失敗：{reason}"),
        }
    }

    fn extension_read(&mut self, id: String, dir: PathBuf, info: Result<Info, String>, source: Source) {
        let discard = |app: &mut Self, reason: &str| {
            let _ = std::fs::remove_dir_all(&dir);
            app.install_failed(&id, reason, source);
        };
        let mut info = match info {
            Ok(info) if info.theme => return discard(self, "這是佈景主題，不是擴充功能"),
            Ok(info) => info,
            Err(reason) => return discard(self, &reason),
        };
        info.name = clean(&info.name);
        let old = self.shared.extensions.get(&id);
        let wants = match &old {
            Some(old) => permissions::added((&old.permissions, &old.hosts), (&info.permissions, &info.hosts)),
            None => permissions::describe(&info.permissions, &info.hosts),
        };
        if source == Source::Auto {
            // 使用者在下載的時候移除了
            if old.is_none() {
                return discard(self, "已經移除了");
            }
            if !wants.is_empty() {
                let _ = std::fs::remove_dir_all(&dir);
                self.shared.extensions.change(&id, |i| i.waiting = Some(info.version));
                return self.shared.extensions.finish(&id);
            }
            return self.put_in_place(id, dir, info, source);
        }
        if old.is_some() && wants.is_empty() {
            return self.put_in_place(id, dir, info, source);
        }
        let title = match &old {
            Some(_) => format!("要更新「{}」嗎？新版需要更多權限", info.name),
            None => format!("要把「{}」加到 Lumen 嗎？", info.name),
        };
        let updating = old.is_some();
        let button = if updating { "更新" } else { "加入擴充功能" };
        let answered = move |yes: bool| {
            host::later(move |app, _| {
                // 問的時候可能已經從別的視窗移除了
                if yes && (!updating || app.shared.extensions.get(&id).is_some()) {
                    return app.put_in_place(id, dir, info, source);
                }
                let _ = std::fs::remove_dir_all(&dir);
                app.shared.extensions.finish(&id);
            });
        };
        match self.asker(source) {
            Some(browser) => browser.ask_about_extension(&title, &wants, button, answered),
            None => answered(false), // 視窗關掉了
        }
    }

    /// 換成新的檔案並開始執行。使用者已經同意，或不需要問。
    ///
    /// 舊版的頁面開著，或可能嵌在網頁裡時，先讓舊版繼續執行，下次開啟 Lumen 才換：
    /// 現在換的話，沒存的內容會不見，嵌著的還會讓新版開始不了（見 `host::stop`）。
    fn put_in_place(&mut self, id: String, dir: PathBuf, info: Info, source: Source) {
        let old = self.shared.extensions.get(&id);
        let open = host::popup_open(&id)
            || self.windows.iter().any(|w| w.tabs.iter().any(|t| owner(&t.url).is_some_and(|o| o == id)));
        let later = old.is_some() && host::running(&id) && (open || host::may_be_embedded(&id));
        if !later {
            self.stop_extension(&id);
        }
        let mut item = Installed {
            id: id.clone(),
            name: info.name,
            version: info.version,
            description: info.description,
            icon: info.icon,
            dir: dir.file_name().unwrap_or_default().to_string_lossy().to_string(),
            enabled: old.as_ref().is_none_or(|o| o.enabled),
            shown: old.as_ref().is_none_or(|o| o.shown),
            permissions: info.permissions,
            hosts: info.hosts,
            waiting: None,
        };
        if let Some(old) = &old {
            // 執行時另外同意過的也要留著
            item.permissions.extend(old.permissions.iter().filter(|p| !item.permissions.contains(p)).cloned().collect::<Vec<_>>());
            item.hosts.extend(old.hosts.iter().filter(|p| !item.hosts.contains(p)).cloned().collect::<Vec<_>>());
        }
        {
            let mut registry = self.shared.extensions.registry.borrow_mut();
            match registry.items.iter_mut().find(|i| i.id == id) {
                Some(place) => *place = item.clone(),
                None => registry.items.push(item.clone()),
            }
            registry.leftovers.retain(|i| *i != id); // 移除後又裝回來，不能清到新的
            store::save(FILE, &*registry);
        }
        self.shared.extensions.finish(&id);
        let name = item.name.clone();
        if later {
            // 舊版的檔案還在用，下次開啟時 `clean_up` 會刪
            self.shared.extensions.later.borrow_mut().insert(id);
            if let Some(browser) = self.asker(source) {
                browser.toast(&format!("下次開啟 Lumen 時會更新「{name}」"), None);
            }
            return;
        }
        item.remove_other_versions();
        let message = if old.is_some() { format!("已更新「{name}」") } else { format!("已加入「{name}」") };
        self.start_extension(item, move |app, error| {
            let Some(browser) = app.asker(source) else { return };
            match error {
                None => browser.toast(&message, None),
                Some(reason) => browser.toast(&format!("「{name}」沒辦法執行：{reason}"), None),
            }
        });
    }

    fn start_extension(&mut self, item: Installed, done: impl FnOnce(&mut App, Option<String>) + 'static) {
        host::touch();
        if !item.enabled {
            return done(self, None);
        }
        if !available() {
            return done(self, Some("系統太舊".into()));
        }
        let path = item.path();
        self.shared.extensions.later.borrow_mut().remove(&item.id);
        self.sync_extensions();
        host::load(&item.id.clone(), &path, item.permissions, item.hosts, mtm(), move |result| {
            host::later(move |app, _| {
                let reason = result.err();
                {
                    let mut errors = app.shared.extensions.errors.borrow_mut();
                    match &reason {
                        Some(reason) => drop(errors.insert(item.id, reason.clone())),
                        None => drop(errors.remove(&item.id)),
                    }
                }
                host::touch();
                done(app, reason);
            });
        });
    }

    /// 停止執行，並關掉它開著的頁面：WebView 沒有了它就只剩空白。
    fn stop_extension(&mut self, id: &str) {
        for browser in &mut self.windows {
            while let Some(i) = browser.tabs.iter().position(|t| owner(&t.url).is_some_and(|o| o == id)) {
                if browser.tabs.len() == 1 {
                    browser.new_tab(ui::NEWTAB_URL, true);
                }
                let i = browser.tabs.iter().position(|t| owner(&t.url).is_some_and(|o| o == id)).unwrap_or(i);
                browser.close_tab(i);
            }
        }
        host::unload(id);
        self.shared.extensions.errors.borrow_mut().remove(id);
    }

    pub fn enable_extension(&mut self, id: &str, on: bool) {
        self.shared.extensions.change(id, |i| i.enabled = on);
        if !on {
            return self.stop_extension(id);
        }
        if let Some(item) = self.shared.extensions.get(id) {
            self.start_extension(item, |_, _| {});
        }
    }

    /// 連同它存的資料一起刪掉。
    pub fn remove_extension(&mut self, id: &str) {
        if self.shared.extensions.get(id).is_none() {
            return;
        }
        {
            let mut registry = self.shared.extensions.registry.borrow_mut();
            registry.items.retain(|i| i.id != id);
            registry.leftovers.push(id.to_string());
            store::save(FILE, &*registry);
        }
        // 清完之前不能再裝，不然會清到新的。可能剛好在下載更新，那個也要等它結束
        *self.shared.extensions.busy.borrow_mut().entry(id.to_string()).or_default() += 1;
        let id = id.to_string();
        host::erase_data(&id.clone(), mtm(), move || {
            let id = id.clone();
            host::later(move |app, _| {
                app.stop_extension(&id);
                app.sync_extensions();
                app.shared.extensions.forget(&id);
                app.shared.extensions.finish(&id);
            });
        });
    }

    // ---------- 更新 ----------

    /// 定期工作：該問商店有沒有新版了嗎？
    pub fn check_extension_updates(&self) {
        let checked = self.shared.extensions.registry.borrow().checked;
        if store::now_secs().saturating_sub(checked) >= UPDATE_EVERY {
            self.ask_for_updates(None);
        }
    }

    #[cfg(feature = "selftest")]
    pub fn check_extension_updates_now(&self) {
        self.ask_for_updates(None);
    }

    fn ask_for_updates(&self, reply: Option<u64>) {
        let installed: Vec<_> =
            self.shared.extensions.registry.borrow().items.iter().map(|i| (i.id.clone(), i.version.clone())).collect();
        if !available() || installed.is_empty() {
            if let Some(id) = reply {
                internal::reply(id, &json!({ "found": 0 }).to_string());
            }
            return;
        }
        let proxy = self.shared.proxy.clone();
        // 馬上記下來：連不上時也等下一次，不要每分鐘都問
        self.shared.extensions.registry.borrow_mut().checked = store::now_secs();
        store::save(FILE, &*self.shared.extensions.registry.borrow());
        std::thread::spawn(move || {
            let result = crx::updates(&installed);
            let _ = proxy.send_event(UserEvent::Extension(Event::Updates { result, reply }));
        });
    }

    fn updates_found(&mut self, result: Result<Vec<(String, String)>, String>, reply: Option<u64>) {
        let answer = match &result {
            Ok(found) => json!({ "found": found.len() }),
            Err(e) => json!({ "error": e }),
        };
        if let Some(id) = reply {
            internal::reply(id, &answer.to_string());
        }
        let extensions = &self.shared.extensions;
        for (id, version) in result.unwrap_or_default() {
            // 同一版已經在等使用者同意，不用再下載一次
            let known = extensions.get(&id).is_none_or(|i| i.waiting.as_deref() == Some(&version));
            if !known && extensions.begin(&id) {
                fetch(&self.shared.proxy, &id, Source::Auto);
            }
        }
    }

    // ---------- 擴充功能要做的事 ----------

    /// 執行中的擴充功能要更多權限。
    pub fn ask_extension_permissions(
        &mut self,
        id: &str,
        permissions: Vec<String>,
        hosts: Vec<String>,
        answer: impl FnOnce(bool) + 'static,
    ) {
        let Some(item) = self.shared.extensions.get(id) else { return answer(false) };
        let wants = permissions::added((&item.permissions, &item.hosts), (&permissions, &hosts));
        let id = item.id;
        let answered = move |yes: bool| {
            answer(yes);
            if yes {
                host::later(move |app, _| {
                    app.shared.extensions.change(&id, |i| {
                        i.permissions.extend(permissions);
                        i.hosts.extend(hosts);
                    });
                });
            }
        };
        if wants.is_empty() {
            return answered(true);
        }
        match self.front_normal() {
            Some(b) => b.ask_about_extension(&format!("「{}」要更多權限，要允許嗎？", item.name), &wants, "允許", answered),
            None => answered(false),
        }
    }

    /// 開一個分頁，回傳它的編號。沒有指定視窗就用最近使用的一般視窗，都沒有就開一個。
    pub fn open_for_extension(
        &mut self,
        target: &Target,
        window: Option<WindowId>,
        url: &str,
        active: bool,
        then: impl FnOnce(&mut Browser, u64),
    ) -> u64 {
        let wanted = window.and_then(|id| self.windows.iter().position(|w| w.window.id() == id));
        let i = match wanted.or_else(|| self.normal_index()) {
            Some(i) => i,
            None => {
                let window = self.open_window_for_extension(target, &[url.to_string()]);
                let i = self.windows.iter().position(|w| w.window.id() == window).expect("剛開的");
                return self.windows[i].tabs[0].id;
            }
        };
        let browser = &mut self.windows[i];
        let id = browser.open_tab(url, active);
        then(browser, id);
        id
    }

    pub fn open_window_for_extension(&mut self, target: &Target, urls: &[String]) -> WindowId {
        let frame = self.active().frame().cascade();
        let browser = self.open_window(target, Some(frame), false);
        // 新分頁開在目前的旁邊，所以第一個以外的倒著開
        for (i, url) in urls.iter().enumerate().take(1).chain(urls.iter().enumerate().skip(1).rev()) {
            browser.open_tab(url, i == 0);
        }
        browser.window.id()
    }

    pub fn open_extension_options(&mut self, id: &str) -> bool {
        let Some((url, browser)) = host::options_url(id).zip(self.front_normal()) else { return false };
        browser.show_page(&url);
        true
    }

    // ---------- 讓擴充功能知道現況 ----------

    /// 每處理完一個事件呼叫。沒裝擴充功能時什麼都不做。
    pub fn sync_extensions(&mut self) {
        if !available() || (self.shared.extensions.is_empty() && !host::is_tracking()) {
            return;
        }
        let front = self.active_index();
        let model = host::Model {
            focused: self.windows.get(front).filter(|w| !w.is_private()).map(|w| w.window.id()),
            windows: self.windows.iter().filter(|w| !w.is_private()).map(Browser::extension_view).collect(),
        };
        host::update(model, mtm());
        self.windows.iter().filter(|w| !w.is_private()).for_each(Browser::push_extensions);
    }
}

// ---------- 一個視窗 ----------

impl Browser {
    fn extension_view(&self) -> host::WindowState {
        let window = self.ns_window();
        let state = if self.window.fullscreen().is_some() {
            WindowMode::Fullscreen
        } else if self.window.is_minimized() {
            WindowMode::Minimized
        } else {
            WindowMode::Normal
        };
        let tab = |t: &crate::Tab| host::TabState {
            id: t.id,
            view: t.view.as_ref().map(|v| Weak::from_retained(&Retained::into_super(v.webview()) as &Retained<WKWebView>)),
            url: t.url.clone(),
            title: t.title.clone(),
            loading: t.loading,
            pinned: t.pinned,
            muted: t.muted,
            playing: t.playing,
            zoom: t.zoom,
        };
        host::WindowState {
            id: self.window.id(),
            window,
            tabs: self.tabs.iter().map(tab).collect(),
            active: self.active,
            frame: window.frame(),
            screen: window.screen().map_or(NSRect::ZERO, |s| s.frame()),
            state,
        }
    }

    /// 更新工具列上的按鈕。樣子跟著分頁變，所以換分頁、換網頁時也要更新；沒變就不用。
    fn push_extensions(&self) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let now = (host::revision(), tab.id, tab.url.clone());
        if self.extensions_shown.replace(Some(now.clone())) == Some(now) {
            return;
        }
        let registry = self.extensions.registry.borrow();
        let buttons: Vec<Value> = registry
            .items
            .iter()
            .filter(|i| i.enabled && i.shown)
            .filter_map(|i| {
                let button = host::button(&i.id, tab.id)?;
                let label = clean(&button.label);
                Some(json!({
                    "id": i.id,
                    "label": if label.is_empty() { &i.name } else { &label },
                    "icon": if button.icon.is_empty() { &i.icon } else { &button.icon },
                    "badge": button.badge.chars().take(4).collect::<String>(),
                    "enabled": button.enabled,
                }))
            })
            .collect();
        let state = json!({ "any": !registry.items.is_empty(), "buttons": buttons });
        drop(registry);
        let _ = self.chrome.evaluate_script(&format!("window.lumen && lumen.extensions({state})"));
    }

    /// 正在看商店裡某個擴充功能的頁面時，網址列要顯示的安裝按鈕。
    pub fn store_state(&self) -> Option<&'static str> {
        let id = crx::id_from_store_url(&self.tabs.get(self.active)?.url)?;
        Some(if self.extensions.busy.borrow().contains_key(id) {
            "busy"
        } else if self.extensions.get(id).is_some() {
            "installed"
        } else {
            "add"
        })
    }

    /// 按了網址列的安裝按鈕。
    pub fn install_from_store(&mut self) {
        let Some(id) = self.tabs.get(self.active).and_then(|t| crx::id_from_store_url(&t.url)).map(str::to_string) else {
            return;
        };
        if self.extensions.get(&id).is_some() {
            return self.show_page(ui::EXTENSIONS_URL);
        }
        self.install_extension(&id);
    }

    /// 開始下載。安裝前還會問一次。
    pub fn install_extension(&mut self, id: &str) {
        if !available() {
            return self.toast("擴充功能需要 macOS 15.4 以上的版本", None);
        }
        if self.is_private() {
            return self.toast("私密視窗裡不能安裝擴充功能，請用一般視窗", None);
        }
        if !self.extensions.begin(id) {
            return;
        }
        fetch(&self.proxy, id, Source::User(self.window.id()));
        self.toast("正在下載擴充功能…", None);
        self.sync();
    }

    /// 問使用者要不要給權限。不能問的時候（有別的對話框）等於不要。
    fn ask_about_extension(&self, title: &str, wants: &[String], yes: &str, answered: impl FnOnce(bool) + 'static) {
        let id = dialogs::question(move |reply| answered(reply.is_some_and(|r| r.button == 0)));
        let (true, Some(view)) = (self.can_ask(self.active), self.active_view()) else {
            self.toast("先回答開著的對話框，再試一次", None);
            return dialogs::reply(id, None);
        };
        let alert = NSAlert::new(mtm());
        alert.setMessageText(&text(title));
        let detail = if wants.is_empty() {
            "它不需要特別的權限。".to_string()
        } else {
            format!("它可以：\n{}", wants.iter().map(|w| format!("• {w}")).collect::<Vec<_>>().join("\n"))
        };
        alert.setInformativeText(&text(&detail));
        // 不設預設按鈕：下載完才跳出來，使用者可能正在打字
        alert.addButtonWithTitle(&text(yes)).setKeyEquivalent(&text(""));
        alert.addButtonWithTitle(&text("取消")).setKeyEquivalent(&text(ESC));
        alert.setAlertStyle(NSAlertStyle::Informational);
        let webview = Retained::as_ptr(&view.webview()) as usize;
        dialogs::show_question(self.ns_window(), id, webview, alert, Vec::new(), |_| {});
    }

    /// 在這個分頁開網址。擴充功能的頁面和一般網頁不能共用 WebView，要換的時候重建一個。
    pub fn load_in_tab(&mut self, idx: usize, url: &str) {
        self.forget_refusals(idx);
        if self.tabs[idx].view.is_some() && owner(url) != owner(&self.tabs[idx].url) {
            if let Some(view) = &self.tabs[idx].view {
                dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
            }
            self.discard_tab(idx);
        }
        // 不先改 tab.url：載入失敗時畫面還是舊頁面，網址要等 PageLoad 回報才更新
        self.tabs[idx].loading = true;
        self.tabs[idx].state = None;
        match &self.tabs[idx].view {
            Some(view) => {
                self.apply_shields_to(view, url);
                let _ = view.load_url(url);
            }
            None => {
                self.tabs[idx].url = url.to_string();
                self.ensure_view(idx);
                if let Some(view) = self.tabs[idx].view.as_ref().filter(|_| idx == self.active) {
                    let _ = view.set_visible(true);
                }
            }
        }
        self.sync();
    }

    // ---------- 選單 ----------

    /// 工具列上「拼圖」的選單：所有擴充功能。
    pub fn show_extensions_menu(&self, x: f64, y: f64) {
        let m = Menu::new();
        let item = |id: String, label: &str| MenuItem::with_id(id, label.replace('&', "&&"), true, None);
        for i in self.extensions.registry.borrow().items.iter().filter(|i| i.enabled) {
            m.append(&item(format!("{}{}", menu::id::EXT_RUN, i.id), &i.name)).ok();
        }
        if !m.items().is_empty() {
            m.append(&PredefinedMenuItem::separator()).ok();
        }
        m.append(&item(menu::id::EXTENSIONS.into(), "管理擴充功能…")).ok();
        m.append(&item(menu::id::EXT_STORE.into(), "到 Chrome 線上應用程式商店…")).ok();
        self.popup(&m, x, y);
    }

    /// 在某個擴充功能的按鈕上按右鍵。
    pub fn show_extension_menu(&self, id: &str, x: f64, y: f64) {
        let Some(found) = self.extensions.get(id) else { return };
        let m = Menu::new();
        m.append(&MenuItem::new(found.name.replace('&', "&&"), false, None)).ok();
        m.append(&PredefinedMenuItem::separator()).ok();
        let options = host::options_url(id).is_some();
        m.append(&MenuItem::with_id(format!("{}{id}", menu::id::EXT_OPTIONS), "選項…", options, None)).ok();
        m.append(&MenuItem::with_id(format!("{}{id}", menu::id::EXT_HIDE), "從工具列隱藏", true, None)).ok();
        m.append(&MenuItem::with_id(menu::id::EXTENSIONS, "管理擴充功能…", true, None)).ok();
        self.popup(&m, x, y);
    }

    pub fn press_extension(&mut self, id: &str) {
        if self.is_private() {
            return;
        }
        if let Some(tab) = self.tabs.get(self.active) {
            host::press(id, tab.id);
        }
    }

    pub fn handle_extension_menu(&mut self, id: &str) {
        if id == menu::id::EXTENSIONS {
            self.show_page(ui::EXTENSIONS_URL);
        } else if id == menu::id::EXT_STORE {
            self.new_tab(STORE_URL, true);
        } else if let Some(id) = id.strip_prefix(menu::id::EXT_RUN) {
            self.press_extension(id);
        } else if let Some(id) = id.strip_prefix(menu::id::EXT_OPTIONS) {
            let id = id.to_string();
            host::later(move |app, _| { app.open_extension_options(&id); });
        } else if let Some(id) = id.strip_prefix(menu::id::EXT_HIDE) {
            self.extensions.change(id, |i| i.shown = false);
        }
    }

    // ---------- 管理頁 ----------

    pub fn handle_extensions_page(&mut self, req: internal::Request) {
        let id = req.body["id"].as_str().unwrap_or_default().to_string();
        let on = req.body["on"].as_bool().unwrap_or(false);
        let mut reply = json!({ "ok": true });
        match req.body["cmd"].as_str().unwrap_or_default() {
            "list" => reply = self.extension_list(),
            "enable" => host::later(move |app, _| app.enable_extension(&id, on)),
            "show" => self.extensions.change(&id, |i| i.shown = on),
            "remove" => host::later(move |app, _| app.remove_extension(&id)),
            "options" => host::later(move |app, _| { app.open_extension_options(&id); }),
            // 等著使用者同意新權限的那一版
            "update" if self.extensions.get(&id).is_some() => self.install_extension(&id),
            "check" => {
                let reply = req.id;
                return host::later(move |app, _| app.ask_for_updates(Some(reply)));
            }
            "store" => self.new_tab(STORE_URL, true),
            _ => reply = Value::Null,
        }
        internal::reply(req.id, &reply.to_string());
    }

    pub fn extension_list(&self) -> Value {
        let errors = self.extensions.errors.borrow();
        let busy = self.extensions.busy.borrow();
        let later = self.extensions.later.borrow();
        let registry = self.extensions.registry.borrow();
        let items: Vec<Value> = registry
            .items
            .iter()
            .map(|i| {
                let problems = errors.get(&i.id).map(|e| vec![e.clone()]).unwrap_or_else(|| host::problems(&i.id));
                json!({
                    "id": i.id,
                    "name": i.name,
                    "version": i.version,
                    "description": i.description,
                    "icon": i.icon,
                    "enabled": i.enabled,
                    "shown": i.shown,
                    "options": host::options_url(&i.id).is_some(),
                    "access": permissions::describe(&i.permissions, &i.hosts),
                    "waiting": i.waiting,
                    "later": later.contains(&i.id),
                    "busy": busy.contains_key(&i.id),
                    "problems": problems,
                    "failed": errors.contains_key(&i.id),
                })
            })
            .collect();
        json!({ "available": available(), "items": items })
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_disturb_the_dialog() {
        assert_eq!(clean(" Dark\u{202e} Reader\n"), "Dark Reader");
        assert_eq!(clean(&"長".repeat(100)).chars().count(), MAX_NAME + 1);
    }

    #[test]
    fn old_registry_files_still_load() {
        let r: Registry = serde_json::from_str(r#"{"items":[{"id":"a","enabled":true}]}"#).unwrap();
        assert!(r.items[0].enabled && r.items[0].permissions.is_empty() && r.checked == 0);
    }
}
