//! 端對端測試，只在 `--features selftest` 時編進來：
//!
//! ```bash
//! cargo run --features selftest                      # 全部
//! LUMEN_SELFTEST=tabs,page cargo run --features selftest   # 只跑指定的段落
//! ```
//!
//! 開真的視窗、用真的 WebKit，連程式內建的本機伺服器。每個功能一段：下載寫在這個檔案，
//! 其他的在 `selftest/` 底下各自一個檔案。某一段失敗時記下來、繼續跑下一段；
//! 全部通過時由「結束前確認」正常結束（結束碼 0），有失敗時結束碼 1。
//!
//! 測試在自己的執行緒跑，要碰瀏覽器時把工作送進主迴圈。家目錄會換成暫存資料夾，
//! 不會動到使用者的設定、下載紀錄和下載資料夾。

use crate::app::App;
use crate::store::{Download, DownloadState};
use crate::{Browser, UserEvent, dialogs, ui};
use objc2_app_kit::{NSAlertFirstButtonReturn, NSAlertSecondButtonReturn};
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tao::event_loop::EventLoopProxy;
use wry::WebView;

mod bookmarks;
mod bundle;
mod extensions;
mod find_history;
mod page;
mod settings;
mod tabs;
mod weight;
mod windows;

/// 送進主迴圈執行的工作
pub type Job = Box<dyn FnOnce(&mut App) + Send>;

/// 限速下載的大小與速度：約 4 秒下載完，夠時間在中途按按鈕
const SLOW_SIZE: usize = 12 << 20;
const FAST_SIZE: usize = 300_000;
const CHUNK: usize = 64 << 10;
const CHUNK_DELAY: Duration = Duration::from_millis(20);
/// `/drop/` 第一次連線送到這裡就斷線
const DROP_AT: usize = 5 << 20;

fn home() -> PathBuf {
    std::env::temp_dir().join(format!("lumen-selftest-{}", std::process::id()))
}

/// 在 `main` 一開始、還沒有其他執行緒時呼叫。
pub fn isolate_home() {
    let home = home();
    std::fs::create_dir_all(home.join("Downloads")).expect("建立測試用的家目錄");
    // SAFETY: 這時只有主執行緒
    unsafe { std::env::set_var("HOME", &home) };
}

const TEST_THREAD: &str = "selftest";

pub fn start(proxy: EventLoopProxy<UserEvent>) {
    // 測試執行緒的 panic 是某一段失敗，由 `run` 接住；其他執行緒（主迴圈）panic 就沒救了，
    // 要讓整個程式以失敗結束
    std::panic::set_hook(Box::new(|info| {
        eprintln!("[selftest] 失敗：{info}");
        if std::thread::current().name() != Some(TEST_THREAD) {
            std::process::exit(1);
        }
    }));
    std::thread::Builder::new()
        .name(TEST_THREAD.into())
        .spawn(move || {
            let server = Server::start();
            Test { proxy: Mutex::new(proxy), server }.run();
        })
        .expect("開測試執行緒");
}

// ---------- 伺服器 ----------

/// 每個位置的內容都不同，續傳接錯位置比對時一定看得出來
fn content(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i ^ (i >> 8) ^ (i >> 16)) as u8).collect()
}

/// (路徑, Range 的起點)
type Request = (String, Option<usize>);

#[derive(Clone)]
struct Server {
    port: u16,
    /// 收到的請求
    log: Arc<Mutex<Vec<Request>>>,
}

