//! 多視窗與私密視窗的端對端測試。測試途中作用中的視窗會變，所以一律用編號指定視窗。

use super::Test;
use crate::app::App;
use crate::frame::Frame;
use crate::store::{DownloadState, Sessions, data_dir};
use crate::{Browser, UserEvent, agent, app, dialogs, menu, passwords, private, ui};
use objc2::MainThreadMarker;
use objc2::rc::Retained;
use tao::dpi::{LogicalPosition, LogicalSize};
use std::sync::mpsc;
use std::time::Duration;
use tao::window::WindowId;
use wry::WebViewExtMacOS;

fn ids(t: &Test) -> Vec<WindowId> {
    t.app(|a| a.windows.iter().map(|w| w.window.id()).collect())
}

/// 對指定的視窗執行 `job`。
fn on<R: Send + 'static>(t: &Test, id: WindowId, job: impl FnOnce(&mut Browser) -> R + Send + 'static) -> R {
    t.app(move |a| job(a.windows.iter_mut().find(|w| w.window.id() == id).expect("視窗已經關掉")))
}

/// 在指定視窗的外框執行 JavaScript。
fn chrome(t: &Test, id: WindowId, script: &str) -> String {
    t.js_in(script, move |a| &a.windows.iter().find(|w| w.window.id() == id).expect("視窗已經關掉").chrome)
}

fn urls(t: &Test, id: WindowId) -> Vec<String> {
    on(t, id, |b| b.tabs.iter().map(|t| t.url.clone()).collect())
}

/// 在指定的視窗開新分頁，等它載入完。
fn open(t: &Test, id: WindowId, url: &str) {
    let target = url.to_string();
    on(t, id, move |b| b.new_tab(&target, true));
    t.wait(&format!("{url} 載入"), || {
        on(t, id, |b| (b.tabs[b.active].url.clone(), b.tabs[b.active].title.clone())) == (url.into(), "page".into())
    });
}

/// 用選單指令開一個新視窗。
fn new_window(t: &Test, from: WindowId) -> WindowId {
    window_from(t, from, menu::id::NEW_WINDOW)
}

/// 執行會開出一個新視窗的選單指令。
fn window_from(t: &Test, from: WindowId, command: &'static str) -> WindowId {
    let before = ids(t);
    on(t, from, move |b| b.handle_menu(command));
    t.wait("新視窗", || ids(t).len() == before.len() + 1);
    ids(t).into_iter().find(|id| !before.contains(id)).unwrap()
}

fn screens(t: &Test) -> Vec<Frame> {
    t.app(|_| app::screens(MainThreadMarker::new().unwrap()))
}

fn near(a: Frame, b: Frame) -> bool {
    [a.x - b.x, a.y - b.y, a.w - b.w, a.h - b.h].iter().all(|d| d.abs() < 1.5)
}

/// 改視窗大小與位置。改大小時左上角會跟著動，超出螢幕時系統也會推回來，所以重試到對為止。
fn resize(t: &Test, id: WindowId, to: Frame) {
    t.wait(&format!("視窗變成 {to:?}"), || {
        on(t, id, move |b| {
            let done = near(b.frame(), to);
            if !done {
                b.window.set_outer_position(LogicalPosition::new(to.x, to.y));
                b.window.set_inner_size(LogicalSize::new(to.w, to.h));
            }
            done
        })
    });
}

