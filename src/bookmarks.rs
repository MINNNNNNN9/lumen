//! 書籤的操作：管理頁（`lumen://app/bookmarks`）、星號選單、書籤列的右鍵與拖曳、
//! 選單列的「書籤」選單、匯入匯出。樹的操作在 bookmark_tree，這裡負責接到畫面。
//!
//! 頁面與選單指書籤用的是「位置＋版本」：版本對不上就不做，請使用者重來一次，
//! 不會改到、刪到別的書籤。表單開著的時間可能很久，改成比對那個位置的內容還是不是
//! 原來那個書籤，這樣別處的小改動不會讓使用者白打字。

use crate::bookmark_tree::{self as tree, Error, Path, Root, Undo, Undone};
use crate::app::Shared;
use crate::store::{self, Bookmark, Bookmarks};
use crate::{Browser, Tab, UserEvent, append_bookmarks, bookmark_dialogs as ask};
use crate::{dialogs, is_web, loadable, menu, netscape, resolve_input, search, tabstrip, ui};
use muda::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use serde_json::{Value, json};
use std::cell::RefCell;
use std::path::PathBuf;
use wry::WebViewExtMacOS;

/// 彈出的資料夾選單最多放幾項
pub const MAX_POPUP: usize = 1000;
/// 選單列的「書籤」選單最多放幾項。每次書籤變動都要重建，放太多會頓
const MAX_MENU_BAR: usize = 300;
/// 送給外框的書籤列項目上限；再寬的螢幕也放不下這麼多，其餘的在「»」裡
pub const MAX_BAR: usize = 200;
/// 「移到」選單最多列幾個資料夾
const MAX_MOVE_TARGETS: usize = 200;
/// 超過這麼多個分頁，「全部開啟」要先確認
const CONFIRM_OPEN: usize = 10;
const MAX_OPEN: usize = 100;
/// 書籤檔的大小上限。帶圖示的匯出檔可以到幾十 MB
const MAX_IMPORT: u64 = 200 << 20;

const STALE: &str = "書籤剛才在別處變動過，請再試一次";
const BAD_URL: &str = "網址不正確。可以用 http、https 或 file 開頭的網址。";

/// 右鍵選單、星號選單裡的動作（開頭都是 [`menu::id::BM_PREFIX`]）
mod id {
    pub const OPEN_TAB: &str = "bm-open-tab";
    pub const OPEN_ALL: &str = "bm-open-all";
    pub const EDIT: &str = "bm-edit";
    pub const REMOVE: &str = "bm-remove";
    /// 移除這個網址的所有書籤（星號選單）
    pub const REMOVE_ALL: &str = "bm-remove-all";
    pub const NEW_FOLDER: &str = "bm-new-folder";
    pub const MOVE_TO_NEW: &str = "bm-move-new";
    /// 後面接目的資料夾的位置
    pub const MOVE: &str = "bm-move:";
}

/// 所有視窗共用的
pub struct State {
    /// 目前的書籤版本，跟著畫面送給外框
    pub rev: RefCell<String>,
    undo: RefCell<Option<Undo>>,
}

impl State {
    pub fn new(bookmarks: &Bookmarks) -> Self {
        Self { rev: RefCell::new(bookmarks.revision()), undo: RefCell::new(None) }
    }
}

/// 這個視窗最近一次彈出的書籤選單
#[derive(Default)]
pub struct Popup {
    /// 針對的書籤：(當時的版本, 位置)
    target: Option<(String, Path)>,
    /// 測試時選單不真的彈出來（會卡住主迴圈），留在這裡檢查
    #[cfg(feature = "selftest")]
    pub menu: Option<Menu>,
}

/// 表單、面板有了結果
pub enum Event {
    Edit { path: Path, original: Bookmark, title: String, url: Option<String> },
    /// 新增資料夾；`moving` 有東西時順便把它搬進去
    NewFolder { parent: Path, index: usize, title: String, moving: Option<(Path, Bookmark)> },
    OpenAll(Vec<(String, String)>),
    Import(PathBuf),
    Export(PathBuf),
}

impl From<Error> for String {
    fn from(e: Error) -> String {
        e.to_string()
    }
}

