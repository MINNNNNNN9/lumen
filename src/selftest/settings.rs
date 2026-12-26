//! 設定頁的端對端測試：操作真的設定頁，再看瀏覽器和網頁的反應。
//!
//! 清除 cookie 與網站資料的部分只在 CI 執行：WebKit 的資料庫不跟著測試用的家目錄走，
//! 在自己的電腦上跑會清到真的資料。

use super::{FAST_SIZE, Test, content, home};
use crate::panels::fake;
use crate::store::{Appearance, DownloadState, Settings};
use crate::{menu, resolve_input, shields, ui};
use serde_json::Value;

/// 廣告頁上的腳本：名稱是比對用的規則
const ADS: [&str; 6] = ["first", "last", "track", "china", "excepted", "plain"];

/// `/settings/` 底下的內容。
pub fn serve(path: &str) -> Option<(&'static str, String)> {
    let path = path.split_once('?').map_or((path, ""), |(p, q)| (p, q));
    let html = |body: String| Some(("text/html", body));
    match path {
        ("/settings/page", _) => html("<!DOCTYPE html><title>page</title>頁面".into()),
        ("/settings/ads", query) => {
            let scripts: String =
                ADS.iter().map(|a| format!("<script src='/settings/lumen-ad-{a}-.js?{query}'></script>")).collect();
            html(format!("<!DOCTYPE html><title>loading</title><body onload=\"document.title='page'\">{scripts}"))
        }
        (p, _) if p.starts_with("/settings/lumen-ad-") => Some(("text/javascript", "1".into())),
        // 60 條用不到的規則夾在中間，讓清單超過測試用的上限（40 條），一定會拆成好幾份
        ("/settings/lists/easylist.txt", _) => {
            let filler: String = (0..60).map(|i| format!("/lumen-filler-{i}-\n")).collect();
            let rules = format!("/lumen-ad-first-\n{filler}/lumen-ad-last-\n/lumen-ad-excepted-\n");
            Some(("text/plain", format!("[Adblock Plus 2.0]\n{rules}")))
        }
        ("/settings/lists/easyprivacy.txt", _) => Some(("text/plain", "! x\n/lumen-ad-track-\n".into())),
        // 例外規則在另一份清單，也要能放行 EasyList 擋的
        ("/settings/lists/easylistchina.txt", _) => {
            Some(("text/plain", "! x\n/lumen-ad-china-\n@@/lumen-ad-excepted-\n".into()))
        }
        // 像是被導到登入頁
        (p, _) if p.starts_with("/settings/broken/") => html("<!DOCTYPE html>請先登入".into()),
        _ => None,
    }
}

fn setting<R: Send + 'static>(t: &Test, get: fn(&Settings) -> R) -> R {
    t.on(move |b| get(&b.settings.borrow()))
}

/// 在設定頁執行 JavaScript，不管它是不是作用中的分頁。
fn page(t: &Test, script: &str) -> String {
    t.js_in(script, |a| {
        let mut tabs = a.windows.iter().flat_map(|w| &w.tabs);
        tabs.find(|t| t.url.starts_with(ui::SETTINGS_URL)).and_then(|t| t.view.as_ref()).expect("設定頁沒開著")
    })
}

fn is(t: &Test, what: &str, script: &str) {
    t.wait(what, || page(t, script) == "true");
}

/// 按下設定頁上的按鈕、開關或選項。
fn press(t: &Test, id: &str) {
    let script = format!(
        "(() => {{ const e = document.getElementById({id:?}); if (!e || e.disabled) return false; e.click(); return true; }})()"
    );
    is(t, &format!("設定頁的 #{id}"), &script);
}

/// 在設定頁的欄位填入文字或選一個選項。
fn fill(t: &Test, id: &str, value: &str) {
    let script = format!(
        "(() => {{ const e = document.getElementById({id:?}); if (!e) return false;
          e.value = {value:?}; e.dispatchEvent(new Event('change')); return true; }})()"
    );
    is(t, &format!("設定頁的 #{id}"), &script);
}

/// 在新分頁開網頁，等它（連同腳本）載入完。
fn visit(t: &Test, url: &str) {
    let target = url.to_string();
    t.on(move |b| b.new_tab(&target, true));
    wait_page(t, url);
}