/// 測試機的螢幕可能只有 1024×768，視窗的大小和位置都不能假設放得下。
pub fn run(t: &Test) {
    let first = ids(t)[0];
    let (page1, page2) = (t.server.url("/page?window=1"), t.server.url("/page?window=2"));

    t.step("新增視窗：只有一個新分頁，和原本的視窗錯開");
    open(t, first, &page1);
    let screen = screens(t)[0];
    let small = Frame { x: screen.x + 40.0, y: screen.y + 40.0, w: 700.0, h: 450.0 };
    resize(t, first, small);
    let second = new_window(t, first);
    assert_eq!(urls(t, second), [ui::NEWTAB_URL]);
    assert_eq!(urls(t, first), [ui::NEWTAB_URL, &page1]);
    let frame = on(t, second, |b| b.frame());
    // 有偏差的話，每次重新開啟視窗都會再移動一點
    assert!(near(frame, small.cascade()), "視窗在 {frame:?}，應該在 {:?}", small.cascade());

    t.step("兩個視窗的分頁互不影響");
    open(t, second, &page2);
    assert_eq!(urls(t, second), [ui::NEWTAB_URL, &page2]);
    assert_eq!(urls(t, first), [ui::NEWTAB_URL, &page1]);
    let mut tabs = t.app(|a| a.windows.iter().flat_map(|w| &w.tabs).map(|t| t.id).collect::<Vec<_>>());
    tabs.sort();
    tabs.dedup();
    assert_eq!(tabs.len(), 4, "分頁編號重複");

    t.step("書籤和書籤列的開關，所有視窗一起更新");
    let bookmarks = |id| chrome(t, id, "document.querySelectorAll('#bookmarks .bm[data-idx]').length");
    let before = bookmarks(second);
    on(t, first, |b| b.bookmark_star(0.0, 0.0));
    t.wait("另一個視窗出現新書籤", || !bookmarks(second).is_empty() && bookmarks(second) != before);
    on(t, first, |b| b.handle_menu("bm-remove-all"));
    t.wait("另一個視窗的書籤移除", || bookmarks(second) == before);
    let hidden = || chrome(t, second, "document.body.classList.contains('no-bar')");
    let was_hidden = hidden();
    on(t, first, |b| b.handle_menu(menu::id::TOGGLE_BAR));
    t.wait("另一個視窗的書籤列切換", || hidden() != was_hidden);
    let heights = t.app(|a| a.windows.iter().map(|w| w.factory.chrome_h.get()).collect::<Vec<_>>());
    assert_eq!(heights[0], heights[1], "網頁的位置沒有跟著移");
    on(t, first, |b| b.handle_menu(menu::id::TOGGLE_BAR));

    t.step("工作階段記得兩個視窗");
    t.app(|a| a.housekeeping());
    let saved = Sessions::load();
    let saved_urls: Vec<Vec<_>> =
        saved.windows.iter().map(|w| w.tabs.iter().map(|t| t.url.as_str()).collect()).collect();
    assert_eq!(saved_urls, [[ui::NEWTAB_URL, &page1], [ui::NEWTAB_URL, &page2]]);
    assert_eq!(saved.windows[1].frame, Some(frame));

    t.step("外部連結開在最後使用的視窗");
    let link = t.server.url("/page?window=link");
    let target = link.clone();
    t.app(move |a| {
        a.focused(first);
        assert!(a.shared.proxy.send_event(UserEvent::OpenUrls(vec![target])).is_ok());
    });
    t.wait("連結開成新分頁", || urls(t, first).contains(&link));
    assert!(!urls(t, second).contains(&link));

    t.step("關閉視窗：另一個不受影響，關掉的分頁可以重新開啟");
    on(t, second, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    t.wait("第二個視窗關掉", || ids(t) == [first]);
    assert!(!on(t, first, |b| b.quitting.get()), "還有視窗卻要結束程式");
    // 剛從外部連結開的分頁可能還在載入，那時 `js` 沒有回覆
    t.wait("留下的視窗的網頁有回應", || t.js(false, "1 + 1") == "2");
    on(t, first, |b| b.handle_menu(menu::id::REOPEN_TAB));
    t.wait("重新開啟關掉的分頁", || urls(t, first).contains(&page2));

    t.step("視窗上有網頁對話框時也能關");
    let third = new_window(t, first);
    open(t, third, &page1);
    on(t, third, |b| drop(b.active_view().unwrap().evaluate_script("alert('關掉我')")));
    t.wait("對話框", || t.on(|_| dialogs::is_open_for(|_| true)));
    on(t, third, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    t.wait("第三個視窗關掉", || ids(t) == [first]);
    assert!(!t.on(|_| dialogs::is_open_for(|_| true)), "對話框沒有收掉");

    t.step("視窗已經填滿螢幕時，新視窗仍然整個看得到");
    resize(t, first, screen);
    let full = new_window(t, first);
    let frame = on(t, full, |b| b.frame());
    assert!(near(frame, screen), "視窗在 {frame:?}，螢幕可用的範圍是 {screen:?}");
    on(t, full, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    t.wait("填滿的視窗關掉", || ids(t) == [first]);
    resize(t, first, small);

    t.step("關掉最後一個分頁等於關掉視窗，只剩一個視窗時則開新分頁");
    let fourth = new_window(t, first);
    on(t, fourth, |b| b.close_tab(0));
    t.wait("第四個視窗關掉", || ids(t) == [first]);
    on(t, first, |b| (0..b.tabs.len()).for_each(|_| b.close_tab(0)));
    assert_eq!(urls(t, first), [ui::NEWTAB_URL]);
}

/// 在指定視窗的作用中分頁執行 JavaScript。
fn page(t: &Test, id: WindowId, script: &str) -> String {
    t.js_in(script, move |a| {
        let b = a.windows.iter().find(|w| w.window.id() == id).expect("視窗已經關掉");
        b.active_view().expect("沒有分頁")
    })
}

/// 這個網頁看得到的 cookie 和 localStorage。
const STORED: &str = "(document.cookie.match(/who=(\\w+)/) || ['', 'none'])[1] + '|' + localStorage.getItem('who')";

fn remember(t: &Test, id: WindowId, who: &str) {
    page(t, id, &format!("document.cookie = 'who={who}'; localStorage.setItem('who', '{who}')"));
    assert_eq!(page(t, id, STORED), format!("\"{who}|{who}\""));
}

/// 直接問 agent 橋接會怎麼回答（不經過 socket）。
fn ask_agent(t: &Test, cmd: agent::Cmd) -> serde_json::Value {
    let (reply, answer) = mpsc::channel();
    t.app(move |a| a.answer_agent(agent::Request { cmd, reply }));
    answer.recv_timeout(Duration::from_secs(10)).expect("agent 沒有得到回答")
}

fn open_urls(a: &App, url: &str) {
    assert!(a.shared.proxy.send_event(UserEvent::OpenUrls(vec![url.to_string()])).is_ok());
}

/// 設定資料夾裡提到 `text` 的檔案。
fn files_mentioning(text: &str) -> Vec<String> {
    let files = std::fs::read_dir(data_dir()).unwrap().flatten().map(|f| f.path()).filter(|p| p.is_file());
    files
        .filter(|p| String::from_utf8_lossy(&std::fs::read(p).unwrap()).contains(text))
        .map(|p| p.display().to_string())
        .collect()
}

pub fn private(t: &Test) {
    let first = ids(t)[0];
    let normal_page = t.server.url("/page?window=normal");
    // 私密視窗裡開的網址都帶這個字，最後檢查磁碟上找不到
    let secret_page = t.server.url("/page?window=hush-hush");
    let secret_popup = t.server.url("/page?popup=hush-hush");
    let secret_file = t.server.url("/fast/hush-hush.bin");

    t.step("私密視窗和一般視窗的 cookie、localStorage 互不相通");
    open(t, first, &normal_page);
    remember(t, first, "normal");
    let secret = window_from(t, first, menu::id::NEW_PRIVATE_WINDOW);
    t.wait("外框是私密的樣子", || chrome(t, secret, "'private' in document.documentElement.dataset") == "true");
    t.wait("新分頁有說明", || page(t, secret, "document.body.innerText").contains("這是私密視窗"));
    open(t, secret, &secret_page);
    assert_eq!(page(t, secret, STORED), "\"none|null\"");
    remember(t, secret, "secret");
    assert_eq!(page(t, first, STORED), "\"normal|normal\"");

    t.step("私密視窗的其他分頁、網頁開的新視窗、其他私密視窗共用同一份");
    open(t, secret, &secret_page);
    t.wait("另一個分頁看到同一份資料", || page(t, secret, STORED) == "\"secret|secret\"");
    let script = format!("window.open({secret_popup:?}); 0");
    page(t, secret, &script);
    t.wait("網頁開的新視窗留在私密視窗", || urls(t, secret).contains(&secret_popup));
    let other = window_from(t, secret, menu::id::NEW_PRIVATE_WINDOW);
    open(t, other, &secret_page);
    t.wait("另一個私密視窗看到同一份資料", || page(t, other, STORED) == "\"secret|secret\"");
    t.app(|a| {
        for w in &a.windows {
            let views = w.tabs.iter().filter_map(|t| t.view.as_ref()).chain([&w.chrome]);
            assert!(views.into_iter().all(|v| private::is_private(&v.webview()) == w.is_private()));
        }
    });

    t.step("廣告阻擋的開關不寫進設定，只影響私密視窗");
    let url = secret_page.clone();
    on(t, secret, |b| b.toggle_shields_for_active());
    let on_for = |id| {
        let url = url.clone();
        on(t, id, move |b| b.shields_on_for(&url))
    };
    assert_eq!([on_for(first), on_for(secret), on_for(other)], [true, false, false]);
    on(t, other, |b| b.toggle_shields_for_active());
    assert_eq!([on_for(first), on_for(secret), on_for(other)], [true, true, true]);

    t.step("縮放比例不寫進設定，只影響私密視窗");
    on(t, secret, |b| b.set_zoom(Some(1.5), 0.0));
    let zoom = |id| on(t, id, |b| b.tabs[b.active].zoom);
    t.wait("其他私密視窗跟著縮放", || zoom(other) == 1.5);
    assert_eq!(zoom(first), 1.0);
    assert!(on(t, first, |b| b.settings.borrow().zoom.is_empty()), "去過的網站寫進設定檔了");
    on(t, secret, |b| b.set_zoom(Some(1.0), 0.0));

    t.step("搜尋分頁與網址列建議不會跨越兩種視窗");
    let listed = |id| {
        t.app(move |a| {
            let from = a.windows.iter().position(|w| w.window.id() == id).unwrap();
            a.listable(from).map(|w| w.window.id()).collect::<Vec<_>>()
        })
    };
    assert_eq!(listed(first), [first]);
    assert_eq!(listed(secret), [secret, other]);

    t.step("私密視窗不提示儲存密碼");
    on(t, secret, |b| {
        let webview = Retained::as_ptr(&b.active_view().unwrap().webview()) as usize;
        let kind = passwords::Kind::Submit { account: "me".into(), password: "hush-hush".into() };
        b.handle_password(passwords::Message { webview, host: "127.0.0.1".into(), secure: true, kind });
        assert!(b.pending_save.is_none());
    });

    t.step("私密視窗的下載：檔案留著，一般視窗看不到來源");
    let target = secret_file.clone();
    on(t, secret, move |b| b.new_tab(&target, true));
    t.wait("私密下載完成", || t.state("hush-hush.bin") == Some(DownloadState::Done));
    let source = |id| {
        on(t, id, |b| {
            let list = b.download_list();
            let mut items = list["items"].as_array().unwrap().iter();
            items.find(|d| d["name"] == "hush-hush.bin").unwrap()["source"].as_str().unwrap().to_string()
        })
    };
    assert_eq!((source(first), source(secret)), (String::new(), secret_file.clone()));

    t.step("AI agent 看不到私密視窗");
    let hidden = on(t, secret, |b| b.tabs[b.active].id);
    let tabs = ask_agent(t, agent::Cmd::ListTabs).to_string();
    assert!(tabs.contains("window=normal") && !tabs.contains("hush-hush"), "{tabs}");
    let read = ask_agent(t, agent::Cmd::ReadPage { tab: Some(hidden), max_chars: 100, offset: 0 });
    assert!(read["error"].is_string(), "{read}");
    assert!(ask_agent(t, agent::Cmd::CloseTab { tab: hidden })["error"].is_string());
    // 私密視窗在最前面時，agent 的指令一樣只對一般視窗有效
    t.app(move |a| a.focused(secret));
    let link = t.server.url("/page?from=agent");
    let opened = ask_agent(t, agent::Cmd::OpenUrl { url: link.clone() });
    assert!(urls(t, first).contains(&link));
    assert!(!urls(t, secret).contains(&link));
    let opened_id = opened["tab"].as_u64().unwrap();
    let closed = ask_agent(t, agent::Cmd::CloseTab { tab: opened_id });
    assert_eq!(closed["closed"], opened_id, "{closed}");
    assert!(!urls(t, first).contains(&link));

    t.step("關掉的私密分頁不能重新開啟");
    let before = urls(t, secret).len();
    on(t, secret, |b| {
        let closed = b.closed.borrow().recent().count();
        b.close_tab(b.active);
        assert_eq!(b.closed.borrow().recent().count(), closed);
        b.handle_menu(menu::id::REOPEN_TAB);
    });
    assert_eq!(urls(t, secret).len(), before - 1);

    t.step("外部連結開在一般視窗，沒有一般視窗時開新的");
    let link = t.server.url("/page?from=outside");
    let target = link.clone();
    t.app(move |a| {
        a.focused(secret);
        open_urls(a, &target);
    });
    t.wait("連結開在一般視窗", || urls(t, first).contains(&link));
    on(t, first, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    t.wait("只剩私密視窗", || ids(t) == [secret, other]);
    t.app(|a| a.housekeeping());
    let saved = Sessions::load();
    assert_eq!(saved.windows.len(), 1);
    assert!(saved.windows[0].tabs.iter().any(|t| t.url == normal_page), "關掉的一般視窗要能還原");
    assert_eq!(ask_agent(t, agent::Cmd::ListTabs)["tabs"], serde_json::json!([]));
    assert!(ask_agent(t, agent::Cmd::OpenUrl { url: link.clone() })["error"].is_string());
    let target = link.clone();
    t.app(move |a| open_urls(a, &target));
    t.wait("開了新的一般視窗", || ids(t).len() == 3);
    let normal = ids(t)[2];
    assert!(!on(t, normal, |b| b.is_private()));
    assert_eq!(urls(t, normal), [link]);

    t.step("磁碟上沒有私密視窗的痕跡");
    t.app(|a| {
        a.save_all();
        assert!(!a.shared.history.borrow().entries.keys().any(|url| url.contains("hush-hush")));
    });
    assert!(!files_mentioning("127.0.0.1").is_empty(), "一般視窗的紀錄應該要在");
    assert_eq!(files_mentioning("hush-hush"), Vec::<String>::new());

    t.step("私密視窗全部關掉後，資料就消失");
    for id in [secret, other] {
        on(t, id, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    }
    t.wait("私密視窗關掉", || ids(t) == [normal]);
    assert!(t.record("hush-hush.bin").is_none(), "私密下載的紀錄還在");
    assert!(t.file("hush-hush.bin").exists(), "下載的檔案不見了");
    let again = window_from(t, normal, menu::id::NEW_PRIVATE_WINDOW);
    open(t, again, &secret_page);
    assert_eq!(page(t, again, STORED), "\"none|null\"");
}

pub fn move_tab(t: &Test) {
    let first = ids(t)[0];
    let stay = t.server.url("/page?window=stay");
    let url = t.server.url("/page?window=moving");
    let popup = t.server.url("/page?popup=moved");

    t.step("分頁移到新視窗：網頁不重新載入，狀態還在");
    open(t, first, &stay);
    open(t, first, &url);
    page(t, first, "window.marker = 42; document.body.append('還沒送出的內容')");
    let tab = on(t, first, |b| b.tabs[b.active].id);
    let loads = t.server.requests("/page?window=moving").len();
    let moved = window_from(t, first, menu::id::MOVE_TAB);
    assert_eq!(urls(t, moved), [url.as_str()]);
    assert_eq!(urls(t, first), [ui::NEWTAB_URL, &stay]);
    assert_eq!(on(t, first, |b| b.tabs[b.active].url.clone()), stay);
    assert_eq!(on(t, moved, |b| b.tabs[0].id), tab);
    assert_eq!(page(t, moved, "window.marker"), "42");
    assert!(page(t, moved, "document.body.innerText").contains("還沒送出的內容"));
    assert_eq!(t.server.requests("/page?window=moving").len(), loads, "網頁重新載入了");
    let placed = on(t, moved, |b| {
        let view = b.active_view().unwrap();
        let bounds = view.bounds().unwrap().size.to_logical::<f64>(b.window.scale_factor());
        let expected = b.factory.content_rect().size.to_logical::<f64>(b.window.scale_factor());
        let window = view.webview().window().unwrap();
        (std::ptr::eq(&*window, b.ns_window()), (bounds.width, bounds.height), (expected.width, expected.height))
    });
    assert!(placed.0, "WebView 不在新視窗裡");
    assert_eq!(placed.1, placed.2, "WebView 的大小沒有跟著新視窗");

    t.step("原本的視窗關掉後，搬走的分頁照常運作");
    on(t, first, |b| b.handle_menu(menu::id::CLOSE_WINDOW));
    t.wait("原本的視窗關掉", || ids(t) == [moved]);
    page(t, moved, "document.title = '搬家了'");
    t.wait("標題更新", || on(t, moved, |b| b.tabs[0].title.clone()) == "搬家了");
    page(t, moved, &format!("window.open({popup:?}); 0"));
    t.wait("網頁開的新視窗在同一個視窗", || urls(t, moved).contains(&popup));

    t.step("只有一個分頁時不搬");
    let single = new_window(t, moved);
    on(t, single, |b| b.handle_menu(menu::id::MOVE_TAB));
    assert_eq!(ids(t), [moved, single]);

    t.step("私密視窗的分頁移出來還是私密的");
    let secret = window_from(t, moved, menu::id::NEW_PRIVATE_WINDOW);
    open(t, secret, &url);
    remember(t, secret, "secret");
    let moved_secret = window_from(t, secret, menu::id::MOVE_TAB);
    assert!(on(t, moved_secret, |b| b.is_private()));
    assert_eq!(page(t, moved_secret, STORED), "\"secret|secret\"");
}
