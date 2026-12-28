//! 網頁和瀏覽器之間的事：相機權限、打不開和當掉的網頁、離開前確認。
//!
//! WebKit 沒公開的部分（假的相機等等）不一定每個 macOS 版本都有，沒有就印出「跳過」，
//! 不假裝通過。

use super::{Test, home};
use crate::panels::fake;
use crate::store::DownloadState;
use crate::{Browser, dialogs, errorpage, menu, output, search};
use block2::RcBlock;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{
    NSAlertFirstButtonReturn, NSAlertSecondButtonReturn, NSAlertThirdButtonReturn, NSMenu, NSMenuItem,
};
use objc2_foundation::{NSObjectProtocol, NSString, NSURL, NSURLRequest};
use objc2_web_kit::WKBackForwardListItem;
use std::net::TcpListener;
use std::time::{Duration, Instant};
use wry::{WebView, WebViewExtMacOS};

/// `/page/` 底下的網頁。`path` 是後面那一段。
pub fn respond(path: &str, authorization: Option<&str>) -> String {
    let name = path.split('?').next().unwrap_or_default();
    if name == "hang" {
        std::thread::sleep(Duration::from_secs(3));
    }
    let (challenge, allowed): (_, fn(&str) -> bool) = match name {
        // 帳號 lumen、密碼 secret
        "auth" | "auth2" => ("Basic realm=\"one\"", |sent| sent == "Basic bHVtZW46c2VjcmV0"),
        "digest" => ("Digest realm=\"two\", nonce=\"abc123\", qop=\"auth\", algorithm=MD5", |sent| {
            sent.starts_with("Digest ") && sent.contains("username=\"lumen\"") && !sent.contains("secret")
        }),
        "locked" => ("Basic realm=\"three\"", |_| false),
        _ => ("", |_| true),
    };
    if !allowed(authorization.unwrap_or_default()) {
        let html = "<!DOCTYPE html><title>denied</title><h1>401</h1>";
        return format!(
            "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: {challenge}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
            html.len()
        );
    }
    let script = match name {
        "opener" => "addEventListener('message', (e) => { window.heard = e.data; });",
        "popup" => {
            "addEventListener('message', (e) => { window.heard = e.data; });
             if (window.opener) opener.postMessage('from popup ' + location.host, '*');"
        }
        "embed" => {
            "const i = new Image(); i.onerror = () => { window.failed = 1 };
             i.src = `http://127.0.0.1:${location.port}/page/locked`;"
        }
        "unsaved" => "addEventListener('beforeunload', (e) => { e.preventDefault(); e.returnValue = '網頁自己的字'; });",
        _ => "",
    };
    let html = format!("<!DOCTYPE html><title>{name}</title><h1>{name}</h1><script>{script}</script>");
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )
}

// ---------- 小工具 ----------

/// 最多等 `limit`，回傳有沒有等到。
fn within(limit: Duration, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if start.elapsed() > limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    true
}

/// 和 `Test::wait` 一樣，但失敗時用 `now` 說明當時的狀況。
fn until(what: &str, now: impl Fn() -> String, done: impl Fn() -> bool) {
    assert!(within(Duration::from_secs(15), done), "等不到：{what}；現在是 {}", now());
}

/// 開一個新分頁並等它載入完，回傳分頁編號。
fn open(t: &Test, path: &str) -> u64 {
    let url = t.server.url(path);
    let id = t.on(move |b| {
        b.new_tab(&url, true);
        b.tabs[b.active].id
    });
    loaded(t, path);
    id
}

/// 等目前的分頁載入完 `path`（用標題認，標題是路徑的最後一段）。
fn loaded(t: &Test, path: &str) {
    let name = path.split('?').next().unwrap_or_default().trim_start_matches("/page/").to_string();
    let state = || t.js(false, "document.readyState + ' ' + document.title");
    until(&format!("{path} 載入完"), state, || state() == format!("\"complete {name}\""));
}

fn sheet_title(t: &Test) -> Option<String> {
    t.on(|b| b.ns_window().attachedSheet().and(dialogs::open_title()))
}

/// 等對話框出現，檢查標題，按下第幾個按鈕。
fn answer(t: &Test, title: &str, button: isize) {
    until(&format!("對話框「{title}」"), || format!("{:?}", sheet_title(t)), || {
        sheet_title(t).is_some_and(|shown| shown.contains(title))
    });
    let id = t.on(move |b| {
        let window = b.ns_window();
        let id = dialogs::open_id();
        window.endSheet_returnCode(&window.attachedSheet().unwrap(), button);
        id
    });
    // 下一個問題可能馬上接著出現，標題也一樣，所以認編號
    until("對話框關掉", || format!("{:?}", sheet_title(t)), || t.on(|_| dialogs::open_id()) != id);
}

fn active_id(b: &mut Browser) -> u64 {
    b.tabs[b.active].id
}

// ---------- 相機和麥克風 ----------

/// 讓目前的分頁用 WebKit 內建的假相機，但一樣要經過詢問。
fn mock_devices(t: &Test) -> bool {
    t.on(|b| unsafe {
        let preferences = b.active_view().unwrap().webview().configuration().preferences();
        let object: &AnyObject = preferences.as_ref();
        let has = |s| preferences.respondsToSelector(s);
        if !has(sel!(_setMockCaptureDevicesEnabled:)) || !has(sel!(_setMockCaptureDevicesPromptEnabled:)) {
            return false;
        }
        let _: () = msg_send![object, _setMockCaptureDevicesEnabled: true];
        let _: () = msg_send![object, _setMockCaptureDevicesPromptEnabled: true];
        if has(sel!(_setMediaCaptureRequiresSecureConnection:)) {
            let _: () = msg_send![object, _setMediaCaptureRequiresSecureConnection: false];
        }
        true
    })
}

