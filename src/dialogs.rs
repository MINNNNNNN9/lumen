//! 網頁的 `alert()`、`confirm()`、`prompt()`。
//!
//! wry 的 UI delegate 沒有實作這三個對話框，WebKit 的預設行為是什麼都不顯示、
//! `confirm` 一律回 false，用它問「確定要刪除嗎？」的網站就會按了沒反應。
//! 這裡在 wry 的 delegate 外面包一層代理：對話框由我們處理，其他方法
//! （網頁開新視窗、選檔案、相機／麥克風權限）原封不動轉給 wry。
//!
//! 對話框用附在視窗上的表單（sheet）顯示，標題一定帶發出對話框的網站，
//! 讓使用者分得出這是網頁說的話，不是 Lumen 說的。
//!
//! Lumen 自己要問使用者的問題（網站要用相機、離開頁面、登入網站）用 [`question`] 和
//! [`show_question`]，和網頁的對話框排在一起：一個視窗一次一個，切走分頁就收掉。
//! 要不要問、問什麼、回答之後做什麼在 page.rs。

use crate::{context_menu, leaving, output, page};
use block2::{DynBlock, RcBlock};
use objc2::ffi::{OBJC_ASSOCIATION_RETAIN_NONATOMIC, objc_setAssociatedObject};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSMenu, NSModalResponse, NSModalResponseAbort, NSTextField, NSWindow,
};
use objc2_foundation::{NSPoint, NSRect, NSSize, NSString};
use objc2_web_kit::{
    WKFrameInfo, WKMediaCaptureType, WKPermissionDecision, WKSecurityOrigin, WKUIDelegate, WKWebView,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;

/// 訊息太長會讓對話框高過螢幕、按鈕按不到，所以只顯示前面這麼多字、這麼多行
const MAX_MESSAGE_CHARS: usize = 1500;
const MAX_MESSAGE_LINES: usize = 30;

pub enum Kind {
    Alert,
    Confirm,
    Prompt { default: String },
}

/// 網頁要求顯示的對話框。一定要用 [`present`] 或 [`answer`] 回覆，網頁的腳本才會繼續跑。
pub struct Request {
    pub id: u64,
    /// 發出對話框的 WKWebView 位址，用來找出是哪個分頁
    pub webview: usize,
    /// 發出對話框的框架來源（可能是內嵌的 iframe），由 WebKit 回報
    pub host: String,
    /// 對話框來自內嵌框架時，外層頁面的主機；來自頁面本身時是 None
    pub embedded_in: Option<String>,
    pub message: String,
    pub kind: Kind,
}

/// WebKit 等著被呼叫的回覆。每個只能呼叫一次，而且不能沒呼叫就丟掉（WebKit 會丟例外）。
enum Pending {
    Alert(RcBlock<dyn Fn()>),
    Confirm(RcBlock<dyn Fn(Bool)>),
    Prompt(RcBlock<dyn Fn(*mut NSString)>),
    /// Lumen 自己問的問題，見 [`question`]
    Question(Box<dyn FnOnce(Option<Reply>)>),
}

/// 使用者對 [`question`] 的回答
#[derive(Clone, Default)]
pub struct Reply {
    /// 按了第幾個按鈕，從 0 起算
    pub button: usize,
    /// 有沒有勾表單下方的核取方塊
    pub checked: bool,
    /// 輸入欄的內容，順序和表單一樣
    pub fields: Vec<String>,
}

/// 回傳 false 表示請求送不出去（事件迴圈已結束）
type Callback = Box<dyn Fn(Request) -> bool>;

thread_local! {
    static CALLBACK: RefCell<Option<Callback>> = const { RefCell::new(None) };
    static PENDING: RefCell<HashMap<u64, Pending>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
    /// 畫面上（或排隊中）的對話框：(編號, 所屬 WKWebView 位址, 提示視窗)
    static OPEN: RefCell<Vec<(u64, usize, Retained<NSAlert>)>> = const { RefCell::new(Vec::new()) };
}

thread_local! {
    /// 「還有下載在進行，確定要結束嗎？」開在哪個視窗上（NSWindow 的位址）；0 表示沒開
    static QUIT_OPEN: Cell<usize> = const { Cell::new(0) };
}

/// 關聯物件用的鍵，只看位址
static PROXY_KEY: u8 = 0;

pub struct ProxyIvars {
    /// wry 原本的 UI delegate
    inner: Option<Retained<AnyObject>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenUIDelegate"]
    #[ivars = ProxyIvars]
    struct Proxy;

    unsafe impl NSObjectProtocol for Proxy {}

    impl Proxy {
        // WebKit 在設定 delegate 時就問好「有沒有實作某個方法」，所以 wry 有實作的
        // 這裡也要答有，之後呼叫時再由 forwardingTargetForSelector 轉過去。
        #[unsafe(method(respondsToSelector:))]
        fn responds_to(&self, sel: Sel) -> bool {
            let own: bool = unsafe { msg_send![super(self), respondsToSelector: sel] };
            own || self
                .ivars()
                .inner
                .as_ref()
                .is_some_and(|inner| unsafe { msg_send![&**inner, respondsToSelector: sel] })
        }

        #[unsafe(method(forwardingTargetForSelector:))]
        fn forwarding_target(&self, _sel: Sel) -> *mut AnyObject {
            match &self.ivars().inner {
                Some(inner) => Retained::as_ptr(inner) as *mut AnyObject,
                None => std::ptr::null_mut(),
            }
        }
    }

    unsafe impl WKUIDelegate for Proxy {
        #[unsafe(method(webView:runJavaScriptAlertPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn alert(&self, web_view: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &DynBlock<dyn Fn()>) {
            ask(web_view, frame, message, Kind::Alert, Pending::Alert(done.copy()));
        }

        #[unsafe(method(webView:runJavaScriptConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn confirm(&self, web_view: &WKWebView, message: &NSString, frame: &WKFrameInfo, done: &DynBlock<dyn Fn(Bool)>) {
            ask(web_view, frame, message, Kind::Confirm, Pending::Confirm(done.copy()));
        }

        #[unsafe(method(webView:runJavaScriptTextInputPanelWithPrompt:defaultText:initiatedByFrame:completionHandler:))]
        fn prompt(
            &self,
            web_view: &WKWebView,
            message: &NSString,
            default_text: Option<&NSString>,
            frame: &WKFrameInfo,
            done: &DynBlock<dyn Fn(*mut NSString)>,
        ) {
            let default = default_text.map(|t| t.to_string()).unwrap_or_default();
            ask(web_view, frame, message, Kind::Prompt { default }, Pending::Prompt(done.copy()));
        }

        #[unsafe(method(webView:requestMediaCapturePermissionForOrigin:initiatedByFrame:type:decisionHandler:))]
        fn media(
            &self,
            web_view: &WKWebView,
            top: &WKSecurityOrigin,
            frame: &WKFrameInfo,
            devices: WKMediaCaptureType,
            done: &DynBlock<dyn Fn(WKPermissionDecision)>,
        ) {
            page::media_requested(web_view, top, frame, devices, done.copy());
        }

        #[unsafe(method(webViewDidClose:))]
        fn did_close(&self, web_view: &WKWebView) {
            page::send(web_view, page::What::Closed);
        }
    }

    // WebKit 沒有公開的 delegate 方法。它會先問有沒有實作才呼叫，所以哪天拿掉了也只是不再被叫到。
    impl Proxy {
        #[unsafe(method(_webView:getContextMenuFromProposedMenu:forElement:userInfo:completionHandler:))]
        fn context_menu(
            &self,
            web_view: &WKWebView,
            menu: &NSMenu,
            element: &AnyObject,
            _user_info: Option<&AnyObject>,
            done: &DynBlock<dyn Fn(*mut NSMenu)>,
        ) {
            context_menu::adjust(web_view, menu, element);
            done.call((menu as *const NSMenu as *mut NSMenu,));
        }

        #[unsafe(method(_webView:printFrame:))]
        fn print(&self, web_view: &WKWebView, frame: &AnyObject) {
            output::requested(web_view, frame);
        }

        // 新的 WebKit 改用這個。馬上回覆：網頁的行程在等，不回覆它就沒辦法排版要印的內容
        #[unsafe(method(_webView:printFrame:pdfFirstPageSize:completionHandler:))]
        fn print_sized(&self, web_view: &WKWebView, frame: &AnyObject, _size: NSSize, done: &DynBlock<dyn Fn()>) {
            output::requested(web_view, frame);
            done.call(());
        }

        #[unsafe(method(_webView:mediaCaptureStateDidChange:))]
        fn capture_changed(&self, web_view: &WKWebView, _state: usize) {
            page::capture_changed(web_view);
        }

        // 沒有實作的話，WebKit 會當成使用者選了留下，或直接離開（看版本）
        #[unsafe(method(_webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn before_unload(
            &self,
            web_view: &WKWebView,
            _message: &NSString,
            _frame: &WKFrameInfo,
            done: &DynBlock<dyn Fn(Bool)>,
        ) {
            let done = done.copy();
            leaving::requested(web_view, move |leave| done.call((Bool::new(leave),)));
        }

        // 同一件事的公開版本，新的 WebKit 才有；兩個都有時 WebKit 用這個。0 是離開，1 是留下
        #[unsafe(method(webView:runBeforeUnloadConfirmPanelWithMessage:initiatedByFrame:completionHandler:))]
        fn before_unload_public(
            &self,
            web_view: &WKWebView,
            _message: &NSString,
            _frame: &WKFrameInfo,
            done: &DynBlock<dyn Fn(isize)>,
        ) {
            let done = done.copy();
            leaving::requested(web_view, move |leave| done.call((if leave { 0 } else { 1 },)));
        }
    }
);

