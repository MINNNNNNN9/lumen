//! 擴充功能的端對端測試：測試自己當商店，用一個小的擴充功能走過安裝、執行、更新、移除。
//!
//! 每次的編號都不同，所以不會碰到使用者真的裝的；最後會移除，不留下資料。

use super::{Test, home};
use crate::extensions::{Signer, TEST_STORE, available, State, allows, real_store, storage};
use crate::{dialogs, menu, ui};
use objc2_app_kit::{NSAlertFirstButtonReturn, NSAlertSecondButtonReturn};
use serde_json::{Value, json};
use std::process::Command;
use std::sync::{LazyLock, Mutex};

static SIGNER: LazyLock<Signer> = LazyLock::new(Signer::new);
/// 商店上架的：(編號, 版本, 簽好的套件)
static SHELF: Mutex<Vec<(String, String, Vec<u8>)>> = Mutex::new(Vec::new());

/// 商店的回應。
pub fn serve(path: &str) -> Vec<u8> {
    let shelf = SHELF.lock().unwrap();
    let (id, version, package) = shelf.iter().find(|(id, ..)| path.contains(id.as_str())).expect("還沒上架");
    if path.contains("response=updatecheck") {
        return format!("<gupdate><app appid=\"{id}\"><updatecheck status=\"ok\" version=\"{version}\"/></app></gupdate>").into();
    }
    package.clone()
}

const BACKGROUND: &str = r"
chrome.runtime.onInstalled.addListener(async ({ reason }) => {
  const { log = '' } = await chrome.storage.local.get('log');
  await chrome.storage.local.set({ log: log + reason + ' ' });
});
const seen = [];
chrome.tabs.onCreated.addListener((t) => seen.push('created'));
chrome.tabs.onRemoved.addListener((id) => seen.push('removed'));
chrome.tabs.onActivated.addListener(() => seen.push('activated'));
chrome.tabs.onUpdated.addListener((id, change) => { if (change.status === 'complete') seen.push('complete'); });
chrome.commands?.onCommand.addListener((name) => seen.push('command:' + name));
const jobs = {
  timer: () => new Promise((done) => setTimeout(() => done('timer'), 50)),
  // 不給看網址的分頁：內部頁面和別的擴充功能的頁面。試著在上面執行程式
  peek: async () => {
    const hidden = (await chrome.tabs.query({})).filter((t) => !t.url);
    const tries = hidden.map((t) => jobs.title(t.id).then((r) => 'read ' + r, () => 'refused'));
    return (await Promise.all(tries)).join(' ');
  },
  window: async (urls) => {
    const { id } = await chrome.windows.create({ url: urls });
    const opened = (await chrome.tabs.query({ windowId: id })).map((t) => t.url.split('?')[1]);
    await chrome.windows.remove(id);
    return opened.join(' ');
  },
  log: async () => (await chrome.storage.local.get('log')).log || '',
  seen: async () => seen.splice(0).join(' '),
  tabs: async () => (await chrome.tabs.query({})).map((t) => t.url + (t.active ? '*' : '')),
  agent: async () => navigator.userAgent,
  windows: async () => (await chrome.windows.getAll()).length,
  open: async (url) => { try { return 'ok ' + (await chrome.tabs.create({ url })).index; } catch (e) { return 'refused'; } },
  badge: async (text) => { await chrome.action.setBadgeText({ text }); return 'ok'; },
  title: async (id) => (await chrome.scripting.executeScript({ target: { tabId: id }, func: () => document.title }))[0].result,
  close: async (part) => {
    const [tab] = (await chrome.tabs.query({})).filter((t) => t.url.includes(part));
    await chrome.tabs.remove(tab.id);
    return 'ok';
  },
  internal: async () => {
    const all = await chrome.tabs.query({});
    const tab = all.find((t) => !t.url);
    if (!tab) return 'no tab';
    try { return 'ran ' + JSON.stringify(await jobs.title(tab.id)); } catch (e) { return 'refused'; }
  },
};
chrome.runtime.onMessage.addListener((m, _, reply) => {
  jobs[m.job](m.with).then((r) => reply(JSON.stringify(r)), (e) => reply('error ' + e.message));
  return true;
});
";

/// 網頁用 `<html data-ask>` 交代工作，結果寫在 `data-answer`。
const CONTENT: &str = r"
document.documentElement.dataset.extension = chrome.runtime.getManifest().version;
new MutationObserver(async () => {
  const { ask } = document.documentElement.dataset;
  if (!ask) return;
  delete document.documentElement.dataset.ask;
  document.documentElement.dataset.answer = await chrome.runtime.sendMessage(JSON.parse(ask));
}).observe(document.documentElement, { attributes: true, attributeFilter: ['data-ask'] });
";

