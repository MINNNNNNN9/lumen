//! 「重量」：每個分頁用了多少記憶體。網址列顯示目前這一頁的，新分頁列出全部，
//! 並且可以當場變輕：清掉用不到的、讓分頁休眠、不載入廣告。
//!
//! 量的是真正的程序用量，和「活動監視器」相同。同一個網站互相開啟的分頁可能共用一個程序，
//! 這時每一個都顯示那個程序的用量，但合計只算一次。

use crate::app::App;
use crate::{Browser, Tab, UserEvent, extensions, host_of, internal, is_web, loadable, memory, menu, output, page, resolve_input, search, shields};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::ffi::c_int;
use std::time::Duration;
use tao::window::WindowId;
use wry::WebViewExtMacOS;

/// 送出清理的通知之後，等這麼久再看輕了多少
const SETTLE: Duration = Duration::from_secs(3);
/// 新分頁的「接著看」列幾頁
const RECENT: usize = 6;

/// 要看到所有視窗才做得了的事
pub enum Event {
    /// 按了網址列上的重量
    Menu { window: WindowId, x: f64, y: f64 },
    Lighten { window: WindowId },
    /// 清理完了，`before` 是清理前的合計
    Lightened { window: WindowId, before: u64 },
    /// 讓別的分頁都休眠
    SleepOthers { window: WindowId },
}

/// 整個 Lumen 目前的用量。
struct Scale {
    total: u64,
    /// 每個網頁程序的用量
    pages: HashMap<c_int, u64>,
}

impl Tab {
    fn pid(&self) -> Option<c_int> {
        self.view.as_ref().and_then(|v| memory::web_process(&v.webview()))
    }
}

impl App {
    fn weigh(&self) -> Scale {
        let tabs = || self.windows.iter().flat_map(|w| &w.tabs);
        let pages: HashMap<c_int, u64> =
            tabs().filter_map(Tab::pid).filter_map(|pid| Some((pid, memory::footprint(pid)?))).collect();
        // 除了網頁：Lumen 自己、每個視窗的外框、擴充功能，以及 WebKit 共用的繪圖和網路程序
        let mut others: HashSet<c_int> = HashSet::from([std::process::id() as c_int]);
        others.extend(self.windows.iter().filter_map(|w| memory::web_process(&w.chrome.webview())));
        others.extend(extensions::processes());
        if let Some(w) = self.windows.first() {
            others.extend(memory::shared_processes(&w.chrome.webview()));
        }
        let others = others.iter().filter(|pid| !pages.contains_key(pid)).filter_map(|pid| memory::footprint(*pid));
        Scale { total: pages.values().sum::<u64>() + others.sum::<u64>(), pages }
    }

    /// 更新每個視窗網址列上的重量。
    pub fn push_weights(&self) {
        for w in &self.windows {
            let _ = w.chrome.evaluate_script(&format!("window.lumen && lumen.weight({})", w.weight()));
        }
    }

    pub(crate) fn handle_weight(&mut self, event: Event) {
        let window = match event {
            Event::Menu { window, .. }
            | Event::Lighten { window }
            | Event::Lightened { window, .. }
            | Event::SleepOthers { window } => window,
        };
        // 等清理的時候視窗可能關了
        let Some(from) = self.windows.iter().position(|w| w.window.id() == window) else { return };
        match event {
            Event::Menu { x, y, .. } => {
                let sleepable = self.listable(from).map(|w| w.sleepable().count()).sum();
                self.windows[from].show_weight_menu(self.weigh().total, sleepable, x, y);
            }
            Event::Lighten { .. } => {
                let before = self.weigh().total;
                memory::trim();
                let proxy = self.shared.proxy.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(SETTLE);
                    let _ = proxy.send_event(UserEvent::Weight(Event::Lightened { window, before }));
                });
            }
            Event::Lightened { before, .. } => {
                self.push_weights();
                self.windows[from].toast(&lightened(before, self.weigh().total), None);
            }
            Event::SleepOthers { .. } => {
                let private = self.windows[from].is_private();
                let mut n = 0;
                for w in self.windows.iter_mut().filter(|w| w.is_private() == private) {
                    for i in w.sleepable().collect::<Vec<_>>() {
                        w.discard_tab(i);
                        n += 1;
                    }
                }
                self.windows[from].toast(&format!("{n} 個分頁休眠了，切回去時會重新載入"), None);
            }
        }
    }

    /// 新分頁送來的指令。
    pub(crate) fn handle_newtab(&mut self, req: internal::Request) {
        // 找不到是哪個視窗的（分頁剛關掉）就什麼都不給，不能猜：可能是私密視窗的
        let Some(from) = self.windows.iter().position(|w| w.tab_by_webview(req.webview).is_some()) else {
            return internal::reply(req.id, "null");
        };
        let id = req.body["id"].as_u64().unwrap_or_default();
        // 私密視窗和一般視窗互相看不到，也碰不到對方的分頁
        let ours = self.listable(from).any(|w| w.tab_index(id).is_some());
        match req.body["cmd"].as_str().unwrap_or_default() {
            "show" if ours => self.show_tab(id),
            "sleep" if ours => {
                for w in &mut self.windows {
                    if let Some(i) = w.tab_index(id).filter(|i| w.can_sleep(*i)) {
                        w.discard_tab(i);
                    }
                }
            }
            "go" => {
                let text = req.body["text"].as_str().unwrap_or_default();
                let w = &mut self.windows[from];
                // 送出後可能馬上切到別的分頁了，要載入的還是原本那個
                if let Some(i) = w.tab_by_webview(req.webview).filter(|_| !text.trim().is_empty()) {
                    w.load_in_tab(i, &loadable(&resolve_input(text)));
                    if i == w.active && let Some(view) = w.active_view() {
                        let _ = view.focus();
                    }
                }
            }
            _ => {}
        }
        internal::reply(req.id, &self.newtab_state(from).to_string());
    }

    fn newtab_state(&self, from: usize) -> Value {
        let scale = self.weigh();
        let mut rows = Vec::new();
        let mut open = HashSet::new();
        let mut listed = HashSet::new();
        for w in self.listable(from) {
            for (i, tab) in w.tabs.iter().enumerate().filter(|(_, t)| is_web(&t.url)) {
                open.insert(tab.url.as_str());
                let used = tab.pid().and_then(|pid| Some((pid, *scale.pages.get(&pid)?)));
                listed.extend(used);
                let bytes = used.map_or(0, |(_, n)| n);
                let row = json!({
                    "id": tab.id,
                    "title": if tab.title.is_empty() { &tab.url } else { &tab.title },
                    "host": host_of(&tab.url),
                    "weight": used.map(|(_, n)| memory::label(n)),
                    "bytes": bytes,
                    "heavy": bytes >= memory::HIGH,
                    "asleep": tab.view.is_none(),
                    "canSleep": w.can_sleep(i),
                });
                rows.push((bytes, row));
            }
        }
        rows.sort_by_key(|(bytes, _)| std::cmp::Reverse(*bytes));
        let listed: u64 = listed.iter().map(|(_, n)| n).sum();
        let private = self.windows[from].is_private();
        let history = self.shared.history.borrow();
        let latest = (!private).then(|| history.latest()).into_iter().flatten();
        let recent: Vec<Value> = latest
            .filter(|(url, _)| is_web(url) && !search::is_results_page(url) && !open.contains(url))
            .take(RECENT)
            .map(|(url, title)| json!({ "url": url, "title": if title.is_empty() { url } else { title }, "host": host_of(url) }))
            .collect();
        json!({
            "total": memory::label(scale.total),
            "other": memory::label(scale.total.saturating_sub(listed)),
            "tabs": rows.into_iter().map(|(_, row)| row).collect::<Vec<_>>(),
            "recent": recent,
        })
    }
}

