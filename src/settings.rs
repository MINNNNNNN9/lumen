//! 設定頁（`lumen://app/settings`）的後端：把設定交給頁面、檢查頁面送來的值、立刻生效並存檔。
//!
//! 請求已經由 `internal` 確認來自設定頁本身，這裡仍然逐一檢查每個值：頁面只能送
//! 開關、清單裡的選項和網址，不能送檔案路徑。

use crate::app::{App, Shared};
use crate::store::{Appearance, Settings, Startup};
use crate::{
    Browser, UserEvent, default_browser, downloads, filters, host_of, internal, loadable, panels, search, shields,
    sitedata, siteprompts, spawn_shields_refresh, ui,
};
use objc2::MainThreadMarker;
use objc2_app_kit::{
    NSAppearance, NSAppearanceNameAqua, NSAppearanceNameDarkAqua, NSApplication,
};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 記憶體節省可以選的分鐘數
const MEMORY_SAVER_CHOICES: [u32; 6] = [5, 15, 30, 60, 120, 240];

/// 讓設定生效。啟動時（開視窗之前）與每次改變時呼叫。
pub fn apply(settings: &Settings) {
    search::configure(&settings.search_engine, &settings.custom_search);
    downloads::configure(settings.download_dir.clone(), settings.ask_download_location);
    apply_appearance(settings.appearance);
}

/// 設在 NSApplication 上，外框、內部頁面、網頁（`prefers-color-scheme`）、選單和對話框
/// 都會跟著變；沒有指定時跟隨系統。
fn apply_appearance(choice: Appearance) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let name = match choice {
        Appearance::System => None,
        Appearance::Light => Some(unsafe { NSAppearanceNameAqua }),
        Appearance::Dark => Some(unsafe { NSAppearanceNameDarkAqua }),
    };
    let appearance = name.and_then(NSAppearance::appearanceNamed);
    NSApplication::sharedApplication(mtm).setAppearance(appearance.as_deref());
}

impl Settings {
    /// 啟動時沒有分頁要還原、命令列也沒帶網址時開的頁面。
    pub fn startup_page(&self) -> &str {
        match self.startup {
            Startup::Url if !self.startup_url.is_empty() => &self.startup_url,
            _ => ui::NEWTAB_URL,
        }
    }

    pub fn home_page(&self) -> &str {
        if self.home_url.is_empty() { ui::NEWTAB_URL } else { &self.home_url }
    }

    /// 分頁多久沒用就釋放；關掉記憶體節省時是永遠不釋放。
    pub fn discard_after(&self) -> Duration {
        if !self.memory_saver {
            return Duration::MAX;
        }
        // 設定檔可能被手動改成 0，那會讓每個背景分頁馬上被釋放
        Duration::from_secs(u64::from(self.memory_saver_minutes.max(1)) * 60)
    }
}

/// 首頁、啟動頁的網址。只接受 http(s)，而且要是 WebKit 讀得懂的。
fn page_url(text: &str) -> Result<String, String> {
    search::web_url(text)
        .filter(|url| loadable(url) == *url)
        .ok_or_else(|| "網址不正確，只能用 http:// 或 https:// 的網址".to_string())
}

/// 顯示用的路徑，家目錄寫成 `~`。
fn home_relative(path: &Path) -> String {
    match dirs::home_dir().and_then(|home| path.strip_prefix(home).ok().map(Path::to_path_buf)) {
        Some(rest) => format!("~/{}", rest.display()),
        None => path.display().to_string(),
    }
}

/// 加進「關閉廣告阻擋的網站」的主機名稱，寫法和 [`host_of`] 一致才比對得到。
/// 中文網域要先由頁面轉成 punycode，因為 WebKit 回報的網址就是那樣。
fn site_host(text: &str) -> Result<String, String> {
    let host = host_of(&page_url(text).map_err(|_| "網站名稱不正確")?);
    if host.is_empty() || !host.is_ascii() { Err("網站名稱不正確".into()) } else { Ok(host) }
}

/// 清除瀏覽資料的時間範圍 → 從什麼時候開始清（Unix 秒）；全部是 None。
fn range_start(range: &str, now: u64) -> Result<Option<u64>, String> {
    let span = match range {
        "hour" => 3600,
        "day" => 24 * 3600,
        "week" => 7 * 24 * 3600,
        "all" => return Ok(None),
        _ => return Err("沒有這個時間範圍".into()),
    };
    Ok(Some(now.saturating_sub(span)))
}