impl Proxy {
    fn new(mtm: MainThreadMarker, inner: Option<Retained<AnyObject>>) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(ProxyIvars { inner });
        unsafe { msg_send![super(this), init] }
    }
}

fn add_pending(pending: Pending) -> u64 {
    let id = NEXT_ID.with(|n| {
        let id = n.get();
        n.set(id + 1);
        id
    });
    PENDING.with(|p| p.borrow_mut().insert(id, pending));
    id
}

fn ask(web_view: &WKWebView, frame: &WKFrameInfo, message: &NSString, kind: Kind, pending: Pending) {
    let id = add_pending(pending);
    let request = Request {
        id,
        webview: web_view as *const WKWebView as usize,
        host: unsafe { frame.securityOrigin().host() }.to_string(),
        embedded_in: (!unsafe { frame.isMainFrame() }).then(|| {
            unsafe { web_view.URL() }.and_then(|url| url.host()).map(|h| h.to_string()).unwrap_or_default()
        }),
        message: message.to_string(),
        kind,
    };
    let sent = CALLBACK.with(|c| c.borrow().as_ref().is_some_and(|callback| callback(request)));
    if !sent {
        answer(id, false, None);
    }
}

/// 啟動時呼叫一次，設定網頁要求對話框時要做什麼（回傳是否成功交給主迴圈）。
pub fn init(callback: impl Fn(Request) -> bool + 'static) {
    CALLBACK.with(|c| *c.borrow_mut() = Some(Box::new(callback)));
}

