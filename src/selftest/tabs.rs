//! 分頁與網址列的端對端測試。
//!
//! 測試用的網頁是 `/tabs/page?n=名字`，標題是「分頁測試 名字」。名字用英文字而不是數字：
//! 網址裡有隨機的埠號，用數字搜尋會碰巧符合。

use super::Test;
use crate::store::Sessions;
use crate::{Browser, Tab, audio, menu, ui};
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::{msg_send, sel};
use objc2_app_kit::NSView;
use objc2_foundation::NSPoint;
use objc2_web_kit::WKWebView;
use std::fmt::Debug;
use std::time::{Duration, Instant};
use wry::WebViewExtMacOS;

/// `/tabs/audio` 載入後一直播放聲音，聲音在頁面裡產生，不用另外的檔案。
const AUDIO_PAGE: &str = "<!DOCTYPE html><meta charset=utf-8><title>播放聲音</title><script>
    const rate = 8000, n = rate * 2, v = new DataView(new ArrayBuffer(44 + n));
    const text = (at, s) => [...s].forEach((c, i) => v.setUint8(at + i, c.charCodeAt(0)));
    text(0, 'RIFF'); v.setUint32(4, 36 + n, true); text(8, 'WAVEfmt '); v.setUint32(16, 16, true);
    v.setUint16(20, 1, true); v.setUint16(22, 1, true); v.setUint32(24, rate, true); v.setUint32(28, rate, true);
    v.setUint16(32, 1, true); v.setUint16(34, 8, true); text(36, 'data'); v.setUint32(40, n, true);
    for (let i = 0; i < n; i++) v.setUint8(44 + i, 128 + 40 * Math.sin(i * 440 * 6.283 / rate));
    window.player = new Audio(URL.createObjectURL(new Blob([v], { type: 'audio/wav' })));
    player.loop = true;
    player.play().catch((e) => { window.playError = String(e); });
    </script>";

/// 測試伺服器上 `/tabs/` 底下的網頁。
pub fn page(path: &str) -> Option<String> {
    if path == "/tabs/audio" {
        return Some(AUDIO_PAGE.into());
    }
    let name = path.strip_prefix("/tabs/page?n=")?;
    Some(format!(
        "<!DOCTYPE html><meta charset=utf-8><title>分頁測試 {name}</title><h1>{name}</h1><div style='height:4000px'></div>"
    ))
}

/// 在作用中的視窗這個位置按下滑鼠，會按到外框還是網頁？和 AppKit 分派滑鼠事件用同一個方法。
fn hit(b: &Browser, x: f64, y: f64) -> &'static str {
    fn ptr(view: Retained<WKWebView>) -> *const NSView {
        Retained::as_ptr(&view).cast()
    }
    let chrome = ptr(Retained::into_super(b.chrome.webview()));
    let page = ptr(Retained::into_super(b.active_view().expect("分頁").webview()));
    let content = b.ns_window().contentView().expect("視窗內容");
    let point = NSPoint::new(x, if content.isFlipped() { y } else { content.frame().size.height - y });
    let parent = unsafe { content.superview() };
    let mut view = content.hitTest(content.convertPoint_toView(point, parent.as_deref()));
    while let Some(v) = view {
        if Retained::as_ptr(&v) == chrome {
            return "外框";
        }
        if Retained::as_ptr(&v) == page {
            return "網頁";
        }
        view = unsafe { v.superview() };
    }
    "都不是"
}

fn titles(b: &Browser) -> String {
    let title = |t: &Tab| format!("{}{}", if t.pinned { "📌" } else { "" }, t.title.trim_start_matches("分頁測試 "));
    b.tabs.iter().map(title).collect::<Vec<_>>().join("｜")
}

impl Test {
    /// 等 `get` 變成 `want`；等不到時說出最後是什麼。
    fn until<T: PartialEq + Debug>(&self, what: &str, want: T, get: impl Fn() -> T) {
        let mut last = get();
        let start = Instant::now();
        while last != want {
            if start.elapsed() > Duration::from_secs(15) {
                panic!("{what}：應該是 {want:?}，現在是 {last:?}\n分頁：{}\n建議：{}", self.on(|b| titles(b)), self.suggestions());
            }
            std::thread::sleep(Duration::from_millis(50));
            last = get();
        }
    }