impl Server {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("開本機伺服器");
        let server = Self { port: listener.local_addr().unwrap().port(), log: Arc::default() };
        let shared = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = shared.clone();
                // 對方中途斷線（取消、暫停）是正常的，忽略寫入錯誤
                std::thread::spawn(move || drop(server.serve(stream)));
            }
        });
        server
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }

    /// 複製一份再用：拿著鎖的時候 panic 的話，之後每一段都會跟著失敗
    fn log(&self) -> Vec<Request> {
        self.log.lock().unwrap().clone()
    }

    fn requests(&self, path: &str) -> Vec<Option<usize>> {
        self.log().iter().filter(|(p, _)| p == path).map(|(_, r)| *r).collect()
    }

    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let mut reader = BufReader::new(stream.try_clone()?);
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let path = line.split(' ').nth(1).unwrap_or_default().to_string();
        let mut range = None;
        let mut authorization = None;
        loop {
            line.clear();
            if reader.read_line(&mut line)? <= 2 {
                break;
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("range")
            {
                range = value.trim().strip_prefix("bytes=").and_then(|r| r.split('-').next()?.parse().ok());
            }
            if let Some((name, value)) = line.split_once(':')
                && name.eq_ignore_ascii_case("authorization")
            {
                authorization = Some(value.trim().to_string());
            }
        }
        if path == "/favicon.ico" {
            return stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        }
        let first = self.requests(&path).is_empty();
        self.log.lock().unwrap().push((path.clone(), range));

        if path.split('?').next() == Some("/page") {
            let html = "<!DOCTYPE html><title>page</title><a id=dl href=/fast/link.bin download>x</a>";
            return write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
        }
        if let Some(html) = tabs::page(&path).or_else(|| find_history::page(&path)) {
            return write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
                html.len()
            );
        }
        if let Some(name) = path.strip_prefix("/bookmarks/") {
            return bookmarks::serve(stream, name);
        }
        if path.starts_with("/extensions/") {
            let body = extensions::serve(&path);
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len())?;
            return stream.write_all(&body);
        }
        if path.starts_with("/settings/") {
            let (status, kind, body) = match settings::serve(&path) {
                Some((kind, body)) => ("200 OK", kind, body),
                None => ("404 Not Found", "text/plain", String::new()),
            };
            return write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Type: {kind}; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
        }
        if let Some(rest) = path.strip_prefix("/page/") {
            return stream.write_all(page::respond(rest, authorization.as_deref()).as_bytes());
        }
        let name = path.rsplit('/').next().unwrap_or_default();
        let fast = path.starts_with("/fast/") || path.starts_with("/missing/");
        let body = content(if fast { FAST_SIZE } else { SLOW_SIZE });
        let resumable = !path.starts_with("/norange/");
        let from = range.filter(|r| resumable && *r < body.len()).unwrap_or(0);
        let status = match (path.starts_with("/missing/"), from) {
            (true, _) => "404 Not Found",
            (_, 0) => "200 OK",
            _ => "206 Partial Content",
        };
        let mut head = format!(
            "HTTP/1.1 {status}\r\nContent-Type: application/octet-stream\r\n\
             Content-Disposition: attachment; filename=\"{name}\"\r\nContent-Length: {}\r\nConnection: close\r\n",
            body.len() - from
        );
        if resumable {
            head += "Accept-Ranges: bytes\r\nETag: \"v1\"\r\n";
        }
        if from > 0 {
            head += &format!("Content-Range: bytes {from}-{}/{}\r\n", body.len() - 1, body.len());
        }
        stream.write_all(format!("{head}\r\n").as_bytes())?;
        let end = if path.starts_with("/drop/") && first { DROP_AT } else { body.len() };
        for chunk in body[from.min(end)..end].chunks(CHUNK) {
            stream.write_all(chunk)?;
            if !fast {
                std::thread::sleep(CHUNK_DELAY);
            }
        }
        Ok(())
    }
}

// ---------- 測試 ----------

struct Test {
    proxy: Mutex<EventLoopProxy<UserEvent>>,
    server: Server,
}

/// 視窗整個被別的程式蓋住時，WebKit 會把網頁當成看不見而停止更新，測試就等不到結果。
/// 測試時不管有沒有被蓋住，這樣跑的時候電腦可以照常用。
pub fn ignore_covered(webview: &objc2_web_kit::WKWebView) {
    use objc2::{msg_send, runtime::NSObjectProtocol, sel};
    if webview.respondsToSelector(sel!(_setWindowOcclusionDetectionEnabled:)) {
        // SAFETY: 確認過有這個方法，參數是 BOOL、沒有回傳值
        let _: () = unsafe { msg_send![webview, _setWindowOcclusionDetectionEnabled: false] };
    }
}