/// 在分頁的 WKWebView 上，把 wry 的 UI delegate 換成我們的代理。
pub fn install(webview: &WKWebView, mtm: MainThreadMarker) {
    let inner = unsafe { webview.UIDelegate() }.map(|d| unsafe { Retained::cast_unchecked::<AnyObject>(d) });
    let proxy = Proxy::new(mtm, inner);
    unsafe {
        webview.setUIDelegate(Some(ProtocolObject::from_ref(&*proxy)));
        // WKWebView 不會保留 delegate，所以把代理掛在 WebView 身上，壽命跟著它
        objc_setAssociatedObject(
            webview as *const WKWebView as *mut AnyObject,
            &PROXY_KEY as *const u8 as *const c_void,
            Retained::as_ptr(&proxy) as *mut AnyObject,
            OBJC_ASSOCIATION_RETAIN_NONATOMIC,
        );
    }
}

/// 回覆網頁。`accepted` 是使用者按了「好」；`text` 只有 prompt 用得到。
/// 同一個對話框只有第一次回覆有效。要在主執行緒呼叫。
pub fn answer(id: u64, accepted: bool, text: Option<&str>) {
    let Some(pending) = PENDING.with(|p| p.borrow_mut().remove(&id)) else { return };
    match pending {
        Pending::Alert(done) => done.call(()),
        Pending::Confirm(done) => done.call((Bool::new(accepted),)),
        Pending::Prompt(done) => match text.filter(|_| accepted) {
            Some(text) => {
                let text = NSString::from_str(text);
                done.call((Retained::as_ptr(&text) as *mut NSString,));
            }
            None => done.call((std::ptr::null_mut(),)),
        },
        Pending::Question(reply) => reply(None),
    }
}