const RULES: &str = r#"[{ "id": 1, "priority": 1, "action": { "type": "block" },
  "condition": { "urlFilter": "/settings/lumen-ad-plain-", "resourceTypes": ["script"] } }]"#;

/// 每一項都要成功，標題才會對
const OPTIONS: &str = r"(async () => {
  const { log } = await chrome.storage.local.get('log');
  // Chrome 對不認得的權限回答沒有，不是丟出錯誤；知道的照常回答
  const asked = [{ permissions: ['privacy'] }, { permissions: ['storage'] }].map((p) => chrome.permissions.contains(p));
  localStorage.visits = Number(localStorage.visits || 0) + 1;
  for (let i = 0; i < 3; i++) { Array.from({ length: 2e6 }, () => ({})); await new Promise((r) => setTimeout(r, 1)); }
  const old = await new Promise((done) => chrome.permissions.contains({ permissions: ['privacy'] }, done));
  document.title = ['options', log.trim().split(' ')[0], ...await Promise.all(asked), old, / Chrome\//.test(navigator.userAgent), localStorage.visits, document.documentElement.dataset.extension2].join(' ').trim();
})().catch((e) => { document.title = 'failed ' + e.message; });";

/// 16×16 的藍色方塊
const ICON: &[u8] = &[137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 16, 0, 0, 0, 16, 8, 2, 0, 0, 0, 144, 145, 104, 54, 0, 0, 0, 22, 73, 68, 65, 84, 120, 218, 99, 112, 104, 248, 79, 18, 98, 24, 213, 48, 170, 97, 248, 106, 0, 0, 228, 21, 191, 16, 252, 57, 139, 140, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130];

/// 做好一個版本，放上商店。
fn publish(version: &str, permissions: &[&str]) {
    let hosts = json!(["http://127.0.0.1/*"]);
    package(&SIGNER, version, permissions, hosts, CONTENT);
}

fn package(signer: &Signer, version: &str, permissions: &[&str], hosts: Value, content: &str) {
    let dir = home().join(format!("{}-{version}", signer.id()));
    std::fs::create_dir_all(&dir).unwrap();
    let permissions = [&["storage", "tabs", "scripting", "declarativeNetRequest"], permissions].concat();
    let manifest = json!({
        "manifest_version": 3,
        "name": "測試\u{202e}小幫手",
        "version": version,
        "description": "給 Lumen 測試用的",
        "permissions": permissions,
        "host_permissions": hosts,
        "optional_host_permissions": ["*://*.google.com/*"],
        "background": { "service_worker": "background.js" },
        "content_scripts": [{ "matches": hosts, "js": ["content.js"], "run_at": "document_start" }],
        "icons": { "16": "icon.png" },
        "action": { "default_popup": "popup.html", "default_title": "小幫手按鈕" },
        "options_ui": { "page": "options.html", "open_in_tab": true },
        "commands": {
            "mine": { "suggested_key": { "default": "Ctrl+Shift+Y" }, "description": "a" },
            "taken": { "suggested_key": { "default": "Ctrl+T" }, "description": "b" },
        },
        "declarative_net_request": { "rule_resources": [{ "id": "r", "enabled": true, "path": "rules.json" }] },
    });
    for (name, content) in [
        ("manifest.json", manifest.to_string().as_str()),
        ("background.js", BACKGROUND),
        ("content.js", content),
        ("rules.json", RULES),
        ("popup.html", "<!DOCTYPE html><meta charset=utf-8><title>popup</title><p style='width:200px'>彈出視窗"),
        ("options.html", "<!DOCTYPE html><meta charset=utf-8><title>options</title><a id=out>x</a><script src=options.js></script>"),
        ("options.js", OPTIONS),
    ] {
        std::fs::write(dir.join(name), content).unwrap();
    }
    std::fs::write(dir.join("icon.png"), ICON).unwrap();
    let zip = dir.with_extension("zip");
    assert!(Command::new("/usr/bin/ditto").args(["-c", "-k"]).arg(&dir).arg(&zip).status().unwrap().success());
    let mut shelf = SHELF.lock().unwrap();
    shelf.retain(|(id, ..)| *id != signer.id());
    shelf.push((signer.id(), version.into(), signer.sign(&std::fs::read(zip).unwrap())));
}

fn answer(t: &Test, title: &str, yes: bool) {
    t.wait(&format!("確認「{title}」"), || t.on(|_| dialogs::open_title()).is_some_and(|open| open.contains(title)));
    t.on(move |b| {
        let window = b.ns_window();
        let button = if yes { NSAlertFirstButtonReturn } else { NSAlertSecondButtonReturn };
        window.endSheet_returnCode(&window.attachedSheet().unwrap(), button);
    });
}