fn as_bool(value: &Value) -> Result<bool, String> {
    value.as_bool().ok_or_else(|| "設定值不正確".to_string())
}

fn choice<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, String> {
    serde_json::from_value(value.clone()).map_err(|_| "沒有這個選項".to_string())
}

impl Browser {
    /// 開設定頁，`section` 是要顯示的分類（空的就是上次看的那個）。
    pub(crate) fn open_settings(&mut self, section: &str) {
        let Some(i) = self.tabs.iter().position(|t| t.url.starts_with(ui::SETTINGS_URL)) else {
            let hash = if section.is_empty() { "" } else { "#" };
            return self.new_tab(&format!("{}{hash}{section}", ui::SETTINGS_URL), true);
        };
        self.select(i);
        if let (false, Some(view)) = (section.is_empty(), self.active_view()) {
            let _ = view.evaluate_script(&format!("window.lumenSettings && lumenSettings.show({})", json!(section)));
        }
    }

    pub(crate) fn handle_settings(&mut self, req: internal::Request) {
        let (id, body) = (req.id, &req.body);
        let text = |key: &str| body[key].as_str().unwrap_or_default();
        let done = |()| json!({});
        let result = match text("cmd") {
            "state" => Ok(json!({})),
            "set" => self.change_setting(text("key"), &body["value"]).map(done),
            "defaultBrowser" => {
                self.make_default_browser();
                Ok(json!({}))
            }
            "chooseFolder" => {
                self.choose_download_folder();
                Ok(json!({}))
            }
            "resetFolder" => {
                self.set_download_folder(None);
                Ok(json!({}))
            }
            "addOffSite" => self.set_shields_off(text("site"), true).map(done),
            "removeOffSite" => self.set_shields_off(text("site"), false).map(done),
            "filterList" => self.set_filter_list(text("id"), body["on"] == true).map(done),
            "updateFilters" => {
                self.refresh_shields(shields::Mode::Force);
                Ok(json!({}))
            }
            "removeNeverSave" => {
                let mut settings = self.settings.borrow_mut();
                settings.never_save_passwords.retain(|h| h != text("site"));
                settings.save();
                drop(settings); // 下面回覆時還要讀
                Ok(json!({}))
            }
            "removeMediaSite" => {
                let mut settings = self.settings.borrow_mut();
                settings.media_grants.remove(text("origin"), text("top"));
                settings.save();
                drop(settings);
                Ok(json!({}))
            }
            // 這幾個要等 WebKit 做完才回覆
            "clearData" => match self.clear_data(id, body) {
                Ok(()) => return,
                Err(e) => Err(e),
            },
            "siteData" => return self.send_site_data(id),
            "removeSiteData" => return self.remove_site_data(id, text("name")),
            _ => Err("不支援的動作".to_string()),
        };
        self.reply_settings(id, result);
    }

    /// 回覆時一律附上目前的設定，頁面照著重畫；被拒絕的值就會自己跳回原樣。
    pub(crate) fn reply_settings(&self, id: u64, result: Result<Value, String>) {
        let mut reply = json!({ "state": self.settings_state() });
        match result {
            Ok(Value::Object(extra)) => reply.as_object_mut().expect("上面建立的物件").extend(extra),
            Ok(_) => {}
            Err(e) => reply["error"] = e.into(),
        }
        internal::reply(id, &reply.to_string());
    }