/// 使用者打的網址 → 書籤的網址；補上協定，不接受搜尋字詞和不能開啟的網址。
fn url_from_input(text: &str) -> Option<String> {
    let text = text.trim();
    let url = resolve_input(text);
    let is_search = url != text && (url == search::url(text) || search::keyword_url(text).is_some());
    let usable = tree::openable(&url) && loadable(&url) == url && !is_search;
    usable.then_some(url)
}

fn delete_label(removed: &[Bookmark]) -> String {
    match removed {
        [item @ Bookmark::Url { .. }] => format!("已刪除「{}」", tree::title_of(item)),
        [Bookmark::Folder { title, children }] => match store::count_urls(children) {
            0 => format!("已刪除資料夾「{title}」"),
            n => format!("已刪除資料夾「{title}」和裡面的 {n} 個書籤"),
        },
        _ => format!("已刪除 {} 個項目", removed.len()),
    }
}

fn parse_paths(body: &Value) -> Result<Vec<Path>, String> {
    let list = body["paths"].as_array().ok_or(Error::Missing)?;
    let paths = list.iter().map(|p| Path::parse(p.as_str()?)).collect::<Option<Vec<_>>>();
    Ok(paths.ok_or(Error::Missing)?)
}

fn parse_path(value: &Value) -> Result<Path, String> {
    Ok(value.as_str().and_then(Path::parse).ok_or(Error::Missing)?)
}

fn parse_index(body: &Value) -> usize {
    body["index"].as_u64().map_or(usize::MAX, |i| i as usize)
}

fn separator() -> PredefinedMenuItem {
    PredefinedMenuItem::separator()
}

fn entry(id: &str, text: &str) -> MenuItem {
    MenuItem::with_id(id, text, true, None)
}

impl Shared {
    /// 選單列的「書籤」選單跟上目前的書籤。
    pub fn fill_bookmarks_menu(&self) {
        let list = &self.app_menu.bookmarks;
        for i in (self.app_menu.bookmarks_fixed..list.items().len()).rev() {
            list.remove_at(i);
        }
        let bookmarks = self.bookmarks.borrow();
        let mut budget = MAX_MENU_BAR;
        let mut items = Vec::new();
        append_bookmarks(&mut items, &bookmarks.bar, &mut budget);
        if !bookmarks.other.is_empty() {
            let mut children = Vec::new();
            append_bookmarks(&mut children, &bookmarks.other, &mut budget);
            let other = Submenu::new(tree::root_title(Root::Other), true);
            children.iter().for_each(|item| drop(other.append(item.as_ref())));
            if !items.is_empty() {
                items.push(Box::new(separator()));
            }
            items.push(Box::new(other));
        }
        if items.is_empty() {
            items.push(Box::new(MenuItem::new("（還沒有書籤）", false, None)));
        }
        items.iter().for_each(|item| drop(list.append(item.as_ref())));
    }

    /// 記下剛做的事，之後可以復原。要在改完之後呼叫。
    fn remember_undo(&self, label: String, before: Bookmarks, removed: Vec<Bookmark>) {
        let undo = Undo::new(label, before, &self.bookmarks.borrow(), removed);
        *self.bm.undo.borrow_mut() = Some(undo);
    }
}

impl Browser {
    // ---------- 改動 ----------

    /// 書籤改動後都要呼叫。存檔之後 `App` 會更新每個視窗、選單列和開著的管理頁。
    pub fn bookmarks_changed(&self) {
        let bookmarks = self.bookmarks.borrow();
        *self.bm.rev.borrow_mut() = bookmarks.revision();
        bookmarks.save();
    }

    /// 只通知管理頁有變動，內容由頁面自己經過驗證的通道來拿。
    pub fn notify_bookmark_pages(&self) {
        for tab in self.tabs.iter().filter(|t| t.url == ui::BOOKMARKS_URL) {
            if let Some(view) = &tab.view {
                let _ = view.evaluate_script("window.dispatchEvent(new Event('lumen-bookmarks'))");
            }
        }
    }

    fn bookmarks_rev(&self) -> String {
        self.bookmarks.borrow().revision()
    }

    fn add_bookmark(&mut self, folder: &Path, index: usize, item: Bookmark) -> Result<Path, Error> {
        let path = self.bookmarks.borrow_mut().insert(folder, index, item)?;
        self.bookmarks_changed();
        Ok(path)
    }