/// 登記一個 Lumen 要問使用者的問題，回傳編號。`reply` 一定會被呼叫剛好一次；決定不問，
/// 或使用者還沒回答就被收掉（切走分頁、關視窗、結束程式）時，參數是 `None`。
pub fn question(reply: impl FnOnce(Option<Reply>) + 'static) -> u64 {
    add_pending(Pending::Question(Box::new(reply)))
}

/// 回答 [`question`]，不經過使用者（例如之前選過「永遠允許」）。
pub fn reply(id: u64, reply: Option<Reply>) {
    let pending = PENDING.with(|p| p.borrow_mut().remove(&id));
    match pending {
        Some(Pending::Question(answer)) => answer(reply),
        Some(other) => drop(PENDING.with(|p| p.borrow_mut().insert(id, other))),
        None => {}
    }
}

/// 畫面上的對話框的標題，給測試檢查。
#[cfg(feature = "selftest")]
pub fn open_title() -> Option<String> {
    OPEN.with(|o| o.borrow().last().map(|(_, _, alert)| alert.messageText().to_string()))
}

/// 畫面上的對話框的編號，給測試分辨是不是同一個。
#[cfg(feature = "selftest")]
pub fn open_id() -> Option<u64> {
    OPEN.with(|o| o.borrow().last().map(|(id, _, _)| *id))
}

/// 勾起畫面上的對話框下方的核取方塊；沒有這個方塊就回傳 false。
#[cfg(feature = "selftest")]
pub fn tick_open() -> bool {
    OPEN.with(|o| {
        let open = o.borrow();
        let Some((_, _, alert)) = open.last().filter(|(_, _, alert)| alert.showsSuppressionButton()) else { return false };
        alert.suppressionButton().is_some_and(|b| {
            b.setState(1);
            true
        })
    })
}

/// 在畫面上的對話框依序填入輸入欄。
#[cfg(feature = "selftest")]
pub fn fill_open(values: &[&str]) {
    OPEN.with(|o| {
        let view = o.borrow().last().and_then(|(_, _, alert)| alert.accessoryView()).expect("對話框沒有輸入欄");
        for (field, value) in view.subviews().iter().zip(values) {
            field.downcast_ref::<NSTextField>().expect("不是輸入欄").setStringValue(&NSString::from_str(value));
        }
    })
}

/// 把 [`question`] 登記的問題顯示在視窗上，算在 `webview` 這個分頁的帳上。使用者回答後先回覆
/// WebKit，再呼叫 `closed`；被收掉時 `closed` 拿到的也是 `None`。
pub fn show_question(
    window: &NSWindow,
    id: u64,
    webview: usize,
    alert: Retained<NSAlert>,
    fields: Vec<Retained<NSTextField>>,
    closed: impl Fn(Option<Reply>) + 'static,
) {
    // 和網頁的對話框一樣，不能擋住使用者結束瀏覽器
    alert.window().setPreventsApplicationTerminationWhenModal(false);
    let buttons = alert.buttons().len();
    let done = RcBlock::new(move |response: NSModalResponse| {
        let shown = take_open(id);
        let answer = usize::try_from(response - NSAlertFirstButtonReturn).ok().filter(|b| *b < buttons).map(|button| Reply {
            button,
            checked: shown.and_then(|a| a.suppressionButton()).is_some_and(|b| b.state() == 1),
            fields: fields.iter().map(|f| f.stringValue().to_string()).collect(),
        });
        reply(id, answer.clone());
        closed(answer);
    });
    OPEN.with(|o| o.borrow_mut().push((id, webview, alert.clone())));
    alert.beginSheetModalForWindow_completionHandler(window, Some(&done));
}

/// 使用者回答了（或被收掉了），從畫面上的名單劃掉。
fn take_open(id: u64) -> Option<Retained<NSAlert>> {
    OPEN.with(|o| {
        let mut open = o.borrow_mut();
        open.iter().position(|(open_id, _, _)| *open_id == id).map(|i| open.remove(i).2)
    })
}

/// 把還沒回覆的對話框全部當成取消。結束程式前呼叫，免得回覆沒被呼叫就被丟掉。
pub fn dismiss_all() {
    let ids: Vec<u64> = PENDING.with(|p| p.borrow().keys().copied().collect());
    for id in ids {
        answer(id, false, None);
    }
}

