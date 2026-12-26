//! 書籤的端對端測試：星號、⌘D、書籤列、選單列、管理頁、匯入匯出。
//!
//! 彈出選單會卡住主迴圈，所以測試版不真的彈，把選單留在 `bookmark_popup.menu`；這裡檢查
//! 選單裡真的有那個項目、而且可以按，再送出它的動作。

use super::{Test, home};
use crate::bookmark_dialogs::{self, testing as sheet};
use crate::bookmarks::Event;
use crate::store::{Bookmark, Bookmarks};
use crate::{Browser, UserEvent, menu, netscape, ui};
use muda::MenuItemKind;
use std::io::Write;
use std::net::TcpStream;
use std::time::Instant;

/// 名稱裡有 HTML，要當成純文字顯示
const TITLE: &str = "<img src=x onerror=\"window.__xss=1\"> & 書籤";

pub fn serve(mut stream: TcpStream, name: &str) -> std::io::Result<()> {
    let title = TITLE.replace('&', "&amp;").replace('<', "&lt;");
    let html = format!("<!DOCTYPE html><meta charset=utf-8><title>{title} {name}</title><p>{name}");
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
}

fn url(title: &str, url: &str) -> Bookmark {
    Bookmark::Url { title: title.into(), url: url.into() }
}

fn folder(title: &str, children: Vec<Bookmark>) -> Bookmark {
    Bookmark::Folder { title: title.into(), children }
}

/// 寫成好比對的樣子：`書籤 資料夾(裡面的 書籤)|其他書籤`
fn show(b: &Bookmarks) -> String {
    fn items(list: &[Bookmark]) -> String {
        let text = list.iter().map(|b| match b {
            Bookmark::Url { title, .. } => title.clone(),
            Bookmark::Folder { title, children } => format!("{title}({})", items(children)),
        });
        text.collect::<Vec<_>>().join(" ")
    }
    format!("{}|{}", items(&b.bar), items(&b.other))
}

/// 選單（含子選單）的所有項目：(id, 文字, 能不能按)
fn flatten(items: Vec<MenuItemKind>, out: &mut Vec<(String, String, bool)>) {
    for item in items {
        match &item {
            MenuItemKind::MenuItem(i) => out.push((i.id().0.clone(), i.text(), i.is_enabled())),
            MenuItemKind::Check(i) => out.push((i.id().0.clone(), i.text(), i.is_enabled())),
            MenuItemKind::Submenu(i) => {
                out.push((String::new(), i.text(), i.is_enabled()));
                flatten(i.items(), out);
            }
            _ => {}
        }
    }
}

fn popped(b: &Browser) -> Vec<(String, String, bool)> {
    let mut out = Vec::new();
    if let Some(menu) = &b.bookmark_popup.menu {
        flatten(menu.items(), &mut out);
    }
    out
}

fn tree(t: &Test) -> String {
    t.on(|b| show(&b.bookmarks.borrow()))
}

fn wait_tree(t: &Test, want: &str) {
    t.wait(&format!("書籤變成 {want}，開始等的時候是 {}", tree(t)), || tree(t) == want);
}

/// 換成指定的書籤，畫面跟著更新
fn set(t: &Test, bar: Vec<Bookmark>, other: Vec<Bookmark>) {
    t.on(move |b| {
        *b.bookmarks.borrow_mut() = Bookmarks { bar, other };
        b.bookmarks_changed();
        b.bookmark_popup.menu = None;
    });
}

/// 等選單彈出來，按下文字符合的項目
fn choose(t: &Test, text: &str) {
    t.wait(&format!("有「{text}」的選單"), || t.on(|b| b.bookmark_popup.menu.is_some()));
    let wanted = text.to_string();
    let items = t.on(move |b| {
        let items = popped(b);
        b.bookmark_popup.menu = None;
        let found = items.iter().find(|(id, label, on)| !id.is_empty() && *on && label.trim_start_matches('　') == wanted);
        let Some(id) = found.map(|(id, ..)| id.clone()) else { return Err(items) };
        b.handle_menu(&id);
        Ok(())
    });
    // 在這裡 panic 而不是在主迴圈裡，其他段落才能繼續
    items.unwrap_or_else(|items| panic!("選單裡沒有可以按的「{text}」：{items:?}"));
}