impl Browser {
    /// 網址列要顯示的重量；內部頁面不顯示。量不到時按鈕還是要在，選單裡有這個網站的廣告開關。
    pub(crate) fn weight(&self) -> Value {
        let Some(tab) = self.tabs.get(self.active).filter(|t| is_web(&t.url)) else { return Value::Null };
        let used = tab.view.as_ref().and_then(|v| memory::usage(&v.webview())).map(|(_, n)| n);
        json!({ "text": used.map_or("—".into(), memory::label), "heavy": used.is_some_and(|n| n >= memory::HIGH) })
    }

    /// 要看到所有視窗才做得了，交給 [`App::handle_weight`]。
    pub(crate) fn ask_weight(&self, event: Event) {
        let _ = self.proxy.send_event(UserEvent::Weight(event));
    }

    /// 正在看的、有聲音的、在用相機或麥克風的不能休眠。載入到一半的也不行：剛送出的表單會不見；
    /// 正在問「要離開嗎」或在列印的，要等它結束。
    pub(crate) fn can_sleep(&self, idx: usize) -> bool {
        let tab = &self.tabs[idx];
        let Some(view) = &tab.view else { return false };
        idx != self.active
            && is_web(&tab.url)
            && !tab.loading
            && !tab.playing
            && self.capture_state(idx) == (false, false)
            && !tab.page.leaving.undecided()
            && !output::is_printing(page::address(&view.webview()))
    }

    fn sleepable(&self) -> impl Iterator<Item = usize> {
        (0..self.tabs.len()).filter(|i| self.can_sleep(*i))
    }

    fn show_weight_menu(&self, total: u64, sleepable: usize, x: f64, y: f64) {
        let Some(tab) = self.tabs.get(self.active) else { return };
        let used = tab.view.as_ref().and_then(|v| memory::usage(&v.webview())).map(|(_, n)| memory::label(n));
        let ads = if !self.settings.borrow().shields {
            menu::Ads::Off
        } else if !shields::is_ready() {
            menu::Ads::Preparing
        } else {
            menu::Ads::Site { skipped: self.shields_on_for(&tab.url) }
        };
        let host = host_of(&tab.url);
        let menu = menu::build_weight_menu(&host, used.as_deref(), &memory::label(total), sleepable, ads);
        self.popup(&menu, x, y);
    }
}

/// WebKit 把記憶體還給系統要一點時間，也可能剛好又載入了別的，所以不一定會變少。
fn lightened(before: u64, after: u64) -> String {
    let (from, to) = (memory::label(before), memory::label(after));
    if after < before && from != to { format!("變輕了：{from} → {to}") } else { format!("已經很輕了，目前 {to}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn says_lighter_only_when_it_is() {
        let mb = |n: u64| n << 20;
        assert_eq!(lightened(mb(684), mb(512)), "變輕了：684 MB → 512 MB");
        assert_eq!(lightened(mb(512), mb(530)), "已經很輕了，目前 530 MB");
        assert_eq!(lightened(mb(512) + 9, mb(512)), "已經很輕了，目前 512 MB");
    }
}
