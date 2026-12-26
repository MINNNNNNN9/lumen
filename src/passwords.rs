//! 網頁端的密碼功能：偵測登入表單、攔截送出的帳號密碼、填入、Touch ID 驗證。
//!
//! 安全設計：偵測腳本和訊息通道都放在獨立的 JavaScript 環境（WKContentWorld
//! `lumen-passwords`）。網頁自己的腳本跑在 page world，看不到這裡的
//! `window.__lumenFill`，也呼叫不到 `messageHandlers.lumenPasswords`，
//! 所以網頁無法偽造「儲存密碼」或騙取填入。網站身分一律用 WebKit 回報的
//! `frameInfo.securityOrigin`，不信任腳本送來的任何網址。

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::{Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_foundation::{NSError, NSString};
use objc2_local_authentication::{LAContext, LAPolicy};
use objc2_web_kit::{
    WKContentWorld, WKScriptMessage, WKScriptMessageHandler, WKUserContentController, WKUserScript,
    WKUserScriptInjectionTime, WKWebView,
};
use std::cell::RefCell;

const WORLD: &str = "lumen-passwords";
const HANDLER: &str = "lumenPasswords";
/// 用來判斷某個 WKUserContentController 是否已經裝過（網頁開的新視窗會共用 controller）
const MARKER: &str = "__lumenPasswordsInstalled";

/// 從網頁送回來、已經過 WebKit 驗證來源的訊息
pub struct Message {
    /// 送出訊息的 WKWebView 位址，用來找出是哪個分頁
    pub webview: usize,
    pub host: String,
    pub secure: bool,
    pub kind: Kind,
}

pub enum Kind {
    /// 頁面上出現了密碼欄位
    FormFound,
    /// 使用者送出登入表單
    Submit { account: String, password: String },
    /// 分兩步登入（先帳號、下一頁才輸入密碼）的第一步
    Username { account: String },
}

const SCRIPT: &str = r#"
(() => {
  if (window.__lumenPasswordsInstalled) return;
  window.__lumenPasswordsInstalled = true;
  const post = (m) => { try { window.webkit.messageHandlers.lumenPasswords.postMessage(JSON.stringify(m)); } catch (_) {} };
  const visible = (el) => !!el && !el.disabled && el.offsetParent !== null && el.type !== 'hidden';
  const pwFields = () => [...document.querySelectorAll('input[type=password]')].filter(visible);
  const userish = (i) => visible(i) && /^(text|email|tel|)$/i.test(i.type || '') &&
    !/search|captcha|otp|code/i.test((i.name || '') + (i.id || '') + (i.autocomplete || ''));
  // 找密碼欄位前面最近的帳號欄位，autocomplete=username 優先
  function findUser(pw) {
    const scope = (pw && pw.form) || document;
    const inputs = [...scope.querySelectorAll('input')].filter(userish);
    const tagged = inputs.find((i) => /username|email/i.test(i.autocomplete || ''));
    if (tagged) return tagged;
    if (!pw) return inputs[inputs.length - 1] || null;
    const before = inputs.filter((i) => i.compareDocumentPosition(pw) & Node.DOCUMENT_POSITION_FOLLOWING);
    return before[before.length - 1] || inputs[0] || null;
  }
  function capture() {
    const pw = pwFields().find((p) => p.value);
    if (pw) {
      const u = findUser(pw);
      post({ type: 'submit', account: u ? u.value : '', password: pw.value });
    } else {
      const u = findUser(null);
      if (u && u.value) post({ type: 'username', account: u.value });
    }
  }
  // 只理會使用者真的做的動作；網頁用程式觸發的事件（el.click()）isTrusted 是 false
  document.addEventListener('submit', (e) => { if (e.isTrusted) capture(); }, true);
  document.addEventListener('keydown', (e) => {
    if (e.isTrusted && e.key === 'Enter' && e.target && e.target.tagName === 'INPUT') capture();
  }, true);
  document.addEventListener('click', (e) => {
    if (!e.isTrusted) return;
    const b = e.target && e.target.closest && e.target.closest('button, input[type=submit], [role=button]');
    if (b) capture();
  }, true);

  let notified = false;
  const check = () => {
    if (!notified && pwFields().length) { notified = true; post({ type: 'form' }); observer.disconnect(); }
  };
  const observer = new MutationObserver(check);
  observer.observe(document.documentElement, { childList: true, subtree: true });
  check();

  // React／Vue 等框架會攔截 value 設定，用原生 setter 並送出 input 事件才會被認得
  const setValue = (el, value) => {
    if (!el) return;
    const setter = Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set;
    el.focus();
    setter.call(el, value);
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  };
  window.__lumenFill = (account, password) => {
    const pw = pwFields()[0];
    const user = findUser(pw);
    if (user && account) setValue(user, account);
    if (pw) setValue(pw, password);
    return !!(pw || user);
  };
})();
"#;

type Callback = Box<dyn Fn(Message)>;

pub struct HandlerIvars {
    callback: Callback,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenPasswordMessageHandler"]
    #[ivars = HandlerIvars]
    pub struct Handler;

    unsafe impl NSObjectProtocol for Handler {}

    unsafe impl WKScriptMessageHandler for Handler {
        #[unsafe(method(userContentController:didReceiveScriptMessage:))]
        fn did_receive(&self, _controller: &WKUserContentController, message: &WKScriptMessage) {
            if let Some(msg) = parse(message) {
                (self.ivars().callback)(msg);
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

fn parse(message: &WKScriptMessage) -> Option<Message> {
    let frame = unsafe { message.frameInfo() };
    // 只處理主框架：iframe 可能是第三方廣告或嵌入頁，不該存它的密碼
    if !unsafe { frame.isMainFrame() } {
        return None;
    }
    let origin = unsafe { frame.securityOrigin() };
    let protocol = unsafe { origin.protocol() }.to_string();
    let host = unsafe { origin.host() }.to_string();
    if host.is_empty() {
        return None;
    }
    let local = host == "localhost" || host == "127.0.0.1" || host.ends_with(".localhost");
    let secure = protocol == "https" || (protocol == "http" && local);
    let webview = unsafe { message.webView() }.map(|w| Retained::as_ptr(&w) as usize)?;

    let body = unsafe { message.body() };
    let text = body.downcast_ref::<NSString>()?.to_string();
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    let str_field = |k: &str| json[k].as_str().unwrap_or_default().to_string();
    let kind = match json["type"].as_str()? {
        "form" => Kind::FormFound,
        "submit" => Kind::Submit {
            account: str_field("account"),
            password: str_field("password"),
        },
        "username" => Kind::Username {
            account: str_field("account"),
        },
        _ => return None,
    };
    Some(Message {
        webview,
        host,
        secure,
        kind,
    })
}

thread_local! {
    static HANDLER_OBJ: RefCell<Option<Retained<Handler>>> = const { RefCell::new(None) };
    static AUTH_CONTEXT: RefCell<Option<Retained<LAContext>>> = const { RefCell::new(None) };
}

fn world(mtm: MainThreadMarker) -> Retained<WKContentWorld> {
    unsafe { WKContentWorld::worldWithName(&NSString::from_str(WORLD), mtm) }
}

/// 啟動時呼叫一次，設定收到訊息時要做什麼。
pub fn init(mtm: MainThreadMarker, callback: impl Fn(Message) + 'static) {
    let handler = Handler::new(mtm, Box::new(callback));
    HANDLER_OBJ.with(|h| *h.borrow_mut() = Some(handler));
}

/// 在分頁的 WKUserContentController 裝上偵測腳本與訊息通道。重複呼叫是安全的
/// （同一個 controller 重複註冊同名 handler 會丟 Objective-C 例外，所以先檢查）。
pub fn install(controller: &WKUserContentController, mtm: MainThreadMarker) {
    let already = unsafe { controller.userScripts() }
        .iter()
        .any(|s| unsafe { s.source() }.to_string().contains(MARKER));
    if already {
        return;
    }
    let Some(handler) = HANDLER_OBJ.with(|h| h.borrow().clone()) else { return };
    let world = world(mtm);
    unsafe {
        let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            WKUserScript::alloc(mtm),
            &NSString::from_str(SCRIPT),
            WKUserScriptInjectionTime::AtDocumentEnd,
            true,
            &world,
        );
        controller.addUserScript(&script);
        controller.addScriptMessageHandler_contentWorld_name(
            ProtocolObject::from_ref(&*handler),
            &world,
            &NSString::from_str(HANDLER),
        );
    }
}

/// 在隔離環境裡填入帳號密碼。帳密用 JSON 編碼，不會被當成程式碼執行。
/// 網站檢查寫在同一段 JS 裡：就算頁面在最後一刻換成別的網站，也只會在
/// 「當下那份文件」確實是 https 且主機相符時才填入（隔離環境的 location 網頁改不了）。
pub fn fill(webview: &WKWebView, host: &str, account: &str, password: &str, mtm: MainThreadMarker) {
    let js = format!(
        "location.protocol === 'https:' && location.hostname.toLowerCase().replace(/^www\\./, '') === {} && window.__lumenFill && window.__lumenFill({}, {})",
        serde_json::Value::String(crate::vault::normalize_host(host)),
        serde_json::Value::String(account.to_string()),
        serde_json::Value::String(password.to_string())
    );
    let world = world(mtm);
    unsafe {
        webview.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
            &NSString::from_str(&js),
            None,
            &world,
            None,
        );
    }
}

/// 要求 Touch ID（沒有 Touch ID 時是 Mac 登入密碼）。結果在背景執行緒回呼。
pub fn authenticate(reason: &str, done: impl Fn(bool) + Send + 'static) {
    let context = unsafe { LAContext::new() };
    let reply = RcBlock::new(move |ok: Bool, _err: *mut NSError| done(ok.as_bool()));
    unsafe {
        context.evaluatePolicy_localizedReason_reply(
            LAPolicy::DeviceOwnerAuthentication,
            &NSString::from_str(reason),
            &reply,
        );
    }
    // 驗證進行中要保持 context 存活，下一次驗證時才換掉
    AUTH_CONTEXT.with(|c| *c.borrow_mut() = Some(context));
}