    pub(super) fn page_url(&self, name: &str) -> String {
        self.server.url(&format!("/tabs/page?n={name}"))
    }

    /// 在新分頁開測試網頁，等它載入完，回傳分頁編號。
    pub(super) fn open_tab(&self, name: &str) -> u64 {
        let url = self.page_url(name);
        let id = self.on(move |b| {
            b.new_tab(&url, true);
            b.tabs[b.active].id
        });
        self.loaded(id, name);
        id
    }

    pub(super) fn loaded(&self, id: u64, name: &str) {
        self.until(&format!("分頁 {id} 的標題與載入中"), Some((format!("分頁測試 {name}"), false)), || {
            self.on(move |b| b.tab_index(id).map(|i| (b.tabs[i].title.clone(), b.tabs[i].loading)))
        });
    }

    /// 外框實際的高度
    fn chrome_height(&self) -> f64 {
        self.on(|b| {
            let size = b.chrome.bounds().expect("外框位置").size;
            size.to_logical::<f64>(b.window.scale_factor()).height
        })
    }

    pub(super) fn active_tab(&self) -> u64 {
        self.on(|b| b.tabs[b.active].id)
    }

    fn run_menu(&self, id: impl Into<String>) {
        let id = id.into();
        self.on(move |b| b.handle_menu(&id));
    }

    fn expect_titles(&self, want: &str) {
        self.until("分頁的順序", want.to_string(), || self.on(|b| titles(b)));
    }

    /// 在外框執行 JavaScript，回傳文字（`script` 的值要是字串）。
    fn chrome_text(&self, script: &str) -> String {
        serde_json::from_str(&self.js(true, script)).unwrap_or_default()
    }

    /// 在網址列打字，取代原本的內容。走 WebKit 的編輯流程，會有真的 input 事件。
    fn type_text(&self, text: &str) {
        let how = self.chrome_text(&format!(
            "(() => {{ const text = {text:?}, url = document.getElementById('url');
              document.execCommand('selectAll');
              if (document.execCommand('insertText', false, text)) return '編輯';
              url.value = text;
              url.dispatchEvent(new InputEvent('input', {{ inputType: 'insertText' }}));
              return '模擬'; }})()"
        ));
        assert!(!how.is_empty(), "外框沒有回應");
        if how != "編輯" {
            println!("[selftest] 打字用{how}的（焦點在 {}）", self.chrome_text("document.activeElement.id"));
        }
    }

    fn key(&self, key: &str, shift: bool) {
        self.js(true, &format!(
            "document.getElementById('url').dispatchEvent(new KeyboardEvent('keydown',
              {{ key: {key:?}, shiftKey: {shift}, bubbles: true, cancelable: true }})); 1"
        ));
    }

    /// 建議清單，一筆一段：選到的前面有 `*`；後面的 `?` 是搜尋、`#` 是分頁、`~` 是關掉的分頁、
    /// `×` 是可以刪的歷程。
    fn suggestions(&self) -> String {
        self.chrome_text(
            "document.getElementById('suggest').hidden ? '關著' : [...document.querySelectorAll('.sg')].map((e) => {
              const of = (c) => e.querySelector(c)?.textContent || '';
              return (e.classList.contains('sel') ? '*' : '') + of('.title').replace('分頁測試 ', '')
                + (of('.addr') === '搜尋' ? '?' : '') + ({ '切換到此分頁': '#', '重新開啟': '~' }[of('.tag')] || '')
                + (e.querySelector('.forget') ? '×' : ''); }).join('｜')",
        )
    }

    /// 等到建議清單有（`has`）和沒有（`not`）這幾筆。
    fn expect_rows(&self, has: &[&str], not: &[&str]) {
        let check = || {
            let list = self.suggestions();
            let ok = {
                let rows: Vec<&str> = list.split('｜').collect();
                has.iter().all(|r| rows.contains(r)) && !not.iter().any(|r| rows.contains(r))
            };
            if ok { String::new() } else { list }
        };
        self.until(&format!("建議清單要有 {has:?}、沒有 {not:?}（空白表示符合）"), String::new(), check);
    }

    fn focus_url(&self) {
        self.on(|b| b.focus_omnibox());
        self.until("網址列取得焦點", "url".to_string(), || self.chrome_text("document.activeElement.id"));
    }
}

pub fn run(t: &Test) {
    omnibox(t);
    other_window(t);
    reopen(t);
    pinned_and_menu(t);
    zoom(t);
    sound(t);
    overflow(t);
}

