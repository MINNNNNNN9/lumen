//! 分頁操作：右鍵選單、釘選、靜音、複製、批次關閉、重新開啟已關閉的分頁，以及每個網站的縮放比例。
//! 位置和順序的規則在 `tabstrip`，這裡負責 WebView 和選單。
//!
//! 重新開啟、複製、記憶體節省後切回來，都用 WebKit 的 `interactionState` 還原：上一頁／下一頁
//! 還在；捲動位置由 WebKit 決定，不一定會還原。裡面可能有表單內容，所以只留在記憶體，不寫進
//! 工作階段檔案。

use crate::tabstrip::{self, Closed};
use crate::{Browser, Ipc, Tab, UserEvent, audio, extensions, host_of, is_web, menu, store, ui};
use muda::{Menu, MenuItem, PredefinedMenuItem};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::sel;
use wry::{WebView, WebViewExtMacOS};

/// WebKit 的瀏覽狀態，內容是 WebKit 自己的格式
pub type State = Retained<AnyObject>;
pub type ClosedTabs = tabstrip::ClosedTabs<State>;

/// 分頁右鍵選單的項目：`tab:動作:分頁編號`
const TAB_MENU: &str = "tab:";
/// 「最近關閉的分頁」的項目：`closed:編號`
const CLOSED_MENU: &str = "closed:";

/// 分頁目前的瀏覽狀態；沒有載入的分頁用釋放時留下來的。
pub fn state_of(tab: &Tab) -> Option<State> {
    // 畫面上是當掉的說明頁，要的是當掉前的狀態
    if tab.page.crashed.is_some() {
        return tab.page.crashed.clone();
    }
    // 還在還原時，WebKit 給的狀態會說「正在載入目前這一頁」；拿去還原會多載入一次，把下一頁的紀錄洗掉
    if tab.state.is_some() {
        return tab.state.clone();
    }
    let view = tab.view.as_ref()?;
    let view = view.webview();
    // macOS 12 才有
    if !view.respondsToSelector(sel!(interactionState)) {
        return None;
    }
    unsafe { view.interactionState() }
}

/// 在還沒載入任何東西的 WebView 還原瀏覽狀態。還原不了就直接載入 `url`。
pub fn restore(view: &WebView, state: &State, url: &str) {
    // 狀態只會來自 `state_of`，型別一定對；內容不能用時 WebKit 什麼都不做，網址會是空的
    unsafe { view.webview().setInteractionState(Some(state)) };
    if view.url().is_err() {
        let _ = view.load_url(url);
    }
}

impl Browser {
    /// 處理外框送來、和分頁有關的指令。回傳 false 表示不是這裡的指令。
    pub(crate) fn handle_tab_ipc(&mut self, msg: &Ipc) -> bool {
        match msg.cmd.as_str() {
            "tabMenu" => self.show_tab_menu(msg.id, msg.x, msg.y),
            "reopenTab" => self.reopen_closed(Some(msg.id)),
            "toggleMute" => {
                if let Some(i) = self.tab_index(msg.id) {
                    self.set_muted(i, !self.tabs[i].muted);
                }
            }
            "zoomReset" => self.set_zoom(Some(1.0), 0.0),
            _ => return false,
        }
        true
    }

    /// 處理這裡做出來的選單項目。回傳 false 表示不是。
    pub(crate) fn handle_tab_menu(&mut self, menu_id: &str) -> bool {
        if let Some(id) = menu_id.strip_prefix(CLOSED_MENU) {
            self.reopen_closed(id.parse().ok());
            return true;
        }
        let Some((action, id)) = menu_id.strip_prefix(TAB_MENU).and_then(|rest| rest.split_once(':')) else {
            return false;
        };
        // 選單開著的時候分頁可能已經被關掉（網頁自己 window.close）
        let Some(i) = id.parse().ok().and_then(|id| self.tab_index(id)) else { return true };
        match action {
            "new" => {
                self.new_tab(ui::NEWTAB_URL, true);
                self.move_tab(self.tabs[self.active].id, i + 1);
            }
            "reload" => self.reload_tab(i, false),
            "duplicate" => self.duplicate_tab(i),
            "pin" => self.set_pinned(i, !self.tabs[i].pinned),
            "to-window" => {
                let _ = self.proxy.send_event(UserEvent::MoveTabToWindow { tab: self.tabs[i].id });
            }
            "mute" => self.set_muted(i, !self.tabs[i].muted),
            "close" => self.request_close(i),
            "close-others" => self.close_many(i, tabstrip::others(&self.pinned_flags(), i)),
            "close-right" => self.close_many(i, tabstrip::right_of(&self.pinned_flags(), i)),
            _ => {}
        }
        true
    }