/// 標題要讓使用者知道是誰在說話。內嵌框架（例如廣告）跳的對話框要寫明它不是
/// 外層頁面說的；來源沒有主機（沙盒框架、`data:` 頁面）時不亂猜。
fn title(host: &str, embedded_in: Option<&str>) -> String {
    match (embedded_in, host.is_empty()) {
        (Some(page), true) if !page.is_empty() => format!("{page} 內嵌的網頁顯示"),
        (Some(_), true) => "內嵌的網頁顯示".to_string(),
        (Some(page), false) if !page.is_empty() && page != host => format!("{page} 內嵌的 {host} 顯示"),
        (None, true) => "這個網頁顯示".to_string(),
        _ => format!("{host} 顯示"),
    }
}

fn clipped(message: &str) -> String {
    let mut text = String::new();
    let (mut chars, mut lines) = (0, 1);
    for c in message.chars() {
        if c == '\n' {
            lines += 1;
        }
        if chars == MAX_MESSAGE_CHARS || lines > MAX_MESSAGE_LINES {
            text.push('…');
            break;
        }
        text.push(c);
        chars += 1;
    }
    text
}

/// 在視窗上顯示對話框，使用者回答後回覆網頁，再呼叫 `closed`；參數是使用者有沒有
/// 勾「不要讓這個網頁再顯示對話框」（`offer_block` 為 true 時才有這個選項）。
pub fn present(
    window: &NSWindow,
    request: Request,
    offer_block: bool,
    mtm: MainThreadMarker,
    closed: impl Fn(bool) + 'static,
) {
    let alert = NSAlert::new(mtm);
    // 預設有表單開著就不能結束程式；網頁不該有辦法擋住使用者結束瀏覽器
    alert.window().setPreventsApplicationTerminationWhenModal(false);
    alert.setMessageText(&NSString::from_str(&title(&request.host, request.embedded_in.as_deref())));
    alert.setInformativeText(&NSString::from_str(&clipped(&request.message)));
    // 第一個按鈕是預設按鈕（Return）。AppKit 只認得英文的「Cancel」會自動配 Esc，
    // 中文標題要自己指定。
    alert.addButtonWithTitle(&NSString::from_str("好"));
    if !matches!(request.kind, Kind::Alert) {
        let cancel = alert.addButtonWithTitle(&NSString::from_str("取消"));
        cancel.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    }
    let field = match &request.kind {
        Kind::Prompt { default } => {
            let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(300.0, 24.0));
            let field = NSTextField::initWithFrame(NSTextField::alloc(mtm), frame);
            field.setStringValue(&NSString::from_str(default));
            alert.setAccessoryView(Some(&field));
            alert.window().setInitialFirstResponder(Some(&field));
            Some(field)
        }
        _ => None,
    };
    if offer_block {
        alert.setShowsSuppressionButton(true);
        if let Some(button) = alert.suppressionButton() {
            button.setTitle(&NSString::from_str("不要讓這個網頁再顯示對話框"));
        }
    }
    let id = request.id;
    OPEN.with(|o| o.borrow_mut().push((id, request.webview, alert.clone())));
    let done = RcBlock::new(move |response: NSModalResponse| {
        // 提示視窗從 OPEN 拿，不讓這個 block 自己抓著它（它也抓著這個 block）
        let shown = take_open(id);
        let accepted = response == NSAlertFirstButtonReturn;
        let text = field.as_ref().map(|f| f.stringValue().to_string());
        answer(id, accepted, text.as_deref());
        let block = shown.and_then(|a| a.suppressionButton()).is_some_and(|b| b.state() == 1);
        closed(offer_block && block);
    });
    alert.beginSheetModalForWindow_completionHandler(window, Some(&done));
}

/// 畫面上是不是已經有對話框（結束前的確認，或 `owns` 認得的 WebView 的）。
pub fn is_open_for(owns: impl Fn(usize) -> bool) -> bool {
    QUIT_OPEN.with(|q| q.get()) != 0 || OPEN.with(|o| o.borrow().iter().any(|(_, webview, _)| owns(*webview)))
}

/// 結束前的確認是不是開在這個視窗上。
pub fn confirming_quit_on(window: &NSWindow) -> bool {
    QUIT_OPEN.with(|q| q.get()) == window as *const NSWindow as usize
}