    fn delete_bookmarks(&mut self, paths: &[Path]) -> Result<(), Error> {
        let before = self.bookmarks.borrow().clone();
        let removed = self.bookmarks.borrow_mut().remove(paths)?;
        self.remember_undo(delete_label(&removed), before, removed);
        self.bookmarks_changed();
        Ok(())
    }

    fn move_bookmarks(&mut self, paths: &[Path], folder: &Path, index: usize) -> Result<Vec<Path>, Error> {
        let before = self.bookmarks.borrow().clone();
        let placed = self.bookmarks.borrow_mut().relocate(paths, folder, index)?;
        if *self.bookmarks.borrow() != before {
            let label = {
                let bookmarks = self.bookmarks.borrow();
                let what = match &placed[..] {
                    [one] => format!("「{}」", bookmarks.get(one).map(tree::title_of).unwrap_or_default()),
                    many => format!(" {} 個項目", many.len()),
                };
                // 目的地的位置可能因為搬走東西而變了，名稱從搬完的位置找
                let parent = placed.first().and_then(Path::split).map(|(parent, _)| parent);
                let to = parent.as_ref().and_then(|p| bookmarks.folder_title(p)).unwrap_or_default();
                format!("已把{what}移到「{to}」")
            };
            self.remember_undo(label, before, Vec::new());
            self.bookmarks_changed();
        }
        Ok(placed)
    }

    pub fn undo_bookmarks(&mut self) {
        let Some(undo) = self.bm.undo.take() else { return };
        let done = undo.apply(&mut self.bookmarks.borrow_mut());
        let message = match done {
            Undone::Restored => "已復原",
            Undone::PutBack => "書籤後來又變動過，刪除的項目已放回「其他書籤」最後面",
            Undone::TooLate => "書籤後來又變動過，沒辦法復原",
        };
        self.bookmarks_changed();
        self.toast(message, None);
    }

    /// 說明剛做的事，按一下提示就能復原。
    fn toast_undo(&self) {
        let Some(label) = self.bm.undo.borrow().as_ref().map(|u| u.label.clone()) else { return };
        let payload = json!({ "text": format!("{label}（按一下復原）"), "action": "bookmarkUndo" });
        let _ = self.chrome.evaluate_script(&format!("window.lumen && lumen.toast({payload})"));
    }

    /// 不是從管理頁來的操作（外框、選單）：結果用提示訊息說。
    fn report<T>(&self, result: Result<T, impl std::fmt::Display>) {
        match result {
            Ok(_) => self.toast_undo(),
            Err(e) => self.toast(&e.to_string(), None),
        }
    }

    // ---------- 開啟 ----------

    /// 每個開一個分頁，切到第一個。其他的等切過去才載入，一次開很多也不會吃光記憶體。
    fn open_many(&mut self, urls: Vec<(String, String)>) {
        // 目前的是釘選分頁時，放在所有釘選分頁後面
        let first = tabstrip::slot(&self.pinned_flags(), self.active + 1, false);
        for (i, (url, title)) in urls.into_iter().take(MAX_OPEN).enumerate() {
            let id = self.factory.alloc_id();
            self.tabs.insert(first + i, Tab::new(id, &url, &title, None));
        }
        self.select(first);
    }

    /// 給管理頁用。數量多時先回報數量，頁面確認後帶 `confirmed` 再來一次。
    fn open_from_page(&mut self, paths: &[Path], confirmed: bool) -> Result<Value, String> {
        let urls = tree::openable_urls(&self.bookmarks.borrow().selected(paths)?);
        match urls.len() {
            0 => Err("沒有可以開啟的網址（javascript: 之類的不能從書籤開啟）".into()),
            1 => {
                self.new_tab(&urls[0].0, true);
                Ok(json!({}))
            }
            n if n > MAX_OPEN => Err(format!("一次最多開啟 {MAX_OPEN} 個，這裡有 {n} 個")),
            n if n > CONFIRM_OPEN && !confirmed => Ok(json!({ "confirm": n })),
            _ => {
                self.open_many(urls);
                Ok(json!({}))
            }
        }
    }

