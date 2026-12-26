//! 要登入才能看的網站（HTTP Basic／Digest）：路由器、NAS、公司內部的網頁常用這種。
//!
//! 沒有處理的話 WebKit 一律當成不登入，畫面只剩「401 Unauthorized」。這裡只處理這兩種，而且
//! 只處理網頁本身的網站；內嵌別的網站的當成不登入。
//!
//! 有了這個方法，每個 https 連線的憑證檢查也會來問。那些一律交給系統照平常的規則處理，
//! 這裡不看也不改，所以不會放行有問題的憑證。
//!
//! 帳號密碼交給 WebKit 就不留了。`ForSession` 的意思是 WebKit 記在記憶體裡，結束 Lumen
//! 就忘記；私密視窗用的是另一份，關掉就忘記。

use crate::Browser;
use crate::dialogs::{self, Reply};
use crate::page::{self, ESC, What, text};
use crate::siteprompts;
use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{NSAlert, NSSecureTextField, NSTextField, NSView};
use objc2_foundation::{
    NSPoint, NSRect, NSSize, NSURLAuthenticationChallenge, NSURLAuthenticationMethodHTTPBasic,
    NSURLAuthenticationMethodHTTPDigest, NSURLCredential, NSURLCredentialPersistence,
};
use objc2_web_kit::WKWebView;
use wry::WebViewExtMacOS;

/// `NSURLSessionAuthChallengeDisposition`：用這組帳號密碼
const USE_CREDENTIAL: isize = 0;
/// 交給系統照平常的規則處理
const DEFAULT: isize = 1;
/// 不登入，顯示網站給沒登入的人看的內容
const REJECT: isize = 3;

type Done = dyn Fn(isize, *mut NSURLCredential);

/// 一次載入最多讓使用者試幾次
const MAX_ATTEMPTS: isize = 3;
/// 按過幾次取消就不再問，直到使用者重新載入或到別的地方。網頁自己換到別的網站不算，
/// 不然兩個網站互相轉址就能一直問下去
const MAX_CANCELS: u32 = 2;

/// 對話框的按鈕順序
const LOGIN: usize = 0;
const CANCEL: usize = 1;

pub struct Ask {
    /// 要求登入的網站，和網址列的一樣
    origin: String,
    /// 剛剛已經答錯幾次
    failures: isize,
    /// 網址裡或上次輸入的使用者名稱
    user: String,
}

/// 每個分頁自己的狀態
#[derive(Default)]
pub struct State {
    canceled: u32,
    /// 在背景載入時要求登入，還沒問過使用者
    missed: bool,
}

/// `webView:didReceiveAuthenticationChallenge:completionHandler:`，由 navigation.rs 掛上去。
pub unsafe extern "C-unwind" fn challenged(
    _this: *mut AnyObject,
    _sel: Sel,
    webview: *mut WKWebView,
    challenge: *mut NSURLAuthenticationChallenge,
    done: *mut DynBlock<Done>,
) {
    let Some(done) = (unsafe { done.as_ref() }).map(|d| d.copy()) else { return };
    let asked = unsafe { (webview.as_ref(), challenge.as_ref()) };
    match asked {
        (Some(webview), Some(challenge)) if is_password(challenge) => match wanted(webview, challenge) {
            Some(ask) => question(webview, ask, done),
            None => reject(&done),
        },
        // 憑證、代理伺服器等等
        _ => done.call((DEFAULT, std::ptr::null_mut())),
    }
}

fn reject(done: &RcBlock<Done>) {
    done.call((REJECT, std::ptr::null_mut()));
}

/// 是網站要帳號密碼，不是憑證檢查或代理伺服器
fn is_password(challenge: &NSURLAuthenticationChallenge) -> bool {
    let space = challenge.protectionSpace();
    let methods = unsafe { [NSURLAuthenticationMethodHTTPBasic, NSURLAuthenticationMethodHTTPDigest] };
    !space.isProxy() && methods.contains(&&*space.authenticationMethod())
}

/// 要不要問使用者，不用問的回傳 None。
fn wanted(webview: &WKWebView, challenge: &NSURLAuthenticationChallenge) -> Option<Ask> {
    let space = challenge.protectionSpace();
    let scheme = space.protocol()?.to_string();
    let origin = siteprompts::origin(&scheme, &space.host().to_string(), u16::try_from(space.port()).ok())?;
    // 網頁裡一張別的網站的圖片也可以要求登入，使用者會以為是正在看的網站在問
    if page::page_origin(webview).as_ref() != Some(&origin) {
        return None;
    }
    let user = challenge.proposedCredential().and_then(|c| c.user()).map(|u| u.to_string()).unwrap_or_default();
    Some(Ask { origin, failures: challenge.previousFailureCount(), user })
}