fn wait_page(t: &Test, url: &str) {
    t.wait(&format!("{url} 載入"), || {
        t.on(|b| (b.tabs[b.active].url.clone(), b.tabs[b.active].title.clone())) == (url.into(), "page".into())
            && t.js(false, "document.readyState === 'complete'") == "true"
    });
}

/// 開廣告頁，回傳真的向伺服器要了哪些腳本。每次用不同的 `n`，才不會被快取影響。
fn ads(t: &Test, n: &str) -> Vec<&'static str> {
    visit(t, &t.server.url(&format!("/settings/ads?{n}")));
    let requested = |ad: &&str| !t.server.requests(&format!("/settings/lumen-ad-{ad}-.js?{n}")).is_empty();
    ADS.into_iter().filter(requested).collect()
}

fn filters(t: &Test) -> Value {
    t.on(|b| shields::status(&b.settings.borrow().filter_lists))
}

fn list(status: &Value, id: &str) -> Value {
    status["lists"].as_array().unwrap().iter().find(|l| l["id"] == id).unwrap().clone()
}

pub fn run(t: &Test) {
    general(t);
    search(t);
    download_place(t);
    ask_where(t);
    ad_blocking(t);
    clearing(t);
}

fn general(t: &Test) {
    t.step("設定頁：從選單打開，已經開著就切過去");
    t.on(|b| b.handle_menu(menu::id::SETTINGS));
    is(t, "設定載入", "document.getElementById('memory-minutes').children.length > 0");
    t.on(|b| b.handle_menu(menu::id::WEIGHT_SETTINGS));
    is(t, "切到效能", "!document.getElementById('performance').hidden && document.getElementById('general').hidden");
    assert_eq!(t.on(|b| b.tabs.iter().filter(|t| t.url.starts_with(ui::SETTINGS_URL)).count()), 1);

    t.step("外觀：網頁和外框一起變");
    let dark = "matchMedia('(prefers-color-scheme: dark)').matches";
    for (value, choice) in [("dark", Appearance::Dark), ("light", Appearance::Light)] {
        fill(t, "appearance", value);
        let expected = (choice == Appearance::Dark).to_string();
        t.wait(&format!("外觀變成 {value}"), || t.js(false, dark) == expected && t.js(true, dark) == expected);
        // 系統本來就是這個外觀時，上面馬上成立，設定可能還沒存
        t.wait("外觀存進設定", || setting(t, |s| s.appearance) == choice);
    }
    fill(t, "appearance", "system");
    t.wait("外觀跟隨系統", || setting(t, |s| s.appearance) == Appearance::System);

    t.step("書籤列：設定頁和選單互相同步");
    let before = setting(t, |s| s.show_bookmarks_bar);
    press(t, "bookmarks-bar");
    t.wait("書籤列切換", || setting(t, |s| s.show_bookmarks_bar) != before);
    t.on(|b| b.handle_menu(menu::id::TOGGLE_BAR));
    is(t, "設定頁跟著選單變", &format!("document.getElementById('bookmarks-bar').checked === {before}"));

    t.step("首頁：不接受 javascript:，按 ⇧⌘H 會開");
    fill(t, "home-url", "javascript:alert(1)");
    is(t, "錯誤訊息", "!!document.getElementById('home-url').closest('.row').querySelector('.error')");
    assert_eq!(setting(t, |s| s.home_url.clone()), "");
    let url = t.server.url("/settings/page?home");
    fill(t, "home-url", &url);
    t.wait("首頁存檔", || setting(t, |s| s.home_url.clone()) == url);
    t.on(|b| {
        b.new_tab(ui::NEWTAB_URL, true);
        b.handle_menu(menu::id::HOME);
    });
    wait_page(t, &url);

    t.step("一般網頁改不了設定");
    t.js(
        false,
        "window.postMessage({ lumen: 'request', id: 1, body: JSON.stringify({ cmd: 'set', key: 'homeUrl', value: 'https://evil.example' }) }, '*');
         try { window.webkit.messageHandlers.lumenInternal.postMessage('{\"cmd\":\"set\",\"key\":\"homeUrl\",\"value\":\"https://evil.example\"}'); } catch (_) {} 1",
    );
    // 接著從設定頁改；那時網頁送的早就處理完了
    press(t, "memory-saver");
    t.wait("記憶體節省關掉", || !setting(t, |s| s.memory_saver));
    assert_eq!(setting(t, |s| s.home_url.clone()), url, "網頁改了設定");
    press(t, "memory-saver");
    fill(t, "home-url", "");
    t.wait("恢復", || setting(t, |s| s.memory_saver && s.home_url.is_empty()));
}

