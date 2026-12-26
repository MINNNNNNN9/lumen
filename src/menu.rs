//! 原生選單列（含快速鍵）與彈出選單。快速鍵掛在選單上，所以網頁取得焦點時
//! 也一樣有效。

use muda::accelerator::{Accelerator, Code, Modifiers};
use muda::{
    AboutMetadata, CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu,
};

pub mod id {
    pub const NEW_TAB: &str = "new-tab";
    pub const NEW_WINDOW: &str = "new-window";
    pub const NEW_PRIVATE_WINDOW: &str = "new-private-window";
    pub const CLOSE_WINDOW: &str = "close-window";
    pub const MOVE_TAB: &str = "move-tab-to-window";
    pub const REOPEN_TAB: &str = "reopen-tab";
    pub const CLOSE_TAB: &str = "close-tab";
    pub const OPEN_LOCATION: &str = "open-location";
    pub const SEARCH_TABS: &str = "search-tabs";
    pub const PRINT: &str = "print";
    pub const SAVE_AS: &str = "save-page";
    pub const SAVE_PDF: &str = "save-page-pdf";
    pub const FIND: &str = "find";
    pub const FIND_NEXT: &str = "find-next";
    pub const FIND_PREV: &str = "find-prev";
    pub const HISTORY: &str = "show-history";
    pub const DOWNLOADS: &str = "show-downloads";
    pub const QUIT: &str = "quit";
    pub const SETTINGS: &str = "show-settings";
    pub const DEFAULT_BROWSER: &str = "default-browser";
    pub const RELOAD: &str = "reload";
    pub const HARD_RELOAD: &str = "hard-reload";
    pub const ZOOM_IN: &str = "zoom-in";
    pub const ZOOM_OUT: &str = "zoom-out";
    pub const ZOOM_RESET: &str = "zoom-reset";
    pub const TOGGLE_BAR: &str = "toggle-bookmarks-bar";
    pub const AGENT_BRIDGE: &str = "agent-bridge";
    pub const DEVTOOLS: &str = "devtools";
    pub const BACK: &str = "back";
    pub const FORWARD: &str = "forward";
    pub const HOME: &str = "home";
    pub const BOOKMARK_PAGE: &str = "bookmark-page";
    pub const NEXT_TAB: &str = "next-tab";
    pub const PREV_TAB: &str = "prev-tab";
    pub const NEXT_TAB_ALT: &str = "next-tab-alt";
    pub const PREV_TAB_ALT: &str = "prev-tab-alt";
    /// 後面接 1–9
    pub const SELECT_TAB: &str = "select-tab-";
    pub const SHIELDS_TOGGLE: &str = "shields-toggle";
    pub const LIGHTEN: &str = "weight-lighten";
    pub const SLEEP_OTHERS: &str = "weight-sleep-others";
    pub const WEIGHT_SETTINGS: &str = "weight-settings";
    /// 後面接書籤的網址。不用位置，書籤變動後才點到舊選單時也不會開錯
    pub const BOOKMARK: &str = "bm:";
    /// 其他書籤動作都用這個開頭，由 `bookmarks` 模組處理
    pub const BM_PREFIX: &str = "bm-";
    pub const BM_MANAGE: &str = "bm-manage";
    pub const BM_IMPORT: &str = "bm-import";
    pub const BM_EXPORT: &str = "bm-export";
    pub const PW_PREFIX: &str = "pw-";
    pub const PW_SAVE: &str = "pw-save";
    pub const PW_NEVER: &str = "pw-never";
    pub const PW_DISMISS: &str = "pw-dismiss";
    pub const PW_KEYCHAIN: &str = "pw-keychain";
    /// 後面接 `menu_accounts` 的索引
    pub const PW_FILL: &str = "pw-fill:";
    pub const PW_DELETE: &str = "pw-del:";
    pub const CAPTURE_PREFIX: &str = "capture-";
    pub const CAPTURE_STOP_CAMERA: &str = "capture-stop-camera";
    pub const CAPTURE_STOP_MIC: &str = "capture-stop-mic";
    pub const CAPTURE_FORGET: &str = "capture-forget";
    /// 擴充功能的動作都用這個開頭，由 `extensions` 模組處理
    pub const EXT_PREFIX: &str = "ext-";
    pub const EXTENSIONS: &str = "ext-manage";
    pub const EXT_STORE: &str = "ext-store";
    /// 後面接擴充功能的編號
    pub const EXT_RUN: &str = "ext-run:";
    pub const EXT_OPTIONS: &str = "ext-options:";
    pub const EXT_HIDE: &str = "ext-hide:";
}