    /// 開始要等 WebKit 的工作；做完呼叫回傳的函式，附上要給頁面的內容。
    fn later(&self, id: u64) -> impl Fn(Value) + Clone + 'static {
        let proxy = self.proxy.clone();
        move |extra| {
            let _ = proxy.send_event(UserEvent::SettingsReply { id, extra });
        }
    }

    fn change_setting(&mut self, key: &str, value: &Value) -> Result<(), String> {
        // 這兩個還要更新選單或開關橋接，走原本的路，存檔也在那裡
        match key {
            "bookmarksBar" => {
                let on = as_bool(value)?;
                self.set_bookmarks_bar(on);
                return Ok(());
            }
            "agentBridge" => {
                let on = as_bool(value)?;
                self.set_agent_bridge(on);
                let opened = self.agent_bridge.borrow().is_some();
                return if opened == on { Ok(()) } else { Err("無法開啟 AI agent 橋接".into()) };
            }
            _ => {}
        }
        let text = value.as_str().unwrap_or_default().trim();
        let mut settings = self.settings.borrow_mut();
        let s = &mut *settings;
        match key {
            "startup" => s.startup = choice(value)?,
            "startupUrl" => s.startup_url = page_url(text)?,
            "homeUrl" => s.home_url = if text.is_empty() { String::new() } else { page_url(text)? },
            "appearance" => s.appearance = choice(value)?,
            "searchEngine" => {
                let known = search::ENGINES.iter().any(|e| e.id == text);
                if !known && !(text == search::CUSTOM && !s.custom_search.is_empty()) {
                    return Err("沒有這個搜尋引擎".into());
                }
                s.search_engine = text.to_string();
            }
            "customSearch" if text.is_empty() => {
                s.custom_search.clear();
                if s.search_engine == search::CUSTOM {
                    s.search_engine.clear();
                }
            }
            "customSearch" => {
                let template = search::check_template(text)?;
                // 實際代換一次，確認 WebKit 讀得懂
                let sample = template.replace("%s", "a");
                if loadable(&sample) != sample {
                    return Err("網址不正確".into());
                }
                s.custom_search = template;
            }
            "askDownload" => s.ask_download_location = as_bool(value)?,
            "offerSave" => s.offer_save_passwords = as_bool(value)?,
            "shields" => s.shields = as_bool(value)?,
            "memorySaver" => s.memory_saver = as_bool(value)?,
            "memorySaverMinutes" => {
                s.memory_saver_minutes = MEMORY_SAVER_CHOICES
                    .into_iter()
                    .find(|m| value.as_u64() == Some(u64::from(*m)))
                    .ok_or("沒有這個選項")?;
            }
            _ => return Err("沒有這個設定".into()),
        }
        settings.save();
        drop(settings);
        apply(&self.settings.borrow());
        self.update_newtab_data();
        if key == "shields" {
            // 關著的時候不更新清單，打開時補上
            self.refresh_shields(shields::Mode::Check);
        }
        Ok(())
    }

    /// 已經開著的頁面要重新載入才會重新套用，這裡不替使用者重新載入（可能有沒送出的表單）。
    fn set_shields_off(&mut self, site: &str, off: bool) -> Result<(), String> {
        let mut settings = self.settings.borrow_mut();
        let sites = &mut settings.shields_off_sites;
        if off {
            let host = site_host(site)?;
            if !sites.contains(&host) {
                sites.push(host);
            }
        } else {
            sites.retain(|h| h != site);
        }
        settings.save();
        Ok(())
    }

    fn set_filter_list(&mut self, id: &str, on: bool) -> Result<(), String> {
        let source = filters::optional(id).ok_or("沒有這份過濾清單")?;
        let mut settings = self.settings.borrow_mut();
        let lists = &mut settings.filter_lists;
        lists.retain(|l| l != source.id);
        if on {
            lists.push(source.id.to_string());
        }
        settings.save();
        drop(settings);
        self.refresh_shields(shields::Mode::Check);
        Ok(())
    }

    /// 清除瀏覽資料。頁面在送出之前已經請使用者確認過。
    fn clear_data(&mut self, id: u64, body: &Value) -> Result<(), String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let since = range_start(body["range"].as_str().unwrap_or_default(), now)?;
        let has = |what: &str| body["what"].as_array().is_some_and(|all| all.iter().any(|w| w == what));
        let mut cleared = Vec::new();
        if has("history") {
            cleared.push(format!("歷程記錄 {} 筆", self.clear_history(since)));
        }
        if has("downloads") {
            cleared.push(format!("下載紀錄 {} 筆", self.clear_download_records(since)));
        }
        let (site, cache) = (has("site"), has("cache"));
        if site {
            cleared.push("cookie 與網站資料".into());
        }
        if cache {
            cleared.push("快取".into());
        }
        if cleared.is_empty() {
            return Err("沒有選擇要清除的項目".into());
        }
        let reply = self.later(id);
        let finish = move || reply(json!({ "cleared": cleared }));
        match MainThreadMarker::new() {
            Some(mtm) if site || cache => sitedata::clear(site, cache, since.unwrap_or(0), mtm, finish),
            _ => finish(),
        }
        Ok(())
    }

    /// 清除 `since` 之後的歷程（None 是全部），回傳清掉幾筆。
    fn clear_history(&mut self, since: Option<u64>) -> usize {
        let cleared = self.history.borrow_mut().clear_since(since);
        // 「重新開啟已關閉的分頁」也是瀏覽紀錄的一部分，它沒有記時間，一律清掉
        self.forget_closed(None);
        self.update_newtab_data();
        cleared
    }

    /// 只清紀錄，不刪檔案；還沒下載完的留著，否則會沒辦法取消。
    fn clear_download_records(&mut self, since: Option<u64>) -> usize {
        let mut records = self.downloads.borrow_mut();
        let ids: Vec<u64> = records
            .items
            .iter()
            .filter(|d| !d.state.is_open() && d.started >= since.unwrap_or(0))
            .map(|d| d.id)
            .collect();
        for id in &ids {
            records.remove(*id);
            downloads::forget(*id);
        }
        records.save();
        ids.len()
    }

    fn send_site_data(&self, id: u64) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let reply = self.later(id);
        sitedata::list(mtm, move |sites| reply(json!({ "sites": sites })));
    }

    fn remove_site_data(&self, id: u64, name: &str) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let reply = self.later(id);
        // 移除後重新列一次，頁面顯示的是 WebKit 真正剩下的
        sitedata::remove(name.to_string(), mtm, move || {
            let reply = reply.clone();
            sitedata::list(mtm, move |sites| reply(json!({ "sites": sites })));
        });
    }

    /// 路徑只從系統面板來，選好後由 `UserEvent::DownloadFolder` 送回來。
    fn choose_download_folder(&self) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (start, _) = downloads::folder(self.settings.borrow().download_dir.as_deref());
        let proxy = self.proxy.clone();
        panels::choose_folder(self.ns_window(), &start, mtm, move |path| {
            if let Some(path) = path {
                let _ = proxy.send_event(UserEvent::DownloadFolder(path));
            }
        });
    }

    /// None 是改回系統的下載資料夾。
    pub(crate) fn set_download_folder(&mut self, path: Option<PathBuf>) {
        let mut settings = self.settings.borrow_mut();
        settings.download_dir = path.filter(|p| *p != downloads::system_folder());
        settings.save();
        apply(&settings);
    }

    fn settings_state(&self) -> Value {
        let s = self.settings.borrow();
        let engine = if s.search_engine.is_empty() { search::ENGINES[0].id } else { &s.search_engine };
        json!({
            "startup": s.startup,
            "startupUrl": s.startup_url,
            "homeUrl": s.home_url,
            "appearance": s.appearance,
            "bookmarksBar": s.show_bookmarks_bar,
            "defaultBrowser": { "bundled": default_browser::in_bundle(), "current": default_browser::is_default() },
            "searchEngine": engine,
            "customSearch": s.custom_search,
            "customKeyword": search::CUSTOM_KEYWORD,
            "engines": search::ENGINES
                .iter()
                .map(|e| json!({ "id": e.id, "name": e.name, "keyword": e.keyword }))
                .collect::<Vec<_>>(),
            "downloads": {
                "folder": home_relative(s.download_dir.as_deref().unwrap_or(&downloads::system_folder())),
                "custom": s.download_dir.is_some(),
                "missing": downloads::folder(s.download_dir.as_deref()).1,
                "ask": s.ask_download_location,
            },
            "passwords": { "offerSave": s.offer_save_passwords, "never": s.never_save_passwords },
            "mediaSites": s.media_grants.list().iter().map(|g| json!({
                "name": siteprompts::grant_name(&g.origin, &g.top),
                "kinds": [siteprompts::devices(g.camera, g.microphone)],
                "origin": g.origin,
                "top": g.top,
            })).collect::<Vec<_>>(),
            "shields": { "on": s.shields, "offSites": s.shields_off_sites, "filters": shields::status(&s.filter_lists) },
            "memorySaver": s.memory_saver,
            "memorySaverMinutes": s.memory_saver_minutes,
            "memorySaverChoices": MEMORY_SAVER_CHOICES,
            "agentBridge": self.agent_bridge.borrow().is_some(),
        })
    }

    /// 設定從別的地方改了（選單、別的視窗、系統的回覆），請開著的設定頁重新讀取。
    pub(crate) fn refresh_settings_page(&self) {
        for tab in self.tabs.iter().filter(|t| t.url.starts_with(ui::SETTINGS_URL)) {
            if let Some(view) = &tab.view {
                let _ = view.evaluate_script("window.lumenSettings && lumenSettings.refresh()");
            }
        }
    }
}

