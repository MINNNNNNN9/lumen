//! 內部頁面（`lumen://app/...`）向 Rust 要資料、下指令的通道。歷程記錄頁和
//! 下載項目頁用它查詢資料、下指令。
//!
//! 安全設計：瀏覽紀錄不能讓一般網頁拿到，所以
//! - 訊息通道放在獨立的 JavaScript 環境（WKContentWorld `lumen-internal`），
//!   一般網頁的腳本看不到 `messageHandlers.lumenInternal`，也無從得知它存在；
//! - 轉接腳本只在 `lumen://app` 的頁面上動作，而且只轉送頁面自己送出的訊息
//!   （`event.source === window`），別的視窗用 `postMessage` 塞進來的不理；
//! - Rust 這邊再用 WebKit 回報的來源把關：必須是主框架、來源是 `lumen://app`。
//!   資料走「回覆」送回去，只會交給發出請求的那份文件。

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::NSString;
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandlerWithReply, WKUserContentController,
    WKUserScript, WKUserScriptInjectionTime,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;

const WORLD: &str = "lumen-internal";
const HANDLER: &str = "lumenInternal";
/// 用來判斷某個 WKUserContentController 是否已經裝過（網頁開的新視窗會共用 controller）
const MARKER: &str = "__lumenInternalInstalled";

/// 內部頁面送來、來源已經過 WebKit 驗證的請求。處理完一定要呼叫 [`reply`]。
pub struct Request {
    pub id: u64,
    /// 發出請求的 WKWebView 位址，用來找出是哪個視窗
    pub webview: usize,
    /// 發出請求的頁面路徑，例如 `/history`
    pub page: String,
    pub body: serde_json::Value,
}

const SCRIPT: &str = r#"
(() => {
  if (window.__lumenInternalInstalled) return;
  window.__lumenInternalInstalled = true;
  if (location.protocol !== 'lumen:' || location.host !== 'app') return;
  window.addEventListener('message', async (e) => {
    const d = e.data;
    if (e.source !== window || !d || d.lumen !== 'request') return;
    let body = null;
    try { body = await window.webkit.messageHandlers.lumenInternal.postMessage(String(d.body)); } catch (_) {}
    window.postMessage({ lumen: 'reply', id: d.id, body }, '*');
  });
})();
"#;

type ReplyBlock = RcBlock<dyn Fn(*mut AnyObject, *mut NSString)>;
/// 回傳 false 表示請求送不出去（事件迴圈已結束），這邊會直接回覆空值
type Callback = Box<dyn Fn(Request) -> bool>;

pub struct HandlerIvars {
    callback: Callback,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenInternalMessageHandler"]
    #[ivars = HandlerIvars]
    pub struct Handler;

    unsafe impl NSObjectProtocol for Handler {}

    unsafe impl WKScriptMessageHandlerWithReply for Handler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:replyHandler:))]
        fn did_receive(
            &self,
            _controller: &WKUserContentController,
            message: &WKScriptMessage,
            reply_handler: &DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>,
        ) {
            let Some((webview, page, body)) = parse(message) else {
                // 來源不對：不給任何資料。回覆只能呼叫一次，所以這裡直接結束這個請求。
                send(reply_handler, "null");
                return;
            };
            let id = NEXT_ID.with(|n| {
                let id = n.get();
                n.set(id + 1);
                id
            });
            PENDING.with(|p| p.borrow_mut().insert(id, reply_handler.copy()));
            if !(self.ivars().callback)(Request { id, webview, page, body }) {
                reply(id, "null");
            }
        }
    }
);

impl Handler {
    fn new(mtm: MainThreadMarker, callback: Callback) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(HandlerIvars { callback });
        unsafe { msg_send![super(this), init] }
    }
}

/// 只接受 `lumen://app` 主框架送來的訊息，回傳（WebView 位址, 頁面路徑, 內容）。
fn parse(message: &WKScriptMessage) -> Option<(usize, String, serde_json::Value)> {
    let frame = unsafe { message.frameInfo() };
    if !unsafe { frame.isMainFrame() } {
        return None;
    }
    let origin = unsafe { frame.securityOrigin() };
    if unsafe { origin.protocol() }.to_string() != "lumen" || unsafe { origin.host() }.to_string() != "app" {
        return None;
    }
    let page = unsafe { frame.request().URL() }?.path()?.to_string();
    let text = unsafe { message.body() }.downcast_ref::<NSString>()?.to_string();
    let webview = unsafe { message.webView() }.map(|w| Retained::as_ptr(&w) as usize)?;
    Some((webview, page, serde_json::from_str(&text).ok()?))
}

fn send(reply_handler: &DynBlock<dyn Fn(*mut AnyObject, *mut NSString)>, json: &str) {
    let text = NSString::from_str(json);
    reply_handler.call((Retained::as_ptr(&text) as *mut AnyObject, std::ptr::null_mut()));
}

thread_local! {
    static HANDLER_OBJ: RefCell<Option<Retained<Handler>>> = const { RefCell::new(None) };
    /// 還沒回覆的請求。WebKit 的回覆只能在主執行緒呼叫，所以留在這裡，事件裡只帶編號。
    static PENDING: RefCell<HashMap<u64, ReplyBlock>> = RefCell::new(HashMap::new());
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
}

/// 啟動時呼叫一次，設定收到請求時要做什麼（回傳是否成功交給主迴圈）。
pub fn init(mtm: MainThreadMarker, callback: impl Fn(Request) -> bool + 'static) {
    let handler = Handler::new(mtm, Box::new(callback));
    HANDLER_OBJ.with(|h| *h.borrow_mut() = Some(handler));
}

/// 回覆某個請求（JSON 文字）。同一個請求只有第一次回覆有效。要在主執行緒呼叫。
pub fn reply(id: u64, json: &str) {
    if let Some(block) = PENDING.with(|p| p.borrow_mut().remove(&id)) {
        send(&block, json);
    }
}

/// 在分頁的 WKUserContentController 裝上轉接腳本與訊息通道。重複呼叫是安全的
/// （同一個 controller 重複註冊同名 handler 會丟 Objective-C 例外，所以先檢查）。
pub fn install(controller: &WKUserContentController, mtm: MainThreadMarker) {
    let already = unsafe { controller.userScripts() }
        .iter()
        .any(|s| unsafe { s.source() }.to_string().contains(MARKER));
    if already {
        return;
    }
    let Some(handler) = HANDLER_OBJ.with(|h| h.borrow().clone()) else { return };
    let world = unsafe { WKContentWorld::worldWithName(&NSString::from_str(WORLD), mtm) };
    unsafe {
        // 在頁面自己的腳本之前就位，頁面一載入就能送請求
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(SCRIPT),
            WKUserScriptInjectionTime::AtDocumentStart,
            true,
            &world,
        );
        controller.addUserScript(&script);
        controller.addScriptMessageHandlerWithReply_contentWorld_name(
            ProtocolObject::from_ref(&*handler),
            &world,
            &NSString::from_str(HANDLER),
        );
    }
}