    fn open_from_menu(&mut self, path: &Path) {
        let urls = self.bookmarks.borrow().selected(std::slice::from_ref(path)).map(|items| tree::openable_urls(&items));
        let Ok(urls) = urls else { return };
        let n = urls.len();
        if n == 0 || n > MAX_OPEN {
            let text = if n == 0 { "沒有可以開啟的網址".into() } else { format!("一次最多開啟 {MAX_OPEN} 個，這裡有 {n} 個") };
            self.toast(&text, None);
        } else if n > CONFIRM_OPEN {
            let Some(mtm) = self.before_dialog() else { return };
            let send = self.bookmark_sender();
            ask::confirm(
                self.ns_window(),
                &format!("要開啟 {n} 個分頁嗎？"),
                "除了第一個，其他的等切換過去才會載入。",
                "全部開啟",
                mtm,
                move || send(Event::OpenAll(urls.clone())),
            );
        } else {
            self.open_many(urls);
        }
    }

    // ---------- 管理頁 ----------

    fn bookmark_state(&self) -> Value {
        let bookmarks = self.bookmarks.borrow();
        json!({
            "rev": bookmarks.revision(),
            "bar": bookmarks.bar,
            "other": bookmarks.other,
            "undo": self.bm.undo.borrow().as_ref().map(|u| json!({ "label": u.label, "at": u.after() })),
        })
    }

    /// 管理頁的請求。會改東西的都要帶頁面看到的版本；不論結果如何都附上目前的
    /// 書籤，頁面不用再問一次。
    pub fn bookmarks_request(&mut self, body: &Value) -> Value {
        let cmd = body["cmd"].as_str().unwrap_or_default();
        let result = match cmd {
            "list" if body["rev"] == self.bookmarks_rev() => return json!({ "same": true }),
            "list" => Ok(json!({})),
            "undo" => {
                self.undo_bookmarks();
                Ok(json!({}))
            }
            "import" | "export" => {
                self.pick_bookmark_file(cmd == "import");
                return json!({ "same": true });
            }
            _ if body["rev"] != self.bookmarks_rev() => Ok(json!({ "stale": true })),
            _ => self.edit_from_page(cmd, body),
        };
        let mut reply = self.bookmark_state();
        match result {
            Ok(Value::Object(extra)) => reply.as_object_mut().unwrap().extend(extra),
            Ok(_) => {}
            Err(e) => reply["error"] = json!(e),
        }
        reply
    }

    fn edit_from_page(&mut self, cmd: &str, body: &Value) -> Result<Value, String> {
        let title = tree::clean_title(body["title"].as_str().unwrap_or_default());
        let url = body["url"].as_str().unwrap_or_default();
        let placed = match cmd {
            "edit" => {
                let path = parse_path(&body["path"])?;
                let url = self.checked_url(&path, &title, url)?;
                self.bookmarks.borrow_mut().edit(&path, &title, url.as_deref())?;
                self.bookmarks_changed();
                vec![path]
            }
            "newFolder" | "newBookmark" => {
                let item = if cmd == "newFolder" {
                    if title.is_empty() {
                        return Err("資料夾要有名稱".into());
                    }
                    Bookmark::Folder { title, children: Vec::new() }
                } else {
                    let url = url_from_input(url).ok_or(BAD_URL)?;
                    Bookmark::Url { title, url }
                };
                vec![self.add_bookmark(&parse_path(&body["parent"])?, parse_index(body), item)?]
            }
            "move" => self.move_bookmarks(&parse_paths(body)?, &parse_path(&body["parent"])?, parse_index(body))?,
            "remove" => {
                self.delete_bookmarks(&parse_paths(body)?)?;
                Vec::new()
            }
            "open" => return self.open_from_page(&parse_paths(body)?, body["confirmed"] == true),
            _ => return Err("不認得的指令".into()),
        };
        // 讓頁面能把動過的項目標出來
        Ok(json!({ "paths": placed.iter().map(Path::to_string).collect::<Vec<_>>() }))
    }