fn visit(t: &Test, path: &str) {
    let url = t.server.url(path);
    let target = url.clone();
    t.on(move |b| b.new_tab(&target, true));
    t.wait(&format!("{path} 載入"), || {
        t.on(|b| (b.tabs[b.active].url.clone(), b.tabs[b.active].loading)) == (url.clone(), false)
            && t.js(false, "document.readyState === 'complete'") == "true"
    });
}

/// 目前的網頁上，擴充功能的版本；沒有作用時是空的。
fn on_page(t: &Test) -> String {
    t.js(false, "document.documentElement.dataset.extension || ''").trim_matches('"').to_string()
}

/// 按下 ⌘ 和一個鍵。
fn press(b: &mut crate::Browser, key: &str, code: u16, shift: bool) {
    use objc2_app_kit::{NSApplication, NSEvent, NSEventModifierFlags, NSEventType};
    use objc2_foundation::{NSPoint, NSString};
    let flags = NSEventModifierFlags::Command | if shift { NSEventModifierFlags::Shift } else { NSEventModifierFlags::empty() };
    let key = NSString::from_str(key);
    let event = NSEvent::keyEventWithType_location_modifierFlags_timestamp_windowNumber_context_characters_charactersIgnoringModifiers_isARepeat_keyCode(
        NSEventType::KeyDown, NSPoint::ZERO, flags, 0.0, b.ns_window().windowNumber(), None, &key, &key, false, code,
    );
    NSApplication::sharedApplication(objc2::MainThreadMarker::new().unwrap()).postEvent_atStart(&event.unwrap(), false);
}

/// 請擴充功能的背景程式做一件事，經過目前的網頁。
fn ask(t: &Test, job: &str, with: Value) -> Value {
    ask_as(t, "", job, with)
}

/// `who` 是空的，或 "2"（第二個擴充功能）。
fn ask_as(t: &Test, who: &str, job: &str, with: Value) -> Value {
    let message = json!({ "job": job, "with": with }).to_string();
    // 工作可能會切到別的分頁，所以一直看發問的這一頁
    let asker = t.on(|b| b.tabs[b.active].id);
    let run = |script: &str| {
        t.js_in(script, move |a| {
            let mut tabs = a.windows.iter().flat_map(|w| &w.tabs);
            tabs.find(|t| t.id == asker).and_then(|t| t.view.as_ref()).expect("發問的分頁不見了")
        })
    };
    run(&format!("delete document.documentElement.dataset.answer{who}; document.documentElement.dataset.ask{who} = {}; 1", json!(message)));
    let read = || run(&format!("document.documentElement.dataset.answer{who} || ''"));
    t.wait(&format!("擴充功能回答 {job}"), || read().len() > 2);
    let text: String = serde_json::from_str(&read()).unwrap();
    serde_json::from_str(&text).unwrap_or(Value::String(text))
}