fn search(t: &Test) {
    t.step("搜尋引擎：預設、關鍵字、自訂");
    let typed = |text: &'static str| t.on(move |_| resolve_input(text));
    assert!(typed("貓").starts_with("https://www.google.com/search?q="));
    press(t, "engine-bing");
    t.wait("換成 Bing", || typed("貓").starts_with("https://www.bing.com/search?q="));
    t.wait("網址列的提示", || t.js(true, "document.getElementById('url').placeholder").contains("Bing"));
    assert!(typed("d cats").starts_with("https://duckduckgo.com/"));

    fill(t, "custom-search", "https://example.com/沒有代換的地方");
    is(t, "錯誤訊息", "!!document.getElementById('custom-search').closest('.row').querySelector('.error')");
    fill(t, "custom-search", &t.server.url("/settings/page?q=%s"));
    t.wait("自訂網址存檔", || setting(t, |s| !s.custom_search.is_empty()));
    press(t, "engine-custom");
    t.wait("換成自訂", || setting(t, |s| s.search_engine == "custom"));
    t.on(|b| b.navigate("hello world", true));
    wait_page(t, &t.server.url("/settings/page?q=hello+world"));

    // 清掉自訂的就回到預設
    fill(t, "custom-search", "");
    t.wait("回到預設", || typed("貓").starts_with("https://www.google.com/search"));
}

fn download_place(t: &Test) {
    t.step("下載位置：存到選的資料夾；資料夾不見時退回系統的下載資料夾");
    let picked = home().join("picked");
    std::fs::create_dir_all(&picked).unwrap();
    t.on(|_| fake::ON.with(|o| o.set(true)));
    press(t, "folder-choose");
    t.wait("選資料夾的面板", || t.on(|_| fake::waiting()) == 1);
    let answer = picked.clone();
    t.on(move |_| fake::answer(Some(answer)));
    t.wait("下載位置存檔", || setting(t, |s| s.download_dir.clone()).as_ref() == Some(&picked));
    t.download("/fast/place.bin");
    t.wait_state("place.bin", DownloadState::Done);
    assert!(std::fs::read(picked.join("place.bin")).unwrap() == content(FAST_SIZE), "內容不對");

    std::fs::remove_dir_all(&picked).unwrap();
    t.on(|b| b.open_settings("downloads"));
    page(t, "lumenSettings.refresh(); 1");
    is(t, "提示資料夾不見了", "!document.getElementById('folder-missing').hidden");
    t.download("/slow/moved.bin");
    t.wait_toast("找不到你選的資料夾");
    assert_eq!(t.record("moved.bin").unwrap().path, t.file("moved.bin"));
    assert!(!picked.exists(), "不該自己建立資料夾");
    t.click("moved.bin", "取消");
    t.wait_state("moved.bin", DownloadState::Canceled);
    press(t, "folder-reset");
    t.wait("恢復預設", || setting(t, |s| s.download_dir.is_none()));
}