/// 等表單出現，回傳預填的內容，填好後按「好」
fn fill(t: &Test, values: &'static [&'static str]) -> Vec<String> {
    t.wait("表單出現", || t.on(|b| sheet::is_shown(b.ns_window())));
    t.on(move |b| {
        let before = sheet::values();
        sheet::accept(b.ns_window(), values);
        before
    })
}

/// 在新分頁打開測試網頁，等它載入完
fn open_page(t: &Test, name: &str) -> String {
    let url = t.server.url(&format!("/bookmarks/{name}"));
    let target = url.clone();
    t.on(move |b| b.new_tab(&target, true));
    let title = format!("{TITLE} {name}");
    t.wait(&format!("{name} 載入"), || t.on(|b| b.tabs[b.active].title.clone()) == title);
    url
}

/// 在管理頁執行 JavaScript；`row(名稱)` 找到那一列，`press(名稱, 按鈕)` 按那一列的按鈕
fn page(t: &Test, script: &str) -> String {
    t.js(
        false,
        &format!(
            "(() => {{ const $ = (id) => document.getElementById(id);
               const rows = [...document.querySelectorAll('#list .row')];
               const row = (name) => rows.find((r) => r.querySelector('.name') && r.querySelector('.name').textContent === name);
               const press = (name, label) => [...row(name).querySelectorAll('button')].find((b) => b.textContent === label).click();
               {script} }})()"
        ),
    )
}

fn wait_page(t: &Test, what: &str, condition: &str) {
    t.wait(&format!("管理頁：{what}"), || page(t, &format!("return !!({condition})")) == "true");
}

fn wait_chrome(t: &Test, what: &str, condition: &str) {
    t.wait(&format!("外框：{what}"), || t.js(true, &format!("!!({condition})")) == "true");
}

pub fn run(t: &Test) {
    set(t, vec![], vec![]);
    star(t);
    bar(t);
    manager(t);
    menu_bar(t);
    files(t);
    unsafe_urls(t);
    open_many(t);
    windows(t);
    large(t);
    panels(t);
}

fn star(t: &Test) {
    t.step("按星號：加入書籤列並彈出選單");
    let a = open_page(t, "a");
    wait_chrome(t, "星號出現", "document.getElementById('star').offsetWidth");
    t.js(true, "document.getElementById('star').click()");
    let name = format!("{TITLE} a");
    wait_tree(t, &format!("{name}|"));
    wait_chrome(t, "星號亮起", "document.getElementById('star').classList.contains('on')");

    t.step("已加入時再按星號不會刪除；選單可以改名，打錯網址會再問一次");
    t.on(|b| b.bookmark_popup.menu = None);
    t.js(true, "document.getElementById('star').click()");
    choose(t, "編輯名稱與網址…");
    assert_eq!(tree(t), format!("{name}|"));
    assert_eq!(fill(t, &["甲 & 乙", "javascript:alert(1)"]), [name.clone(), a.clone()]);
    let typed = vec!["甲 & 乙".to_string(), "javascript:alert(1)".into()];
    t.wait("表單帶著打過的內容再出現", || t.on(|b| sheet::is_shown(b.ns_window()).then(sheet::values)) == Some(typed.clone()));
    assert_eq!(tree(t), format!("{name}|"), "網址不對時不能只改一半");
    t.on(move |b| sheet::accept(b.ns_window(), &["甲 & 乙", &a]));
    wait_tree(t, "甲 & 乙|");

    t.step("⌘D 彈出同一個選單；移到新資料夾、移到其他書籤");
    t.on(|b| b.handle_menu(menu::id::BOOKMARK_PAGE));
    choose(t, "新資料夾…");
    fill(t, &["收藏"]);
    wait_tree(t, "收藏(甲 & 乙)|");
    t.on(|b| b.handle_menu(menu::id::BOOKMARK_PAGE));
    choose(t, "其他書籤");
    wait_tree(t, "收藏()|甲 & 乙");

    t.step("移除後可以復原一次");
    t.on(|b| b.handle_menu(menu::id::BOOKMARK_PAGE));
    choose(t, "移除書籤");
    wait_tree(t, "收藏()|");
    wait_chrome(t, "星號熄滅", "!document.getElementById('star').classList.contains('on')");
    t.wait_toast("已刪除「甲 & 乙」（按一下復原）");
    t.js(true, "document.getElementById('toast').click()");
    wait_tree(t, "收藏()|甲 & 乙");
    t.on(|b| b.undo_bookmarks());
    assert_eq!(tree(t), "收藏()|甲 & 乙", "只能復原一次");
    assert!(t.on(|b| Bookmarks::load() == *b.bookmarks.borrow()), "書籤要存進檔案");
}