fn omnibox(t: &Test) {
    t.step("開新分頁後馬上換到別的網頁：網址列不會停在打字的狀態");
    let url = t.page_url("quick");
    t.on(move |b| {
        b.new_tab(ui::NEWTAB_URL, true);
        b.new_tab(&url, true);
    });
    t.until("網址列的網址", true, || t.chrome_text("document.getElementById('url').value").contains("quick"));
    t.reset();

    t.step("建議面板蓋在網頁上，不推動網頁；關掉後網頁點得到");
    let alpha = t.open_tab("alpha");
    let bravo = t.open_tab("bravo");
    let bar = t.on(|b| b.chrome_height());
    assert_eq!(t.chrome_height(), bar);
    assert_eq!(t.on(move |b| hit(b, 400.0, bar + 40.0)), "網頁", "面板還沒打開");
    let page_frame = || t.on(|b| format!("{:?}", b.active_view().unwrap().webview().frame()));
    let frame = page_frame();

    t.focus_url();
    t.type_text("分頁測試");
    // 目前這個分頁不列成「切換到此分頁」，只是歷程裡的一筆
    t.expect_rows(&["*分頁測試?", "alpha#", "bravo×"], &["bravo#"]);
    t.until("外框撐高，裡面的網頁也跟著變高", true, || {
        let height = t.chrome_height();
        height > bar && t.js(true, "innerHeight").parse() == Ok(height)
    });
    let height = t.chrome_height();
    let bottom: f64 = t.js(true, "document.getElementById('suggest').getBoundingClientRect().bottom").parse().unwrap();
    assert!(bottom <= height && height < bottom + 30.0, "外框高 {height}，面板底部 {bottom}");
    let hits = t.on(move |b| [hit(b, 400.0, bottom - 10.0), hit(b, 400.0, height + 10.0)]);
    assert_eq!(hits, ["外框", "網頁"], "按面板上和面板下方（面板底部 {bottom}，外框高 {height}）");
    assert_eq!(page_frame(), frame, "網頁被推動了");
    let focused = t.on(|b| {
        let responder = b.ns_window().firstResponder().map(|r| Retained::as_ptr(&r) as usize);
        responder == Some(Retained::as_ptr(&b.chrome.webview()) as usize)
    });
    assert!(focused, "調整疊放順序之後，輸入焦點離開了外框");

    t.key("Escape", false);
    t.until("外框縮回來", bar, || t.chrome_height());
    assert_eq!(t.on(move |b| hit(b, 400.0, bottom - 10.0)), "網頁", "建議關掉後，外框還蓋著網頁");

    t.step("上下鍵選分頁，Enter 切過去；切換分頁時面板跟著收掉");
    t.type_text("分頁測試 alpha");
    t.expect_rows(&["alpha#"], &["bravo×"]);
    t.key("ArrowDown", false);
    t.expect_rows(&["*alpha#"], &[]);
    t.key("Enter", false);
    t.until("目前的分頁", alpha, || t.active_tab());
    t.until("外框高度", bar, || t.chrome_height());
    t.focus_url();
    t.type_text("分頁測試 bravo");
    t.expect_rows(&["bravo#"], &[]);
    t.until("外框撐高", true, || t.chrome_height() > bar);
    t.on(move |b| b.select(b.tab_index(bravo).unwrap()));
    t.until("外框高度", bar, || t.chrome_height());
    t.until("建議清單", "關著".to_string(), || t.suggestions());

    t.step("打字時又收到一次取得焦點的事件，打好的字還在");
    t.focus_url();
    t.type_text("打到一半");
    t.js(true, "document.getElementById('url').dispatchEvent(new FocusEvent('focus')); 1");
    assert_eq!(t.chrome_text("document.getElementById('url').value"), "打到一半");
    t.key("Escape", false);
    t.key("Escape", false);

    t.step("內嵌補字補到網域；刪掉單筆歷程");
    t.on(move |b| b.close_tab(b.tab_index(alpha).unwrap()));
    t.focus_url();
    t.type_text("127");
    let host = t.server.url("").replace("http://", "");
    t.until("網址列補上的字", host, || t.chrome_text("document.getElementById('url').value"));
    t.type_text("分頁測試 alpha");
    t.expect_rows(&["alpha×"], &["alpha#"]);
    t.key("ArrowDown", false);
    t.expect_rows(&["*alpha×"], &[]);
    t.key("Delete", true);
    t.expect_rows(&[], &["alpha×", "*alpha×"]);
    let url = t.page_url("alpha");
    assert!(!t.on(move |b| b.history.borrow().entries.contains_key(&url)), "歷程還在");
    t.key("Escape", false);
    t.key("Escape", false);

    t.step("搜尋分頁：第一筆是上一個看過的分頁");
    t.open_tab("charlie");
    t.run_menu(menu::id::SEARCH_TABS);
    t.expect_rows(&["*bravo#", "charlie#", "新分頁#"], &["alpha~"]);
    t.type_text("charlie");
    t.expect_rows(&["*charlie#"], &["bravo#", "*bravo#"]);
    t.type_text("測試 bravo");
    t.expect_rows(&["*bravo#"], &["charlie#", "*charlie#"]);
    t.key("Enter", false);
    t.until("目前的分頁", bravo, || t.active_tab());
    t.until("外框高度", bar, || t.chrome_height());
}