/// 網頁要求相機或麥克風；結果放在 `window.got`。
fn request(t: &Test, constraints: &str) {
    t.js(
        false,
        &format!(
            "window.got = 'waiting'; navigator.mediaDevices.getUserMedia({constraints})
               .then((s) => {{ window.stream = s; window.got = 'ok'; }}, (e) => {{ window.got = e.name; }}); 0"
        ),
    );
}

fn got(t: &Test) -> String {
    t.js(false, "String(window.got)").trim_matches('"').to_string()
}

fn wait_got(t: &Test, wanted: &str) {
    until(&format!("getUserMedia 的結果是 {wanted}"), || got(t), || got(t) == wanted);
}

pub fn media(t: &Test) {
    t.step("相機和麥克風要先問");
    open(t, "/page/media");
    if !mock_devices(t) || t.js(false, "!!(navigator.mediaDevices && navigator.mediaDevices.getUserMedia)") != "true" {
        println!("[selftest] 跳過：這個版本的 WebKit 沒有假的相機可以用");
        return;
    }
    let host = "127.0.0.1";
    request(t, "{ audio: true, video: true }");
    answer(t, &format!("要讓 http://{host}:{} 使用你的相機和麥克風嗎？", t.server.port), NSAlertThirdButtonReturn);
    wait_got(t, "NotAllowedError");

    t.step("拒絕過就不再問，使用者重新載入後可以再問");
    request(t, "{ audio: true, video: true }");
    wait_got(t, "NotAllowedError");
    assert!(sheet_title(t).is_none(), "拒絕過還在問");
    t.on(|b| b.reload(false));
    t.wait("重新載入", || t.js(false, "document.readyState + ' ' + typeof window.got") == "\"complete undefined\"");
    request(t, "{ audio: true, video: true }");
    answer(t, "使用你的相機和麥克風嗎？", NSAlertFirstButtonReturn);
    t.wait("網頁拿到結果", || got(t) != "waiting");
    assert_ne!(got(t), "NotAllowedError", "允許一次之後還是被擋");
    assert!(t.on(|b| b.settings.borrow().media_grants.list().is_empty()), "允許一次不該記下來");

    t.step("使用中有圖示，按下去可以停止");
    if got(t) == "ok" {
        t.wait("外框顯示相機圖示", || {
            t.on(|b| b.capture_state(b.active)) == (true, true)
                && t.js(true, "document.getElementById('capture').style.display") == "\"\""
                && t.js(true, "document.querySelectorAll('.tab.capturing').length") == "1"
        });
        t.on(|b| b.handle_menu(menu::id::CAPTURE_STOP_CAMERA));
        t.wait("相機停止", || t.on(|b| b.capture_state(b.active)) == (false, true));
        t.on(|b| b.handle_menu(menu::id::CAPTURE_STOP_MIC));
        t.wait("圖示收起來", || {
            t.on(|b| b.capture_state(b.active)) == (false, false)
                && t.js(true, "document.getElementById('capture').style.display") == "\"none\""
        });
    } else {
        println!("[selftest] 跳過圖示：假的相機沒有啟動（{}）", got(t));
    }

    t.step("永遠允許之後不再問；收回後又會問");
    open(t, "/page/always");
    mock_devices(t);
    request(t, "{ audio: true }");
    answer(t, "使用你的麥克風嗎？", NSAlertSecondButtonReturn);
    t.wait("記下來", || t.on(|b| b.settings.borrow().media_grants.list().len()) == 1);
    open(t, "/page/again");
    mock_devices(t);
    request(t, "{ audio: true }");
    t.wait("不用問就有結果", || got(t) != "waiting" || sheet_title(t).is_some());
    assert!(sheet_title(t).is_none() && got(t) != "NotAllowedError", "永遠允許之後：{} {:?}", got(t), sheet_title(t));
    // 只允許過麥克風
    request(t, "{ video: true }");
    answer(t, "使用你的相機嗎？", NSAlertThirdButtonReturn);
    t.on(|b| b.handle_menu(menu::id::CAPTURE_FORGET));
    assert!(t.on(|b| b.settings.borrow().media_grants.list().is_empty()), "沒有收回");

    t.step("設定頁列出允許過的網站，可以移除");
    let origin = format!("http://{host}:{}", t.server.port);
    let grant = origin.clone();
    t.on(move |b| {
        b.settings.borrow_mut().media_grants.allow(&grant, "", true, true);
        b.open_settings("privacy");
    });
    let row = || t.js(false, "(document.querySelector('#media-sites .site') || {}).innerText || ''");
    until("清單裡有這個網站", row, || row().contains(&origin) && row().contains("相機和麥克風"));
    t.js(false, "document.querySelector('#media-sites button').click()");
    t.wait("移除", || t.on(|b| b.settings.borrow().media_grants.list().is_empty()));

    t.step("私密視窗的「永遠允許」不寫進設定檔，也看不到一般視窗允許過的");
    let grant = origin.clone();
    t.on(move |b| b.settings.borrow_mut().media_grants.allow(&grant, "", false, true));
    t.on(|b| b.handle_menu(menu::id::NEW_PRIVATE_WINDOW));
    t.wait("私密視窗", || t.on(|b| b.is_private()));
    open(t, "/page/private");
    mock_devices(t);
    request(t, "{ audio: true }");
    answer(t, "使用你的麥克風嗎？", NSAlertSecondButtonReturn);
    t.wait("只記在記憶體", || {
        t.on(|b| b.factory.private.as_ref().map(|p| p.media.borrow().list().len())) == Some(1)
    });
    open(t, "/page/private2");
    mock_devices(t);
    request(t, "{ audio: true, video: true }");
    answer(t, "使用你的相機和麥克風嗎？", NSAlertSecondButtonReturn);
    t.wait("加進同一筆", || {
        t.on(|b| b.factory.private.as_ref().is_some_and(|p| p.media.borrow().list().iter().all(|g| g.camera)))
    });
    assert!(t.on(|b| b.settings.borrow().media_grants.list().iter().all(|g| !g.camera)), "私密視窗的決定寫進設定檔了");
    t.app(|a| {
        let id = a.active().window.id();
        a.close_window(id);
    });
    t.wait("私密視窗關掉", || t.on(|b| !b.is_private()));
    t.on(|b| {
        b.settings.borrow_mut().media_grants = Default::default();
    });

    t.step("背景分頁不能要相機");
    let id = open(t, "/page/background");
    mock_devices(t);
    open(t, "/page/front");
    let in_background = |script: &str| js_tab(t, id, script);
    in_background(
        "window.got = 'waiting'; navigator.mediaDevices.getUserMedia({ audio: true })
           .then(() => window.got = 'ok', (e) => window.got = e.name); 0",
    );
    // WebKit 可能直接拒絕，也可能讓它等到分頁顯示出來；兩種都可以，就是不能問、不能允許
    let result = || in_background("String(window.got)");
    within(Duration::from_secs(3), || result() != "\"waiting\"" || sheet_title(t).is_some());
    assert!(sheet_title(t).is_none() && result() != "\"ok\"", "背景分頁：{} {:?}", result(), sheet_title(t));
    assert_ne!(t.on(active_id), id);
}