fn bar(t: &Test) {
    let x = t.server.url("/bookmarks/x");
    set(
        t,
        vec![url("一", &x), folder("F", vec![url("內", "https://in.example/")]), url("三", "https://three.example/")],
        vec![],
    );
    let context = |path: &str| {
        let path = path.to_string();
        t.on(move |b| {
            let rev = b.bookmarks.borrow().revision();
            b.show_bookmark_context(&rev, &path, 10.0, 90.0);
        });
    };

    t.step("書籤列的右鍵選單");
    wait_chrome(t, "書籤列畫好", "document.querySelectorAll('.bm[data-idx]').length === 3");
    let before = t.on(|b| b.tabs.len());
    t.js(
        true,
        "document.querySelector('.bm[data-idx=\"0\"]').dispatchEvent(
           new MouseEvent('contextmenu', { bubbles: true, cancelable: true, clientX: 30, clientY: 92 }))",
    );
    choose(t, "在新分頁開啟");
    let title = format!("{TITLE} x");
    t.wait("書籤開在新分頁", || t.on(|b| b.tabs[b.active].title.clone()) == title);
    assert_eq!(t.on(|b| b.tabs.len()), before + 1);
    context("bar/0");
    choose(t, "F");
    wait_tree(t, "F(內 一) 三|");
    context("bar/0");
    choose(t, "編輯…");
    assert_eq!(fill(t, &["資料夾"]), ["F"]);
    wait_tree(t, "資料夾(內 一) 三|");
    context("bar/0");
    choose(t, "新增資料夾…");
    fill(t, &["空"]);
    wait_tree(t, "資料夾(內 一) 空() 三|");
    context("bar/0");
    let items = t.on(|b| popped(b));
    assert!(items.iter().any(|(_, text, on)| text == "全部在新分頁開啟（2）" && *on), "{items:?}");
    let itself = items.iter().find(|(id, ..)| id == "bm-move:bar/0").expect("「移到」要列出資料夾");
    assert!(!itself.2, "不能搬進自己：{items:?}");
    choose(t, "刪除");
    wait_tree(t, "空() 三|");

    t.step("選單開著時書籤變了，動作不會套到別的書籤");
    context("bar/1");
    t.on(|b| {
        b.bookmarks.borrow_mut().bar.insert(0, url("插隊", "https://cut.example/"));
        b.bookmarks_changed();
    });
    choose(t, "刪除");
    t.wait_toast("別處變動過");
    assert_eq!(tree(t), "插隊 空() 三|");

    t.step("書籤列拖曳排序、放進資料夾，把連結拖進來");
    // 合成的事件：和真的拖曳走同一套處理，只差系統的拖放
    let drag = |from: Option<usize>, to: usize, at: f64, link: &str| {
        let from = from.map_or(-1, |i| i as i64);
        t.js(
            true,
            &format!(
                "(() => {{ const from = document.querySelector('.bm[data-idx=\"{from}\"]'), to = document.querySelector('.bm[data-idx=\"{to}\"]');
                   const r = to.getBoundingClientRect(), dataTransfer = new DataTransfer();
                   if ({link:?}) dataTransfer.setData('text/uri-list', {link:?});
                   const fire = (el, type) => el.dispatchEvent(new DragEvent(type, {{ bubbles: true, cancelable: true, dataTransfer,
                     clientX: r.left + r.width * {at}, clientY: r.top + 10 }}));
                   if (from) fire(from, 'dragstart'); fire(to, 'dragover'); fire(to, 'drop'); if (from) fire(from, 'dragend'); }})()"
            ),
        );
    };
    let shows = |i: usize, name: &str| {
        let texts = "[...document.querySelectorAll('.bm[data-idx]')].map((e) => e.textContent.trim())";
        wait_chrome(t, &format!("書籤列第 {i} 個是「{name}」"), &format!("{texts}[{i}] === {name:?}"));
    };
    shows(0, "插隊");
    drag(Some(0), 2, 0.9, "");
    wait_tree(t, "空() 三 插隊|");
    shows(2, "插隊");
    drag(Some(1), 0, 0.5, "");
    wait_tree(t, "空(三) 插隊|");
    shows(1, "插隊");
    drag(None, 1, 0.1, "https://dropped.example/page");
    wait_tree(t, "空(三) dropped.example 插隊|");
    t.on(|b| {
        let rev = b.bookmarks.borrow().revision();
        b.drop_on_bar(&rev, "javascript:alert(1)", "bar", 0);
        // 目前分頁的網址：用它的標題；位置過時就放最後
        let current = b.tabs[b.active].url.clone();
        b.drop_on_bar("舊版本", &current, "bar", 0);
    });
    assert_eq!(tree(t), format!("空(三) dropped.example 插隊 {TITLE} x|"));
}