fn other_window(t: &Test) {
    t.step("建議與搜尋分頁找得到別的視窗的分頁，切過去時帶到前面");
    t.reset();
    t.open_tab("alpha");
    t.run_menu(menu::id::NEW_WINDOW);
    t.until("視窗數", 2, || t.app(|a| a.windows.len()));
    let delta = t.open_tab("delta");
    t.open_tab("echo");
    let windows = t.app(|a| [a.windows[0].window.id(), a.windows[1].window.id()]);
    let active_window = || t.on(|b| b.window.id());
    t.app(move |a| {
        a.windows[0].window.set_focus();
        a.focused(windows[0]);
    });
    t.until("作用中的視窗", windows[0], active_window);

    t.focus_url();
    t.type_text("分頁測試");
    t.expect_rows(&["delta#", "echo#", "alpha×"], &["alpha#"]);
    t.type_text("分頁測試 delta");
    t.expect_rows(&["delta#"], &["echo#"]);
    t.key("ArrowDown", false);
    t.expect_rows(&["*delta#"], &[]);
    t.key("Enter", false);
    t.until("切到另一個視窗的分頁", (windows[1], delta), || (active_window(), t.active_tab()));
    // 要是還會變回去（例如系統又把原本的視窗帶到前面），這裡就會看到
    t.run_menu(menu::id::SEARCH_TABS);
    t.expect_rows(&["*alpha#", "echo#", "delta#"], &[]);
    assert_eq!(active_window(), windows[1]);
    t.key("Escape", false);
    t.until("建議清單", "關著".to_string(), || t.suggestions());
}

fn reopen(t: &Test) {
    t.step("重新開啟已關閉的分頁：位置、釘選、上一頁都還在");
    t.reset();
    t.on(|b| b.forget_closed(None));
    let tab = t.open_tab("alpha");
    let next = t.page_url("bravo");
    t.on(move |b| b.navigate(&next, false));
    t.loaded(tab, "bravo");
    t.js(false, "scrollTo(0, 1500)");
    std::thread::sleep(Duration::from_millis(700)); // WebKit 等捲動停下來才記位置
    t.on(move |b| b.set_pinned(b.tab_index(tab).unwrap(), true));
    t.expect_titles("📌bravo｜新分頁");
    t.on(|b| b.close_tab(0));
    let listed = || {
        t.on(|b| {
            let items = b.app_menu.recently_closed.items();
            items.iter().map(|i| (i.id().0.clone(), i.as_menuitem().unwrap().text())).collect::<Vec<_>>()
        })
    };
    let items = listed();
    assert!(items.len() == 1 && items[0].1 == "分頁測試 bravo", "最近關閉的分頁：{items:?}");
    t.run_menu(items[0].0.clone());
    let reopened = t.active_tab();
    t.expect_titles("📌bravo｜新分頁");
    assert_eq!(listed()[0].1, "（沒有）");
    assert!(t.on(|b| b.active_view().unwrap().can_go_back().unwrap()), "上一頁的紀錄不見了");
    t.until("重新開啟的分頁載入完", "\"complete\"".to_string(), || t.js(false, "document.readyState"));
    // WebKit 可能在載入完之後才還原捲動位置，所以多看幾次
    let scrolls: Vec<_> = (0..6)
        .map(|_| {
            let y = t.js(false, "scrollY");
            std::thread::sleep(Duration::from_millis(500));
            y
        })
        .collect();
    println!("[selftest] 重新開啟後每半秒的捲動位置：{scrolls:?}（關閉前 1500）");
    t.on(|b| b.active_view().unwrap().go_back().unwrap());
    t.loaded(reopened, "alpha");

    t.step("記憶體節省後切回來、複製分頁：上一頁／下一頁還在");
    t.on(|b| {
        b.select(1);
        b.discard_tab(0);
        assert!(b.tabs[0].view.is_none() && b.tabs[0].state.is_some(), "沒有留下瀏覽狀態");
        b.select(0);
    });
    assert!(t.on(|b| b.active_view().unwrap().can_go_forward().unwrap()), "釋放後下一頁的紀錄不見了");
    t.run_menu(format!("tab:duplicate:{reopened}"));
    t.expect_titles("📌alpha｜📌alpha｜新分頁");
    let copy = t.active_tab();
    assert_ne!(copy, reopened);
    assert!(t.on(|b| b.active_view().unwrap().can_go_forward().unwrap()), "複製的分頁沒有下一頁的紀錄");
    t.on(|b| b.active_view().unwrap().go_forward().unwrap());
    t.loaded(copy, "bravo");
}