/// 結束前的確認。不論結束或繼續都回覆，系統登出也在等結果。已經開著就不重複開。
pub fn confirm_quit(window: &NSWindow, downloads: usize, mtm: MainThreadMarker, answered: impl Fn(bool) + 'static) {
    if QUIT_OPEN.with(|q| q.get()) != 0 {
        return;
    }
    QUIT_OPEN.with(|q| q.set(window as *const NSWindow as usize));
    let alert = NSAlert::new(mtm);
    // 系統要求結束時，由 applicationShouldTerminate: 等待同一個問題的答案
    alert.window().setPreventsApplicationTerminationWhenModal(false);
    alert.setMessageText(&NSString::from_str(&format!("還有 {downloads} 個檔案沒下載完，要結束 Lumen 嗎？")));
    alert.setInformativeText(&NSString::from_str("結束後這些下載會中斷，暫停中的也一樣，下次要從頭下載。"));
    alert.addButtonWithTitle(&NSString::from_str("結束 Lumen"));
    let stay = alert.addButtonWithTitle(&NSString::from_str("繼續下載"));
    stay.setKeyEquivalent(&NSString::from_str("\u{1b}"));
    let done = RcBlock::new(move |response: NSModalResponse| {
        QUIT_OPEN.with(|q| q.set(0));
        answered(response == NSAlertFirstButtonReturn);
    });
    alert.beginSheetModalForWindow_completionHandler(window, Some(&done));
}

/// 分頁要關了或被切走了：把它還開著的對話框收掉（當成取消），不要留一個沒有主人的
/// 對話框在視窗上。
pub fn close_for(webview: usize, window: &NSWindow) {
    output::close_for(webview, window);
    // 先把名單拿出來再關：關閉時會回頭改 OPEN
    let alerts: Vec<Retained<NSAlert>> = OPEN.with(|o| {
        o.borrow().iter().filter(|(_, owner, _)| *owner == webview).map(|(_, _, alert)| alert.clone()).collect()
    });
    for alert in alerts {
        window.endSheet_returnCode(&alert.window(), NSModalResponseAbort);
    }
}

/// 整個視窗要關了：和 `close_for` 一樣，但視窗馬上就不在，不一定等得到對話框的回呼，
/// 所以由這裡回覆網頁並劃掉。
pub fn window_closing(webview: usize, window: &NSWindow) {
    let ids: Vec<u64> =
        OPEN.with(|o| o.borrow().iter().filter(|(_, owner, _)| *owner == webview).map(|(id, _, _)| *id).collect());
    ids.into_iter().for_each(|id| answer(id, false, None));
    close_for(webview, window);
    output::forget(webview);
    OPEN.with(|o| o.borrow_mut().retain(|(_, owner, _)| *owner != webview));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_names_the_site() {
        assert_eq!(title("example.com", None), "example.com 顯示");
        assert_eq!(title("", None), "這個網頁顯示");
        // 內嵌框架：寫明外層是誰、裡面是誰
        assert_eq!(title("ads.net", Some("news.com")), "news.com 內嵌的 ads.net 顯示");
        assert_eq!(title("", Some("news.com")), "news.com 內嵌的網頁顯示");
        assert_eq!(title("", Some("")), "內嵌的網頁顯示");
        // 同網站的內嵌框架不用囉嗦
        assert_eq!(title("news.com", Some("news.com")), "news.com 顯示");
    }

    #[test]
    fn long_messages_are_clipped() {
        assert_eq!(clipped("短訊息"), "短訊息");
        let long = "字".repeat(MAX_MESSAGE_CHARS + 10);
        let shown = clipped(&long);
        assert_eq!(shown.chars().count(), MAX_MESSAGE_CHARS + 1);
        assert!(shown.ends_with('…'));
        // 剛好在上限內的不動
        assert_eq!(clipped(&"字".repeat(MAX_MESSAGE_CHARS)).chars().count(), MAX_MESSAGE_CHARS);
        let exact = vec!["行"; MAX_MESSAGE_LINES].join("\n");
        assert_eq!(clipped(&exact), exact);
        // 字數不多但行數很多：一樣要截
        let tall = clipped(&"\n".repeat(500));
        assert_eq!(tall.lines().count(), MAX_MESSAGE_LINES);
        assert!(tall.ends_with('…'));
    }
}
