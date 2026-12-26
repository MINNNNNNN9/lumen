//! 網頁和瀏覽器之間的事：網頁要用相機或麥克風、打不開、當掉。
//! 離開和關閉在 leaving.rs。
//!
//! WebKit 的回呼（dialogs.rs 的 UI delegate、navigation.rs 的 navigation delegate）進到這裡，整理成 [`Event`] 送回主迴圈，
//! 由網頁所屬的視窗（下面的 `impl Browser`）決定怎麼做。要使用者回答的，用
//! `dialogs::question` 登記，規則和網頁的對話框一樣：只有正在看的分頁可以問，一次一個。

use crate::dialogs::{self, Reply};
use crate::siteprompts::{self, already_refused};
use crate::store::MediaGrants;
use crate::{Browser, errorpage, host_of, leaving, login, menu, navigation, output, tabs, ui};
use block2::RcBlock;
use muda::{Menu, MenuItem, PredefinedMenuItem};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObjectProtocol};
use objc2::{MainThreadMarker, msg_send, sel};
use objc2_app_kit::{NSAlert, NSAlertStyle, NSTextField};
use objc2_foundation::{NSError, NSString, NSURL};
use objc2_web_kit::{
    WKFrameInfo, WKMediaCaptureState, WKMediaCaptureType, WKPermissionDecision, WKSecurityOrigin, WKWebView,
};
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tao::window::WindowId;
use wry::WebViewExtMacOS;

/// 事件是哪個分頁的
#[derive(Clone, Copy)]
pub enum Source {
    Tab(u64),
    /// WKWebView 的位址
    WebView(usize),
    /// 不是分頁，是這個視窗的外框（分頁列和工具列）
    Chrome(WindowId),
}

pub struct Event {
    pub source: Source,
    pub what: What,
}