fn pinned_and_menu(t: &Test) {
    t.step("釘選、關閉其他、關閉右側、工作階段");
    t.reset();
    let [alpha, _, charlie, delta] = ["alpha", "bravo", "charlie", "delta"].map(|n| t.open_tab(n));
    t.expect_titles("新分頁｜alpha｜bravo｜charlie｜delta");
    t.run_menu(format!("tab:pin:{charlie}"));
    t.expect_titles("📌charlie｜新分頁｜alpha｜bravo｜delta");
    assert_eq!(t.active_tab(), delta, "釘選別的分頁，目前的分頁不變");
    // 拖曳時釘選和一般的不能混在一起
    t.on(move |b| {
        b.move_tab(charlie, 4);
        b.move_tab(delta, 0);
    });
    t.expect_titles("📌charlie｜delta｜新分頁｜alpha｜bravo");
    t.until("外框裡釘選和一般分頁的數量", "1 4".to_string(), || {
        t.chrome_text("['#pinned', '#tabs'].map((s) => document.querySelectorAll(s + ' .tab').length).join(' ')")
    });

    t.app(|a| a.housekeeping());
    let saved = Sessions::load();
    let pinned: Vec<bool> = saved.windows[0].tabs.iter().map(|t| t.pinned).collect();
    assert_eq!((pinned, saved.windows[0].active), (vec![true, false, false, false, false], 1), "存進工作階段的釘選");

    t.run_menu(format!("tab:close-right:{alpha}"));
    t.expect_titles("📌charlie｜delta｜新分頁｜alpha");
    t.run_menu(format!("tab:close-others:{alpha}"));
    t.expect_titles("📌charlie｜alpha");
    assert_eq!(t.active_tab(), alpha);
    t.run_menu(menu::id::REOPEN_TAB);
    t.expect_titles("📌charlie｜delta｜alpha");
    t.run_menu(format!("tab:new:{charlie}"));
    t.expect_titles("📌charlie｜新分頁｜delta｜alpha");
}

fn zoom(t: &Test) {
    t.step("縮放比例跟著網站，同網站的分頁一起變");
    t.reset();
    let alpha = t.open_tab("alpha");
    let bravo = t.open_tab("bravo");
    let percent = |id: u64| {
        t.on(move |b| {
            let view = b.tabs[b.tab_index(id).unwrap()].view.as_ref().unwrap().webview();
            (unsafe { view.pageZoom() } * 100.0).round()
        })
    };
    t.run_menu(menu::id::ZOOM_IN);
    t.until("兩個分頁的比例", [110.0, 110.0], || [percent(alpha), percent(bravo)]);
    t.until("網址列顯示的比例", "110%".to_string(), || t.chrome_text("document.getElementById('zoom').textContent"));
    let charlie = t.open_tab("charlie");
    assert_eq!(percent(charlie), 110.0, "新分頁也要用記住的比例");
    let other = t.page_url("delta").replace("127.0.0.1", "localhost");
    t.on(move |b| b.navigate(&other, false));
    t.loaded(charlie, "delta");
    assert_eq!(percent(charlie), 100.0, "別的網站不受影響");
    let back = t.page_url("echo");
    t.on(move |b| b.navigate(&back, false));
    t.loaded(charlie, "echo");
    assert_eq!(percent(charlie), 110.0, "換回原本的網站");
    t.js(true, "document.getElementById('zoom').click(); 1");
    t.until("按比例之後恢復", [100.0, 100.0], || [percent(alpha), percent(charlie)]);
    assert!(t.on(|b| b.settings.borrow().zoom.is_empty()), "100% 不用記");
}

