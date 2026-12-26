//! 頁內尋找與歷程記錄的端對端測試。

use super::Test;
use crate::history::History;
use crate::store::{data_dir, now_secs};
use crate::{menu, ui};
use serde_json::json;
use std::time::{Duration, Instant};

/// 測試伺服器的 `/find/...`
pub fn page(path: &str) -> Option<String> {
    let body = match path.strip_prefix("/find/")? {
        "basic" => {
            "<p>foo 一</p><p>f<b>o</b>o 二</p><p style='display:none'>foo</p><script>var foo;</script>\
             <div style='height:0;overflow:hidden'>foo</div><p>fo</p><p>o</p><p>FOO 三 哈哈哈</p>"
        }
        "inside" => {
            "<p>foo</p><p><input value='a foo b'></p><div id=host></div><p>f\u{f3}o</p>\
             <script>host.attachShadow({ mode: 'open' }).innerHTML = '<p>foo</p>'</script>"
        }
        // localhost 和 127.0.0.1 是不同的網站
        "frame" => {
            "<p>foo</p><p>foo</p><script>document.write(`<iframe src='http://localhost:${location.port}/find/basic'></iframe>`)</script>"
        }
        "big" => return Some(format!("<!DOCTYPE html><title>big</title>{}", "<div><i>x</i> <b>foo</b></div>".repeat(30_000))),
        "a" | "b" => "內容",
        _ => return None,
    };
    let name = path.rsplit('/').next()?;
    Some(format!("<!DOCTYPE html><title>頁面 {name} &lt;b&gt;</title>{body}"))
}