fn acc(mods: Modifiers, code: Code) -> Option<Accelerator> {
    Some(Accelerator::new(mods, code))
}

const CMD: Modifiers = Modifiers::META;
const CMD_SHIFT: Modifiers = Modifiers::META.union(Modifiers::SHIFT);
const CMD_ALT: Modifiers = Modifiers::META.union(Modifiers::ALT);

fn item(id: &str, text: &str, accel: Option<Accelerator>) -> MenuItem {
    MenuItem::with_id(id, text, true, accel)
}

pub struct AppMenu {
    pub menu: Menu,
    pub bookmarks_bar: CheckMenuItem,
    /// 「視窗」選單，系統會在裡面列出所有視窗
    pub window: Submenu,
    /// 「書籤」選單。前 `bookmarks_fixed` 項是固定的，後面列出書籤
    pub bookmarks: Submenu,
    pub bookmarks_fixed: usize,
    /// 「最近關閉的分頁」，內容由 `tabs` 更新
    pub recently_closed: Submenu,
}

/// 「最近關閉的分頁」是空的時候顯示的項目
pub fn nothing_closed() -> MenuItem {
    MenuItem::new("（沒有）", false, None)
}

pub fn build_app_menu(show_bar: bool) -> AppMenu {
    let menu = Menu::new();

    let app = Submenu::new("Lumen", true);
    app.append_items(&[
        &PredefinedMenuItem::about(
            Some("關於 Lumen"),
            Some(AboutMetadata {
                name: Some("Lumen".into()),
                version: Some(env!("CARGO_PKG_VERSION").into()),
                comments: Some("Rust + WebKit 的輕量瀏覽器".into()),
                ..Default::default()
            }),
        ),
        &PredefinedMenuItem::separator(),
        &item(id::SETTINGS, "設定…", acc(CMD, Code::Comma)),
        &item(id::EXTENSIONS, "擴充功能…", None),
        &item(id::DEFAULT_BROWSER, "將 Lumen 設為預設瀏覽器…", None),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::services(Some("服務")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::hide(Some("隱藏 Lumen")),
        &PredefinedMenuItem::hide_others(Some("隱藏其他")),
        &PredefinedMenuItem::separator(),
        &item(id::QUIT, "結束 Lumen", acc(CMD, Code::KeyQ)),
    ])
    .ok();

    let file = Submenu::new("檔案", true);
    file.append_items(&[
        &item(id::NEW_TAB, "新增分頁", acc(CMD, Code::KeyT)),
        &item(id::NEW_WINDOW, "新增視窗", acc(CMD, Code::KeyN)),
        &item(id::NEW_PRIVATE_WINDOW, "新增私密視窗", acc(CMD_SHIFT, Code::KeyN)),
        &item(id::REOPEN_TAB, "重新開啟已關閉的分頁", acc(CMD_SHIFT, Code::KeyT)),
        &item(id::OPEN_LOCATION, "開啟位置…", acc(CMD, Code::KeyL)),
        &PredefinedMenuItem::separator(),
        &item(id::CLOSE_TAB, "關閉分頁", acc(CMD, Code::KeyW)),
        &item(id::CLOSE_WINDOW, "關閉視窗", acc(CMD_SHIFT, Code::KeyW)),
        &item(id::SAVE_AS, "另存新檔…", acc(CMD, Code::KeyS)),
        &item(id::SAVE_PDF, "儲存為 PDF…", None),
        &PredefinedMenuItem::separator(),
        &item(id::PRINT, "列印…", acc(CMD, Code::KeyP)),
    ])
    .ok();

    let edit = Submenu::new("編輯", true);
    edit.append_items(&[
        &PredefinedMenuItem::undo(Some("還原")),
        &PredefinedMenuItem::redo(Some("重做")),
        &PredefinedMenuItem::separator(),
        &PredefinedMenuItem::cut(Some("剪下")),
        &PredefinedMenuItem::copy(Some("拷貝")),
        &PredefinedMenuItem::paste(Some("貼上")),
        &PredefinedMenuItem::select_all(Some("全選")),
        &PredefinedMenuItem::separator(),
        &item(id::FIND, "尋找…", acc(CMD, Code::KeyF)),
        &item(id::FIND_NEXT, "尋找下一個", acc(CMD, Code::KeyG)),
        &item(id::FIND_PREV, "尋找上一個", acc(CMD_SHIFT, Code::KeyG)),
    ])
    .ok();

    let bookmarks_bar = CheckMenuItem::with_id(
        id::TOGGLE_BAR,
        "顯示書籤列",
        true,
        show_bar,
        acc(CMD_SHIFT, Code::KeyB),
    );
    let view = Submenu::new("顯示方式", true);
    view.append_items(&[
        &item(id::RELOAD, "重新載入", acc(CMD, Code::KeyR)),
        &item(id::HARD_RELOAD, "強制重新載入", acc(CMD_SHIFT, Code::KeyR)),
        &PredefinedMenuItem::separator(),
        &item(id::ZOOM_RESET, "實際大小", acc(CMD, Code::Digit0)),
        &item(id::ZOOM_IN, "放大", acc(CMD, Code::Equal)),
        &item(id::ZOOM_OUT, "縮小", acc(CMD, Code::Minus)),
        &PredefinedMenuItem::separator(),
        &bookmarks_bar,
        &PredefinedMenuItem::fullscreen(Some("進入全螢幕")),
        &PredefinedMenuItem::separator(),
        &item(id::DEVTOOLS, "開發者工具", acc(CMD_ALT, Code::KeyI)),
    ])
    .ok();

    let recently_closed = Submenu::new("最近關閉的分頁", true);
    recently_closed.append(&nothing_closed()).ok();
    let history = Submenu::new("歷程記錄", true);
    history
        .append_items(&[
            &item(id::BACK, "上一頁", acc(CMD, Code::BracketLeft)),
            &item(id::FORWARD, "下一頁", acc(CMD, Code::BracketRight)),
            &item(id::HOME, "首頁", acc(CMD_SHIFT, Code::KeyH)),
            &PredefinedMenuItem::separator(),
            &recently_closed,
            &item(id::HISTORY, "顯示所有歷程記錄", acc(CMD, Code::KeyY)),
            &item(id::DOWNLOADS, "顯示下載項目", acc(CMD_ALT, Code::KeyL)),
        ])
        .ok();

    let bookmarks = Submenu::new("書籤", true);
    bookmarks
        .append_items(&[
            &item(id::BOOKMARK_PAGE, "將此分頁加入書籤…", acc(CMD, Code::KeyD)),
            &item(id::BM_MANAGE, "書籤管理", acc(CMD_ALT, Code::KeyB)),
            &PredefinedMenuItem::separator(),
            &item(id::BM_IMPORT, "匯入書籤檔…", None),
            &item(id::BM_EXPORT, "匯出書籤…", None),
            &PredefinedMenuItem::separator(),
        ])
        .ok();

    let window = Submenu::new("視窗", true);
    window
        .append_items(&[
            &PredefinedMenuItem::minimize(Some("縮到最小")),
            &PredefinedMenuItem::separator(),
            &item(id::NEXT_TAB, "下一個分頁", acc(Modifiers::CONTROL, Code::Tab)),
            &item(
                id::PREV_TAB,
                "上一個分頁",
                acc(Modifiers::CONTROL.union(Modifiers::SHIFT), Code::Tab),
            ),
            &item(id::NEXT_TAB_ALT, "下一個分頁", acc(CMD_ALT, Code::ArrowRight)),
            &item(id::PREV_TAB_ALT, "上一個分頁", acc(CMD_ALT, Code::ArrowLeft)),
            &item(id::SEARCH_TABS, "搜尋分頁…", acc(CMD_SHIFT, Code::KeyA)),
            &item(id::MOVE_TAB, "將分頁移到新視窗", None),
            &PredefinedMenuItem::separator(),
        ])
        .ok();
    let digits = [
        Code::Digit1,
        Code::Digit2,
        Code::Digit3,
        Code::Digit4,
        Code::Digit5,
        Code::Digit6,
        Code::Digit7,
        Code::Digit8,
        Code::Digit9,
    ];
    for (i, code) in digits.into_iter().enumerate() {
        let n = i + 1;
        let label = if n == 9 { "最後一個分頁".to_string() } else { format!("分頁 {n}") };
        window
            .append(&item(&format!("{}{n}", id::SELECT_TAB), &label, acc(CMD, code)))
            .ok();
    }

    menu.append_items(&[&app, &file, &edit, &view, &history, &bookmarks, &window])
        .ok();
    AppMenu {
        menu,
        bookmarks_bar,
        window,
        recently_closed,
        bookmarks_fixed: bookmarks.items().len(),
        bookmarks,
    }
}

/// 右上角「≡」主選單。
pub fn build_main_menu(show_bar: bool, agent_on: bool) -> Menu {
    let menu = Menu::new();
    let agent = CheckMenuItem::with_id(id::AGENT_BRIDGE, "允許 AI agent 讀取網頁", true, agent_on, None);
    let bar = CheckMenuItem::with_id(id::TOGGLE_BAR, "顯示書籤列", true, show_bar, None);
    menu.append_items(&[
        &item(id::NEW_TAB, "新增分頁", acc(CMD, Code::KeyT)),
        &item(id::NEW_WINDOW, "新增視窗", acc(CMD, Code::KeyN)),
        &item(id::NEW_PRIVATE_WINDOW, "新增私密視窗", acc(CMD_SHIFT, Code::KeyN)),
        &item(id::REOPEN_TAB, "重新開啟已關閉的分頁", acc(CMD_SHIFT, Code::KeyT)),
        &PredefinedMenuItem::separator(),
        &bar,
        &item(id::BM_MANAGE, "書籤管理", acc(CMD_ALT, Code::KeyB)),
        &item(id::HISTORY, "歷程記錄", acc(CMD, Code::KeyY)),
        &item(id::DOWNLOADS, "下載項目", acc(CMD_ALT, Code::KeyL)),
        &item(id::EXTENSIONS, "擴充功能", None),
        &PredefinedMenuItem::separator(),
        &item(id::PRINT, "列印…", acc(CMD, Code::KeyP)),
        &item(id::SAVE_AS, "另存新檔…", acc(CMD, Code::KeyS)),
        &item(id::SAVE_PDF, "儲存為 PDF…", None),
        &item(id::FIND, "尋找…", acc(CMD, Code::KeyF)),
        &item(id::ZOOM_IN, "放大", acc(CMD, Code::Equal)),
        &item(id::ZOOM_OUT, "縮小", acc(CMD, Code::Minus)),
        &item(id::ZOOM_RESET, "實際大小", acc(CMD, Code::Digit0)),
        &PredefinedMenuItem::separator(),
        &item(id::DEVTOOLS, "開發者工具", acc(CMD_ALT, Code::KeyI)),
        &agent,
        &PredefinedMenuItem::separator(),
        &item(id::SETTINGS, "設定…", acc(CMD, Code::Comma)),
        &item(id::QUIT, "結束 Lumen", acc(CMD, Code::KeyQ)),
    ])
    .ok();
    menu
}

/// 這一頁的廣告現在怎麼處理。
pub enum Ads {
    /// 在設定裡整個關掉了
    Off,
    /// 規則還沒準備好
    Preparing,
    Site { skipped: bool },
}

/// 按網址列上的重量：看用了多少，和可以怎麼變輕。
pub fn build_weight_menu(host: &str, page: Option<&str>, total: &str, sleepable: usize, ads: Ads) -> Menu {
    let menu = Menu::new();
    let note = |text: String| MenuItem::new(text, false, None);
    let (text, enabled, on) = match ads {
        Ads::Off => ("不載入廣告（在設定裡關掉了）".to_string(), false, false),
        Ads::Preparing => ("不載入廣告（正在準備）".to_string(), false, false),
        Ads::Site { skipped } => (format!("在 {host} 不載入廣告"), true, skipped),
    };
    let sleep = if sleepable == 0 {
        "沒有可以休眠的分頁".to_string()
    } else {
        format!("讓其他 {sleepable} 個分頁休眠（含別的視窗，沒送出的內容會消失）")
    };
    menu.append_items(&[
        &note(format!("這一頁 {}", page.unwrap_or("—"))),
        &note(format!("整個 Lumen {total}")),
        &PredefinedMenuItem::separator(),
        &item(id::LIGHTEN, "清掉用不到的部分", None),
        &MenuItem::with_id(id::SLEEP_OTHERS, sleep, sleepable > 0, None),
        &CheckMenuItem::with_id(id::SHIELDS_TOGGLE, text, enabled, on, None),
        &PredefinedMenuItem::separator(),
        &item(id::WEIGHT_SETTINGS, "設定…", None),
    ])
    .ok();
    menu
}