fn manager(t: &Test) {
    let html = "<b>粗</b><img src=x onerror=\"window.__xss=1\">";
    set(
        t,
        vec![url(html, "https://a.example/"), folder("F", vec![url("內", "https://in.example/")]), url("三", "https://three.example/")],
        vec![url("四", "https://four.example/")],
    );
    t.step("管理頁：名稱當純文字顯示，列出資料夾");
    t.on(|b| b.handle_menu(menu::id::BM_MANAGE));
    assert_eq!(t.on(|b| b.tabs[b.active].url.clone()), ui::BOOKMARKS_URL);
    wait_page(t, "清單", "row('三') && row('四') && row('書籤列')");
    assert_eq!(page(t, &format!("return !!row({html:?}) && !document.querySelector('#list img, #list b')")), "true");

    t.step("管理頁：展開、改名、新增");
    page(t, "row('F').querySelector('.twist').click()");
    wait_page(t, "展開", "row('內')");
    page(t, "press('F', '編輯')");
    page(t, "$('f-title').value = '改名'; $('edit-ok').click()");
    wait_tree(t, &format!("{html} 改名(內) 三|四"));
    wait_page(t, "改名後仍然展開", "row('改名') && row('內') && !$('edit').open");
    page(t, "press('三', '編輯')");
    page(t, "$('f-url').value = 'data:text/html,x'; $('edit-ok').click()");
    wait_page(t, "網址不對", "$('edit').open && $('edit-error').textContent.includes('網址不正確')");
    page(t, "$('f-url').value = 'three.example/new'; $('edit-ok').click()");
    t.wait("網址補上 https", || t.on(|b| b.bookmarks.borrow().contains("https://three.example/new")));
    wait_page(t, "表單關掉", "row('三') && !$('edit').open");
    page(t, "$('clear-sel').click(); row('改名').click(); $('new-folder').click()");
    page(t, "$('f-title').value = '子'; $('edit-ok').click()");
    wait_tree(t, &format!("{html} 改名(內 子()) 三|四"));

    t.step("管理頁：拖曳搬移、多選刪除、復原");
    wait_page(t, "新資料夾", "row('子') && !$('edit').open");
    page(
        t,
        "const from = row('四'), to = row('子'), r = to.getBoundingClientRect(), dataTransfer = new DataTransfer();
         const fire = (el, type) => el.dispatchEvent(new DragEvent(type, { bubbles: true, cancelable: true, dataTransfer,
           clientX: r.left + 80, clientY: r.top + r.height / 2 }));
         fire(from, 'dragstart'); fire(to, 'dragover'); fire(to, 'drop'); fire(from, 'dragend')",
    );
    wait_tree(t, &format!("{html} 改名(內 子(四)) 三|"));
    wait_page(t, "搬完", "row('內') && row('三') && $('toast').textContent.includes('移到「子」')");
    page(
        t,
        "$('clear-sel').click(); row('內').click();
         row('三').dispatchEvent(new MouseEvent('click', { bubbles: true, metaKey: true })); $('del-sel').click()",
    );
    wait_tree(t, &format!("{html} 改名(子(四))|"));
    wait_page(t, "可以復原", "!$('toast').hidden && $('toast').textContent.includes('已刪除 2 個項目')");
    page(t, "$('toast').querySelector('.undo').click()");
    wait_tree(t, &format!("{html} 改名(內 子(四)) 三|"));

    t.step("管理頁：頁面還沒更新時，操作不會套到別的書籤");
    wait_page(t, "復原後的清單", "row('內') && row('三')");
    // 不通知頁面，模擬通知還在路上
    t.on(|b| b.bookmarks.borrow_mut().bar.insert(0, url("插隊", "https://cut.example/")));
    page(t, "press('三', '刪除')");
    wait_page(t, "請使用者重來", "$('toast').textContent.includes('別處變動過') && row('插隊')");
    assert_eq!(tree(t), format!("插隊 {html} 改名(內 子(四)) 三|"));
    page(t, "press('插隊', '刪除')");
    wait_tree(t, &format!("{html} 改名(內 子(四)) 三|"));

    t.step("管理頁：別處的變動會自動出現，可以搜尋");
    t.on(|b| {
        b.bookmarks.borrow_mut().other.push(url("外面加的", "https://outside.example/"));
        b.bookmarks_changed();
    });
    wait_page(t, "自動更新", "row('外面加的')");
    page(t, "$('q').value = 'outside'; $('q').dispatchEvent(new Event('input'))");
    wait_page(t, "搜尋結果", "rows.length === 1 && row('外面加的')");
    page(t, "$('q').value = ''; $('q').dispatchEvent(new Event('input'))");
    assert_eq!(page(t, "return typeof window.__xss"), "\"undefined\"");
    assert_eq!(t.js(true, "typeof window.__xss"), "\"undefined\"");
}