    fn show_tab_menu(&self, id: u64, x: f64, y: f64) {
        let Some(i) = self.tab_index(id) else { return };
        let (tab, flags) = (&self.tabs[i], self.pinned_flags());
        let item = |action: &str, text: &str, enabled: bool| {
            MenuItem::with_id(format!("{TAB_MENU}{action}:{id}"), text, enabled, None)
        };
        let can_reopen = !self.is_private() && self.closed.borrow().recent().next().is_some();
        let menu = Menu::new();
        menu.append_items(&[
            &item("new", "新增分頁", true),
            &PredefinedMenuItem::separator(),
            &item("reload", "重新載入", true),
            &item("duplicate", "複製分頁", true),
            &item("pin", if tab.pinned { "取消釘選分頁" } else { "釘選分頁" }, true),
            &item("to-window", "移到新視窗", self.tabs.len() > 1),
        ])
        .ok();
        if audio::can_mute() {
            menu.append(&item("mute", if tab.muted { "取消分頁靜音" } else { "將分頁靜音" }, true)).ok();
        }
        menu.append_items(&[
            &PredefinedMenuItem::separator(),
            &item("close", "關閉分頁", true),
            &item("close-others", "關閉其他分頁", !tabstrip::others(&flags, i).is_empty()),
            &item("close-right", "關閉右側的分頁", !tabstrip::right_of(&flags, i).is_empty()),
            &PredefinedMenuItem::separator(),
            &MenuItem::with_id(menu::id::REOPEN_TAB, "重新開啟已關閉的分頁", can_reopen, None),
        ])
        .ok();
        self.popup(&menu, x, y);
    }

    pub(crate) fn pinned_flags(&self) -> Vec<bool> {
        self.tabs.iter().map(|t| t.pinned).collect()
    }

    /// 釘選的放到釘選那一段的最後，取消釘選的放到一般分頁的最前面，兩個是同一個位置。
    pub(crate) fn set_pinned(&mut self, idx: usize, pinned: bool) {
        let active = self.tabs[self.active].id;
        let mut tab = self.tabs.remove(idx);
        tab.pinned = pinned;
        self.tabs.insert(tabstrip::slot(&self.pinned_flags(), 0, false), tab);
        self.active = self.tab_index(active).unwrap_or(0);
        self.sync();
    }

    /// `doomed` 要由右到左，關掉前面的才不會影響後面的索引。
    fn close_many(&mut self, keep: usize, doomed: Vec<usize>) {
        if doomed.contains(&self.active) {
            self.select(keep);
        }
        for i in doomed {
            self.request_close(i);
        }
    }

    /// 記憶體節省：放掉 WebView，留下瀏覽狀態，切回來時還原。
    pub(crate) fn discard_tab(&mut self, idx: usize) {
        let tab = &mut self.tabs[idx];
        tab.state = state_of(tab);
        tab.audio = None; // 它抓著 WebView，要先放掉
        if let Some(view) = tab.view.take() {
            extensions::close_page(&tab.url, &view.webview());
        }
        tab.playing = false;
        tab.loading = false;
        self.sync();
    }

    fn duplicate_tab(&mut self, idx: usize) {
        let mut copy = Tab::new(self.factory.alloc_id(), &self.tabs[idx].url, &self.tabs[idx].title, None);
        copy.pinned = self.tabs[idx].pinned;
        copy.muted = self.tabs[idx].muted;
        copy.state = state_of(&self.tabs[idx]);
        self.insert_saved(idx + 1, copy);
    }

    /// 放進一個還沒有 WebView 的分頁並切過去，切過去時才依它的瀏覽狀態建立 WebView。
    fn insert_saved(&mut self, at: usize, tab: Tab) {
        let at = tabstrip::slot(&self.pinned_flags(), at, tab.pinned);
        self.tabs.insert(at, tab);
        if at <= self.active && self.tabs.len() > 1 {
            self.active += 1;
        }
        self.select(at);
    }

    // ---------- 聲音 ----------

    /// 分頁有了新的 WebView 時呼叫。靜音跟著 WebView 走，要重新套用。
    pub(crate) fn watch_audio(&mut self, idx: usize) {
        let proxy = self.proxy.clone();
        let tab = &mut self.tabs[idx];
        let Some(view) = &tab.view else { return };
        let view = Retained::into_super(view.webview());
        if tab.muted {
            audio::set_muted(&view, true);
        }
        let id = tab.id;
        tab.audio = audio::Observer::new(view, move || {
            let _ = proxy.send_event(UserEvent::Audio { tab: id });
        });
    }