fn sound(t: &Test) {
    t.step("播放聲音的圖示與靜音");
    t.reset();
    assert!(t.on(|_| audio::can_mute()), "這個版本的 WebKit 沒有 _setPageMuted:，靜音會停用");
    let url = t.server.url("/tabs/audio");
    let id = t.on(move |b| {
        b.new_tab(&url, true);
        b.tabs[b.active].id
    });
    // CI 的機器可能沒有音效裝置，播不出來就沒得測
    let start = Instant::now();
    let mut played = false;
    while !played && start.elapsed() < Duration::from_secs(8) {
        std::thread::sleep(Duration::from_millis(100));
        played = t.js(false, "!!window.player && !player.paused && player.currentTime > 0.1") == "true";
    }
    if played {
        t.until("分頁標記成播放中", true, || t.on(move |b| b.tabs[b.tab_index(id).unwrap()].playing));
        t.until("有喇叭圖示的分頁", "1".to_string(), || t.js(true, "document.querySelectorAll('.tab.sounding').length"));
    } else {
        println!("[selftest] 略過播放偵測，這台機器播不出聲音：{}", t.js(false, "String(window.playError)"));
    }

    // WebKit 那邊記的靜音狀態，1 是喇叭靜音
    let muted_state = || {
        t.on(move |b| {
            let view: Retained<WKWebView> = Retained::into_super(b.active_view().unwrap().webview());
            if !view.respondsToSelector(sel!(_mediaMutedState)) {
                return None;
            }
            let state: usize = unsafe { msg_send![&*view, _mediaMutedState] };
            Some(state)
        })
    };
    t.run_menu(format!("tab:mute:{id}"));
    assert!(muted_state().is_none_or(|s| s == 1), "WebKit 沒有靜音：{:?}", muted_state());
    t.until("喇叭圖示的說明", "取消分頁靜音".to_string(), || {
        t.chrome_text("document.querySelector('.tab.active .sound').title")
    });
    t.app(|a| a.housekeeping());
    assert!(Sessions::load().windows[0].tabs.iter().any(|t| t.muted), "靜音沒有存進工作階段");
    t.on(move |b| {
        let i = b.tab_index(id).unwrap();
        b.select(0);
        b.discard_tab(i);
        b.select(i);
    });
    assert!(muted_state().is_none_or(|s| s == 1), "重新建立 WebView 後沒有靜音：{:?}", muted_state());
    t.run_menu(format!("tab:mute:{id}"));
    assert!(muted_state().is_none_or(|s| s == 0), "取消不了靜音：{:?}", muted_state());
}

fn overflow(t: &Test) {
    t.step("分頁很多時可以捲動，切換時自動捲到看得見");
    t.reset();
    t.on(|b| {
        for i in 0..60 {
            let id = b.factory.alloc_id();
            b.tabs.push(Tab::new(id, ui::NEWTAB_URL, &format!("很多 {i}"), None));
        }
        b.sync();
    });
    // 分頁數，第一個和最後一個看不看得到
    let seen = || {
        t.chrome_text(
            "(() => { const all = [...document.querySelectorAll('#tabs .tab')];
              const box = document.getElementById('tabs').getBoundingClientRect();
              const shown = (e) => { const r = e.getBoundingClientRect(); return r.left > box.left - 2 && r.right < box.right + 2; };
              return [all.length, shown(all[0]), shown(all[all.length - 1])].join(' '); })()",
        )
    };
    t.until("分頁數、看得到第一個、看得到最後一個", "61 true false".to_string(), seen);
    t.on(|b| b.select(b.tabs.len() - 1));
    t.until("切到最後一個之後", "61 false true".to_string(), seen);
    t.on(|b| b.select(0));
    t.until("切回第一個之後", "61 true false".to_string(), seen);
}