    /// 修改後的網址；資料夾沒有網址。沒改網址就不檢查，否則從別的瀏覽器匯入的
    /// `chrome://` 之類的書籤連改名都不行。
    fn checked_url(&self, path: &Path, title: &str, input: &str) -> Result<Option<String>, String> {
        match self.bookmarks.borrow().get(path).ok_or(Error::Missing)? {
            Bookmark::Folder { .. } if title.is_empty() => Err("資料夾要有名稱".into()),
            Bookmark::Folder { .. } => Ok(None),
            Bookmark::Url { url, .. } if url == input.trim() => Ok(None),
            Bookmark::Url { .. } => Ok(Some(url_from_input(input).ok_or(BAD_URL)?)),
        }
    }

    // ---------- 選單 ----------

    fn popup_bookmark_menu(&mut self, menu: Menu, x: f64, y: f64) {
        #[cfg(feature = "selftest")]
        {
            let _ = (x, y);
            self.bookmark_popup.menu = Some(menu);
        }
        #[cfg(not(feature = "selftest"))]
        self.popup(&menu, x, y);
    }

    /// 按了星號（或 ⌘D）。還沒加入就先加到書籤列，再彈出選單讓使用者改名、換資料夾或移除。
    pub fn bookmark_star(&mut self, x: f64, y: f64) {
        let Some(tab) = self.tabs.get(self.active).filter(|t| is_web(&t.url)) else { return };
        let (title, url) = (tree::clean_title(&tab.title), tab.url.clone());
        let found = self.bookmarks.borrow().find(&url);
        let (path, header) = match found.first() {
            Some(path) => {
                let bookmarks = self.bookmarks.borrow();
                let folder = path.split().and_then(|(p, _)| Some(bookmarks.folder_title(&p)?.to_string()));
                (path.clone(), format!("已在「{}」", tree::menu_label(&folder.unwrap_or_default())))
            }
            None => {
                let bar = Path { root: Root::Bar, at: Vec::new() };
                let Ok(path) = self.add_bookmark(&bar, usize::MAX, Bookmark::Url { title, url }) else { return };
                (path, "已加入書籤列".to_string())
            }
        };
        let remove = if found.len() > 1 { format!("移除書籤（共 {} 個）", found.len()) } else { "移除書籤".into() };
        let menu = Menu::new();
        menu.append_items(&[
            &MenuItem::new(header, false, None),
            &separator(),
            &entry(id::EDIT, "編輯名稱與網址…"),
            &self.move_menu(&path),
            &entry(id::REMOVE_ALL, &remove),
            &separator(),
            &entry(menu::id::BM_MANAGE, "書籤管理"),
        ])
        .ok();
        self.bookmark_popup.target = Some((self.bookmarks_rev(), path));
        self.popup_bookmark_menu(menu, x, y);
    }

    /// 書籤列的右鍵選單；`path` 是空的表示按在空白處。
    pub fn show_bookmark_context(&mut self, rev: &str, path: &str, x: f64, y: f64) {
        let path = Path::parse(if path.is_empty() { "bar" } else { path });
        let Some(path) = path.filter(|_| rev == self.bookmarks_rev()) else {
            self.toast(STALE, None);
            return self.sync();
        };
        let menu = Menu::new();
        match self.bookmarks.borrow().get(&path) {
            Some(Bookmark::Url { .. }) => {
                menu.append(&entry(id::OPEN_TAB, "在新分頁開啟")).ok();
            }
            Some(item @ Bookmark::Folder { .. }) => {
                let n = tree::openable_urls(std::slice::from_ref(item)).len();
                menu.append(&MenuItem::with_id(id::OPEN_ALL, format!("全部在新分頁開啟（{n}）"), n > 0, None)).ok();
            }
            None => {}
        }
        if !path.at.is_empty() {
            menu.append_items(&[
                &separator(),
                &entry(id::EDIT, "編輯…"),
                &self.move_menu(&path),
                &entry(id::REMOVE, "刪除"),
                &separator(),
            ])
            .ok();
        }
        menu.append_items(&[&entry(id::NEW_FOLDER, "新增資料夾…"), &entry(menu::id::BM_MANAGE, "書籤管理")]).ok();
        if path.at.is_empty() {
            let shown = self.settings.borrow().show_bookmarks_bar;
            menu.append_items(&[&separator(), &CheckMenuItem::with_id(menu::id::TOGGLE_BAR, "顯示書籤列", true, shown, None)]).ok();
        }
        self.bookmark_popup.target = Some((self.bookmarks_rev(), path));
        self.popup_bookmark_menu(menu, x, y);
    }

