//! 網址列建議與「搜尋分頁」：從歷程、書籤和開著的分頁找出符合的，交給外框顯示。
//! 比對和排序在 `suggest`，這裡負責資料來源，以及讓外框蓋在網頁上面。
//!
//! 建議面板畫在外框 WebView 裡，但外框平常只有工具列的高度。面板打開時把外框加高、
//! 移到分頁 WebView 的上面，多出來的部分背景是透明的，所以網頁不會被推動或蓋掉。
//! 透明的部分仍然會收到滑鼠事件，所以外框只加高到面板的底部，關掉時馬上縮回來，
//! 否則網頁那一塊會點不到。
//!
//! 輸入的內容只在本機比對，不會送到網路上。

use crate::app::App;
use crate::store::Bookmark;
use crate::suggest::{self, Direct, OpenTab, Page};
use crate::{Browser, Ipc, Rect, UserEvent, is_web, loadable, resolve_input, search, search_url, ui};
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use objc2_foundation::NSArray;
use objc2_web_kit::WKWebView;
use serde_json::json;
use std::cmp::Reverse;
use std::collections::HashMap;
use std::time::Instant;
use tao::dpi::{LogicalPosition, LogicalSize};
use tao::window::WindowId;
use wry::WebViewExtMacOS;

/// 網址 → 書籤標題。`javascript:` 之類的書籤不能出現在建議裡，否則等於繞過書籤的限制。
fn collect_bookmarks<'a>(items: &'a [Bookmark], out: &mut HashMap<&'a str, &'a str>) {
    for item in items {
        match item {
            Bookmark::Url { title, url } if is_web(url) => drop(out.insert(url, title)),
            Bookmark::Url { .. } => {}
            Bookmark::Folder { children, .. } => collect_bookmarks(children, out),
        }
    }
}

/// 外框要的一次查詢。要列出所有視窗的分頁，所以交給 `App` 回答。
pub struct Ask {
    pub window: WindowId,
    /// 外框用來丟掉過時的回覆
    seq: u64,
    text: String,
    /// 可以在網址列裡補字
    inline: bool,
    /// 只搜尋分頁
    tabs_only: bool,
}

impl App {
    /// 第 `from` 個視窗的建議裡可以列出哪些視窗的分頁，自己排第一個。
    /// 私密視窗的分頁不可以出現在一般視窗，反過來也不行。
    pub(crate) fn listable(&self, from: usize) -> impl Iterator<Item = &Browser> {
        let private = self.windows[from].is_private();
        let others = self.windows.iter().enumerate().filter(move |(i, w)| *i != from && w.is_private() == private);
        let others = others.map(|(_, w)| w);
        std::iter::once(&self.windows[from]).chain(others)
    }

    pub(crate) fn answer(&self, ask: &Ask) {
        let Some(from) = self.windows.iter().position(|w| w.window.id() == ask.window) else { return };
        let answer =
            if ask.tabs_only { self.search_tabs(from, &ask.text) } else { self.suggest(from, &ask.text, ask.inline) };
        let payload = json!({ "seq": ask.seq, "rows": answer.rows, "complete": answer.complete });
        let _ = self.windows[from].chrome.evaluate_script(&format!("window.lumen && lumen.suggestions({payload})"));
    }

    fn suggest(&self, from: usize, query: &str, inline: bool) -> suggest::Answer {
        let (bookmarks, history) = (self.shared.bookmarks.borrow(), self.shared.history.borrow());
        let mut marks = HashMap::new();
        collect_bookmarks(&bookmarks.bar, &mut marks);
        collect_bookmarks(&bookmarks.other, &mut marks);
        let visited = &history.entries;
        let pages = visited
            .iter()
            .map(|(url, v)| Page {
                url,
                title: &v.title,
                visits: v.visits,
                last: v.last,
                bookmark: marks.get(url.as_str()).copied(),
            })
            .chain(marks.iter().filter(|(url, _)| !visited.contains_key(**url)).map(|(url, title)| Page {
                url,
                title: "",
                visits: 0,
                last: 0,
                bookmark: Some(title),
            }));
        let direct = (!query.trim().is_empty()).then(|| {
            // `g 貓` 這種指定了搜尋引擎的也是搜尋
            if let Some(url) = search::keyword_url(query) {
                return Direct { url, search: true };
            }
            let url = resolve_input(query);
            let search = url == search_url(query) || loadable(&url) != url;
            Direct { url: if search { search_url(query) } else { url }, search }
        });
        let current = self.windows[from].tabs.get(self.windows[from].active).map(|t| t.id);
        let tabs: Vec<OpenTab> = self
            .listable(from)
            .flat_map(|w| &w.tabs)
            .filter(|t| Some(t.id) != current && t.url != ui::NEWTAB_URL)
            .map(|t| OpenTab { id: t.id, url: &t.url, title: &t.title })
            .collect();
        suggest::suggest(query, direct, pages, &tabs, inline, crate::store::now_secs())
    }