pub enum What {
    /// 網頁要用相機或麥克風。`id` 是 `dialogs::question` 的編號，一定要回覆
    Media { id: u64, ask: MediaAsk },
    MediaAnswered { ask: MediaAsk, reply: Option<Reply> },
    /// 開始或停止使用相機、麥克風
    Capture,
    /// 網頁要開這種 Lumen 不會開的網址
    Unsupported { scheme: String },
    /// 打不開，而且沒辦法顯示錯誤頁
    LoadFailed { url: String, title: &'static str },
    /// 按了錯誤頁上的「重試」
    Retry,
    /// 網頁的行程意外結束
    Crashed,
    /// 在右鍵選單選了搜尋選取的文字
    Search { text: String },
    /// 網頁自己呼叫了 `print()`
    Print,
    /// 列印結束，或在面板按了取消
    Printed { printed: bool },
    /// 使用者選好網頁要存到哪裡
    SaveTo { path: PathBuf },
    Saved { path: PathBuf, error: Option<String> },
    /// 網站要求登入。`id` 一定要回覆
    Login { id: u64, ask: login::Ask },
    LoginAnswered { canceled: bool },
    /// 網頁在離開前要確認（`beforeunload`）。`id` 一定要回覆
    Leave { id: u64 },
    LeaveAnswered { reply: Option<Reply> },
    /// WebKit 說這個分頁可以關了，或網頁自己呼叫了 `window.close()`
    Closed,
    /// 使用者要關的分頁，網頁那邊確定沒有要問，或太久沒有回應
    CloseNow { since: Instant },
}

#[derive(Clone)]
pub struct MediaAsk {
    /// 要使用裝置的網站（可能是內嵌的）
    pub origin: String,
    /// 內嵌時外層頁面的網站；不是內嵌的就是空的
    pub top: String,
    pub camera: bool,
    pub microphone: bool,
}

/// 每個分頁自己的狀態
#[derive(Default)]
pub struct TabState {
    /// 使用者在這個網站上拒絕過的 (要用的網站, 相機, 麥克風)
    media_denied: Vec<(String, bool, bool)>,
    /// 畫面上是 Lumen 的錯誤頁，不是網站的內容
    pub failed: bool,
    /// 當掉的網頁原本的瀏覽狀態。說明頁會蓋掉「下一頁」，重新載入時要用這個還原
    pub crashed: Option<tabs::State>,
    pub leaving: leaving::State,
    pub login: login::State,
    pub output: output::State,
}

/// 回傳 false 表示送不出去（事件迴圈已結束）
type Callback = Box<dyn Fn(Event) -> bool>;

thread_local! {
    static CALLBACK: RefCell<Option<Callback>> = const { RefCell::new(None) };
}

/// 啟動時呼叫一次，設定怎麼把事件交給主迴圈。
pub fn init(callback: impl Fn(Event) -> bool + 'static) {
    CALLBACK.with(|c| *c.borrow_mut() = Some(Box::new(callback)));
}

pub fn send(webview: &WKWebView, what: What) -> bool {
    emit(Source::WebView(address(webview)), what)
}

pub fn emit(source: Source, what: What) -> bool {
    CALLBACK.with(|c| c.borrow().as_ref().is_some_and(|callback| callback(Event { source, what })))
}

pub fn address(webview: &WKWebView) -> usize {
    webview as *const WKWebView as usize
}

/// 送出一個要使用者回答的問題；送不出去就當成沒回答，WebKit 才不會一直等。
pub fn ask(webview: &WKWebView, id: u64, what: What) {
    if !send(webview, what) {
        dialogs::reply(id, None);
    }
}

/// 分頁要去 `url`（包括內嵌框架），回傳可不可以。錯誤頁沒有腳本，「重試」是一個特別的連結，
/// 在這裡攔下來。別的網頁也可以連到它，所以真的在顯示錯誤頁時才理會。
pub fn allow_navigation(tab: u64, url: &str) -> bool {
    let retry = url == errorpage::RETRY_URL;
    if retry {
        emit(Source::Tab(tab), What::Retry);
    }
    !retry
}

/// 網頁的行程意外結束了。wry 接走這個通知，所以 WebKit 不會自己重新載入，
/// 我們不處理的話畫面就一直是空白的。
pub fn crashed(source: Source) {
    emit(source, What::Crashed);
}

/// 在網頁裡執行腳本，但不算使用者操作，`done` 拿到 JSON 文字。一般的執行方式會讓網頁以為
/// 使用者按過它了，那它就能攔住使用者離開、自己開新視窗。`script` 要是一個運算式。
pub fn run_quietly(webview: &WKWebView, script: &str, done: impl Fn(String) + 'static) {
    let script = text(&format!("JSON.stringify({script})"));
    let done = RcBlock::new(move |value: *mut AnyObject, _error: *mut NSError| {
        let value = unsafe { value.as_ref() }.and_then(|v| v.downcast_ref::<NSString>());
        done(value.map(|v| v.to_string()).unwrap_or_default());
    });
    unsafe {
        if webview.respondsToSelector(sel!(_evaluateJavaScriptWithoutUserGesture:completionHandler:)) {
            let _: () = msg_send![
                webview,
                _evaluateJavaScriptWithoutUserGesture: &*script,
                completionHandler: &*done
            ];
        } else {
            webview.evaluateJavaScript_completionHandler(&script, Some(&done));
        }
    }
}

// ---------- 相機和麥克風 ----------

fn origin_of(origin: &WKSecurityOrigin) -> Option<String> {
    let (scheme, host, port) = unsafe { (origin.protocol(), origin.host(), origin.port()) };
    siteprompts::origin(&scheme.to_string(), &host.to_string(), u16::try_from(port).ok())
}

pub fn page_origin(webview: &WKWebView) -> Option<String> {
    let url = unsafe { webview.URL() }?;
    let port = url.port().and_then(|p| u16::try_from(p.integerValue()).ok());
    siteprompts::origin(&url.scheme()?.to_string(), &url.host()?.to_string(), port)
}

/// 由 UI delegate 呼叫。沒有這一段的話 wry 會一律允許，任何網頁都能直接打開相機。
pub fn media_requested(
    webview: &WKWebView,
    top: &WKSecurityOrigin,
    frame: &WKFrameInfo,
    devices: WKMediaCaptureType,
    done: RcBlock<dyn Fn(WKPermissionDecision)>,
) {
    let deny = || done.call((WKPermissionDecision::Deny,));
    let asking = unsafe { frame.securityOrigin() };
    let Some(origin) = origin_of(&asking) else { return deny() };
    let top = if unsafe { frame.isMainFrame() } {
        String::new()
    } else {
        // WebKit 給的 `top` 是外層頁面的來源（文件沒寫清楚），和網址列不一致時以網址列為準：
        // 使用者看到的是那個。都不知道外層是誰就不要讓它用。
        match origin_of(top).filter(|t| *t != origin).or_else(|| page_origin(webview)) {
            // 同一個網站自己嵌自己，和頁面本身一樣
            Some(top) if top == origin => String::new(),
            Some(top) => top,
            None => return deny(),
        }
    };
    // 其他（以後才有的）種類當成兩個都要
    let ask_for = MediaAsk {
        camera: devices != WKMediaCaptureType::Microphone,
        microphone: devices != WKMediaCaptureType::Camera,
        origin,
        top,
    };
    let secure = |origin: &str| siteprompts::is_secure(origin);
    if !secure(&ask_for.origin) || !(ask_for.top.is_empty() || secure(&ask_for.top)) {
        return deny();
    }
    let id = dialogs::question(move |reply| {
        let allowed = reply.is_some_and(|r| r.button != DENY);
        done.call((if allowed { WKPermissionDecision::Grant } else { WKPermissionDecision::Deny },));
    });
    ask(webview, id, What::Media { id, ask: ask_for });
}

/// 由 UI delegate 呼叫：網頁開始或停止使用相機、麥克風了。
pub fn capture_changed(webview: &WKWebView) {
    send(webview, What::Capture);
}

/// 相機權限對話框的按鈕順序
const ALLOW_ONCE: usize = 0;
const ALLOW_ALWAYS: usize = 1;
const DENY: usize = 2;

/// 網頁現在用著哪些裝置（靜音也算，它隨時可以恢復）：(相機, 麥克風)
pub fn capturing(webview: &WKWebView) -> (bool, bool) {
    let (camera, microphone) = unsafe { (webview.cameraCaptureState(), webview.microphoneCaptureState()) };
    (camera != WKMediaCaptureState::None, microphone != WKMediaCaptureState::None)
}

fn stop_capture(webview: &WKWebView, camera: bool, microphone: bool) {
    unsafe {
        if camera {
            webview.setCameraCaptureState_completionHandler(WKMediaCaptureState::None, None);
        }
        if microphone {
            webview.setMicrophoneCaptureState_completionHandler(WKMediaCaptureState::None, None);
        }
    }
}

// ---------- 視窗怎麼處理 ----------

pub fn text(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

pub const ESC: &str = "\u{1b}";

impl Browser {
    pub fn handle_page(&mut self, event: Event) {
        let found = match event.source {
            Source::Tab(id) => self.tab_index(id),
            Source::WebView(ptr) => self.tab_by_webview(ptr),
            Source::Chrome(_) => None,
        };
        match event.what {
            What::Media { id, ask } => match found {
                Some(i) => self.ask_media(i, id, ask),
                None => dialogs::reply(id, None),
            },
            What::MediaAnswered { ask, reply } => {
                if let Some(i) = found {
                    self.media_answered(i, ask, reply);
                }
            }
            What::Capture => self.sync(),
            What::Unsupported { scheme } => {
                self.load_ended();
                if found == Some(self.active) {
                    self.toast(&format!("Lumen 沒辦法開啟「{scheme}:」開頭的連結"), None);
                }
            }
            What::LoadFailed { url, title } => {
                self.load_ended();
                if found == Some(self.active) {
                    self.toast(&format!("{title}：{}", host_of(&url)), None);
                }
            }
            What::Crashed => match (event.source, found) {
                (Source::Chrome(_), _) => self.chrome_crashed(),
                (_, Some(i)) => self.tab_crashed(i),
                _ => {}
            },
            What::Search { text } => {
                if found.is_some() {
                    self.search_selected(&text);
                }
            }
            What::Print => {
                if let Source::WebView(webview) = event.source {
                    self.page_prints(found, webview);
                }
            }
            What::Printed { printed } => {
                if let Some(i) = found {
                    self.print_ended(i, printed);
                }
            }
            What::SaveTo { path } => self.save_page_to(found, path),
            What::Saved { path, error } => self.page_saved(&path, error),
            What::Login { id, ask } => match found {
                Some(i) => self.ask_login(i, id, ask),
                None => dialogs::reply(id, None),
            },
            What::LoginAnswered { canceled } => {
                if let Some(i) = found {
                    self.login_answered(i, canceled);
                }
            }
            What::Leave { id } => match found {
                Some(i) => self.ask_leave(i, id),
                None => dialogs::reply(id, None),
            },
            What::LeaveAnswered { reply } => match found {
                Some(i) => self.leave_answered(i, reply),
                None => self.ask_next(),
            },
            What::Closed => {
                if let Some(i) = found {
                    self.page_closed(i);
                }
            }
            What::CloseNow { since } => {
                if let Some(i) = found {
                    self.close_now(i, since);
                }
            }
            What::Retry => {
                if let Some(i) = found.filter(|i| self.tabs[*i].page.failed) {
                    self.reload_tab(i, false);
                }
            }
        }
    }

    /// 換到別的網站了，之前對這個網站做的決定不再適用。
    pub fn site_changed(&mut self, idx: usize) {
        let page = &mut self.tabs[idx].page;
        page.media_denied.clear();
        page.leaving.site_changed();
    }

    /// 開出一個 Lumen 問的問題，使用者回答後送出 `answered` 給的事件。
    pub fn show_question(
        &self,
        idx: usize,
        id: u64,
        webview: &WKWebView,
        alert: Retained<NSAlert>,
        fields: Vec<Retained<NSTextField>>,
        answered: impl Fn(Option<Reply>) -> What + 'static,
    ) {
        let (tab, proxy) = (self.tabs[idx].id, self.proxy.clone());
        dialogs::show_question(self.ns_window(), id, address(webview), alert, fields, move |reply| {
            let event = Event { source: Source::Tab(tab), what: answered(reply) };
            let _ = proxy.send_event(crate::UserEvent::Page(event));
        });
    }

    /// 正在看的分頁當掉時說明原因，讓使用者自己決定要不要重新載入：自動載入的話，
    /// 一打開就當掉的網頁會一直重來。沒在看的分頁先放掉，切過去時才重新載入。
    fn tab_crashed(&mut self, idx: usize) {
        let Some(webview) = self.tabs[idx].view.as_ref().map(|v| v.webview()) else { return };
        dialogs::close_for(address(&webview), self.ns_window());
        // 本來就要關的，不用再說明了
        if self.tabs[idx].page.leaving.closing() {
            return self.agreed(idx);
        }
        if idx != self.active {
            return self.discard_tab(idx);
        }
        let tab = &mut self.tabs[idx];
        tab.loading = false;
        tab.page.crashed = tabs::state_of(tab);
        let shown = NSURL::URLWithString(&text(&tab.url))
            .is_some_and(|url| navigation::show(&webview, &errorpage::crashed(&tab.url), &url));
        if !shown {
            self.toast("這個網頁當掉了，按重新載入可以恢復", None);
        }
        self.sync();
    }

    /// 畫面上是當掉或打不開的說明頁時，重新載入要換一個 WebView、還原瀏覽狀態（當掉的是當掉前的）。
    /// 直接重新載入的話，WebKit 會多記一筆，按上一頁又回到同一個網頁。回傳是不是這種情況。
    pub fn revive(&mut self, idx: usize) -> bool {
        let tab = &self.tabs[idx];
        if tab.page.crashed.is_none() && !tab.page.failed {
            return false;
        }
        let Some(state) = tabs::state_of(tab) else { return false };
        self.tabs[idx].page.crashed = None;
        self.discard_tab(idx);
        self.tabs[idx].page.failed = false;
        self.tabs[idx].state = Some(state);
        if idx == self.active {
            self.select(idx);
        }
        true
    }

    /// 外框當掉就沒有分頁列和工具列了，所以自動載入回來；短時間內一直當掉就不再試。
    fn chrome_crashed(&mut self) {
        self.chrome_crashes.retain(|at| at.elapsed() < Duration::from_secs(60));
        if self.chrome_crashes.len() >= 3 {
            eprintln!("[page] 外框一直當掉，不再重新載入");
            return;
        }
        self.chrome_crashes.push(Instant::now());
        // 載入好之後外框會送 `ready`，內容在那時更新
        let _ = self.chrome.load_url(ui::CHROME_URL);
    }

    /// 載入停了但沒有換頁：轉圈圈停下來，網址列回到畫面上這一頁的網址。
    pub fn load_ended(&mut self) {
        self.refresh_loading();
        self.sync();
    }

    /// 使用者主動重新載入或到別的地方：之前拒絕過的可以再問一次。網頁自己重新載入不算，
    /// 否則它重載一次就能再煩一次。
    pub fn forget_refusals(&mut self, idx: usize) {
        if let Some(tab) = self.tabs.get_mut(idx) {
            tab.page.media_denied.clear();
            tab.page.login = Default::default();
            tab.page.output.forgive();
        }
    }

    /// 目前分頁的 WKWebView 能不能跳出 Lumen 的問題：正在看，而且畫面上沒有別的對話框。
    pub fn can_ask(&self, idx: usize) -> bool {
        let ours = |webview| self.tab_by_webview(webview).is_some();
        idx == self.active && !dialogs::is_open_for(ours) && !output::is_printing_for(ours)
    }

    /// 私密視窗只看自己記得的：設定檔裡允許過的網站，不代表願意在私密視窗裡給它看。
    fn with_grants<R>(&self, read: impl FnOnce(&MediaGrants) -> R) -> R {
        match &self.factory.private {
            Some(private) => read(&private.media.borrow()),
            None => read(&self.settings.borrow().media_grants),
        }
    }

    fn change_grants(&self, change: impl FnOnce(&mut MediaGrants)) {
        match &self.factory.private {
            Some(private) => change(&mut private.media.borrow_mut()),
            None => {
                let mut settings = self.settings.borrow_mut();
                change(&mut settings.media_grants);
                settings.save();
            }
        }
    }

    fn ask_media(&mut self, idx: usize, id: u64, ask: MediaAsk) {
        let page = &self.tabs[idx].page;
        let refused = page
            .media_denied
            .iter()
            .any(|(origin, camera, mic)| *origin == ask.origin && already_refused((*camera, *mic), ask.camera, ask.microphone));
        // 背景分頁一律不行，之前允許過的也一樣：不能在使用者沒在看的時候打開相機
        if refused || idx != self.active {
            return dialogs::reply(id, None);
        }
        if self.with_grants(|g| g.allowed(&ask.origin, &ask.top, ask.camera, ask.microphone)) {
            return dialogs::reply(id, Some(Reply { button: ALLOW_ONCE, ..Reply::default() }));
        }
        let (true, Some(mtm), Some(view)) = (self.can_ask(idx), MainThreadMarker::new(), &self.tabs[idx].view) else {
            return dialogs::reply(id, None);
        };
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&text(&siteprompts::media_title(&ask.origin, &ask.top, ask.camera, ask.microphone)));
        alert.setInformativeText(&text(
            "「允許一次」到離開或重新載入這個網頁為止。使用中時網址列會有圖示，按下去可以停止。",
        ));
        // 不設預設按鈕：使用者正在打字時跳出來，按到 Return 不能變成允許
        alert.addButtonWithTitle(&text("允許一次")).setKeyEquivalent(&text(""));
        alert.addButtonWithTitle(&text("永遠允許"));
        alert.addButtonWithTitle(&text("不允許")).setKeyEquivalent(&text(ESC));
        alert.setAlertStyle(NSAlertStyle::Informational);
        self.show_question(idx, id, &view.webview(), alert, Vec::new(), move |reply| What::MediaAnswered {
            ask: ask.clone(),
            reply,
        });
    }

    fn media_answered(&mut self, idx: usize, ask: MediaAsk, reply: Option<Reply>) {
        match reply.map(|r| r.button) {
            Some(ALLOW_ALWAYS) => {
                self.change_grants(|g| g.allow(&ask.origin, &ask.top, ask.camera, ask.microphone));
            }
            Some(DENY) => {
                self.toast(
                    &format!("沒有允許使用{}（按重新載入可以再決定）", siteprompts::devices(ask.camera, ask.microphone)),
                    None,
                );
                self.tabs[idx].page.media_denied.push((ask.origin, ask.camera, ask.microphone));
            }
            // 允許一次，或還沒回答就切走了
            _ => {}
        }
    }

    /// 給外框的：分頁正在使用 (相機, 麥克風)。
    pub fn capture_state(&self, idx: usize) -> (bool, bool) {
        self.tabs.get(idx).and_then(|t| t.view.as_ref()).map_or((false, false), |v| capturing(&v.webview()))
    }

    /// 按網址列上的相機圖示：可以停止使用，也可以收回「永遠允許」。
    pub fn show_capture_menu(&self, x: f64, y: f64) {
        let (camera, microphone) = self.capture_state(self.active);
        let Some(origin) = self.active_view().and_then(|v| page_origin(&v.webview())) else { return };
        let menu = Menu::new();
        let item = |id: &str, label: &str| MenuItem::with_id(id, label, true, None);
        menu.append(&MenuItem::new(
            format!("{} 正在使用{}", siteprompts::display(&origin), siteprompts::devices(camera, microphone)),
            false,
            None,
        ))
        .ok();
        menu.append(&PredefinedMenuItem::separator()).ok();
        if camera {
            menu.append(&item(menu::id::CAPTURE_STOP_CAMERA, "停止使用相機")).ok();
        }
        if microphone {
            menu.append(&item(menu::id::CAPTURE_STOP_MIC, "停止使用麥克風")).ok();
        }
        if self.with_grants(|g| g.list().iter().any(|g| g.origin == origin || g.top == origin)) {
            menu.append(&item(menu::id::CAPTURE_FORGET, "停止，下次使用要先問我")).ok();
        }
        self.popup(&menu, x, y);
    }

    pub fn handle_capture_menu(&mut self, id: &str) {
        let Some(webview) = self.active_view().map(|v| v.webview()) else { return };
        match id {
            menu::id::CAPTURE_STOP_CAMERA => stop_capture(&webview, true, false),
            menu::id::CAPTURE_STOP_MIC => stop_capture(&webview, false, true),
            menu::id::CAPTURE_FORGET => {
                stop_capture(&webview, true, true);
                let Some(origin) = page_origin(&webview) else { return };
                self.change_grants(|grants| {
                    let related: Vec<_> =
                        grants.list().iter().filter(|g| g.origin == origin || g.top == origin).cloned().collect();
                    for grant in related {
                        grants.remove(&grant.origin, &grant.top);
                    }
                });
            }
            _ => {}
        }
    }
}