    /// 「移到資料夾」子選單，用縮排表示階層，目前所在的打勾。
    fn move_menu(&self, path: &Path) -> Submenu {
        let menu = Submenu::new("移到資料夾", true);
        let here = path.split().map(|(parent, _)| parent);
        let bookmarks = self.bookmarks.borrow();
        let folders = bookmarks.folders();
        for (folder, title) in folders.iter().take(MAX_MOVE_TARGETS) {
            let current = here.as_ref() == Some(folder);
            let label = format!("{}{}", "　".repeat(folder.at.len()), tree::menu_label(title));
            let usable = !current && !folder.is_within(path);
            menu.append(&CheckMenuItem::with_id(format!("{}{folder}", id::MOVE), label, usable, current, None)).ok();
        }
        if folders.len() > MAX_MOVE_TARGETS {
            menu.append(&entry(menu::id::BM_MANAGE, "在書籤管理中檢視全部…")).ok();
        }
        menu.append_items(&[&separator(), &entry(id::MOVE_TO_NEW, "新資料夾…")]).ok();
        menu
    }

    pub fn handle_bookmark_menu(&mut self, menu_id: &str) {
        match menu_id {
            menu::id::BM_MANAGE => return self.show_page(ui::BOOKMARKS_URL),
            menu::id::BM_IMPORT => return self.pick_bookmark_file(true),
            menu::id::BM_EXPORT => return self.pick_bookmark_file(false),
            _ => {}
        }
        // 其他的都是針對彈出選單時的那個書籤
        let Some((rev, path)) = self.bookmark_popup.target.take() else { return };
        if rev != self.bookmarks_rev() {
            return self.toast(STALE, None);
        }
        let item = self.bookmarks.borrow().get(&path).cloned();
        if let Some(folder) = menu_id.strip_prefix(id::MOVE).and_then(Path::parse) {
            let result = self.move_bookmarks(&[path], &folder, usize::MAX);
            return self.report(result);
        }
        match (menu_id, item) {
            (id::OPEN_TAB, Some(Bookmark::Url { url, .. })) => self.open_bookmark(&url, true),
            (id::OPEN_ALL, Some(_)) => self.open_from_menu(&path),
            (id::EDIT, Some(item)) => {
                let url = if let Bookmark::Url { url, .. } = &item { Some(url.clone()) } else { None };
                let title = match &item {
                    Bookmark::Url { title, .. } | Bookmark::Folder { title, .. } => title.clone(),
                };
                self.ask_edit(path, item, &title, url, "");
            }
            (id::REMOVE, Some(_)) => {
                let result = self.delete_bookmarks(&[path]);
                self.report(result);
            }
            (id::REMOVE_ALL, Some(Bookmark::Url { url, .. })) => {
                let paths = self.bookmarks.borrow().find(&url);
                let result = self.delete_bookmarks(&paths);
                self.report(result);
            }
            // 放在按的那個後面；按在空白處就放最後
            (id::NEW_FOLDER, _) => match path.split() {
                Some((parent, i)) => self.ask_new_folder(parent, i + 1, None),
                None => self.ask_new_folder(path, usize::MAX, None),
            },
            (id::MOVE_TO_NEW, Some(item)) => {
                if let Some((parent, i)) = path.split() {
                    self.ask_new_folder(parent, i + 1, Some((path, item)));
                }
            }
            _ => {}
        }
    }

    // ---------- 書籤列的拖曳 ----------

    pub fn move_on_bar(&mut self, rev: &str, path: &str, folder: &str, index: usize) {
        let (Some(path), Some(folder)) = (Path::parse(path), Path::parse(folder)) else { return };
        if rev != self.bookmarks_rev() {
            self.toast(STALE, None);
            return self.sync();
        }
        match self.move_bookmarks(&[path], &folder, index) {
            // 在書籤列上換位置看得見結果，不用提示；放進資料夾就看不見了
            Ok(_) if folder.at.is_empty() => {}
            result => self.report(result),
        }
    }