/// 選單列的「書籤」選單裡，固定項目後面的文字
fn menu_texts(t: &Test) -> Vec<String> {
    t.on(|b| {
        let mut out = Vec::new();
        flatten(b.app_menu.bookmarks.items().split_off(b.app_menu.bookmarks_fixed), &mut out);
        out.into_iter().map(|(_, text, _)| text).collect()
    })
}

fn menu_bar(t: &Test) {
    t.step("選單列的「書籤」選單跟著書籤變動，可以直接開啟");
    let y = t.server.url("/bookmarks/y");
    set(t, vec![url("Q&A", &y), folder("F", vec![])], vec![url("別的", "https://other.example/")]);
    assert_eq!(menu_texts(t), ["Q&A", "F", "（空白）", "其他書籤", "別的"]);
    t.on(move |b| b.handle_menu(&format!("{}{y}", menu::id::BOOKMARK)));
    let title = format!("{TITLE} y");
    t.wait("從選單開啟書籤", || t.on(|b| b.tabs[b.active].title.clone()) == title);
    set(t, vec![], vec![]);
    assert_eq!(menu_texts(t), ["（還沒有書籤）"]);
}

fn files(t: &Test) {
    t.step("匯出後再匯入，內容不變");
    let before = Bookmarks {
        bar: vec![
            url(TITLE, "https://a.example/?a=1&copy=2"),
            folder("外 <x>", vec![folder("內", vec![url("b", "http://b.example/")])]),
        ],
        other: vec![url("c", "https://c.example/")],
    };
    set(t, before.bar.clone(), before.other.clone());
    let file = home().join("匯出.html");
    let target = file.clone();
    t.on(move |b| b.handle_bookmark_event(Event::Export(target)));
    t.wait_toast("已匯出 3 個書籤");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.starts_with("<!DOCTYPE NETSCAPE-Bookmark-file-1>"), "{text}");
    assert!(netscape::parse(&text) == before, "{text}");
    set(t, vec![], vec![]);
    t.on(move |b| b.handle_bookmark_event(Event::Import(file)));
    assert_eq!(tree(t), show(&before));

    t.step("匯入別的瀏覽器的檔案：略過已有的，不收 javascript:");
    let file = home().join("safari.html");
    let html = "<!DOCTYPE NETSCAPE-Bookmark-file-1><HTML><H1>Bookmarks</H1><DT><H3 FOLDED>Favorites</H3><DL><p>
        <DT><A HREF=\"https://a.example/?a=1&amp;copy=2\">有了</A><DT><A HREF=\"https://new.example/\">新&#30340;</A>
        <DT><A HREF=\"&#106;avascript:document.title=1\">壞</A></DL><p></HTML>";
    std::fs::write(&file, html).unwrap();
    t.on(move |b| b.handle_bookmark_event(Event::Import(file)));
    t.wait_toast("已匯入 1 個書籤，略過 1 個已經有的、1 個不支援的網址");
    let list = show(&before);
    let (bar, other) = list.split_once('|').unwrap();
    assert_eq!(tree(t), format!("{bar} 匯入的書籤(新的)|{other}"));
    t.on(|b| b.undo_bookmarks());
    assert_eq!(tree(t), list, "匯入可以復原");
}