/// 背景程式記下的啟動原因，同樣的連續幾次只算一次：停用再啟用時 WebKit 也算「剛安裝」，
/// 和 Chrome 不一樣。它是非同步的，所以要等。
fn wait_log(t: &Test, expected: &str) {
    let log = || {
        let log = ask(t, "log", Value::Null);
        let mut words: Vec<_> = log.as_str().unwrap_or_default().split(' ').filter(|w| !w.is_empty()).collect();
        words.dedup();
        words.join(" ")
    };
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < 8 && log() != expected {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    assert_eq!(log(), expected);
}

fn title_is(t: &Test, expected: &str) {
    let title = || t.on(|b| b.tabs[b.active].title.clone());
    let start = std::time::Instant::now();
    while start.elapsed().as_secs() < 8 && title() != expected {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(title(), expected);
}

/// 管理頁上的東西
fn card(t: &Test, script: &str) -> String {
    // 測試視窗被別的視窗遮住時，頁面以為沒有人在看，就不更新
    t.js(false, &format!("(() => {{ Object.defineProperty(document, 'hidden', {{ value: false, configurable: true }}); const c = document.querySelector('.card'); return c ? ({script}) : 'none'; }})()"))
}

pub fn run(t: &Test) {
    if !t.on(|_| available()) {
        println!("[selftest] 略過：這個系統沒有 WKWebExtension");
        return;
    }
    let id = SIGNER.id();
    *TEST_STORE.lock().unwrap() = Some((t.server.url("/extensions/crx"), SIGNER.store_key()));
    publish("1.0", &[]);
    let folder = home().join("Library/Application Support/Lumen/extensions").join(&id);
    let install = |t: &Test| {
        let id = SIGNER.id();
        t.on(move |b| b.install_extension(&id));
    };

    // WebKit 把控制器剛建立幾秒內載入的，都當成原本就裝好的，不發「剛安裝」的事件
    std::thread::sleep(std::time::Duration::from_secs(6));

    t.step("安裝前先問，取消就什麼都不留");
    install(t);
    answer(t, "要把「測試小幫手」加到 Lumen 嗎？", false);
    t.wait("檔案刪掉", || std::fs::read_dir(&folder).map_or(0, |d| d.count()) == 0);
    visit(t, "/page?none");
    assert_eq!(on_page(t), "");

    t.step("簽章不對的不裝");
    let good = SHELF.lock().unwrap().clone();
    SHELF.lock().unwrap()[0].2.push(0);
    install(t);
    t.wait_toast("簽章不正確");
    *SHELF.lock().unwrap() = good;

    t.step("安裝後馬上在網頁上有作用");
    install(t);
    answer(t, "加到 Lumen 嗎", true);
    t.wait_toast("已加入「測試小幫手」");
    visit(t, "/page?a");
    t.wait("內容程式執行", || on_page(t) == "1.0");
    wait_log(t, "install");

    // 套件是給 Chrome 的；網頁看到的還是 Safari
    assert!(ask(t, "agent", Value::Null).to_string().contains(" Chrome/"));
    assert!(!t.js(false, "navigator.userAgent").contains("Chrome/"));

    t.wait("背景程式算進合計的重量", || !t.on(|_| crate::extensions::processes()).is_empty());

    t.step("看得到分頁，和實際的一樣");
    ask(t, "seen", Value::Null);
    visit(t, "/page?b");
    let expected = t.on(|b| {
        let active = b.active;
        // 內部頁面的網址不給看
        let url = |t: &crate::Tab| if t.url.starts_with(ui::ORIGIN) { String::new() } else { t.url.clone() };
        b.tabs.iter().enumerate().map(|(i, t)| url(t) + if i == active { "*" } else { "" }).collect::<Vec<_>>()
    });
    assert_eq!(ask(t, "tabs", Value::Null), json!(expected));
    let seen = ask(t, "seen", Value::Null).to_string();
    assert!(["created", "activated", "complete"].iter().all(|e| seen.contains(e)), "{seen}");
    assert_eq!(ask(t, "open", json!(t.server.url("/page?opened"))), format!("ok {}", expected.len()));
    t.wait("擴充功能開的分頁", || t.on(|b| b.tabs[b.active].url.ends_with("opened")));
    t.wait("內容程式執行", || on_page(t) == "1.0");
    ask(t, "close", json!("page?b"));
    assert!(t.on(|b| b.tabs.iter().all(|t| !t.url.ends_with("page?b"))));

    t.step("碰不到內部頁面");
    let count = t.on(|b| b.tabs.len());
    for url in ["lumen://app/settings", "file:///etc/hosts", "javascript:1"] {
        assert_eq!(ask(t, "open", json!(url)), "refused", "{url}");
    }
    assert_eq!(t.on(|b| b.tabs.len()), count);
    assert_eq!(ask(t, "internal", Value::Null), "refused");

    t.step("擴充功能的阻擋規則，不會被廣告阻擋的開關弄掉");
    for round in ["on", "off"] {
        visit(t, &format!("/settings/ads?ext-{round}"));
        let asked = |ad: &str| !t.server.requests(&format!("/settings/lumen-ad-{ad}-.js?ext-{round}")).is_empty();
        assert!(asked("excepted") && !asked("plain"), "{round}");
        t.on(|b| b.reapply_shields_all());
    }

    t.step("工具列按鈕：標記、彈出視窗");
    visit(t, "/page?c");
    ask(t, "badge", json!("7"));
    let button = "(() => { const e = document.querySelector('.ext'); return e && e.querySelector('img') ? e.title + e.textContent : ''; })()";
    t.wait("按鈕", || t.js(true, button).contains("小幫手按鈕7"));
    let popups = || t.on(|b| b.ns_window().childWindows().map_or(0, |w| w.count()));
    assert_eq!(popups(), 0);
    t.js(true, "document.querySelector('.ext').click()");
    t.wait("彈出視窗", || popups() == 1);
    let asked = "chrome.permissions.contains({ permissions: ['privacy'] }).then((r) => { document.title = String(r); }), 1";
    t.js_popup(asked);
    t.wait("彈出視窗裡問不認得的權限", || t.js_popup("document.title") == "\"false\"");
    // 不能直接關視窗，那樣網頁還活著
    t.js_popup("window.close()");
    t.wait("彈出視窗關掉", || popups() == 0);

    t.step("選項頁：可以用擴充功能的 API，也可以離開");
    let run = format!("{}{id}", menu::id::EXT_OPTIONS);
    t.on(move |b| b.handle_menu(&run));
    title_is(t, "options install false true false true 1");
    let url = t.server.url("/page?left");
    t.on(move |b| b.navigate(&url, false));
    t.wait("離開選項頁", || t.on(|b| b.tabs[b.active].url.ends_with("left")) && on_page(t) == "1.0");

    let options = format!("{}{id}", menu::id::EXT_OPTIONS);
    let show_options = |visits: usize| {
        let options = options.clone();
        t.on(move |b| b.handle_menu(&options));
        let title = format!("options install false true false true {visits}");
        title_is(t, &title);
    };
    show_options(2);
    t.step("選項頁：記憶體節省釋放後切回來還打得開");
    let tab = t.on(|b| {
        let i = b.active;
        b.new_tab(ui::NEWTAB_URL, true);
        b.discard_tab(i);
        b.tabs[i].id
    });
    t.on(move |b| b.select(b.tab_index(tab).unwrap()));
    t.wait("選項頁回來", || t.on(|b| b.tabs[b.active].title.clone()).ends_with(" 3"));
    t.step("執行中多要的權限要先問，而且還是碰不到商店");
    let me = id.clone();
    let allowed = move |t: &Test, url: &'static str| {
        let me = me.clone();
        t.on(move |_| allows(&me, url))
    };
    let (mail, shop) = ("https://mail.google.com/", "https://chromewebstore.google.com/detail/x");
    for yes in [false, true] {
        t.on(|b| b.active_view().unwrap().evaluate_script("chrome.permissions.request({ origins: ['*://*.google.com/*'] })").unwrap());
        answer(t, "要更多權限", yes);
        std::thread::sleep(std::time::Duration::from_millis(500));
        assert_eq!(allowed(t, mail), yes);
        assert!(!allowed(t, shop));
    }

    t.step("選項頁：連到一般網站的連結");
    let link = |target: &str, url: &str| {
        let url = json!(t.server.url(url));
        // 這樣執行才算使用者的操作，不然會被當成網頁自己跳出來的視窗擋掉
        let click = format!("(() => {{ const a = document.getElementById('out'); a.href = {url}; a.target = '{target}'; a.click(); }})()");
        t.on(move |b| b.active_view().unwrap().evaluate_script(&click).unwrap());
    };
    let count = t.on(|b| b.tabs.len());
    let click = format!(
        "(() => {{ const a = document.getElementById('out'); a.href = {}; a.target = ''; a.dispatchEvent(new MouseEvent('click', {{ metaKey: true, bubbles: true, cancelable: true }})); }})()",
        json!(t.server.url("/page?command")),
    );
    t.on(move |b| b.active_view().unwrap().evaluate_script(&click).unwrap());
    t.wait("⌘ 加點連結，在背景開", || t.on(|b| b.tabs.iter().any(|t| t.url.ends_with("command"))));
    assert_eq!(t.on(|b| b.tabs[b.active].id), tab);
    t.on(|b| b.close_tab(b.tabs.iter().position(|t| t.url.ends_with("command")).unwrap()));
    link("_blank", "/page?beside");
    t.wait("新分頁", || t.on(|b| b.tabs[b.active].url.ends_with("beside")) && on_page(t) == "1.0");
    assert_eq!(t.on(|b| b.tabs.len()), count + 1);
    t.on(move |b| b.select(b.tab_index(tab).unwrap()));
    let open = format!("window.open({})", json!(t.server.url("/page?opener")));
    t.on(move |b| b.active_view().unwrap().evaluate_script(&open).unwrap());
    t.wait("window.open", || t.on(|b| b.tabs[b.active].url.ends_with("opener")));
    t.on(move |b| b.select(b.tab_index(tab).unwrap()));
    link("", "/page?through");
    t.wait("同一個分頁", || t.on(|b| b.tabs[b.active].url.ends_with("through")) && on_page(t) == "1.0");
    assert_eq!(t.on(|b| b.tabs[b.active].id), tab);
    let options = format!("chrome-extension://{id}/options.html");
    t.on(move |b| b.navigate(&options, false));
    title_is(t, "options install false true false true 4");
    let leave = format!("location.href = {}", json!(t.server.url("/page?assigned")));
    t.on(move |b| b.active_view().unwrap().evaluate_script(&leave).unwrap());
    t.wait("用 location 換頁", || t.on(|b| b.tabs[b.active].url.ends_with("assigned")) && on_page(t) == "1.0");
    assert_eq!(ask(t, "window", json!(["a", "b", "c"].map(|p| t.server.url(&format!("/page?{p}"))))), "a b c");

    t.step("快速鍵：Lumen 自己有的不能搶");
    ask(t, "seen", Value::Null);
    t.on(|b| press(b, "y", 16, true));
    t.wait("快速鍵", || ask(t, "seen", Value::Null).to_string().contains("command:mine"));
    let count = t.on(|b| b.tabs.len());
    t.on(|b| press(b, "t", 17, false));
    t.wait("Lumen 的 ⌘T", || t.on(|b| b.tabs.len()) == count + 1);
    visit(t, "/page?keys");
    assert!(!ask(t, "seen", Value::Null).to_string().contains("command:taken"));

    t.step("別的擴充功能就算能用所有網站，也碰不到它的頁面");
    let other = Signer::new();
    let theirs = CONTENT.replace("dataset.ask", "dataset.ask2").replace("{ ask }", "{ ask2: ask }").replace("data-ask", "data-ask2");
    let theirs = theirs.replace("dataset.answer", "dataset.answer2").replace("dataset.extension", "dataset.extension2");
    let (other_id, key) = (other.id(), other.store_key());
    package(&other, "2.0", &[], json!(["<all_urls>"]), &theirs);
    let store = TEST_STORE.lock().unwrap().replace((t.server.url("/extensions/crx"), key));
    let wanted = other_id.clone();
    t.on(move |b| b.install_extension(&wanted));
    answer(t, "加到 Lumen 嗎", true);
    t.wait_toast("已加入");
    show_options(5); // 標題最後會多出它留下的記號，如果它的程式跑得進來
    visit(t, "/page?spy");
    t.wait("第二個擴充功能", || t.js(false, "document.documentElement.dataset.extension2 || ''") == "\"2.0\"");
    let peek = ask_as(t, "2", "peek", Value::Null).to_string();
    assert!(peek.contains("refused") && !peek.contains("read"), "{peek}");
    assert!(!ask_as(t, "2", "tabs", Value::Null).to_string().contains(&id));
    let me = id.clone();
    t.app(move |a| [false, true].iter().for_each(|on| a.enable_extension(&me, *on)));
    std::thread::sleep(std::time::Duration::from_secs(1));
    visit(t, "/page?both");
    t.wait("兩個都在", || on_page(t) == "1.0" && t.js(false, "document.documentElement.dataset.extension2 || ''") == "\"2.0\"");
    assert_eq!(ask_as(t, "2", "timer", Value::Null), "timer");
    assert_eq!(ask(t, "timer", Value::Null), "timer");
    t.app(move |a| a.remove_extension(&other_id));
    std::thread::sleep(std::time::Duration::from_secs(1));
    visit(t, "/page?alone");
    ask(t, "seen", Value::Null); // 移除別的，自己的背景程式還在
    *TEST_STORE.lock().unwrap() = store;

    t.step("頁面開著時更新：舊版繼續執行，下次開始時才換");
    show_options(6);
    publish("1.0.1", &[]);
    t.app(|a| a.check_extension_updates_now());
    t.wait("更新", || t.on(|b| b.extension_list()["items"][0]["later"] == true));
    assert!(t.on(|b| b.tabs.iter().any(|t| t.title.starts_with("options"))));
    visit(t, "/page?later");
    assert_eq!(on_page(t), "1.0");
    assert_eq!(ask(t, "timer", Value::Null), "timer");
    t.on(|b| {
        let i = b.tabs.iter().position(|t| t.title.starts_with("options")).unwrap();
        b.close_tab(i);
    });

    t.step("開了馬上又關，不會偷偷執行");
    let toggle = |all: &'static [bool]| {
        let me = id.clone();
        t.app(move |a| all.iter().for_each(|on| a.enable_extension(&me, *on)));
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    toggle(&[false, true, false]);
    visit(t, "/page?quick");
    assert_eq!(on_page(t), "");
    toggle(&[true]);

    t.step("頁面開著時停用再啟用，背景程式還會回應");
    for visits in 7..10 {
        show_options(visits);
        toggle(&[false, true]);
        visit(t, "/page?left");
        t.wait("又可以用", || on_page(t) == "1.0.1");
        assert_eq!(ask(t, "timer", Value::Null), "timer");
    }

    t.step("私密視窗裡沒有作用，擴充功能也看不到");
    t.on(|b| b.handle_menu(menu::id::NEW_PRIVATE_WINDOW));
    t.wait("私密視窗", || t.on(|b| b.is_private()));
    visit(t, "/page?secret");
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(on_page(t), "");
    install(t);
    t.wait_toast("私密視窗裡不能安裝");
    t.app(|a| {
        let private = a.windows.iter().find(|w| w.is_private()).unwrap().window.id();
        a.close_window(private);
    });
    let urls = ask(t, "tabs", Value::Null).to_string();
    assert!(!urls.contains("secret"), "{urls}");

    t.step("另一個視窗的分頁也看得到，搬過去還是同一個");
    t.on(|b| b.handle_menu(menu::id::MOVE_TAB));
    t.wait("兩個視窗", || t.app(|a| a.windows.len()) == 2);
    assert_eq!(ask(t, "windows", Value::Null), 2);
    assert!(ask(t, "tabs", Value::Null).to_string().contains("left*"));

    t.step("管理頁：停用、啟用");
    t.on(|b| b.handle_menu(menu::id::EXTENSIONS));
    t.wait("管理頁", || card(t, "c.querySelector('.name').textContent").contains("測試小幫手1.0.1"));
    let access = card(t, "c.querySelector('.access').textContent");
    assert!(access.contains("127.0.0.1") && access.contains("google.com（含所有子網域）"), "{access}");
    card(t, "c.querySelector('.power').click()");
    t.wait("停用", || card(t, "c.classList.contains('off')") == "true");
    visit(t, "/page?disabled");
    assert_eq!(on_page(t), "");
    t.on(|b| b.show_page(ui::EXTENSIONS_URL));
    card(t, "c.querySelector('.power').click()");
    t.wait("啟用", || card(t, "c.classList.contains('off')") == "false");
    visit(t, "/page?enabled");
    t.wait("內容程式執行", || on_page(t) == "1.0.1");

    t.step("更新：權限沒變多就直接換；變多了要先同意");
    let check = |t: &Test| {
        t.on(|b| b.show_page(ui::EXTENSIONS_URL));
        t.js(false, "document.getElementById('check').click()");
    };
    publish("1.1", &["alarms"]);
    check(t);
    t.wait("自動更新", || card(t, "c.querySelector('.version').textContent") == "\"1.1\"");
    visit(t, "/page?updated");
    t.wait("新版執行", || on_page(t) == "1.1");
    wait_log(t, "install update install update"); // 之前存的都還在：1.0.1、1.1 各更新一次
    publish("1.2", &["cookies"]);
    check(t);
    t.wait("等使用者同意", || card(t, "!!c.querySelector('.update')") == "true");
    assert_eq!(card(t, "c.querySelector('.version').textContent"), "\"1.1\"");
    card(t, "c.querySelector('.update').click()");
    answer(t, "新版需要更多權限", true);
    t.wait_toast("已更新");
    t.wait("更新好了", || card(t, "c.querySelector('.version').textContent + !!c.querySelector('.update')") == "\"1.2false\"");
    assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1, "舊版的檔案沒刪掉");

    t.step("移除：檔案和資料都刪掉，再裝一次是全新的");
    card(t, "c.querySelector('.remove').click()");
    t.wait("要再按一次", || card(t, "c.querySelector('.remove').textContent").contains("確定"));
    card(t, "c.querySelector('.remove').click()");
    t.wait("移除", || !folder.exists() && t.js(false, "document.getElementById('empty').hidden") == "false");
    let kept = t.on(|_| storage()).expect("WebKit 沒說資料放在哪裡").join(&id);
    assert!(!kept.exists(), "WebKit 還留著 {}", kept.display());
    visit(t, "/page?removed");
    assert_eq!(on_page(t), "");
    install(t);
    answer(t, "加到 Lumen 嗎", true);
    t.wait_toast("已加入");
    visit(t, "/page?anew");
    t.wait("內容程式執行", || on_page(t) == "1.2");
    wait_log(t, "install");
    show_options(1); // 頁面自己存的也從頭開始
    let saved = || std::fs::read_to_string(home().join("Library/Application Support/Lumen/extensions.json")).unwrap();
    let left = || serde_json::from_str::<Value>(&saved()).unwrap()["leftovers"].to_string();
    assert!(!left().contains(&SIGNER.id()), "下次開啟會清掉剛裝的");
    let id = SIGNER.id();
    t.app(move |a| a.remove_extension(&id));
    t.wait("移除", || !folder.exists() && !kept.exists());
    assert!(left().contains(&SIGNER.id()));

    t.step("移除到一半就結束的，下次開啟時清完");
    let (left, file) = (folder.parent().unwrap().join("a".repeat(32)), home().join("Library/Application Support/Lumen/extensions.json"));
    std::fs::create_dir_all(&left).unwrap();
    std::fs::write(&file, json!({ "leftovers": ["a".repeat(32)] }).to_string()).unwrap();
    t.on(|_| drop(State::start(objc2::MainThreadMarker::new().unwrap())));
    assert!(!left.exists() && !std::fs::read_to_string(&file).unwrap().contains("aaaa"));
}