    /// 把連結拖到書籤列上。
    pub fn drop_on_bar(&mut self, rev: &str, url: &str, folder: &str, index: usize) {
        if !is_web(url) || loadable(url) != url {
            return self.toast("只能把 http 或 https 的連結加入書籤列", None);
        }
        let title = match self.tabs.get(self.active) {
            Some(tab) if tab.url == url => tab.title.clone(),
            _ => ask::dragged_title(url)
                .or_else(|| self.history.borrow().entries.get(url).map(|v| v.title.clone()))
                .unwrap_or_default(),
        };
        let title = Some(tree::clean_title(&title)).filter(|t| !t.is_empty()).unwrap_or_else(|| crate::host_of(url));
        // 位置過時的話放到最後，不要因為這樣就不加
        let place = Path::parse(folder).filter(|_| rev == self.bookmarks_rev()).map(|folder| (folder, index));
        let (folder, index) = place.unwrap_or((Path { root: Root::Bar, at: Vec::new() }, usize::MAX));
        let place = self.bookmarks.borrow().folder_title(&folder).unwrap_or_default().to_string();
        match self.add_bookmark(&folder, index, Bookmark::Url { title: title.clone(), url: url.to_string() }) {
            Ok(_) => self.toast(&format!("已把「{title}」加入「{place}」"), None),
            Err(e) => self.toast(&e.to_string(), None),
        }
    }

    // ---------- 表單與面板 ----------

    /// 網頁的對話框開著時，我們的表單會排在它後面，等於網頁能擋住使用者，所以先收掉。
    fn before_dialog(&self) -> Option<MainThreadMarker> {
        if let Some(view) = self.active_view() {
            dialogs::close_for(Retained::as_ptr(&view.webview()) as usize, self.ns_window());
        }
        MainThreadMarker::new()
    }