fn unsafe_urls(t: &Test) {
    t.step("不能從書籤執行 javascript:");
    open_page(t, "z");
    let bad = "javascript:document.title='駭';'https://x'";
    set(t, vec![url("壞", bad)], vec![]);
    t.on(move |b| b.handle_menu(&format!("{}{bad}", menu::id::BOOKMARK)));
    t.wait_toast("不能從書籤開啟這種網址");
    wait_chrome(t, "書籤列更新", "document.querySelectorAll('.bm[data-idx]').length === 1");
    t.js(true, "document.getElementById('toast').textContent = ''; document.querySelector('.bm[data-idx=\"0\"]').click()");
    t.wait_toast("不能從書籤開啟這種網址");
    assert_eq!(t.js(false, "document.title"), serde_json::to_string(&format!("{TITLE} z")).unwrap());
    t.on(|b| b.handle_menu(menu::id::BM_MANAGE));
    wait_page(t, "清單更新", "row('壞')");
    let before = t.on(|b| b.tabs.len());
    page(t, "press('壞', '開啟')");
    wait_page(t, "不能開啟", "$('toast').textContent.includes('沒有可以開啟的網址')");
    assert_eq!(t.on(|b| b.tabs.len()), before);
}

fn open_many(t: &Test) {
    t.step("全部開啟：很多時先確認，切過去才載入");
    let urls = (0..12).map(|i| url(&format!("第{i}"), &t.server.url(&format!("/bookmarks/m{i}")))).collect();
    set(t, vec![folder("很多", urls)], vec![]);
    t.on(|b| b.handle_menu(menu::id::BM_MANAGE));
    wait_page(t, "清單更新", "row('很多')");
    let before = t.on(|b| b.tabs.len());
    page(t, "press('很多', '全部開啟')");
    wait_page(t, "先確認", "$('confirm').open && $('confirm-title').textContent.includes('12')");
    assert_eq!(t.on(|b| b.tabs.len()), before);
    page(t, "$('confirm-ok').click()");
    t.wait("開了 12 個分頁", || t.on(|b| b.tabs.len()) == before + 12);
    let first = t.server.url("/bookmarks/m0");
    assert_eq!(t.on(|b| b.tabs[b.active].url.clone()), first);
    let loaded = t.on(|b| b.tabs.iter().filter(|t| t.url.contains("/bookmarks/m") && t.view.is_some()).count());
    assert_eq!(loaded, 1, "切過去才載入");
    t.reset();
}