    pub(crate) fn refresh_audio(&mut self, id: u64) {
        let Some(i) = self.tab_index(id) else { return };
        let playing = self.tabs[i].view.as_ref().is_some_and(|v| audio::is_playing(&v.webview()));
        if playing != self.tabs[i].playing {
            self.tabs[i].playing = playing;
            self.sync();
        }
    }

    pub(crate) fn set_muted(&mut self, idx: usize, muted: bool) {
        if !audio::can_mute() {
            return;
        }
        self.tabs[idx].muted = muted;
        if let Some(view) = &self.tabs[idx].view {
            audio::set_muted(&view.webview(), muted);
        }
        self.sync();
    }

    // ---------- 縮放 ----------

    /// 改目前分頁的縮放比例（`zoom` 是 None 時依 `delta` 的正負放大或縮小一級）。
    /// 網站的比例會記住，同一個網站的其他分頁也一起變。
    pub(crate) fn set_zoom(&mut self, zoom: Option<f64>, delta: f64) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let zoom = zoom.unwrap_or_else(|| tabstrip::zoom_step(tab.zoom, delta > 0.0));
        if is_web(&tab.url) {
            let host = host_of(&tab.url);
            if let Some(private) = &self.factory.private {
                private.zoom.borrow_mut().insert(host, zoom);
                return store::touch();
            }
            let mut settings = self.settings.borrow_mut();
            if zoom == 1.0 {
                settings.zoom.remove(&host);
            } else {
                settings.zoom.insert(host, zoom);
            }
            settings.save(); // 接著 `App` 會叫每個視窗 `sync_zoom`
        } else {
            self.apply_zoom(self.active, zoom);
            self.sync();
        }
    }

    /// 網站的比例可能改了：套用到開著的分頁。
    pub(crate) fn sync_zoom(&mut self) {
        for i in 0..self.tabs.len() {
            if is_web(&self.tabs[i].url) {
                self.refresh_zoom(i, false);
            }
        }
    }

    pub(crate) fn apply_zoom(&mut self, idx: usize, zoom: f64) {
        self.tabs[idx].zoom = zoom;
        if let Some(view) = &self.tabs[idx].view {
            let _ = view.zoom(zoom);
        }
    }

    /// 分頁有了新的 WebView，或開始載入一頁時呼叫。WebKit 的縮放跟著 WebView 走，
    /// 換網站時不會自己變。內部頁面不記比例，離開就恢復。
    pub(crate) fn refresh_zoom(&mut self, idx: usize, new_site: bool) {
        let tab = &self.tabs[idx];
        let zoom = if is_web(&tab.url) {
            let host = host_of(&tab.url);
            let private = self.factory.private.as_ref().and_then(|p| p.zoom.borrow().get(&host).copied());
            let zoom = private.or_else(|| self.settings.borrow().zoom.get(&host).copied());
            zoom.map_or(1.0, tabstrip::valid_zoom)
        } else if new_site {
            1.0
        } else {
            tab.zoom
        };
        self.apply_zoom(idx, zoom);
    }

    // ---------- 最近關閉的分頁 ----------

    /// `id` 是 None 時開最近關閉的那一個。
    pub(crate) fn reopen_closed(&mut self, id: Option<u64>) {
        if self.is_private() {
            // 清單裡只有一般視窗的分頁，在這裡打開會讓人以為私密視窗也有記
            return self.toast("私密視窗不會記得關掉的分頁", None);
        }
        let found = match id {
            Some(id) => self.closed.borrow_mut().take(id),
            None => self.closed.borrow_mut().pop(),
        };
        let Some(Closed { url, title, pinned, index, state, .. }) = found else { return };
        self.refresh_closed_menu();
        let mut tab = Tab::new(self.factory.alloc_id(), &url, &title, None);
        tab.pinned = pinned;
        tab.state = state;
        self.insert_saved(index, tab);
    }

    /// 清除歷程時一起忘掉。`url` 是 None 時全部清除。
    pub(crate) fn forget_closed(&self, url: Option<&str>) {
        self.closed.borrow_mut().forget(url);
        self.refresh_closed_menu();
    }

    /// 整個程式共用一份清單和一個選單，`self.closed` 改了就要呼叫。
    pub(crate) fn refresh_closed_menu(&self) {
        let menu = &self.app_menu.recently_closed;
        while menu.remove_at(0).is_some() {}
        for c in self.closed.borrow().recent().take(tabstrip::CLOSED_IN_MENU) {
            let label = tabstrip::menu_label(&c.title, &c.url);
            menu.append(&MenuItem::with_id(format!("{CLOSED_MENU}{}", c.id), label, true, None)).ok();
        }
        if menu.items().is_empty() {
            menu.append(&menu::nothing_closed()).ok();
        }
    }
}
