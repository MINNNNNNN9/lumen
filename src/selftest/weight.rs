//! 「重量」：網址列上的用量、新分頁的清單、變輕的選單。

use super::Test;
use crate::app::App;
use crate::{menu, ui};
use std::time::Duration;

/// 在作用中的新分頁執行 JavaScript。
fn page(t: &Test, script: &str) -> String {
    t.js(false, script)
}

fn is(t: &Test, what: &str, script: &str) {
    t.wait(what, || page(t, script) == "true");
}

/// 新分頁上標題含 `name` 的那一列
fn row(name: &str) -> String {
    format!("[...document.querySelectorAll('#tabs .row')].find((r) => r.textContent.includes('{name}'))")
}

fn chip(t: &Test) -> String {
    t.js(true, "(() => { const e = document.getElementById('weight'); return e.style.display === 'none' ? '沒有' : e.textContent; })()")
}

fn asleep(t: &Test, id: u64) -> bool {
    t.on(move |b| b.tabs[b.tab_index(id).expect("分頁不見了")].view.is_none())
}

pub fn run(t: &Test) {
    t.step("重量：網址列顯示網頁的用量，內部頁面不顯示");
    t.wait("新分頁不顯示重量", || chip(t) == "\"沒有\"");
    let alpha = t.open_tab("alpha");
    let bravo = t.open_tab("bravo");
    t.wait("網址列的重量", || chip(t).ends_with(" MB\""));

    t.step("新分頁列出每個分頁，合計不會比它們少");
    t.on(|b| b.new_tab(ui::NEWTAB_URL, true));
    is(t, "兩個分頁都量到了", &format!("[{}, {}].every((r) => / MB$/.test(r.querySelector('.size').textContent))", row("alpha"), row("bravo")));
    let sum: f64 = page(t, "[...document.querySelectorAll('#tabs .size')].reduce((n, e) => n + parseFloat(e.textContent), 0)").parse().unwrap();
    let total = page(t, "document.getElementById('total').textContent");
    let shown: f64 = total.trim_matches('"').split(' ').next().unwrap().parse().unwrap();
    let shown = if total.contains("GB") { shown * 1024.0 } else { shown };
    println!("[selftest] 兩個分頁 {sum} MB，合計 {total}");
    assert!(sum > 0.0 && shown > sum, "合計 {total}，分頁加起來 {sum}");

    t.step("休眠一個分頁，按它會切回去並重新載入");
    is(t, "按休眠", &format!("(() => {{ const b = {}.querySelector('.sleep'); if (!b.disabled) b.click(); return !b.disabled; }})()", row("alpha")));
    t.wait("alpha 休眠", || asleep(t, alpha));
    is(t, "列出休眠中", &format!("{}.textContent.includes('休眠中')", row("alpha")));
    assert!(!asleep(t, bravo), "只有按的那個");
    page(t, &format!("{}.querySelector('.open').click(); 1", row("alpha")));
    t.wait("切到 alpha", || t.active_tab() == alpha && !asleep(t, alpha));
    t.loaded(alpha, "alpha");

    t.step("載入到一半的不能休眠");
    t.on(move |b| {
        let i = b.tab_index(bravo).unwrap();
        assert!(b.can_sleep(i));
        b.tabs[i].loading = true;
        assert!(!b.can_sleep(i));
        b.tabs[i].loading = false;
    });

    t.step("選單：清掉用不到的、讓其他分頁休眠，有聲音的不動");
    let yankee = t.open_tab("yankee");
    t.on(move |b| {
        let i = b.tab_index(bravo).unwrap();
        b.tabs[i].playing = true;
        b.handle_menu(menu::id::SLEEP_OTHERS);
    });
    t.wait_toast("1 個分頁休眠了");
    assert!(asleep(t, alpha) && !asleep(t, bravo) && !asleep(t, yankee));
    t.on(|b| b.handle_menu(menu::id::LIGHTEN));
    t.wait("說明輕了多少", || {
        let text = t.js(true, "document.getElementById('toast').textContent");
        text.contains("變輕了：") || text.contains("已經很輕了")
    });

    t.step("接著看：剛關掉的在前，開著的不列；輸入網址就過去");
    t.on(move |b| {
        b.close_tab(b.tab_index(yankee).unwrap());
        b.new_tab(ui::NEWTAB_URL, true);
    });
    let recent = "[...document.querySelectorAll('#pages .name')].map((e) => e.textContent).join('｜')";
    t.wait("接著看", || page(t, recent).starts_with("\"分頁測試 yankee"));
    let listed = page(t, recent);
    assert!(!listed.contains("alpha") && !listed.contains("bravo"), "{listed}");
    let target = t.page_url("delta");
    page(t, &format!("document.getElementById('q').value = {target:?}; document.getElementById('go').requestSubmit(); 1"));
    t.loaded(t.active_tab(), "delta");

    t.step("私密視窗的新分頁看不到、也動不了一般視窗的分頁");
    t.on(|b| b.handle_menu(menu::id::NEW_PRIVATE_WINDOW));
    t.wait("私密視窗", || t.on(|b| b.is_private() && b.active_view().is_some()));
    is(t, "量好了", "!!document.getElementById('total') && document.getElementById('total').textContent !== ''");
    assert_eq!(page(t, "document.querySelectorAll('#tabs .row, #pages .row').length"), "0");
    // 沒有別的理由不能休眠，才驗得到是因為視窗不同
    let normal = |a: &mut App| a.windows.iter().position(|w| !w.is_private()).expect("一般視窗");
    t.app(move |a| {
        let w = normal(a);
        let i = a.windows[w].tab_index(bravo).unwrap();
        a.windows[w].tabs[i].playing = false;
        assert!(a.windows[w].can_sleep(i));
    });
    let state = move || t.app(move |a| {
        let w = normal(a);
        let b = &a.windows[w];
        (b.tabs[b.active].id, b.tabs[b.tab_index(bravo).unwrap()].view.is_some(), a.active().is_private())
    });
    let before = state();
    assert!(before.1 && before.2);
    for cmd in ["sleep", "show"] {
        page(t, &format!("window.postMessage({{ lumen: 'request', id: 9999, body: JSON.stringify({{ cmd: '{cmd}', id: {bravo} }}) }}, '*'); 1"));
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(state(), before, "私密視窗的 {cmd}");
    }
}