// ---------- 打不開的網頁 ----------

/// 沒有人在聽的網址，回傳 (網址, 連接埠)
fn dead_url(path: &str) -> (String, u16) {
    let port = TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    (format!("http://127.0.0.1:{port}{path}"), port)
}

/// 從這時候開始有伺服器在聽
fn revive(t: &Test, port: u16) {
    let listener = TcpListener::bind(("127.0.0.1", port)).expect("開第二個伺服器");
    let server = t.server.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let server = server.clone();
            std::thread::spawn(move || drop(server.serve(stream)));
        }
    });
}

/// 在某個分頁執行腳本，不管是不是正在看的
fn js_tab(t: &Test, id: u64, script: &str) -> String {
    t.js_in(script, move |a| {
        let b = a.active();
        let i = b.tab_index(id).expect("分頁不見了");
        b.tabs[i].view.as_ref().expect("分頁沒有 WebView")
    })
}

/// 目前分頁的上一頁／下一頁紀錄，只留路徑；目前這一頁前面加 `*`
fn trail(t: &Test) -> String {
    t.on(|b| {
        let list = unsafe { b.active_view().expect("分頁").webview().backForwardList() };
        let (back, now, next) = unsafe { (list.backList(), list.currentItem(), list.forwardList()) };
        let path = |item: &WKBackForwardListItem| {
            let url = unsafe { item.URL() }.absoluteString().map(|s| s.to_string()).unwrap_or_default();
            url.rsplit('/').next().unwrap_or_default().to_string()
        };
        let mut all: Vec<_> = back.iter().map(|i| path(&i)).collect();
        all.extend(now.map(|i| format!("*{}", path(&i))));
        all.extend(next.iter().map(|i| path(&i)));
        all.join(" ")
    })
}

/// 目前分頁的 (網址, 是不是錯誤頁, 標題)
fn current(t: &Test) -> (String, bool, String) {
    t.on(|b| {
        let tab = &b.tabs[b.active];
        (tab.url.clone(), tab.page.failed, tab.title.clone())
    })
}

fn wait_failed(t: &Test, url: &str, title: &str) {
    until(&format!("{url} 的錯誤頁「{title}」"), || format!("{:?}", current(t)), || {
        current(t) == (url.to_string(), true, title.to_string())
    });
}

pub fn failures(t: &Test) {
    t.step("打不開的網頁：顯示原因，網址列是要去的網址");
    open(t, "/page/before");
    let (bad, port) = dead_url("/page/later");
    let target = bad.clone();
    t.on(move |b| b.navigate(&target, false));
    wait_failed(t, &bad, "連不上這個網站");
    let text = t.js(false, "document.body.innerText + ' ' + document.scripts.length + ' ' + origin");
    assert!(text.contains(&bad) && text.contains(" 0 "), "錯誤頁的內容：{text}");
    assert!(!text.contains("lumen://"), "錯誤頁不能有內部頁面的來源：{text}");
    let (shown, target) = (t.js(true, "document.getElementById('url').value"), bad.clone());
    assert!(shown.contains(&port.to_string()), "網址列：{shown}");
    assert!(!t.on(move |b| b.history.borrow().latest().any(|(url, _)| url == target)), "沒打開的記進歷程了");

    t.step("重試，上一頁和下一頁");
    revive(t, port);
    t.js(false, "document.querySelector('a').click()");
    loaded(t, "/page/later");
    assert_eq!(current(t), (bad.clone(), false, "later".to_string()));
    assert_eq!(trail(t), "before *later");
    t.on(|b| b.handle_menu(menu::id::BACK));
    loaded(t, "/page/before");
    assert_eq!(trail(t), "*before later");
    t.on(|b| b.handle_menu(menu::id::FORWARD));
    loaded(t, "/page/later");

    t.step("使用者按重新載入也是重試；第一個網頁就打不開也一樣");
    let (bad, port) = dead_url("/page/fresh");
    let target = bad.clone();
    t.on(move |b| b.new_tab(&target, true));
    wait_failed(t, &bad, "連不上這個網站");
    revive(t, port);
    t.on(|b| b.reload(false));
    loaded(t, "/page/fresh");
    assert_eq!(trail(t), "*fresh");

    t.step("別的網頁不能借用「重試」");
    open(t, "/page/fake");
    let retry = errorpage::RETRY_URL;
    t.js(false, &format!("window.marker = 1; location.href = '{retry}'; 0"));
    within(Duration::from_secs(1), || t.js(false, "window.marker") != "1");
    assert_eq!(t.js(false, "window.marker"), "1", "網頁用重試的連結重新載入了");

    t.step("別的 App 的連結：留在原本的網頁");
    t.js(false, "location.href = 'mailto:someone@example.com'; 0");
    t.wait_toast("mailto:");
    assert_eq!((current(t).1, t.js(false, "document.title")), (false, "\"fake\"".to_string()));

    t.step("還沒換頁之前，網址列不會先變成要去的網址");
    let here = current(t).0;
    t.js(false, "location.href = '/page/hang'; 0");
    let pending = || t.on(|b| b.active_view().unwrap().url().unwrap_or_default());
    until("開始載入", pending, || pending().ends_with("/page/hang"));
    t.js(false, "document.title = 'still here'; 0");
    until("標題更新", || format!("{:?}", current(t)), || current(t).2 == "still here");
    assert_eq!(current(t).0, here);
    loaded(t, "/page/hang");
    assert!(current(t).0.ends_with("/page/hang"));
}