fn ask_where(t: &Test) {
    t.step("每次詢問：一次問一個，照選的檔名存，取消就不下載");
    press(t, "ask-download");
    t.wait("開關打開", || setting(t, |s| s.ask_download_location));
    let start = |path: &str| {
        let url = t.server.url(path);
        t.on(move |b| b.new_tab(&url, true));
        t.wait("連到伺服器", || !t.server.requests(path).is_empty());
    };
    let waiting = |n: usize| t.wait(&format!("{n} 個面板"), || t.on(|_| fake::waiting()) == n);
    start("/fast/ask1.bin");
    waiting(1);
    start("/fast/ask2.bin");
    let renamed = t.file("renamed.bin");
    // 先放一個同名的檔案，等於使用者在面板按了「取代」。舊檔會進垃圾桶，所以只在 CI 測
    if std::env::var_os("CI").is_some() {
        std::fs::write(&renamed, "舊的").unwrap();
    }
    t.on(move |_| fake::answer(Some(renamed)));
    t.wait_state("renamed.bin", DownloadState::Done);
    t.assert_complete("renamed.bin", FAST_SIZE);
    waiting(1); // 輪到第二個
    t.on(|_| fake::answer(None));
    start("/fast/ask3.bin");
    waiting(1);
    t.on(|_| fake::answer(None));
    for name in ["ask1.bin", "ask2.bin", "ask3.bin"] {
        assert!(t.record(name).is_none() && !t.file(name).exists(), "{name} 不該下載");
    }

    t.step("真的面板：主迴圈照常運作，要結束或關視窗時會收掉");
    t.on(|_| fake::ON.with(|o| o.set(false)));
    let sheets = |i: usize| t.app(move |a| a.windows[i].ns_window().attachedSheet().is_some());
    start("/fast/panel1.bin");
    t.wait("儲存面板", || sheets(0));
    assert_eq!(t.js(true, "1 + 1"), "2");
    t.on(|_| crate::downloads::dismiss_asking());
    t.wait("面板收掉", || !sheets(0));

    t.on(|b| b.handle_menu(menu::id::NEW_WINDOW));
    t.wait("新視窗", || t.app(|a| a.windows.len()) == 2);
    let url = t.server.url("/fast/panel2.bin");
    t.app(move |a| a.windows[1].new_tab(&url, true));
    t.wait("新視窗上的儲存面板", || sheets(1));
    t.app(|a| a.close_window(a.windows[1].window.id()));
    assert_eq!(t.app(|a| a.windows.len()), 1);
    // 前一個收乾淨了才輪得到下一個
    t.on(|_| fake::ON.with(|o| o.set(true)));
    start("/fast/ask4.bin");
    waiting(1);
    t.on(|_| fake::answer(None));
    t.on(|_| fake::ON.with(|o| o.set(false)));
    assert!(t.record("panel1.bin").is_none() && t.record("panel2.bin").is_none());
    press(t, "ask-download");
    t.wait("開關關掉", || !setting(t, |s| s.ask_download_location));
}

fn ad_blocking(t: &Test) {
    let server = |base: Option<&str>| *shields::TEST_SERVER.lock().unwrap() = base.map(|b| t.server.url(b));
    let settled = |id: &'static str| {
        t.wait(&format!("{id} 更新完"), || {
            let status = filters(t);
            let l = list(&status, id);
            status["updating"] == false && l["on"] == true && (l["rules"] != 0 || l["error"] != "")
        });
    };

    t.step("廣告阻擋：清單拆成好幾份，每一份都有作用");
    server(Some("/settings/lists"));
    press(t, "filters-update");
    settled("easylist");
    assert_eq!(filters(t)["error"], "");
    assert_eq!(ads(t, "base"), ["china", "plain"]);

    t.step("加選清單：不重新下載原本的，新清單的例外規則對原本的也有效");
    press(t, "list-easylistchina");
    settled("easylistchina");
    assert_eq!(t.server.requests("/settings/lists/easylist.txt").len(), 1);
    assert_eq!(ads(t, "china"), ["excepted", "plain"]);

    t.step("清單下載失敗：說明原因，其他清單照常使用");
    press(t, "list-cjx-annoyance");
    settled("cjx-annoyance");
    assert_ne!(list(&filters(t), "cjx-annoyance")["error"], "");
    is(t, "設定頁顯示原因", "!!document.getElementById('list-cjx-annoyance').closest('.row').querySelector('.bad')");
    assert_eq!(ads(t, "cjx"), ["excepted", "plain"]);
    press(t, "list-cjx-annoyance");
    t.wait("取消勾選", || setting(t, |s| s.filter_lists.clone()) == ["easylistchina"]);

    t.step("更新到壞掉的清單：繼續用原本的規則");
    let rules = t.on(|_| shields::rule_count());
    server(Some("/settings/broken"));
    press(t, "filters-update");
    t.wait("更新失敗", || {
        let status = filters(t);
        status["updating"] == false && list(&status, "easylist")["error"] != ""
    });
    assert_eq!(t.on(|_| shields::rule_count()), rules);
    assert_eq!(ads(t, "broken"), ["excepted", "plain"]);
    server(None);

    t.step("總開關與個別網站");
    press(t, "shields-on");
    t.wait("總開關關掉", || !setting(t, |s| s.shields));
    assert_eq!(ads(t, "off"), ADS);
    press(t, "shields-on");
    t.wait("總開關打開", || setting(t, |s| s.shields));
    fill(t, "off-input", "http://127.0.0.1/");
    page(t, "document.getElementById('off-form').requestSubmit(); 1");
    t.wait("加入例外", || setting(t, |s| s.shields_off_sites.clone()) == ["127.0.0.1"]);
    assert_eq!(ads(t, "site-off"), ADS);
    is(
        t,
        "移除例外",
        "(() => { const b = document.querySelector('#off-sites button'); if (b) b.click(); return !!b; })()",
    );
    t.wait("例外移除", || setting(t, |s| s.shields_off_sites.is_empty()));
    assert_eq!(ads(t, "site-on"), ["excepted", "plain"]);
    t.on(|b| {
        let mut settings = b.settings.borrow_mut();
        settings.filter_lists.clear();
        settings.save();
    });
}