    /// 把表單的結果送回這個視窗。
    fn bookmark_sender(&self) -> impl Fn(Event) + 'static {
        let (proxy, window) = (self.proxy.clone(), self.window.id());
        move |event| drop(proxy.send_event(UserEvent::Bookmark { window, event }))
    }

    fn ask_edit(&self, path: Path, original: Bookmark, title: &str, url: Option<String>, info: &str) {
        let Some(mtm) = self.before_dialog() else { return };
        let mut fields = vec![("名稱", title)];
        if let Some(url) = &url {
            fields.push(("網址", url));
        }
        let heading = if url.is_some() { "編輯書籤" } else { "重新命名資料夾" };
        let send = self.bookmark_sender();
        ask::form(self.ns_window(), heading, info, &fields, mtm, move |values| {
            let mut values = values.into_iter();
            let title = values.next().unwrap_or_default();
            let event = Event::Edit { path: path.clone(), original: original.clone(), title, url: values.next() };
            send(event);
        });
    }

    fn ask_new_folder(&self, parent: Path, index: usize, moving: Option<(Path, Bookmark)>) {
        let Some(mtm) = self.before_dialog() else { return };
        let info = match &moving {
            Some((_, item)) => format!("「{}」會移到這個資料夾。", tree::title_of(item)),
            None => String::new(),
        };
        let send = self.bookmark_sender();
        ask::form(self.ns_window(), "新增資料夾", &info, &[("名稱", "新資料夾")], mtm, move |values| {
            let title = values.into_iter().next().unwrap_or_default();
            let event = Event::NewFolder { parent: parent.clone(), index, title, moving: moving.clone() };
            send(event);
        });
    }

    fn pick_bookmark_file(&self, import: bool) {
        let Some(mtm) = self.before_dialog() else { return };
        let send = self.bookmark_sender();
        if import {
            ask::pick_file(self.ns_window(), mtm, move |path| send(Event::Import(path)));
        } else {
            ask::pick_destination(self.ns_window(), "Lumen 書籤.html", mtm, move |path| send(Event::Export(path)));
        }
    }

    pub fn handle_bookmark_event(&mut self, event: Event) {
        match event {
            Event::Edit { path, original, title, url } => {
                if self.bookmarks.borrow().get(&path) != Some(&original) {
                    return self.toast("這個書籤剛才在別處被改過或搬走了，沒有修改", None);
                }
                let new_title = tree::clean_title(&title);
                match self.checked_url(&path, &new_title, url.as_deref().unwrap_or_default()) {
                    // 打錯了就帶著打好的內容再問一次
                    Err(e) => self.ask_edit(path, original, &title, url, &e),
                    Ok(new_url) => {
                        let edited = self.bookmarks.borrow_mut().edit(&path, &new_title, new_url.as_deref());
                        if edited.is_ok() {
                            self.bookmarks_changed();
                        }
                    }
                }
            }
            Event::NewFolder { parent, index, title, moving } => self.create_folder(parent, index, &title, moving),
            Event::OpenAll(urls) => self.open_many(urls),
            Event::Import(path) => self.import_bookmarks(&path),
            Event::Export(path) => self.export_bookmarks(&path),
        }
    }

    fn create_folder(&mut self, parent: Path, index: usize, title: &str, moving: Option<(Path, Bookmark)>) {
        let title = Some(tree::clean_title(title)).filter(|t| !t.is_empty()).unwrap_or_else(|| "新資料夾".into());
        let folder = Bookmark::Folder { title: title.clone(), children: Vec::new() };
        let Some((path, item)) = moving else {
            // 原本的位置不見了就放到書籤列最後
            let bar = Path { root: Root::Bar, at: Vec::new() };
            let known = self.bookmarks.borrow().children(&parent).is_some();
            let parent = if known { parent } else { bar };
            if let Err(e) = self.add_bookmark(&parent, index, folder) {
                self.toast(&e.to_string(), None);
            }
            return;
        };
        if self.bookmarks.borrow().get(&path) != Some(&item) {
            return self.toast("這個書籤剛才在別處被改過或搬走了，沒有移動", None);
        }
        // 新資料夾放在它後面，所以它的位置不變；兩步當成一次，復原時一起回去
        let before = self.bookmarks.borrow().clone();
        let done = {
            let mut bookmarks = self.bookmarks.borrow_mut();
            bookmarks.insert(&parent, index, folder).and_then(|to| bookmarks.relocate(&[path], &to, 0))
        };
        if let Err(e) = done {
            *self.bookmarks.borrow_mut() = before;
            return self.toast(&e.to_string(), None);
        }
        self.remember_undo(format!("已把「{}」移到「{title}」", tree::title_of(&item)), before, Vec::new());
        self.bookmarks_changed();
        self.toast_undo();
    }

    // ---------- 匯入匯出 ----------

    fn import_bookmarks(&mut self, file: &std::path::Path) {
        let read = || -> Result<Vec<u8>, String> {
            let size = std::fs::metadata(file).map_err(|e| e.to_string())?.len();
            if size > MAX_IMPORT {
                return Err("檔案太大，不像是書籤檔".into());
            }
            std::fs::read(file).map_err(|e| e.to_string())
        };
        let found = match read() {
            Ok(bytes) => netscape::parse(&netscape::decode(&bytes)),
            Err(e) => return self.toast(&format!("匯入失敗：{e}"), None),
        };
        let before = self.bookmarks.borrow().clone();
        let merged = self.bookmarks.borrow_mut().merge(found.bar, found.other, "匯入的書籤");
        let mut skipped = Vec::new();
        if merged.known > 0 {
            skipped.push(format!("{} 個已經有的", merged.known));
        }
        if merged.unsupported > 0 {
            skipped.push(format!("{} 個不支援的網址", merged.unsupported));
        }
        let skipped = if skipped.is_empty() { String::new() } else { format!("，略過 {}", skipped.join("、")) };
        if merged.added > 0 {
            let label = format!("已匯入 {} 個書籤{skipped}", merged.added);
            self.remember_undo(label, before, Vec::new());
            self.bookmarks_changed();
            self.toast_undo();
        } else if skipped.is_empty() {
            self.toast("這個檔案裡沒有書籤", None);
        } else {
            self.toast(&format!("沒有新的書籤{skipped}"), None);
        }
    }

    fn export_bookmarks(&self, file: &std::path::Path) {
        let (total, html) = {
            let bookmarks = self.bookmarks.borrow();
            let total = store::count_urls(&bookmarks.bar) + store::count_urls(&bookmarks.other);
            (total, netscape::generate(&bookmarks))
        };
        match std::fs::write(file, html) {
            Ok(()) => self.toast(&format!("已匯出 {total} 個書籤（按一下顯示）"), Some(&file.to_string_lossy())),
            Err(e) => self.toast(&format!("匯出失敗：{e}"), None),
        }
    }
}