// ---------- 真的商店 ----------

/// 等很多東西下載和啟動，比平常久。回傳最後的樣子，由看結果的人判斷。
fn settle(what: &str, seconds: u64, now: impl Fn() -> String, good: impl Fn(&str) -> bool) -> String {
    let start = std::time::Instant::now();
    loop {
        let last = now();
        if good(&last) || start.elapsed().as_secs() >= seconds {
            println!("[real]   {what}（{:.1} 秒）：{last}", start.elapsed().as_secs_f32());
            return last;
        }
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
}

/// 在沒有限制的網頁上連一個追蹤網站，看有沒有被擋。用另一個分頁，看完就關掉。
fn tracker(t: &Test) -> String {
    let url = t.server.url("/page?tracker");
    t.on(move |b| b.new_tab(&url, true));
    settle("測試頁", 10, || t.js(false, "document.readyState + document.title"), |s| s.contains("completepage"));
    // 這幾個整個網域都在過濾清單裡，不會換成無害的替代檔
    t.js(false, "window.ads = {}; for (const u of ['https://static.criteo.net/js/ld/ld.js', 'https://cdn.taboola.com/libtrc/unip/1/tfa.js', 'https://bat.bing.com/bat.js', 'https://static.hotjar.com/c/hotjar-1.js?sv=6']) { const s = document.createElement('script'); const k = u.split('/')[2]; s.onload = () => ads[k] = 'loaded'; s.onerror = () => ads[k] = 'blocked'; s.src = u; document.body.append(s); } 0");
    let result = settle("追蹤碼", 8, || t.js(false, "JSON.stringify(ads)"), |s| s.matches("ed").count() >= 4);
    t.on(|b| b.close_tab(b.active));
    result
}

/// 從真的商店裝真的擴充功能，印出結果。`LUMEN_REAL` 是要裝的編號，用逗號分開。
pub fn real(t: &Test) {
    std::thread::sleep(std::time::Duration::from_secs(5));
    *TEST_STORE.lock().unwrap() = Some(real_store());
    let ids = std::env::var("LUMEN_REAL").expect("要用 LUMEN_REAL 指定擴充功能");
    for id in ids.split(',') {
        println!("[real] {id}");
        let before = tracker(t);
        let store = format!("https://chromewebstore.google.com/detail/x/{id}");
        t.on(move |b| b.navigate(&store, false));
        settle("商店頁", 20, || t.js(true, "document.getElementById('ext-install').textContent"), |s| s.contains("加到"));
        t.js(true, "document.getElementById('ext-install').click()");
        settle("對話框", 60, || t.on(|_| dialogs::open_title()).unwrap_or_default(), |s| !s.is_empty());
        println!("[real]   權限：{}", t.on(|b| {
            let sheet = b.ns_window().attachedSheet().map(|s| s.contentView().unwrap());
            fn words(v: &objc2_app_kit::NSView, out: &mut Vec<String>) {
                if let Some(f) = v.downcast_ref::<objc2_app_kit::NSTextField>() { out.push(f.stringValue().to_string()); }
                v.subviews().iter().for_each(|v| words(&v, out));
            }
            let mut out = Vec::new();
            if let Some(v) = sheet { words(&v, &mut out); }
            out.join(" / ").replace('\n', " ")
        }));
        answer(t, "加到 Lumen 嗎", true);
        settle("安裝", 30, || t.js(true, "document.getElementById('toast').textContent"), |s| s.contains("已加入") || s.contains("沒辦法"));
        std::thread::sleep(std::time::Duration::from_secs(4));
        let site = "https://en.wikipedia.org/wiki/Web_browser";
        t.on(move |b| b.new_tab(site, true));
        settle("網頁", 20, || t.js(false, "document.readyState + ' ' + document.title"), |s| s.contains("complete"));
        std::thread::sleep(std::time::Duration::from_secs(3));
        println!("[real]   背景色：{}", t.js(false, "getComputedStyle(document.documentElement).backgroundColor + ' ' + getComputedStyle(document.body).backgroundColor"));
        // 規則多的要編譯一陣子才會開始擋
        let start = std::time::Instant::now();
        let mut after = tracker(t);
        while id.starts_with("ddkj") && after.contains("loaded") && start.elapsed().as_secs() < 60 {
            std::thread::sleep(std::time::Duration::from_secs(3));
            after = tracker(t);
        }
        println!("[real]   追蹤碼：裝之前 {before}，網頁載入後 {} 秒 {after}", start.elapsed().as_secs());
        t.js(true, "(document.querySelector('.ext') || document.body).click()");
        let popup = || t.js_popup("document.title + ' | ' + document.body.innerText.replace(/\\s+/g, ' ').slice(0, 300)");
        settle("彈出視窗", 12, popup, |s| s.len() > 25);
        if let Ok(dir) = std::env::var("LUMEN_SHOTS") {
            std::thread::sleep(std::time::Duration::from_secs(1));
            let number = t.on(|b| b.ns_window().windowNumber());
            let _ = Command::new("screencapture").args(["-x", "-o", "-l", &number.to_string(), &format!("{dir}/{id}.png")]).status();
        }
        println!("[real]   分頁：{:?}", t.on(|b| b.tabs.iter().map(|t| t.url.chars().take(90).collect::<String>()).collect::<Vec<_>>()));
        println!("[real]   {}", t.on(|b| b.extension_list()["items"].as_array().unwrap().iter().map(|i| format!("{} {} 問題：{}", i["name"], i["version"], i["problems"])).collect::<Vec<_>>().join("\n")));
        let gone = id.to_string();
        t.app(move |a| a.remove_extension(&gone));
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}