fn clearing(t: &Test) {
    t.step("清除瀏覽資料：歷程與下載紀錄，檔案留著");
    visit(t, &t.server.url("/settings/page?clear"));
    assert!(t.on(|b| !b.history.borrow().entries.is_empty()));
    assert!(!t.records().is_empty());
    t.on(|b| b.open_settings("privacy"));
    let clear = |what: &[&str]| {
        fill(t, "clear-range", "all");
        let script = format!(
            "for (const b of document.querySelectorAll('#clear-card input[type=checkbox]')) if (b.checked !== {what:?}.includes(b.value)) b.click();
             document.getElementById('clear-result').textContent = ''; 1"
        );
        page(t, &script);
        press(t, "clear");
        press(t, "confirm-clear");
        is(t, "清除完成", "document.getElementById('clear-result').textContent.startsWith('已清除')");
    };
    clear(&["history", "downloads"]);
    assert_eq!(t.on(|b| (b.history.borrow().entries.len(), b.closed.borrow().recent().count())), (0, 0));
    assert!(t.records().is_empty());
    assert!(t.file("renamed.bin").exists(), "只該清紀錄");

    if std::env::var_os("CI").is_none() {
        return;
    }
    t.step("網站資料：列出、單獨移除、全部清除");
    let site = t.server.url("/settings/page?data");
    let stored = |t: &Test| t.js(false, "document.cookie + (localStorage.getItem('lumen') || '')");
    // 只看 cookie：快取之類的，頁面一開又會有
    let row = "[...document.querySelectorAll('#site-data .site')].find((n) => n.textContent.startsWith('127.0.0.1') && n.textContent.includes('cookie'))";
    let store = || {
        visit(t, &site);
        t.js(false, "document.cookie = 'lumen=1; max-age=3600'; localStorage.setItem('lumen', 'yes'); 1");
        assert!(stored(t).contains("lumen=1") && stored(t).contains("yes"));
        t.on(|b| b.open_settings("privacy"));
    };
    let gone = || {
        visit(t, &site);
        !stored(t).contains("lumen=1")
    };
    store();
    // cookie 晚一點才寫進資料庫，所以每隔一秒重新讀取
    let listed = format!("window.polls = (window.polls || 0) + 1; if (polls % 10 === 1) lumenSettings.show('privacy'); !!{row}");
    is(t, "列出 127.0.0.1", &listed);
    is(t, "移除的按鈕", &format!("(() => {{ const n = {row}; if (n) n.querySelector('button').click(); return !!n; }})()"));
    is(t, "127.0.0.1 移除", &format!("!{row}"));
    assert!(gone(), "cookie 還在");
    store();
    clear(&["site", "cache"]);
    assert!(gone(), "cookie 還在");
}