// ---------- 網頁當掉 ----------

/// 直接結束某個 WebView 的網頁行程；這個版本的 WebKit 查不到行程時回傳 false。
fn kill(t: &Test, view: impl FnOnce(&mut Browser) -> Option<&WebView> + Send + 'static) -> bool {
    let pid: Option<i32> = t.on(|b| {
        let webview = view(b).expect("沒有 WebView").webview();
        let object: &AnyObject = webview.as_ref();
        webview.respondsToSelector(sel!(_webProcessIdentifier)).then(|| unsafe { msg_send![object, _webProcessIdentifier] })
    });
    let Some(pid) = pid.filter(|p| *p > 0) else {
        println!("[selftest] 跳過：查不到網頁行程");
        return false;
    };
    // 只結束我們自己的 WebView 的行程
    std::process::Command::new("kill").args(["-9", &pid.to_string()]).status().expect("執行 kill").success()
}

pub fn crashes(t: &Test) {
    t.step("正在看的網頁當掉：說明原因，可以重新載入");
    let id = open(t, "/page/crash");
    let url = t.server.url("/page/crash");
    if !kill(t, |b| b.active_view()) {
        return;
    }
    wait_failed(t, &url, "這個網頁當掉了");
    assert_eq!(t.on(active_id), id);
    t.js(false, "document.querySelector('a').click()");
    loaded(t, "/page/crash");
    assert!(!current(t).1);

    t.step("當掉的網頁重新載入後，下一頁還在");
    let next = t.server.url("/page/after");
    t.on(move |b| b.navigate(&next, false));
    loaded(t, "/page/after");
    t.on(|b| b.handle_menu(menu::id::BACK));
    loaded(t, "/page/crash");
    kill(t, |b| b.active_view());
    wait_failed(t, &url, "這個網頁當掉了");
    t.on(|b| b.reload(false));
    loaded(t, "/page/crash");
    assert!(t.on(|b| b.active_view().unwrap().can_go_forward().unwrap_or(false)), "下一頁不見了");

    t.step("背景分頁當掉：切過去時重新載入");
    open(t, "/page/other");
    let view = move |b: &Browser| b.tabs[b.tab_index(id).unwrap()].view.is_some();
    kill(t, move |b| {
        let i = b.tab_index(id)?;
        b.tabs[i].view.as_ref()
    });
    until("放掉當掉的分頁", || t.on(move |b| view(b)).to_string(), || !t.on(move |b| view(b)));
    t.on(move |b| b.select(b.tab_index(id).unwrap()));
    loaded(t, "/page/crash");
    assert_eq!(current(t).0, url);

    t.step("分頁列當掉會自己回來");
    kill(t, |b| Some(&b.chrome));
    let tabs = || t.js(true, "document.querySelectorAll('.tab').length");
    let count = t.on(|b| b.tabs.len()).to_string();
    until("分頁列", tabs, || tabs() == count);
}

// ---------- 離開前確認 ----------

const LEAVE: isize = NSAlertFirstButtonReturn;
const STAY: isize = NSAlertSecondButtonReturn;

fn exists(t: &Test, id: u64) -> bool {
    t.on(move |b| b.tab_index(id).is_some())
}

fn wait_closed(t: &Test, id: u64) {
    until("分頁關掉", || format!("{:?} {:?}", current(t), sheet_title(t)), || !exists(t, id));
}

/// 開一個有東西還沒儲存的網頁。測試用的 `js` 會算成使用者操作，網頁才有資格攔。
fn open_unsaved(t: &Test) -> u64 {
    let id = open(t, "/page/unsaved");
    t.js(false, "window.typed = true");
    id
}

fn close_active(t: &Test) {
    t.on(|b| b.handle_menu(menu::id::CLOSE_TAB));
}