    /// 最近看過的分頁在前，目前這個放最後：打開後直接按 Enter 就回到上一個分頁。
    fn search_tabs(&self, from: usize, query: &str) -> suggest::Answer {
        let mut tabs: Vec<_> = self
            .listable(from)
            .enumerate()
            .flat_map(|(n, w)| {
                w.tabs.iter().enumerate().map(move |(i, t)| {
                    let shown = i == w.active;
                    // 別的視窗正在顯示的分頁，切換視窗時才是最後一次看到它
                    let seen = if shown { t.last_active.max(w.focused_at) } else { t.last_active };
                    ((n == 0 && shown, Reverse(seen)), OpenTab { id: t.id, url: &t.url, title: &t.title })
                })
            })
            .collect();
        tabs.sort_by_key(|(order, _)| *order);
        let open: Vec<OpenTab> = tabs.into_iter().map(|(_, t)| t).collect();
        let closed = self.shared.closed.borrow();
        let closed: Vec<OpenTab> =
            closed.recent().filter(|_| !self.windows[from].is_private()).map(|c| OpenTab { id: c.id, url: &c.url, title: &c.title }).collect();
        suggest::search_tabs(query, &open, &closed)
    }

    /// 切到某個分頁；在別的視窗時把那個視窗帶到前面。
    pub(crate) fn show_tab(&mut self, id: u64) {
        let Some((w, i)) = self.windows.iter_mut().find_map(|w| w.tab_index(id).map(|i| (w, i))) else { return };
        w.select(i);
        // 縮到 Dock 的視窗要先放回來，不然拿不到焦點
        if w.window.is_minimized() {
            w.window.set_minimized(false);
        }
        w.window.set_focus();
        w.focused_at = Instant::now();
    }
}

impl Browser {
    /// 處理外框送來、和網址列有關的指令。回傳 false 表示不是這裡的指令。
    pub(crate) fn handle_omnibox_ipc(&mut self, msg: &Ipc) -> bool {
        match msg.cmd.as_str() {
            "suggest" | "searchTabs" => {
                let _ = self.proxy.send_event(UserEvent::Omnibox(Ask {
                    window: self.window.id(),
                    seq: msg.id,
                    text: msg.text.clone(),
                    inline: msg.inline,
                    tabs_only: msg.cmd == "searchTabs",
                }));
            }
            "showTab" => {
                // 分頁可能在別的視窗，這個視窗的焦點要還給網頁
                if let Some(view) = self.active_view() {
                    let _ = view.focus();
                }
                let _ = self.proxy.send_event(UserEvent::ShowTab(msg.id));
            }
            "overlay" => self.set_overlay(msg.y),
            "forget" => {
                let removed = self.history.borrow_mut().remove(&msg.text);
                if removed {
                    self.forget_closed(Some(&msg.text));
                    self.update_newtab_data();
                }
            }
            _ => return false,
        }
        true
    }

    pub(crate) fn open_tab_search(&mut self) {
        let _ = self.chrome.focus();
        let _ = self.chrome.evaluate_script("window.lumen && lumen.searchTabs()");
    }

    // ---------- 外框的高度與疊放 ----------

    /// 外框要多高：平常是工具列那幾條，面板打開時到面板底部。
    fn chrome_frame_height(&self) -> f64 {
        let window: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        self.chrome_height().max(self.overlay.min(window.height))
    }

    pub(crate) fn layout_chrome(&self) {
        let window: LogicalSize<f64> = self.window.inner_size().to_logical(self.window.scale_factor());
        let _ = self.chrome.set_bounds(Rect {
            position: LogicalPosition::new(0.0, 0.0).into(),
            size: LogicalSize::new(window.width, self.chrome_frame_height()).into(),
        });
    }

    /// `bottom` 是面板底部的位置，0 表示面板關著。
    fn set_overlay(&mut self, bottom: f64) {
        let bottom = if bottom.is_finite() { bottom.max(0.0) } else { 0.0 };
        if bottom == self.overlay {
            return;
        }
        self.overlay = bottom;
        if bottom > 0.0 {
            self.raise_chrome();
        }
        self.layout_chrome();
    }

    /// 切換分頁等由這邊發起的動作：先把面板收掉，不等外框自己發現失去焦點。
    pub(crate) fn close_overlay(&mut self) {
        if self.overlay > 0.0 {
            self.set_overlay(0.0);
            let _ = self.chrome.evaluate_script("window.lumen && lumen.closeSuggest()");
        }
    }

    /// 分頁 WebView 都比外框晚加進視窗，疊在外框上面，所以要把外框移到最上層。
    /// 用 `setSubviews` 調整順序時，AppKit 不會把 view 移除再加回去，輸入焦點才會留在網址列
    /// （`addSubview` 會）。
    fn raise_chrome(&self) {
        let chrome: Retained<WKWebView> = Retained::into_super(self.chrome.webview());
        let chrome: Retained<NSView> = Retained::into_super(chrome);
        let Some(parent) = (unsafe { chrome.superview() }) else { return };
        let mut views = parent.subviews().to_vec();
        if views.last().is_some_and(|v| *v == chrome) {
            return;
        }
        views.retain(|v| *v != chrome);
        views.push(chrome);
        parent.setSubviews(&NSArray::from_retained_slice(&views));
    }
}