fn windows(t: &Test) {
    t.step("兩個視窗：書籤和管理頁一起更新，表單回到自己的視窗");
    let x = t.server.url("/bookmarks/x");
    set(t, vec![url("一", &x)], vec![]);
    t.on(|b| b.handle_menu(menu::id::BM_MANAGE));
    wait_page(t, "清單", "row('一')");
    let first = t.on(|b| b.window.id());
    t.app(|a| drop(a.shared.proxy.send_event(UserEvent::NewWindow { private: false })));
    t.wait("新視窗", || t.app(|a| a.windows.len()) == 2);
    let ids: Vec<_> = t.app(|a| a.windows.iter().map(|w| w.window.id()).collect());
    let second = *ids.iter().find(|id| **id != first).unwrap();
    // 第一個視窗的管理頁上有沒有這個名稱
    let listed = |name: &str| {
        let script = format!("[...document.querySelectorAll('#list .name')].some((e) => e.textContent === {name:?})");
        t.js_in(&script, move |a| {
            a.windows.iter().find(|w| w.window.id() == first).and_then(|w| w.active_view()).expect("管理頁不見了")
        }) == "true"
    };
    let edit = |id| {
        t.app(move |a| {
            let b = a.windows.iter_mut().find(|w| w.window.id() == id).unwrap();
            let rev = b.bookmarks.borrow().revision();
            b.show_bookmark_context(&rev, "bar/0", 10.0, 90.0);
            b.handle_menu("bm-edit");
        });
        t.wait("表單出現", || t.app(move |a| a.windows.iter().any(|w| w.window.id() == id && sheet::is_shown(w.ns_window()))));
    };
    edit(second);
    assert!(!t.app(move |a| a.windows.iter().any(|w| w.window.id() == first && bookmark_dialogs::is_open(w.ns_window()))));
    t.app(move |a| {
        let b = a.windows.iter().find(|w| w.window.id() == second).unwrap();
        sheet::accept(b.ns_window(), &["二", "https://two.example/"]);
    });
    wait_tree(t, "二|");
    t.wait("另一個視窗的管理頁更新", || listed("二"));

    t.step("表單開著時關掉視窗，不會留下東西");
    edit(second);
    t.app(move |a| a.close_window(second));
    assert_eq!(t.app(|a| a.windows.len()), 1);
    edit(first);
    t.on(|b| bookmark_dialogs::cancel(b.ns_window()));
    t.wait("表單關掉", || t.on(|b| b.ns_window().attachedSheet().is_none()));
    assert_eq!(tree(t), "二|", "取消不能改到書籤");
}

fn large(t: &Test) {
    t.step("幾千個書籤：更新不會卡住，選單列只放一部分");
    let many = |n: usize| (0..n).map(|i| url(&format!("書籤 {i}"), &format!("https://many.example/{i}"))).collect::<Vec<_>>();
    let (bar, other) = (many(500), (0..50).map(|i| folder(&format!("資料夾 {i}"), many(100))).collect());
    let start = Instant::now();
    set(t, bar, other);
    // 存檔後的更新在這個工作之前做完
    t.on(|_| ());
    let took = start.elapsed();
    println!("[selftest] 5500 個書籤更新一次花 {took:?}");
    assert!(took.as_secs() < 3, "花了 {took:?}");
    let texts = menu_texts(t);
    assert!(texts.len() < 400 && texts.iter().any(|t| t == "在書籤管理中檢視全部…"), "選單有 {} 項", texts.len());
    set(t, vec![], vec![]);
}

fn panels(t: &Test) {
    t.step("匯入匯出會打開系統的開檔、存檔面板");
    t.on(|b| b.handle_menu(menu::id::BM_MANAGE));
    wait_page(t, "載入", "document.readyState === 'complete' && row('書籤列')");
    for button in ["import", "export"] {
        page(t, &format!("$('{button}').click()"));
        t.wait(&format!("{button} 面板出現"), || t.on(|b| sheet::is_shown(b.ns_window())));
        t.on(|b| bookmark_dialogs::cancel(b.ns_window()));
        t.wait(&format!("{button} 面板關掉"), || t.on(|b| b.ns_window().attachedSheet().is_none()));
    }
    assert_eq!(tree(t), "|");
}