pub fn leaving(t: &Test) {
    let title = format!("要離開 http://127.0.0.1:{} 嗎？", t.server.port);

    t.step("沒有要攔的網頁直接關");
    let id = open(t, "/page/plain");
    close_active(t);
    wait_closed(t, id);

    t.step("⌘W 時有沒儲存的內容：先問，留下就不關");
    let id = open_unsaved(t);
    close_active(t);
    answer(t, &title, STAY);
    // WebKit 在回答之後還有一個 50 毫秒的計時器會說「可以關了」
    within(Duration::from_millis(500), || !exists(t, id));
    assert!(exists(t, id), "選了留下還是關掉了");
    assert_eq!(t.js(false, "window.typed"), "true", "網頁被重新載入了");

    t.step("重新載入和到別的網頁也會問；第二次起可以選不要再問");
    t.on(|b| b.reload(false));
    until("對話框", || format!("{:?}", sheet_title(t)), || sheet_title(t).is_some());
    assert!(t.on(|_| dialogs::tick_open()), "第二次應該有「不要再問」");
    t.on(|b| {
        let window = b.ns_window();
        window.endSheet_returnCode(&window.attachedSheet().unwrap(), LEAVE);
    });
    let typed = || t.js(false, "document.readyState + ' ' + typeof window.typed");
    until("重新載入", typed, || typed() == "\"complete undefined\"");
    t.js(false, "window.typed = true");
    close_active(t);
    until("不問就關掉", || format!("{:?}", sheet_title(t)), || !exists(t, id) || sheet_title(t).is_some());
    assert!(!exists(t, id), "選了不要再問，還是問了");

    t.step("到別的網頁：留下時網址列還原，離開才換頁，上一頁也要問");
    let id = open_unsaved(t);
    let url = t.server.url("/page/next");
    let target = url.clone();
    t.on(move |b| b.navigate(&target, false));
    answer(t, &title, STAY);
    let bar = || t.js(true, "document.getElementById('url').value");
    until("網址列還原", bar, || bar().contains("/page/unsaved"));
    let target = url.clone();
    t.on(move |b| b.navigate(&target, false));
    answer(t, &title, LEAVE);
    loaded(t, "/page/next");
    t.on(|b| b.handle_menu(menu::id::BACK));
    loaded(t, "/page/unsaved");
    t.js(false, "window.typed = true");
    t.on(|b| b.handle_menu(menu::id::FORWARD));
    answer(t, &title, LEAVE);
    loaded(t, "/page/next");
    close_active(t);
    wait_closed(t, id);

    t.step("按背景分頁的叉叉：切過去再問；問的時候切走就是留下");
    let id = open_unsaved(t);
    let front = open(t, "/page/front");
    let close_it = move |b: &mut Browser| b.handle_ipc(&format!(r#"{{"cmd":"closeTab","id":{id}}}"#));
    t.on(close_it);
    until("切過去問", || format!("{:?}", sheet_title(t)), || sheet_title(t).as_deref() == Some(title.as_str()));
    assert_eq!(t.on(active_id), id);
    t.on(move |b| b.select(b.tab_index(front).unwrap()));
    until("對話框收掉", || format!("{:?}", sheet_title(t)), || sheet_title(t).is_none());
    within(Duration::from_millis(500), || !exists(t, id));
    assert!(exists(t, id), "切走不該關掉分頁");

    t.step("問的時候再按 ⌘W 不會誤關；按離開就關掉");
    t.on(close_it);
    until("對話框", || format!("{:?}", sheet_title(t)), || sheet_title(t).is_some());
    close_active(t);
    assert!(exists(t, id) && sheet_title(t).is_some(), "多按一次 ⌘W 就關掉了");
    answer(t, &title, LEAVE);
    wait_closed(t, id);

    t.step("一次關很多分頁：一個一個問，留下的留著");
    let keep = open(t, "/page/keep");
    let (a, b) = (open_unsaved(t), open_unsaved(t));
    t.on(move |b| b.handle_menu(&format!("tab:close-others:{keep}")));
    answer(t, &title, STAY);
    until("第二個對話框", || format!("{:?}", sheet_title(t)), || sheet_title(t).is_some());
    let stayed = if exists(t, a) && t.on(active_id) == b { a } else { b };
    answer(t, &title, LEAVE);
    let ids = || t.on(|b| b.tabs.iter().map(|t| t.id).collect::<Vec<_>>());
    let mut wanted = vec![keep, stayed];
    wanted.sort();
    until(&format!("只剩 {wanted:?}"), || format!("{:?}", ids()), || {
        let mut ids = ids();
        ids.sort();
        ids == wanted
    });

    t.step("關視窗也會問：留下就整個不關，都離開才關");
    let windows = || t.app(|a| a.windows.len());
    assert_eq!(windows(), 1);
    t.on(|b| b.handle_menu(menu::id::NEW_WINDOW));
    until("新視窗", || windows().to_string(), || windows() == 2);
    let (first, second) = (open_unsaved(t), open_unsaved(t));
    let close = || t.app(|a| {
        let id = a.active().window.id();
        a.request_close_window(id);
    });
    close();
    answer(t, &title, LEAVE);
    answer(t, &title, STAY);
    within(Duration::from_millis(500), || windows() == 1);
    assert!(exists(t, first) && exists(t, second), "選了留下，分頁卻不見了");
    close();
    answer(t, &title, LEAVE);
    answer(t, &title, LEAVE);
    until("視窗關掉", || windows().to_string(), || windows() == 1);
}

// ---------- 登入網站 ----------

/// 在登入的對話框填帳號密碼並送出
fn log_in(t: &Test, user: &'static str, password: &'static str) {
    until("登入的對話框", || format!("{:?}", sheet_title(t)), || sheet_title(t).is_some_and(|s| s.contains("要求登入")));
    t.on(move |_| dialogs::fill_open(&[user, password]));
    answer(t, "要求登入", NSAlertFirstButtonReturn);
}

/// 不等載入完，它會停下來問
fn visit(t: &Test, path: &str, activate: bool) -> u64 {
    let url = t.server.url(path);
    t.on(move |b| {
        b.new_tab(&url, activate);
        b.tabs[if activate { b.active } else { b.active + 1 }].id
    })
}

/// 測試結束（包括失敗）時收掉
struct Killed(std::process::Child);

impl Drop for Killed {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

pub fn https(t: &Test) {
    use std::process::{Command, Stdio};

    t.step("HTTPS：憑證不可信任的不開");
    let dir = std::env::temp_dir().join(format!("lumen-selftest-tls-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let args = "req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost -keyout key.pem -out cert.pem";
    let made = Command::new("openssl").args(args.split(' ')).current_dir(&dir).stderr(Stdio::null()).status();
    assert!(made.is_ok_and(|s| s.success()), "做不出測試用的憑證");
    let (_, port) = dead_url("");
    let server = Command::new("openssl")
        .args(["s_server", "-accept", &port.to_string(), "-cert", "cert.pem", "-key", "key.pem", "-www"])
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    let server = Killed(server.expect("開 HTTPS 伺服器"));
    let listening = within(Duration::from_secs(10), || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
    assert!(listening, "HTTPS 伺服器沒有開起來");
    let bad = format!("https://127.0.0.1:{port}/");
    let target = bad.clone();
    t.on(move |b| b.new_tab(&target, true));
    until("憑證的錯誤頁", || format!("{:?}", current(t)), || {
        let (url, failed, title) = current(t);
        url == bad && failed && title == "沒辦法確認網站的身分"
    });
    drop(server);
    let _ = std::fs::remove_dir_all(&dir);

    // 本機的伺服器沒有可信任的憑證，只能用外面的網站確認；這台機器連不出去時才跳過
    let good = "https://example.com/";
    let online = Command::new("curl").args(["-sf", "-m", "10", "-o", "/dev/null", good]).status();
    if !online.is_ok_and(|s| s.success()) {
        println!("[selftest] 跳過：連不到 {good}");
        return;
    }
    t.step("HTTPS：正常的網站打得開");
    t.on(move |b| b.new_tab(good, true));
    until("打開 HTTPS 網站", || format!("{:?}", current(t)), || {
        let (url, failed, title) = current(t);
        url == good && !failed && title == "Example Domain"
    });
}

pub fn login(t: &Test) {
    let title = format!("http://127.0.0.1:{} 要求登入", t.server.port);
    let denied = || until("沒登入的內容", || format!("{:?}", current(t)), || {
        t.js(false, "document.readyState + ' ' + document.title") == "\"complete denied\""
    });

    t.step("網站要求登入：答錯再問，答對就能看，同一個網站不再問");
    visit(t, "/page/auth", true);
    until("登入的對話框", || format!("{:?}", sheet_title(t)), || sheet_title(t).as_ref() == Some(&title));
    log_in(t, "lumen", "wrong");
    log_in(t, "lumen", "secret");
    loaded(t, "/page/auth");
    open(t, "/page/auth2");
    assert!(sheet_title(t).is_none());
    visit(t, "/page/digest", true);
    log_in(t, "lumen", "secret");
    loaded(t, "/page/digest");

    t.step("一直答錯：問三次就停，顯示網站的內容");
    visit(t, "/page/locked", true);
    for _ in 0..3 {
        log_in(t, "a", "b");
    }
    t.wait_toast("登入失敗太多次");
    denied();
    assert!(sheet_title(t).is_none(), "還在問");

    t.step("取消：顯示網站的內容；網頁一直重新載入也不會一直問");
    t.on(|b| b.reload(false));
    answer(t, &title, NSAlertSecondButtonReturn);
    denied();
    t.js(false, "location.reload(); 0");
    answer(t, &title, NSAlertSecondButtonReturn);
    denied();
    let before = t.server.requests("/page/locked").len();
    t.js(false, "location.reload(); 0");
    until("網頁重新載入", || t.server.requests("/page/locked").len().to_string(), || {
        t.server.requests("/page/locked").len() > before
    });
    denied();
    assert!(sheet_title(t).is_none(), "取消兩次了還在問");

    t.step("背景分頁不問，切過去才問；內嵌別的網站的不問");
    let id = visit(t, "/page/locked", false);
    let state = move |b: &mut Browser| b.tab_index(id).is_some_and(|i| !b.tabs[i].loading);
    until("背景分頁載入完", || format!("{:?}", sheet_title(t)), || t.on(state) || sheet_title(t).is_some());
    assert!(sheet_title(t).is_none(), "背景分頁跳出對話框");
    t.on(move |b| {
        let i = b.tab_index(id).unwrap();
        b.select(i);
    });
    answer(t, &title, NSAlertSecondButtonReturn);
    let url = format!("http://localhost:{}/page/embed", t.server.port);
    t.on(move |b| b.new_tab(&url, true));
    loaded(t, "/page/embed");
    until("圖片載入失敗", || format!("{:?}", sheet_title(t)), || t.js(false, "window.failed") == "1");
    assert!(sheet_title(t).is_none(), "圖片的網站跳出登入");
}

// ---------- 網頁開出來的分頁 ----------

/// 「用某某帳號登入」的流程：開一個別的網站的視窗，登入完用 `postMessage` 通知原本的網頁，
/// 再關掉自己。
pub fn popups(t: &Test) {
    t.step("登入視窗：和原本的網頁互相傳訊息，關掉後回到原本的網頁");
    let opener = open(t, "/page/opener");
    // 換個主機名稱就是別的網站
    let site = format!("localhost:{}", t.server.port);
    t.js(false, &format!("window.child = window.open('http://{site}/page/popup'); 0"));
    loaded(t, "/page/popup");
    let popup = t.on(active_id);
    assert_ne!(popup, opener);
    assert_eq!(t.js(false, "!!window.opener"), "true", "開出來的分頁沒有 opener");
    let heard = |id| js_tab(t, id, "String(window.heard)");
    until("原本的網頁收到訊息", || heard(opener), || heard(opener) == format!("\"from popup {site}\""));
    js_tab(t, opener, "child.postMessage('from opener', '*'); 0");
    until("登入視窗收到訊息", || heard(popup), || heard(popup) == "\"from opener\"");
    t.js(false, "window.close(); 0");
    until("登入視窗關掉", || format!("{:?}", current(t)), || !exists(t, popup));
    assert_eq!(t.on(active_id), opener, "沒有回到原本的網頁");
    until("原本的網頁知道它關了", || heard(opener), || js_tab(t, opener, "child.closed") == "true");

    t.step("使用者開的分頁，網頁不能自己關掉");
    let id = open(t, "/page/mine");
    t.js(false, "window.close(); 0");
    within(Duration::from_millis(500), || !exists(t, id));
    assert!(exists(t, id), "網頁關掉了使用者開的分頁");
    assert_eq!(t.js(false, "document.title"), "\"mine\"");
}

// ---------- 儲存和列印 ----------

pub fn saving(t: &Test) {
    t.step("另存新檔：網頁封存檔和 PDF");
    open(t, "/page/save");
    t.on(|_| fake::ON.with(|o| o.set(true)));
    for (command, name, start) in [
        (menu::id::SAVE_AS, "page.webarchive", &b"bplist00"[..]),
        (menu::id::SAVE_AS, "typed.pdf", b"%PDF-"),
        (menu::id::SAVE_PDF, "page.pdf", b"%PDF-"),
    ] {
        t.on(move |b| b.handle_menu(command));
        t.wait("儲存面板", || t.on(|_| fake::waiting()) == 1);
        let path = home().join(name);
        let chosen = path.clone();
        t.on(move |_| fake::answer(Some(chosen)));
        t.wait_toast(&format!("已儲存「{name}」"));
        let saved = std::fs::read(&path).unwrap();
        assert!(saved.starts_with(start), "{name} 的開頭是 {:?}", &saved[..saved.len().min(8)]);
        assert!(saved.len() > 200, "{name} 只有 {} 位元組", saved.len());
    }
    t.on(|b| b.handle_menu(menu::id::SAVE_AS));
    t.on(|_| fake::answer(Some("/沒有這個資料夾/a.webarchive".into())));
    t.wait_toast("沒辦法儲存");
    t.on(|_| fake::ON.with(|o| o.set(false)));
}

pub fn printing(t: &Test) {
    let sheet = || t.on(|b| b.ns_window().attachedSheet().is_some());
    let panel = |shown: bool| {
        let what = if shown { "列印面板" } else { "列印面板收掉" };
        until(what, || format!("{:?}", t.on(|b| b.tabs[b.active].title.clone())), || sheet() == shown);
    };
    let idle = || t.wait("列印工作結束", || !t.on(|_| output::is_printing_for(|_| true)));
    let cancel = || {
        t.on(|b| {
            let window = b.ns_window();
            window.endSheet_returnCode(&window.attachedSheet().unwrap(), 0);
        });
        idle();
    };

    t.step("網頁呼叫 print()：開列印面板，印完才讓網頁關掉自己");
    let opener = open(t, "/page/opener");
    t.js(false, "window.open('/page/receipt'); 0");
    loaded(t, "/page/receipt");
    let receipt = t.on(active_id);
    t.js(false, "window.print(); window.close(); 0");
    panel(true);
    within(Duration::from_millis(500), || !exists(t, receipt));
    assert!(exists(t, receipt), "還在列印，分頁就關了");
    cancel();
    wait_closed(t, receipt);
    assert_eq!(t.on(active_id), opener);

    t.step("切走分頁會收掉列印面板；取消兩次就不再理會");
    let id = open(t, "/page/nag");
    for round in 0..2 {
        t.js(false, "window.print(); 0");
        panel(true);
        if round == 0 {
            t.on(move |b| {
                let i = b.tab_index(opener).unwrap();
                b.select(i);
            });
            panel(false);
            idle();
            t.on(move |b| {
                let i = b.tab_index(id).unwrap();
                b.select(i);
            });
        } else {
            cancel();
        }
    }
    t.wait_toast("忽略這個網頁的列印要求");
    t.js(false, "window.print(); 0");
    within(Duration::from_millis(500), sheet);
    assert!(!sheet(), "取消兩次了還在開列印面板");
    // 使用者自己要印的不受影響
    t.on(|b| b.handle_menu(menu::id::PRINT));
    panel(true);
    cancel();
    panel(false);

    t.step("關掉開著列印面板的視窗");
    let windows = || t.app(|a| a.windows.len());
    t.on(|b| b.handle_menu(menu::id::NEW_WINDOW));
    until("新視窗", || windows().to_string(), || windows() == 2);
    open(t, "/page/second");
    t.on(|b| b.handle_menu(menu::id::PRINT));
    panel(true);
    t.on(|b| b.handle_menu(menu::id::CLOSE_WINDOW));
    until("視窗關掉", || windows().to_string(), || windows() == 1);
    assert!(!t.on(|_| output::is_printing_for(|_| true)), "視窗關了還記著列印");
    assert!(!sheet(), "列印面板留在別的視窗上");

    t.step("印出來的有內容");
    let path = home().join("printed.pdf");
    let target = path.clone();
    t.on(move |b| output::print_to_file(&b.active_view().unwrap().webview(), b.ns_window(), &target));
    let size = || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
    until("印成檔案", || size().to_string(), || size() > 0);
    idle();
    let printed = std::fs::read(&path).unwrap();
    // 空白的頁面不會用到字型
    let has_font = printed.windows(5).any(|w| w == b"/Font");
    assert!(printed.starts_with(b"%PDF-") && has_font, "印出來 {} 位元組，有字型：{has_font}", printed.len());
}

// ---------- 右鍵選單 ----------

/// 真的選單會卡住主迴圈，所以自己做一個和 WebKit 給的一樣的，交給 delegate 修改。
pub fn context_menu(t: &Test) {
    t.step("右鍵選單：開新分頁的字，用選的搜尋引擎搜尋");
    let template = format!("{}?q=%s", t.server.url("/page/results"));
    t.on(move |_| search::configure(search::CUSTOM, &template));
    open(t, "/page/menu");
    t.js(false, "getSelection().selectAllChildren(document.querySelector('h1')); 0");
    let titles = t.on(|b| {
        let webview = b.active_view().unwrap().webview();
        let mtm = MainThreadMarker::new().unwrap();
        let menu = NSMenu::new(mtm);
        for name in ["OpenLinkInNewWindow", "CopyLink", "SearchWeb", "Unknown"] {
            let item = NSMenuItem::new(mtm);
            item.setTitle(&NSString::from_str("original"));
            let id = NSString::from_str(&format!("WKMenuItemIdentifier{name}"));
            unsafe {
                let _: () = msg_send![&*item, setIdentifier: &*id];
            }
            menu.addItem(&item);
        }
        let delegate = unsafe { webview.UIDelegate() }.unwrap();
        let delegate: &AnyObject = (*delegate).as_ref();
        let element = NSObject::new();
        let done = RcBlock::new(|_menu: *mut NSMenu| {});
        unsafe {
            let _: () = msg_send![
                delegate,
                _webView: &*webview,
                getContextMenuFromProposedMenu: &*menu,
                forElement: &*element,
                userInfo: None::<&AnyObject>,
                completionHandler: &*done
            ];
        }
        let search = menu.itemAtIndex(2).unwrap();
        let target = search.target().expect("搜尋沒有換成我們的");
        let action = search.action().unwrap();
        unsafe {
            let _: () = msg_send![&*target, performSelectorOnMainThread: action, withObject: &*search, waitUntilDone: true];
        }
        menu.itemArray().iter().map(|i| i.title().to_string()).collect::<Vec<_>>()
    });
    assert_eq!(titles[0], "在新分頁開啟連結");
    assert_eq!(titles[1], "拷貝連結");
    assert!(titles[2].starts_with("用 ") && titles[2].ends_with(" 搜尋選取的文字"), "{titles:?}");
    assert_eq!(titles[3], "original");
    loaded(t, "/page/results");
    assert!(current(t).0.ends_with("?q=menu"), "搜尋的網址：{}", current(t).0);
    t.on(|b| crate::settings::apply(&b.settings.borrow()));

    t.step("從右鍵選單下載");
    let url = t.server.url("/fast/menu.bin");
    t.on(move |b| {
        let webview = b.active_view().unwrap().webview();
        let request = NSURLRequest::requestWithURL(&NSURL::URLWithString(&NSString::from_str(&url)).unwrap());
        let owner = webview.clone();
        let done = RcBlock::new(move |download: *mut AnyObject| unsafe {
            let delegate = owner.navigationDelegate().unwrap();
            let delegate: &AnyObject = (*delegate).as_ref();
            let _: () = msg_send![delegate, _webView: &*owner, contextMenuDidCreateDownload: &*download];
        });
        unsafe {
            let _: () = msg_send![&*webview, startDownloadUsingRequest: &*request, completionHandler: &*done];
        }
    });
    t.wait_state("menu.bin", DownloadState::Done);
}

pub fn quitting(t: &Test) {
    t.step("⌘Q 逐頁詢問，一般視窗選離開、私密視窗選留下時全部保留");
    let first = open_unsaved(t);
    open(t, "/page/front");
    t.on(|b| b.handle_menu(menu::id::NEW_PRIVATE_WINDOW));
    until("私密視窗", || t.app(|a| a.windows.len()).to_string(), || t.on(|b| b.is_private()));
    let second = open_unsaved(t);
    let quit = || t.on(|b| b.handle_menu(menu::id::QUIT));
    quit();
    until("切回有未存內容的分頁", || format!("{:?}", sheet_title(t)), || {
        t.on(active_id) == first && sheet_title(t).is_some()
    });
    quit(); // 重複要求不能直接結束或多排一個問題
    answer(t, "要離開", LEAVE);
    answer(t, "要離開", STAY);
    until("取消結束", || format!("{:?}", sheet_title(t)), || !t.on(|b| b.checking_quit()));
    assert_eq!(t.app(|a| a.windows.len()), 2);
    assert_eq!(t.on(active_id), second);
    assert_eq!(t.js(false, "window.typed"), "true");
    assert_eq!(t.js_in("window.typed", move |a| {
        let w = &a.windows[0];
        w.tabs[w.tab_index(first).unwrap()].view.as_ref().unwrap()
    }), "true");

    t.step("取消結束後，下次 ⌘Q 仍然會問");
    quit();
    answer(t, "要離開", STAY);
    until("再次取消結束", || format!("{:?}", sheet_title(t)), || !t.on(|b| b.checking_quit()));
    assert_eq!(t.on(active_id), first);
    assert!(!t.on(|b| b.quitting.get()));
}