impl Test {
    /// 在主迴圈對作用中的視窗執行 `job`，等它的結果。
    fn on<R: Send + 'static>(&self, job: impl FnOnce(&mut Browser) -> R + Send + 'static) -> R {
        self.app(|a| job(a.active()))
    }

    /// 和 `on` 一樣，但拿到的是整個程式（所有視窗）。
    fn app<R: Send + 'static>(&self, job: impl FnOnce(&mut App) -> R + Send + 'static) -> R {
        let (tx, rx) = mpsc::channel();
        let job: Job = Box::new(move |a| drop(tx.send(job(a))));
        assert!(self.proxy.lock().unwrap().send_event(UserEvent::SelfTest(job)).is_ok(), "主迴圈已經結束");
        rx.recv_timeout(Duration::from_secs(20)).expect("主迴圈沒有回應")
    }

    fn wait(&self, what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            if start.elapsed() > Duration::from_secs(30) {
                panic!("等不到：{what}\n紀錄：{:#?}\n請求：{:?}\n下載頁：{}", self.records(), self.server.log(), self.page_text());
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn records(&self) -> Vec<Download> {
        self.on(|b| b.downloads.borrow().items.clone())
    }

    /// 某個檔名最新的一筆紀錄
    fn record(&self, name: &str) -> Option<Download> {
        self.records().into_iter().rev().find(|d| d.path.ends_with(name))
    }

    fn state(&self, name: &str) -> Option<DownloadState> {
        self.record(name).map(|d| d.state)
    }

    fn received(&self, name: &str) -> u64 {
        let Some(d) = self.record(name) else { return 0 };
        self.on(move |_| crate::downloads::progress(d.id)).map_or(0, |(received, _)| received)
    }

    fn file(&self, name: &str) -> PathBuf {
        home().join("Downloads").join(name)
    }

    fn wait_state(&self, name: &str, state: DownloadState) {
        self.wait(&format!("{name} 變成 {state:?}"), || self.state(name) == Some(state));
    }

    fn assert_complete(&self, name: &str, size: usize) {
        let d = self.record(name).unwrap();
        assert_eq!(d.path, self.file(name));
        assert_eq!(d.size, size as u64, "{name} 紀錄的大小");
        assert!(std::fs::read(&d.path).unwrap() == content(size), "{name} 的內容不對");
    }

    /// 在目前的分頁（`in_chrome` 時是外框）執行 JavaScript，回傳 JSON 文字。
    fn js(&self, in_chrome: bool, script: &str) -> String {
        self.js_in(script, move |a| {
            let b = a.active();
            if in_chrome { &b.chrome } else { b.active_view().expect("沒有分頁") }
        })
    }

    /// 和 `js` 一樣，但由 `view` 選要在哪個 WebView 執行。
    fn js_in(&self, script: &str, view: impl FnOnce(&mut App) -> &WebView + Send + 'static) -> String {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let script = script.to_string();
        self.app(move |a| {
            let view = view(a);
            let _ = view.evaluate_script_with_callback(&script, move |r| drop(tx.lock().unwrap().send(r)));
        });
        match rx.recv_timeout(Duration::from_secs(20)) {
            // 系統產生的 JSON 會把 `/` 寫成 `\/`，換回來才能和網址比對
            Ok(result) => result.replace("\\/", "/"),
            // 頁面還沒載入完時，wry 會把腳本排隊、丟掉回覆：當成還沒準備好，由呼叫的人重試
            Err(mpsc::RecvTimeoutError::Disconnected) => String::new(),
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("JavaScript 沒有回應"),
        }
    }

    /// 在擴充功能的彈出視窗執行 JavaScript；沒開著就是空的。
    fn js_popup(&self, script: &str) -> String {
        fn find(view: &objc2_app_kit::NSView) -> Option<objc2::rc::Retained<objc2_web_kit::WKWebView>> {
            use objc2::Message;
            if let Some(web) = view.downcast_ref::<objc2_web_kit::WKWebView>() {
                return Some(web.retain());
            }
            view.subviews().iter().find_map(|v| find(&v))
        }
        let (tx, rx) = mpsc::channel();
        let script = script.to_string();
        self.on(move |b| {
            let windows = b.ns_window().childWindows().map(|w| w.to_vec()).unwrap_or_default();
            if let Some(view) = windows.iter().find_map(|w| find(&*w.contentView()?)) {
                crate::page::run_quietly(&view, &script, move |r| drop(tx.send(r)));
            }
        });
        rx.recv_timeout(Duration::from_secs(5)).unwrap_or_default()
    }

    fn page_text(&self) -> String {
        self.js(false, "document.hidden + ' ' + document.body.innerText")
    }

    fn wait_toast(&self, text: &str) {
        self.wait(&format!("提示「{text}」"), || self.js(true, "document.getElementById('toast').textContent").contains(text));
    }

    /// 在新分頁下載，再切到下載項目頁。
    fn download(&self, path: &str) {
        let url = self.server.url(path);
        self.on(move |b| b.new_tab(&url, true));
        let name = path.rsplit('/').next().unwrap().to_string();
        self.wait(&format!("{name} 開始下載"), || self.record(&name).is_some());
        self.on(|b| b.show_page(ui::DOWNLOADS_URL));
    }

    /// 按下載項目頁上某個檔案的按鈕。
    fn click(&self, name: &str, button: &str) {
        let script = format!(
            "(() => {{ const row = [...document.querySelectorAll('.row')].find((r) => r.querySelector('.name').textContent === {name:?});
              const b = row && [...row.querySelectorAll('button')].find((b) => b.textContent === {button:?});
              if (b) b.click(); return !!b; }})()"
        );
        self.wait(&format!("{name} 的「{button}」按鈕"), || self.js(false, &script) == "true");
    }

    fn step(&self, name: &str) {
        println!("[selftest] {name}");
    }

    /// 每一段開始前都回到同樣的狀態：只剩一個（不是私密的）視窗、一個新分頁。
    fn reset(&self) {
        self.on(|_| crate::panels::fake::ON.with(|o| o.set(false)));
        let normal = |a: &App| a.windows.iter().find(|w| !w.is_private()).map(|w| w.window.id());
        if self.app(move |a| normal(a).is_none()) {
            self.on(|b| b.handle_menu(crate::menu::id::NEW_WINDOW));
            self.wait("一般視窗", || self.app(move |a| normal(a).is_some()));
        }
        self.app(move |a| {
            let keep = normal(a);
            let ids: Vec<_> = a.windows.iter().map(|w| w.window.id()).filter(|id| Some(*id) != keep).collect();
            ids.into_iter().for_each(|id| a.close_window(id));
        });
        self.on(|b| {
            b.new_tab(ui::NEWTAB_URL, true);
            let keep = b.tabs[b.active].id;
            while let Some(i) = b.tabs.iter().position(|t| t.id != keep) {
                b.close_tab(i);
            }
        });
    }

    fn run(&self) {
        type Section = (&'static str, fn(&Test));
        let sections: [Section; 22] = [
            ("downloads", Self::downloads),
            ("find_history", find_history::run),
            ("bookmarks", bookmarks::run),
            ("settings", settings::run),
            ("tabs", tabs::run),
            ("weight", weight::run),
            ("page-media", page::media),
            ("page-failures", page::failures),
            ("page-crashes", page::crashes),
            ("page-leaving", page::leaving),
            ("quit", page::quitting),
            ("page-https", page::https),
            ("page-login", page::login),
            ("page-popups", page::popups),
            ("page-context_menu", page::context_menu),
            ("page-saving", page::saving),
            ("windows", windows::run),
            ("private", windows::private),
            ("move_tab", windows::move_tab),
            ("extensions", extensions::run),
            ("bundle", bundle::run),
            // 用到系統的列印，卡住時不影響其他段落
            ("page-printing", page::printing),
        ];
        let only = std::env::var("LUMEN_SELFTEST").unwrap_or_default();
        // 要連真的商店和網站，結果會跟著它們變，所以指名才跑
        let real: Section = ("real_extensions", extensions::real);
        let picked = |name: &str, n: &str| n == name || name.split('-').next() == Some(n);
        // 打錯名字時不能一段都沒跑就說通過
        for n in only.split(',').filter(|n| !n.is_empty() && *n != real.0) {
            if !sections.iter().any(|(name, _)| picked(name, n)) {
                eprintln!("[selftest] 沒有「{n}」這一段");
                std::process::exit(1);
            }
        }
        let sections = sections.into_iter().chain((only == real.0).then_some(real));
        let mut failed = Vec::new();
        for (name, section) in sections {
            if !only.is_empty() && !only.split(',').any(|n| picked(name, n)) {
                continue;
            }
            println!("[selftest] ===== {name}");
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.reset();
                section(self);
            }));
            if result.is_err() {
                failed.push(name);
            }
        }
        if !failed.is_empty() {
            eprintln!("[selftest] 沒通過的段落：{}", failed.join("、"));
            std::process::exit(1);
        }
        self.reset();
        self.quit();
        eprintln!("[selftest] 結束的流程沒有通過");
        std::process::exit(1);
    }

    fn downloads(&self) {
        use DownloadState::*;

        self.step("下載附件，內容、大小、提示都正確；同名檔案加編號");
        self.download("/fast/a.bin");
        self.wait_state("a.bin", Done);
        self.assert_complete("a.bin", FAST_SIZE);
        self.wait_toast("下載完成：a.bin");
        let url = self.server.url("/fast/a.bin");
        self.on(move |b| b.new_tab(&url, true));
        self.wait_state("a (1).bin", Done);
        self.assert_complete("a (1).bin", FAST_SIZE);

        self.step("網頁裡的 <a download>");
        let url = self.server.url("/page");
        self.on(move |b| b.new_tab(&url, true));
        self.wait("網頁載入", || self.js(false, "!!document.getElementById('dl')") == "true");
        self.js(false, "document.getElementById('dl').click()");
        self.wait_state("link.bin", Done);
        self.assert_complete("link.bin", FAST_SIZE);

        self.step("暫停、繼續：接著下載，不是重來");
        self.download("/slow/pause.bin");
        self.wait("收到 2 MB", || self.received("pause.bin") > 2 << 20);
        self.click("pause.bin", "暫停");
        self.wait_state("pause.bin", Paused);
        let paused_at = self.received("pause.bin");
        assert!(paused_at > 0 && paused_at < SLOW_SIZE as u64, "暫停時收到 {paused_at}");
        std::thread::sleep(Duration::from_secs(1));
        assert_eq!(self.received("pause.bin"), paused_at, "暫停後還在下載");
        self.click("pause.bin", "繼續");
        self.wait_state("pause.bin", Done);
        self.assert_complete("pause.bin", SLOW_SIZE);
        let requests = self.server.requests("/slow/pause.bin");
        assert!(matches!(requests[..], [None, Some(from)] if from > 0), "續傳的請求：{requests:?}");

        self.step("連線中斷後繼續");
        self.download("/drop/drop.bin");
        self.wait_state("drop.bin", Failed);
        self.click("drop.bin", "繼續");
        self.wait_state("drop.bin", Done);
        self.assert_complete("drop.bin", SLOW_SIZE);

        self.step("取消會刪掉半成品，再重新下載");
        self.download("/slow/cancel.bin");
        self.wait("收到 1 MB", || self.received("cancel.bin") > 1 << 20);
        self.click("cancel.bin", "取消");
        self.wait_state("cancel.bin", Canceled);
        self.wait("半成品刪掉", || !self.file("cancel.bin").exists());
        let old = self.record("cancel.bin").unwrap().id;
        self.click("cancel.bin", "重新下載");
        self.wait_state("cancel.bin", Done);
        self.assert_complete("cancel.bin", SLOW_SIZE);
        assert!(self.records().iter().all(|d| d.id != old), "原本那筆應該被取代");

        self.step("暫停後取消也會刪掉半成品");
        self.download("/slow/both.bin");
        self.wait("收到 1 MB", || self.received("both.bin") > 1 << 20);
        self.click("both.bin", "暫停");
        self.wait_state("both.bin", Paused);
        self.click("both.bin", "取消");
        self.wait_state("both.bin", Canceled);
        self.wait("半成品刪掉", || !self.file("both.bin").exists());

        self.step("不支援續傳的不能暫停；關掉開始下載的分頁不影響");
        self.download("/norange/tab.bin");
        let id = self.record("tab.bin").unwrap().id;
        assert!(!self.on(move |_| crate::downloads::can_pause_now(id)), "不該提供暫停");
        let origin = self.server.url("");
        self.on(move |b| {
            // 只留下載項目頁
            while let Some(i) = b.tabs.iter().position(|t| t.url != ui::DOWNLOADS_URL) {
                b.close_tab(i);
            }
            assert!(b.tabs.iter().all(|t| !t.url.starts_with(&origin)));
        });
        assert_eq!(self.state("tab.bin"), Some(Active));
        self.wait_state("tab.bin", Done);
        self.assert_complete("tab.bin", SLOW_SIZE);

        self.step("404 不會存成檔案");
        let before = self.records().len();
        let url = self.server.url("/missing/none.bin");
        self.on(move |b| b.new_tab(&url, true));
        self.wait_toast("404");
        assert_eq!(self.records().len(), before);
        assert!(!self.file("none.bin").exists());
    }

    /// 最後一段：還有下載時結束要先確認，按「結束」後程式以結束碼 0 結束，不會回來。
    fn quit(&self) {
        self.step("還有下載時，結束前先確認");
        self.download("/slow/quit.bin");
        self.on(|b| b.request_quit());
        let answer = |code| {
            self.wait("確認視窗", || self.on(|b| b.ns_window().attachedSheet().is_some()));
            self.on(move |b| {
                assert!(dialogs::confirming_quit_on(b.ns_window()) && !b.quitting.get());
                let window = b.ns_window();
                window.endSheet_returnCode(&window.attachedSheet().unwrap(), code);
            });
        };
        answer(NSAlertSecondButtonReturn); // 繼續下載
        self.wait("確認視窗關掉", || !self.on(|_| dialogs::is_open_for(|_| true)));
        std::thread::sleep(Duration::from_millis(500));
        assert!(!self.on(|b| b.quitting.get()), "選了繼續下載卻結束了");
        assert_eq!(self.state("quit.bin"), Some(DownloadState::Active));
        self.step("暫停的下載也會中斷，讓 AppKit 真的要求結束，取消後仍可操作");
        self.click("quit.bin", "暫停");
        self.wait_state("quit.bin", DownloadState::Paused);
        let system_quit = || self.on(|_| {
            use objc2::{MainThreadMarker, msg_send, sel};
            use objc2_app_kit::NSApplication;
            let app = NSApplication::sharedApplication(MainThreadMarker::new().unwrap());
            // 等 tao 先離開這次事件回呼，才能在 AppKit 等待答案時繼續處理事件。
            unsafe {
                let _: () = msg_send![&*app, performSelector: sel!(terminate:),
                    withObject: std::ptr::null::<objc2::runtime::AnyObject>(), afterDelay: 0.0f64];
            }
        });
        system_quit();
        answer(NSAlertSecondButtonReturn);
        self.wait("取消系統結束", || !self.on(|b| b.checking_quit()));
        assert_eq!(self.state("quit.bin"), Some(DownloadState::Paused));
        assert!(!self.on(|b| b.quitting.get()));
        self.step("再次要求系統結束，這次同意");
        system_quit();
        self.wait("系統結束前的下載提醒", || self.on(|b| dialogs::confirming_quit_on(b.ns_window())));
        println!("[selftest] 全部通過，結束 Lumen");
        answer(NSAlertFirstButtonReturn);
        // 正常的話程式在這之前就結束了（結束碼 0）
        std::thread::sleep(Duration::from_secs(10));
        panic!("按了結束，但 Lumen 沒有結束");
    }
}