fn question(webview: &WKWebView, ask: Ask, done: RcBlock<Done>) {
    let id = dialogs::question(move |reply| {
        let fields = reply.filter(|r| r.button == LOGIN).map(|r| r.fields).unwrap_or_default();
        let [user, password] = &fields[..] else { return reject(&done) };
        let credential = NSURLCredential::credentialWithUser_password_persistence(
            &text(user),
            &text(password),
            NSURLCredentialPersistence::ForSession,
        );
        done.call((USE_CREDENTIAL, Retained::as_ptr(&credential).cast_mut()));
    });
    page::ask(webview, id, What::Login { id, ask });
}

/// 帳號和密碼兩個輸入欄，回傳 (放進對話框的 view, 輸入欄)
fn fields(user: &str, mtm: MainThreadMarker) -> (Retained<NSView>, [Retained<NSTextField>; 2]) {
    let rect = |y: f64, h: f64| NSRect::new(NSPoint::new(0.0, y), NSSize::new(260.0, h));
    let name = NSTextField::initWithFrame(NSTextField::alloc(mtm), rect(32.0, 24.0));
    let password =
        Retained::into_super(NSSecureTextField::initWithFrame(NSSecureTextField::alloc(mtm), rect(0.0, 24.0)));
    name.setStringValue(&text(user));
    name.setPlaceholderString(Some(&text("使用者名稱")));
    password.setPlaceholderString(Some(&text("密碼")));
    let view = NSView::initWithFrame(NSView::alloc(mtm), rect(0.0, 56.0));
    view.addSubview(&name);
    view.addSubview(&password);
    unsafe { name.setNextKeyView(Some(&password)) };
    (view, [name, password])
}

impl Browser {
    pub fn ask_login(&mut self, idx: usize, id: u64, ask: Ask) {
        let state = &self.tabs[idx].page.login;
        if state.canceled >= MAX_CANCELS {
            return dialogs::reply(id, None);
        }
        if ask.failures >= MAX_ATTEMPTS {
            self.tabs[idx].page.login.canceled = MAX_CANCELS;
            dialogs::reply(id, None);
            return self.toast("登入失敗太多次了，按重新載入可以再試", None);
        }
        let Some(webview) = self.tabs[idx].view.as_ref().map(|v| v.webview()) else {
            return dialogs::reply(id, None);
        };
        let (true, Some(mtm)) = (self.can_ask(idx), MainThreadMarker::new()) else {
            // 還沒有任何內容的分頁，切過去時再載入一次就會問；已經有內容的不行，填到一半的會不見
            let fresh = unsafe { webview.backForwardList().currentItem() }.is_none();
            self.tabs[idx].page.login.missed = idx != self.active && fresh;
            return dialogs::reply(id, None);
        };
        let alert = NSAlert::new(mtm);
        alert.setMessageText(&text(&siteprompts::login_title(&ask.origin)));
        alert.setInformativeText(&text(&siteprompts::login_detail(&ask.origin, ask.failures > 0)));
        alert.addButtonWithTitle(&text("登入"));
        alert.addButtonWithTitle(&text("取消")).setKeyEquivalent(&text(ESC));
        let (view, inputs) = fields(&ask.user, mtm);
        alert.setAccessoryView(Some(&view));
        alert.window().setInitialFirstResponder(Some(&inputs[usize::from(!ask.user.is_empty())]));
        // 事件裡只放有沒有取消，帳號密碼不跟著走
        self.show_question(idx, id, &webview, alert, inputs.to_vec(), |reply: Option<Reply>| What::LoginAnswered {
            canceled: reply.is_some_and(|r| r.button == CANCEL),
        });
    }

    pub fn login_answered(&mut self, idx: usize, canceled: bool) {
        let state = &mut self.tabs[idx].page.login;
        state.canceled += u32::from(canceled);
        if canceled && state.canceled == MAX_CANCELS {
            self.toast("不會再詢問登入了，按重新載入可以再登入", None);
        }
    }

    /// 切到這個分頁了。它在背景時要求過登入的話，重新載入一次讓它再問。
    pub fn ask_missed_login(&mut self, idx: usize) {
        if std::mem::take(&mut self.tabs[idx].page.login.missed)
            && let Some(view) = &self.tabs[idx].view
        {
            let _ = view.reload();
        }
    }
}