impl Shared {
    /// 在背景更新過濾清單。整個關掉時不做定期檢查。
    pub(crate) fn refresh_shields(&self, mode: shields::Mode) {
        let settings = self.settings.borrow();
        if settings.shields || mode == shields::Mode::Force {
            spawn_shields_refresh(self.proxy.clone(), mode, settings.filter_lists.clone());
        }
    }
}

impl App {
    /// 更新用的程序做完了。有新的規則就從規則庫載入，換掉現在用的。
    pub(crate) fn shields_updated(&mut self, result: Result<bool, String>) {
        match result {
            Ok(true) => {}
            Ok(false) => return self.shields_refreshed(Ok(())),
            Err(e) => return self.shields_refreshed(Err(e)),
        }
        let mtm = MainThreadMarker::new().expect("主執行緒");
        let (done, missing) = (self.shared.proxy.clone(), self.shared.proxy.clone());
        shields::load_cached(
            mtm,
            move || {
                let _ = done.send_event(UserEvent::ShieldsLoaded(Ok(())));
            },
            move || {
                let _ = missing.send_event(UserEvent::ShieldsLoaded(Err("找不到剛編譯好的過濾規則".into())));
            },
        );
    }

    /// 更新結束，不管有沒有成功；途中又改了勾選的清單就再跑一次。
    pub(crate) fn shields_refreshed(&mut self, result: Result<(), String>) {
        let error = result.err().unwrap_or_default();
        if !error.is_empty() {
            eprintln!("[shields] {error}");
        }
        if let Some(mode) = shields::finish(&error) {
            self.shared.refresh_shields(mode);
        }
        self.windows.iter().for_each(Browser::refresh_settings_page);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn startup_and_home_pages() {
        let mut s = Settings::default();
        assert_eq!((s.startup_page(), s.home_page()), (ui::NEWTAB_URL, ui::NEWTAB_URL));
        // 選了指定網址但還沒填：開新分頁
        s.startup = Startup::Url;
        assert_eq!(s.startup_page(), ui::NEWTAB_URL);
        s.startup_url = "https://a.com".into();
        s.home_url = "https://b.com".into();
        assert_eq!((s.startup_page(), s.home_page()), ("https://a.com", "https://b.com"));
        s.startup = Startup::NewTab;
        assert_eq!(s.startup_page(), ui::NEWTAB_URL);
    }

    #[test]
    fn memory_saver_time() {
        let mut s = Settings::default();
        assert_eq!(s.discard_after(), Duration::from_secs(30 * 60));
        s.memory_saver_minutes = 0;
        assert_eq!(s.discard_after(), Duration::from_secs(60));
        s.memory_saver = false;
        assert_eq!(s.discard_after(), Duration::MAX);
    }

    #[test]
    fn clearing_ranges() {
        assert_eq!(range_start("hour", 10_000), Ok(Some(6_400)));
        assert_eq!(range_start("week", 10_000), Ok(Some(0)));
        assert_eq!(range_start("all", 10_000), Ok(None));
        assert!(range_start("", 10_000).is_err());
    }

    #[test]
    fn off_sites_match_host_of() {
        assert_eq!(site_host("https://www.Example.com/a?b").as_deref(), Ok("example.com"));
        assert_eq!(site_host("m.example.com").as_deref(), Ok("m.example.com"));
        assert_eq!(site_host("localhost:3000").as_deref(), Ok("localhost"));
        for bad in ["", "a b", "javascript:alert(1)", "lumen://app", "中文.tw"] {
            assert!(site_host(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn page_urls_must_be_loadable() {
        assert_eq!(page_url("example.com").as_deref(), Ok("https://example.com"));
        assert!(page_url("javascript:alert(1)").is_err());
        assert!(page_url("lumen://app/history").is_err());
    }
}