/// 等 `value` 變成 `expected`；等不到時說明最後是什麼。
fn wait_for(what: &str, expected: &str, value: impl Fn() -> String) {
    let start = Instant::now();
    loop {
        let got = value();
        if got == expected {
            return;
        }
        assert!(start.elapsed() < Duration::from_secs(15), "{what}：得到 {got}，應該是 {expected}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// 執行 JavaScript，結果是字串。要照 JSON 解開：macOS 會把裡面的 `/` 寫成 `\/`。
fn text(t: &Test, in_chrome: bool, script: &str) -> String {
    serde_json::from_str(&t.js(in_chrome, script)).unwrap_or_default()
}

fn open(t: &Test, path: &str) {
    let url = t.server.url(path);
    let target = url.clone();
    t.on(move |b| b.new_tab(&target, true));
    t.wait(&format!("{path} 載入"), || {
        t.on(|b| (b.tabs[b.active].url.clone(), b.tabs[b.active].loading)) == (url.clone(), false)
    });
}

pub fn run(t: &Test) {
    let before = t.on(|b| b.tabs.iter().map(|t| t.id).collect::<Vec<_>>());
    find(t);
    history(t);
    // 收掉這裡開的分頁，後面的測試才不受影響
    t.on(move |b| {
        while let Some(i) = b.tabs.iter().position(|t| !before.contains(&t.id)) {
            b.close_tab(i);
        }
        b.forget_closed(None);
    });
}

// ---------- 頁內尋找 ----------

fn status(t: &Test) -> String {
    text(t, true, "document.getElementById('find-status').textContent")
}

fn type_query(t: &Test, text: &str) {
    t.js(true, &format!("(() => {{ const f = document.getElementById('find-input'); f.value = {text:?}; f.dispatchEvent(new Event('input')); }})()"));
}

/// 按按鈕，等狀態改變後回傳新的狀態。還在數的時候會先變成空白，所以空白要多等一下才算數。
fn press(t: &Test, button: &str) -> String {
    let before = status(t);
    t.js(true, &format!("document.getElementById('{button}').click()"));
    let start = Instant::now();
    loop {
        let now = status(t);
        let settled = Duration::from_millis(if now.is_empty() { 1500 } else { 0 });
        if (now != before && start.elapsed() >= settled) || start.elapsed() > Duration::from_secs(4) {
            return now;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

fn find(t: &Test) {
    t.step("尋找：顯示第幾個／共幾個，隱藏的不算，跨標籤的算");
    open(t, "/find/basic");
    t.on(|b| b.open_find());
    type_query(t, "f");
    wait_for("打一個字", "1/4", || status(t));
    type_query(t, "foo");
    wait_for("多打幾個字還是第一個", "1/3", || status(t));
    let seen: Vec<_> = (0..3).map(|_| press(t, "find-next")).collect();
    assert_eq!(seen, ["2/3", "3/3", "1/3"], "下一個，最後會繞回");
    let seen: Vec<_> = (0..2).map(|_| press(t, "find-prev")).collect();
    assert_eq!(seen, ["3/3", "2/3"], "上一個，也會繞回");
    type_query(t, "foozzz");
    wait_for("找不到", "找不到", || status(t));
    type_query(t, "哈哈");
    wait_for("中文，重疊的只算一個", "1/1", || status(t));

    t.step("尋找：頁面改了會重數");
    t.js(false, "document.body.insertAdjacentHTML('afterbegin', '<p>哈哈</p>')");
    assert_eq!(press(t, "find-next"), "1/2");

    t.step("尋找：換頁、換分頁、關掉尋找列後不留舊的數字");
    let next = t.server.url("/find/a");
    t.on(move |b| b.navigate(&next, false));
    wait_for("換頁後的狀態", "", || status(t));
    open(t, "/find/basic");
    type_query(t, "foo");
    wait_for("另一個分頁", "1/3", || status(t));
    t.on(|b| b.select(0));
    wait_for("換分頁後的狀態", "", || status(t));

    t.step("尋找：輸入欄位、shadow DOM、有附加符號的字");
    open(t, "/find/inside");
    type_query(t, "foo");
    wait_for("第一個", "1/4", || status(t));
    let seen: Vec<_> = (0..4).map(|_| press(t, "find-next")).collect();
    println!("[selftest]   {seen:?}");
    // 選取範圍在這些地方時，網頁不一定看得到；看不到可以不給數字，但不能給錯的
    for (got, expected) in seen.iter().zip(["2/4", "3/4", "4/4", "1/4"]) {
        assert!(got == expected || got.is_empty(), "{seen:?}");
    }
    assert_eq!(seen[3], "1/4", "{seen:?}");

    t.step("尋找：在別的網站的 iframe 裡時不給數字");
    let loads = t.server.requests("/find/basic").len();
    open(t, "/find/frame");
    t.wait("iframe 載入", || t.server.requests("/find/basic").len() > loads && t.on(|b| !b.any_loading()));
    type_query(t, "foo");
    wait_for("第一個", "1/2", || status(t));
    let seen: Vec<_> = (0..2).map(|_| press(t, "find-next")).collect();
    println!("[selftest]   {seen:?}");
    assert_eq!(seen[0], "2/2", "{seen:?}");
    assert!(["", "1/2"].contains(&seen[1].as_str()), "{seen:?}");

    t.step("尋找：很大的頁面有上限");
    open(t, "/find/big");
    let start = Instant::now();
    type_query(t, "foo");
    wait_for("上限", "1/9999+", || status(t));
    println!("[selftest]   {:?}", start.elapsed());
    t.on(|b| b.close_find());
    wait_for("關掉尋找列", "", || status(t));
}

// ---------- 歷程記錄 ----------

/// 歷程記錄頁上的列數與摘要
fn rows(t: &Test) -> String {
    text(t, false, "document.querySelectorAll('.row').length + ' ' + document.getElementById('summary').textContent")
}

fn act(t: &Test, script: &str) {
    t.js(false, &format!("(() => {{ {script} }})()"));
}

fn file() -> String {
    std::fs::read_to_string(data_dir().join("history.jsonl")).unwrap_or_default()
}

fn history(t: &Test) {
    t.step("歷程：每次造訪各一筆，重新載入與馬上回來的不重複列");
    t.on(|b| b.history.borrow_mut().clear());
    open(t, "/find/a");
    open(t, "/find/b");
    open(t, "/find/a");
    let loads = t.server.requests("/find/a").len();
    t.on(|b| b.reload(false));
    let a = t.server.url("/find/a");
    let visits = |url: &str| {
        let url = url.to_string();
        t.on(move |b| b.history.borrow().entries.get(&url).map_or(0, |v| v.visits))
    };
    t.wait("重新載入", || t.server.requests("/find/a").len() > loads && visits(&a) == 3);
    t.on(|b| b.show_page(ui::HISTORY_URL));
    wait_for("兩筆", "2 共 2 筆", || rows(t));
    let titles = text(t, false, "[...document.querySelectorAll('.row a')].map((a) => a.textContent).join('|')");
    assert_eq!(titles, "頁面 b <b>|頁面 a <b>", "標題要當成純文字");
    assert_eq!(t.on(|b| b.history.borrow().top(1)[0].0.clone()), a, "載入最多次的排前面");

    t.step("歷程：舊格式自動轉換");
    let now = now_secs();
    let mut entries = serde_json::Map::new();
    for i in 0..450 {
        entries.insert(format!("https://old{}.test/{i}", i % 3), json!({ "title": format!("舊的 {i}"), "visits": 5, "last": now - 7200 - i * 60 }));
    }
    let old = data_dir().join("history.json");
    std::fs::write(&old, json!({ "entries": entries }).to_string()).unwrap();
    t.on(|b| {
        b.history.borrow_mut().save();
        *b.history.borrow_mut() = History::load();
    });
    assert!(!old.exists(), "轉換後要刪掉舊檔案");
    assert_eq!((visits(&a), visits("https://old0.test/0")), (3, 5));

    t.step("歷程：捲到底自動載入更多");
    t.on(|b| b.reload(false));
    wait_for("先載入一部分", "200 共 452 筆", || rows(t));
    t.wait("捲到底載入全部", || {
        act(t, "scrollTo(0, document.body.scrollHeight)");
        rows(t) == "452 共 452 筆"
    });

    t.step("歷程：移除一筆、選取的幾筆、整個網站");
    act(t, "document.querySelector('.row .del').click()");
    wait_for("移除一筆", "451 共 451 筆", || rows(t));
    assert!(!file().contains("/find/b"), "檔案裡還有刪掉的網址");
    act(t, "const r = document.querySelectorAll('.row input'); r[1].click(); r[2].click(); \
            document.getElementById('remove-picked').click(); document.getElementById('ok').click()");
    wait_for("移除兩筆", "449 共 449 筆", || rows(t));
    assert!(!file().contains("https://old0.test/0\"") && file().contains("https://old2.test/2\""));
    act(t, "[...document.querySelectorAll('.row')].find((r) => r.textContent.includes('old2.test')).querySelector('.menu').click(); \
            document.querySelector('#popup .danger').click()");
    t.wait("確認移除整個網站", || t.js(false, "document.getElementById('confirm').open") == "true");
    act(t, "document.getElementById('ok').click()");
    t.wait("網站的紀錄移除", || !file().contains("old2.test"));
    let left = t.on(|b| b.history.borrow().entries.len());
    assert_eq!(left, 299);

    t.step("歷程：清除過去一小時、全部");
    let closed = t.server.url("/find/b");
    t.on(move |b| b.close_tab(b.tabs.iter().position(|t| t.url == closed).expect("開著的分頁")));
    act(t, "document.getElementById('clear').click(); document.getElementById('ok').click()");
    t.wait("過去一小時的清掉", || !file().contains("/find/a"));
    assert_eq!(t.on(|b| b.history.borrow().entries.len()), 298, "更早的要留著");
    t.on(|b| {
        let before = b.tabs.len();
        b.handle_menu(menu::id::REOPEN_TAB);
        assert_eq!(b.tabs.len(), before, "關掉的分頁也是瀏覽紀錄，不能再重新開啟");
    });
    act(t, "document.getElementById('clear').click(); document.querySelector('input[value=all]').click(); document.getElementById('ok').click()");
    wait_for("全部清除", "0 ", || rows(t));
    assert_eq!(file().lines().count(), 1, "{}", file());
}
