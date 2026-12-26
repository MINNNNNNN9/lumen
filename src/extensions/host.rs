//! WebKit 執行擴充功能的部分（`WKWebExtension`，macOS 15.4 起）。
//!
//! WebKit 會隨時同步地問「開著哪些視窗和分頁、標題是什麼」，那時拿不到 `App`，所以這裡留一份
//! 目前狀態的快照（[`Model`]）。`App` 每處理完一個事件就給新的快照，[`update`] 比較兩份，把差別
//! 通知 WebKit；分頁的程式碼不用管擴充功能。擴充功能要動分頁時反過來，用 [`later`] 排進主迴圈。
//!
//! 私密視窗不在快照裡，它的 WebView 也沒有接上控制器，所以擴充功能看不到也碰不到。

use super::Event;
use crate::app::{App, Target};
use crate::page::{self, text};
use crate::{UserEvent, is_web, memory, ui};
use block2::{DynBlock, RcBlock};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyClass, AnyObject, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSBitmapImageFileType, NSBitmapImageRep, NSEvent, NSEventMask, NSEventModifierFlags, NSImage, NSMenu,
    NSPopover, NSWindow,
};
use objc2_foundation::{
    NSArray, NSDataBase64EncodingOptions, NSDate, NSDictionary, NSError, NSLocalizedDescriptionKey, NSRect, NSRectEdge,
    NSSet, NSSize, NSString, NSURL,
};
use objc2_web_kit::{
    WKUserContentController, WKUserScript, WKUserScriptInjectionTime, WKWebExtension, WKWebExtensionAction, WKWebExtensionContext,
    WKWebExtensionContextPermissionStatus as Status, WKWebExtensionController, WKWebExtensionControllerConfiguration,
    WKWebExtensionControllerDelegate,
    WKWebExtensionMatchPattern, WKWebExtensionTab, WKWebExtensionTabChangedProperties as Changed,
    WKWebExtensionTabConfiguration, WKWebExtensionWindow, WKWebExtensionWindowConfiguration,
    WKWebExtensionWindowState, WKWebExtensionWindowType, WKWebView, WKWebViewConfiguration,
};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::ffi::c_int;
use std::path::{Path, PathBuf};
use std::ptr::{NonNull, null_mut};
use tao::event_loop::EventLoopProxy;
use tao::window::WindowId;

/// 擴充功能頁面的網址開頭，後面接編號。用和 Chrome 一樣的，有些擴充功能會檢查
const SCHEME: &str = "chrome-extension";
/// 擴充功能不能動的：商店的網頁（可以假造介紹和評價，騙人安裝別的），和別的擴充功能的頁面
/// （「所有網站」也包含它們，例如密碼管理工具）。自己的頁面不受影響。
const OFF_LIMITS: [&str; 3] =
    ["*://chromewebstore.google.com/*", "*://chrome.google.com/webstore/*", "chrome-extension://*/*"];
/// 工具列圖示的邊長（點）。螢幕是兩倍解析度，所以拿兩倍大的
const ICON: f64 = 36.0;

type Window = ProtocolObject<dyn WKWebExtensionWindow>;
type Tab = ProtocolObject<dyn WKWebExtensionTab>;
type Done = DynBlock<dyn Fn(*mut NSError)>;
type Job = Box<dyn FnOnce(&mut App, &Target)>;

struct Host {
    controller: Retained<WKWebExtensionController>,
    /// 控制器不會保留它
    _delegate: Retained<Delegate>,
    proxy: EventLoopProxy<UserEvent>,
}

thread_local! {
    static HOST: RefCell<Option<Host>> = const { RefCell::new(None) };
    static CONTEXTS: RefCell<HashMap<String, Retained<WKWebExtensionContext>>> = RefCell::default();
    /// 要執行的，和是第幾次要求的
    static WANTED: RefCell<HashMap<String, u64>> = RefCell::default();
    static TURN: Cell<u64> = const { Cell::new(0) };
    static MODEL: RefCell<Model> = RefCell::default();
    static JOBS: RefCell<VecDeque<Job>> = const { RefCell::new(VecDeque::new()) };
    /// 最近一次的彈出視窗，停用時要關掉。顯示過才有後面那個
    static POPUP: RefCell<Option<(Retained<WKWebExtensionAction>, Weak<NSPopover>)>> = const { RefCell::new(None) };
    /// 工具列上的按鈕可能變了就加一
    static REVISION: Cell<u64> = const { Cell::new(1) };
}

// ---------- 啟動 ----------

/// 擴充功能自己的頁面和背景程式用的 User-Agent 結尾；網頁看到的還是 Safari。
/// 商店的套件是給 Chrome 的，自稱 Safari 時有的會走進 Safari 版才有的路：Bitwarden 會一直空轉。
const CHROME: &str = "Chrome/143.0.0.0 Safari/537.36";

/// 擴充功能的頁面載入前先執行，補上 WebKit 和 Chrome 不同的地方。
///
/// - 問有沒有 WebKit 不認得的權限時，Chrome 回答沒有，WebKit 丟出錯誤，Bitwarden 的畫面就停在空白。
/// - 連到一般網站時，WebKit 不讓它在同一個 WebView 裡過去，直接取消，也不通知我們，所以改成
///   請擴充功能的介面換頁或開分頁。
const PAGE_FIXES: &str = r"(() => {
  const chrome = globalThis.chrome;
  if (location.protocol !== 'chrome-extension:' || !chrome) return;

  const permissions = chrome.permissions;
  const contains = permissions?.contains;
  if (contains) {
    // 沒有人拿著的話，WebKit 會回收這個物件，下次再給一個新的，改過的就不見了
    Object.defineProperty(globalThis, Symbol('lumen'), { value: permissions });
    permissions.contains = function (wanted, done) {
      const none = (error) => {
        if (!/is not a valid permission/.test(error?.message)) throw error;
        return false;
      };
      let answer;
      try {
        answer = Promise.resolve(contains.call(permissions, wanted)).catch(none);
      } catch (error) {
        answer = Promise.resolve(none(error));
      }
      if (!done) return answer;
      answer.then(done);
    };
  }

  const outside = (url) => /^https?:/.test(url);
  const beside = (target) => !!target && !/^_(self|parent|top)$/.test(target);
  const go = async (url) => {
    const tab = await chrome.tabs.getCurrent(); // 彈出視窗不是分頁，要另外開
    if (tab) chrome.tabs.update(tab.id, { url });
    else chrome.tabs.create({ url });
  };
  const open = globalThis.open;
  globalThis.open = function (url, target = '_blank', ...rest) {
    const full = url ? new URL(url, location.href).href : '';
    if (!outside(full) || !beside(target)) return open.call(globalThis, url, target, ...rest);
    chrome.tabs.create({ url: full });
    return null;
  };
  addEventListener('click', (event) => {
    const link = event.composedPath().find((node) => node instanceof HTMLAnchorElement);
    if (event.defaultPrevented || !link || !outside(link.href) || link.hasAttribute('download')) return;
    const apart = event.metaKey || beside(link.target);
    if (!apart && globalThis !== top) return;
    event.preventDefault();
    if (apart) chrome.tabs.create({ url: link.href, active: !event.metaKey || event.shiftKey });
    else go(link.href);
  });
  // 程式自己換頁（location = …）
  if (globalThis === top) {
    globalThis.navigation?.addEventListener('navigate', (event) => {
      if (!event.cancelable || !outside(event.destination.url)) return;
      if (event.formData || event.downloadRequest != null) return; // 送出的資料帶不過去
      event.preventDefault();
      go(event.destination.url);
    });
  }
})();";

fn page_fixes(mtm: MainThreadMarker) -> Retained<WKUserScript> {
    unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
            WKUserScript::alloc(mtm),
            &text(PAGE_FIXES),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
        )
    }
}

/// 啟動時呼叫一次，要在建立任何分頁之前。系統太舊就什麼都不做，[`available`] 會是 false。
pub fn init(proxy: EventLoopProxy<UserEvent>, mtm: MainThreadMarker) {
    if AnyClass::get(c"WKWebExtensionController").is_none() {
        return;
    }
    let delegate: Retained<Delegate> = unsafe { msg_send![super(Delegate::alloc(mtm).set_ivars(())), init] };
    let controller = unsafe {
        WKWebExtensionMatchPattern::registerCustomURLScheme(&text(SCHEME), mtm);
        // 這些屬性讀出來都是複本，所以改完要放回去，再拿來建立控制器
        let config = WKWebExtensionControllerConfiguration::defaultConfiguration(mtm);
        let web = config.webViewConfiguration();
        web.setApplicationNameForUserAgent(Some(&text(CHROME)));
        config.setWebViewConfiguration(Some(&web));
        let controller = WKWebExtensionController::initWithConfiguration(WKWebExtensionController::alloc(mtm), &config);
        controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate)));
        controller
    };
    HOST.with(|h| *h.borrow_mut() = Some(Host { controller, _delegate: delegate, proxy }));
    watch_shortcuts();
}

pub fn available() -> bool {
    HOST.with(|h| h.borrow().is_some())
}

fn controller() -> Option<Retained<WKWebExtensionController>> {
    HOST.with(|h| h.borrow().as_ref().map(|h| h.controller.clone()))
}

fn context(id: &str) -> Option<Retained<WKWebExtensionContext>> {
    CONTEXTS.with(|c| c.borrow().get(id).cloned())
}

/// 指名要 [`OFF_LIMITS`] 裡的東西嗎？
fn off_limits(pattern: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let (scheme, rest) = pattern.split_once("://").unwrap_or(("", &pattern));
    let host = rest.split('/').next().unwrap_or_default();
    scheme == SCHEME || ["chromewebstore.google.com", "chrome.google.com"].contains(&host.trim_start_matches("*."))
}

/// 已經授權的規則涵蓋到 [`OFF_LIMITS`] 時，拒絕那個部分。每次授權後都要做：
/// - 新授權的規則涵蓋到它們時（例如 `*://*.google.com/*`），WebKit 會拿掉原本的拒絕。
/// - 沒涵蓋到就不能先拒絕，不然之後要求更大的範圍時，WebKit 不問使用者也不給，還回答成功。
fn forbid(context: &WKWebExtensionContext, mtm: MainThreadMarker) {
    unsafe {
        let granted = context.grantedPermissionMatchPatterns().allKeys().to_vec();
        for pattern in OFF_LIMITS {
            let Some(pattern) = WKWebExtensionMatchPattern::matchPatternWithString(&text(pattern), mtm) else { continue };
            if granted.iter().any(|g| g.matchesPattern(Some(&pattern))) {
                context.setPermissionStatus_forMatchPattern(Status::DeniedExplicitly, &pattern);
            }
        }
    }
}

/// 擴充功能現在能不能用這個網址。
#[cfg(feature = "selftest")]
pub fn allows(id: &str, url: &str) -> bool {
    let (context, url) = context(id).zip(NSURL::URLWithString(&text(url))).unwrap();
    unsafe { context.permissionStatusForURL(&url) }.0 > 0
}

fn id_of(context: &WKWebExtensionContext) -> String {
    unsafe { context.uniqueIdentifier() }.to_string()
}

/// 等主迴圈有空時執行。WebKit 的回呼裡拿不到 `App`，也不能當場改動分頁。
pub fn later(job: impl FnOnce(&mut App, &Target) + 'static) {
    JOBS.with(|j| j.borrow_mut().push_back(Box::new(job)));
    HOST.with(|h| {
        if let Some(host) = &*h.borrow() {
            let _ = host.proxy.send_event(UserEvent::Extension(Event::Jobs));
        }
    });
}

pub fn next_job() -> Option<Job> {
    JOBS.with(|j| j.borrow_mut().pop_front())
}

pub fn revision() -> u64 {
    REVISION.with(|r| r.get())
}

pub fn touch() {
    REVISION.with(|r| r.set(r.get() + 1));
}

// ---------- 分頁的設定 ----------

/// 這個網址是哪個擴充功能的頁面。只認載入中的。
pub fn owner(url: &str) -> Option<String> {
    let id = url.strip_prefix(SCHEME)?.strip_prefix("://")?.split(['/', '?', '#']).next()?;
    CONTEXTS.with(|c| c.borrow().contains_key(id)).then(|| id.to_string())
}

/// 擴充功能的頁面開在分頁裡時的 User-Agent。
pub fn user_agent(safari: &str) -> String {
    let system = safari.split_once(" Version/").map_or(safari, |(system, _)| system);
    format!("{system} {CHROME}")
}

/// 一般視窗的分頁要用的設定。擴充功能的頁面一定要用它自己的，WebKit 不讓兩種互相切換。
/// 系統太舊時是 None，由 wry 自己建立。
pub fn config(url: Option<&str>, mtm: MainThreadMarker) -> Option<Retained<WKWebViewConfiguration>> {
    let controller = controller()?;
    if let Some(context) = url.and_then(owner).and_then(|id| context(&id))
        && let Some(config) = unsafe { context.webViewConfiguration() }
    {
        // 原本的那個和背景程式共用，不能把分頁的腳本裝上去
        unsafe {
            let scripts = WKUserContentController::new(mtm);
            scripts.addUserScript(&page_fixes(mtm));
            config.setUserContentController(&scripts);
        }
        return Some(config);
    }
    let config = unsafe { WKWebViewConfiguration::new(mtm) };
    unsafe { config.setWebExtensionController(Some(&controller)) };
    Some(config)
}

// ---------- 載入 ----------

fn describe(error: &NSError) -> String {
    error.localizedDescription().to_string()
}

fn failed(reason: &str) -> Retained<NSError> {
    let info = NSDictionary::from_slices(&[unsafe { NSLocalizedDescriptionKey }], &[text(reason).as_ref()]);
    unsafe { NSError::errorWithDomain_code_userInfo(&text("LumenExtension"), 1, Some(&info)) }
}

fn open(dir: &Path, mtm: MainThreadMarker, done: impl FnOnce(Result<Retained<WKWebExtension>, String>) + 'static) {
    let done = Cell::new(Some(done));
    let opened = RcBlock::new(move |extension: *mut WKWebExtension, error: *mut NSError| {
        let Some(done) = done.take() else { return };
        done(match (unsafe { Retained::retain(extension) }, unsafe { error.as_ref() }) {
            (Some(extension), _) => Ok(extension),
            (None, Some(error)) => Err(describe(error)),
            (None, None) => Err("讀不到擴充功能".into()),
        });
    });
    let url = NSURL::fileURLWithPath_isDirectory(&text(&dir.to_string_lossy()), true);
    unsafe { WKWebExtension::extensionWithResourceBaseURL_completionHandler(&url, &opened, mtm) };
}

/// 套件裡寫的資料。都是外來的，顯示前要當成不可信的文字。
#[derive(Clone, Default)]
pub struct Info {
    pub name: String,
    pub version: String,
    pub description: String,
    /// `data:` 網址，沒有就是空的
    pub icon: String,
    pub permissions: Vec<String>,
    pub hosts: Vec<String>,
    /// 佈景主題也用同一種套件，但不是程式
    pub theme: bool,
}

/// 只讀資料，不執行。
pub fn read(dir: &Path, mtm: MainThreadMarker, done: impl FnOnce(Result<Info, String>) + 'static) {
    open(dir, mtm, |opened| {
        done(opened.map(|extension| unsafe {
            let string = |s: Option<Retained<NSString>>| s.map(|s| s.to_string()).unwrap_or_default();
            let patterns = extension.allRequestedMatchPatterns().to_vec();
            Info {
                name: string(extension.displayName()),
                version: string(extension.version()),
                description: string(extension.displayDescription()),
                icon: extension.iconForSize(NSSize::new(ICON * 2.0, ICON * 2.0)).and_then(|i| png(&i)).unwrap_or_default(),
                permissions: extension.requestedPermissions().to_vec().iter().map(|p| p.to_string()).collect(),
                hosts: patterns.iter().map(|p| p.string().to_string()).collect(),
                theme: extension.manifest().objectForKey(&text("theme")).is_some(),
            }
        }))
    });
}

fn png(image: &NSImage) -> Option<String> {
    let tiff = image.TIFFRepresentation()?;
    let bitmap = NSBitmapImageRep::imageRepWithData(&tiff)?;
    let data = unsafe { bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }?;
    let base64 = data.base64EncodedStringWithOptions(NSDataBase64EncodingOptions(0));
    Some(format!("data:image/png;base64,{base64}"))
}

/// 開始執行。`permissions` 和 `hosts` 是使用者同意過的，沒列在裡面的要用時會再問。
/// 還沒開始就被 [`unload`] 的話，不會執行，也不會呼叫 `done`。
pub fn load(
    id: &str,
    dir: &Path,
    permissions: Vec<String>,
    hosts: Vec<String>,
    mtm: MainThreadMarker,
    done: impl FnOnce(Result<(), String>) + 'static,
) {
    let id = id.to_string();
    let turn = TURN.with(|t| t.replace(t.get() + 1));
    WANTED.with(|w| w.borrow_mut().insert(id.clone(), turn));
    open(dir, mtm, move |opened| {
        // 讀檔案的時候使用者停用或移除了，或又重新載入了一次
        if WANTED.with(|w| w.borrow().get(&id) != Some(&turn)) {
            return;
        }
        done(opened.and_then(|extension| start(&id, &extension, &permissions, &hosts, mtm)));
    });
}

fn start(
    id: &str,
    extension: &WKWebExtension,
    permissions: &[String],
    hosts: &[String],
    mtm: MainThreadMarker,
) -> Result<(), String> {
    let controller = controller().ok_or("系統太舊")?;
    stop(id);
    let context = unsafe {
        let context = WKWebExtensionContext::contextForExtension(extension);
        // 固定的編號和網址，重新開啟後才找得到它存的資料
        context.setUniqueIdentifier(&text(id));
        let base = NSURL::URLWithString(&text(&format!("{SCHEME}://{id}/"))).ok_or("擴充功能的編號不正確")?;
        context.setBaseURL(&base);
        for permission in permissions {
            context.setPermissionStatus_forPermission(Status::GrantedExplicitly, &text(permission));
        }
        for pattern in hosts.iter().filter(|p| !off_limits(p)) {
            if let Some(pattern) = WKWebExtensionMatchPattern::matchPatternWithString(&text(pattern), mtm) {
                context.setPermissionStatus_forMatchPattern(Status::GrantedExplicitly, &pattern);
            }
        }
        forbid(&context, mtm);
        context
    };
    // 載入的途中 WebKit 就會來問，要先登記好
    CONTEXTS.with(|c| c.borrow_mut().insert(id.to_string(), context.clone()));
    let result = unsafe { controller.loadExtensionContext_error(&context) };
    if result.is_err() {
        CONTEXTS.with(|c| c.borrow_mut().remove(id));
    }
    touch();
    result.map_err(|e| describe(&e))
}

pub fn unload(id: &str) {
    WANTED.with(|w| w.borrow_mut().remove(id));
    stop(id);
}

/// 閒置 30 秒的背景程式會被 WebKit 卸載。這時網頁裡如果還嵌著它的頁面，下次就再也開始不了
/// （原因同 [`stop`]）。所以可能嵌著的都定期叫一聲，不讓它閒置。
pub fn keep_awake() {
    let ids: Vec<String> = CONTEXTS.with(|c| c.borrow().keys().cloned().collect());
    for context in ids.iter().filter(|id| may_be_embedded(id)).filter_map(|id| context(id)) {
        unsafe {
            if context.webExtension().hasBackgroundContent() {
                context.loadBackgroundContentWithCompletionHandler(&RcBlock::new(|_: *mut NSError| ()));
            }
        }
    }
}

/// 擴充功能的背景程式用的程序，算記憶體用量時要用。
pub fn processes() -> Vec<c_int> {
    let background = |context: &WKWebExtensionContext| -> Option<Retained<WKWebView>> {
        // 不是公開的介面，沒有了就只是少算這一份
        let known: bool = unsafe { msg_send![context, respondsToSelector: sel!(_backgroundWebView)] };
        if known { unsafe { msg_send![context, _backgroundWebView] } } else { None }
    };
    CONTEXTS.with(|c| c.borrow().values().filter_map(|c| memory::web_process(&*background(c)?)).collect())
}

fn belongs(action: &WKWebExtensionAction, id: &str) -> bool {
    unsafe { action.webExtensionContext() }.is_some_and(|c| id_of(&c) == id)
}

pub fn popup_open(id: &str) -> bool {
    POPUP.with(|p| p.borrow().as_ref().is_some_and(|(action, popover)| {
        belongs(action, id) && popover.load().is_some_and(|p| p.isShown())
    }))
}

pub fn running(id: &str) -> bool {
    context(id).is_some()
}

/// 執行中的擴充功能的頁面，可不可能正嵌在網頁裡。看不出實際上有沒有，只知道它有沒有開放。
pub fn may_be_embedded(id: &str) -> bool {
    context(id).is_some_and(|c| unsafe { embeddable(&c.webExtension().manifest()) })
}

/// 有沒有開放頁面給網頁嵌入。新舊格式都是清單，新的多包一層。
fn embeddable(manifest: &NSDictionary<NSString, AnyObject>) -> bool {
    let list = |value: Option<Retained<AnyObject>>| value.and_then(|v| v.downcast::<NSArray>().ok()).map_or(Vec::new(), |a| a.to_vec());
    let entries = list(manifest.objectForKey(&text("web_accessible_resources")));
    let paths = entries.into_iter().flat_map(|entry| match entry.downcast::<NSDictionary>() {
        Ok(entry) => list(entry.objectForKey(&text("resources"))),
        Err(path) => vec![path],
    });
    paths.filter_map(|p| p.downcast::<NSString>().ok()).any(|p| [".html", ".htm", ".xhtml", ".svg", "*"].iter().any(|end| p.to_string().ends_with(end)))
}

/// 放掉分頁的 WebView 之前呼叫：擴充功能的頁面現在就關掉。只放掉的話，畫面系統還會拿著它一下子，
/// 網頁要晚一點才關；這時停用擴充功能，就會變成背景程式先停（見 [`stop`]）。
pub fn close_page(url: &str, view: &WKWebView) {
    if owner(url).is_none() {
        return;
    }
    // 不是公開的介面，哪天沒有了就只能等它自己關
    if view.respondsToSelector(sel!(_close)) {
        let _: () = unsafe { msg_send![view, _close] };
    }
}

/// 它的頁面都要先關掉，最後才停背景程式。反過來的話，WebKit 會把執行 service worker 的舊程序再留
/// 10 秒；這時又啟用，背景程式就在舊程序裡執行，那裡沒有 `chrome`，之後整個沒有反應。
fn stop(id: &str) {
    let context = CONTEXTS.with(|c| c.borrow_mut().remove(id));
    if let Some((context, controller)) = context.zip(controller()) {
        let popup = POPUP.with(|p| p.borrow_mut().take_if(|(action, _)| belongs(action, id)));
        if let Some((action, _)) = popup {
            unsafe { action.closePopup() };
        }
        if let Err(e) = unsafe { controller.unloadExtensionContext_error(&context) } {
            eprintln!("[extensions] 停不掉 {id}：{}", describe(&e));
        }
        touch();
    }
}

/// WebKit 把所有擴充功能的資料（設定、規則、註冊過的程式）放在哪裡，底下每個編號一個資料夾。
/// 公開的介面只刪得掉 `storage` 的部分，其他的要自己刪；WebKit 改掉這個名稱的話就只好留著。
pub fn storage() -> Option<PathBuf> {
    let config = unsafe { controller()?.configuration() };
    if !config.respondsToSelector(sel!(_storageDirectoryPath)) {
        return None;
    }
    let path: Option<Retained<NSString>> = unsafe { msg_send![&*config, _storageDirectoryPath] };
    path.map(|p| PathBuf::from(p.to_string())).filter(|p| p.is_absolute())
}

/// 刪掉停止執行的擴充功能留下的所有資料。
pub fn erase_files(id: &str) {
    // 編號會變成路徑的一部分
    let Some(storage) = storage().filter(|_| super::crx::is_id(id)) else { return };
    let _ = std::fs::remove_dir_all(storage.join(id));
    // 它的頁面自己存的（localStorage、IndexedDB）和網站的放在一起。公開的介面不會列出擴充功能的，
    // 所以直接找：WebsiteData/<名稱>/<網頁>/<框架>/，裡面的 `origin` 寫著是誰的
    let Some((base, name)) = storage.parent().and_then(Path::parent).zip(storage.file_name()) else { return };
    // 來源的寫法：協定、名稱長度（4 個位元組）、1、名稱
    let origin = [SCHEME.as_bytes(), &(id.len() as u32).to_le_bytes(), &[1], id.as_bytes()].concat();
    let inside = |dir: PathBuf| std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path());
    for dir in inside(base.join("WebsiteData").join(name)).flat_map(inside) {
        let theirs = std::fs::read(dir.join("origin")).is_ok_and(|o| o.windows(origin.len()).any(|w| w == origin));
        if theirs {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

/// 刪掉擴充功能存的設定，要在它還在執行時呼叫。
pub fn erase_data(id: &str, mtm: MainThreadMarker, done: impl Fn() + 'static) {
    let Some((controller, context)) = controller().zip(context(id)) else { return done() };
    let types = unsafe { WKWebExtensionController::allExtensionDataTypes(mtm) };
    let done = RcBlock::new(done);
    let (owner, kinds) = (controller.clone(), types.clone());
    let found = RcBlock::new(move |record: *mut objc2_web_kit::WKWebExtensionDataRecord| {
        match unsafe { Retained::retain(record) } {
            Some(record) => unsafe {
                let records = NSArray::from_retained_slice(&[record]);
                owner.removeDataOfTypes_fromDataRecords_completionHandler(&kinds, &records, &done);
            },
            None => done.call(()),
        }
    });
    unsafe { controller.fetchDataRecordOfTypes_forExtensionContext_completionHandler(&types, &context, &found) };
}

/// 擴充功能執行時的問題，給管理頁顯示。
pub fn problems(id: &str) -> Vec<String> {
    let Some(context) = context(id) else { return Vec::new() };
    let mut all: Vec<String> = unsafe { context.errors() }.to_vec().iter().map(|e| describe(e)).collect();
    // 網頁裡嵌著它的頁面時停用再啟用（見 `stop`）。沒辦法知道、也沒辦法只關掉那些頁面
    if all.iter().any(|p| p.contains("Can't find variable: chrome")) {
        return vec!["背景程式沒有開始，重新開啟 Lumen 就會好".into()];
    }
    all.dedup();
    all
}

pub fn options_url(id: &str) -> Option<String> {
    unsafe { context(id)?.optionsPageURL() }?.absoluteString().map(|s| s.to_string())
}

// ---------- 工具列按鈕 ----------

pub struct Button {
    pub label: String,
    pub icon: String,
    pub badge: String,
    pub enabled: bool,
}

/// 按鈕在這個分頁上的樣子。沒有按鈕的擴充功能是 None。
pub fn button(id: &str, tab: u64) -> Option<Button> {
    let action = unsafe { context(id)?.actionForTab(tab_object(tab).as_deref()) }?;
    unsafe {
        Some(Button {
            label: action.label().to_string(),
            icon: action.iconForSize(NSSize::new(ICON, ICON)).and_then(|i| png(&i)).unwrap_or_default(),
            badge: action.badgeText().to_string(),
            enabled: action.isEnabled(),
        })
    }
}

/// 使用者按了按鈕。有彈出視窗的話，準備好之後會呼叫 delegate 的 presentPopup。
pub fn press(id: &str, tab: u64) {
    if let Some(context) = context(id) {
        let tab = tab_object(tab);
        prepare_popup(&context, tab.as_deref());
        unsafe { context.performActionForTab(tab.as_deref()) };
    }
}

/// 彈出視窗的腳本是自己一份，和分頁、背景程式都不共用，要在顯示之前裝上 [`PAGE_FIXES`]。
/// WebKit 在裡面也放了自己的，所以認內容。一拿到就開始載入，因此只在真的要顯示時呼叫。
fn prepare_popup(context: &WKWebExtensionContext, tab: Option<&Tab>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    unsafe {
        let action = context.actionForTab(tab).filter(|a| a.presentsPopup());
        if let Some(popup) = action.and_then(|a| a.popupWebView()) {
            let scripts = popup.configuration().userContentController();
            if scripts.userScripts().iter().all(|s| s.source().to_string() != PAGE_FIXES) {
                scripts.addUserScript(&page_fixes(mtm));
            }
        }
    }
}

/// 選單列（和底下的子選單）已經有這個快速鍵嗎？
fn in_menu(menu: &NSMenu, event: &NSEvent) -> bool {
    let keys = NSEventModifierFlags::Command | NSEventModifierFlags::Option | NSEventModifierFlags::Control | NSEventModifierFlags::Shift;
    let key = event.charactersIgnoringModifiers().map(|k| k.to_string().to_lowercase()).unwrap_or_default();
    let held = event.modifierFlags() & keys;
    menu.itemArray().iter().any(|item| {
        let own = item.keyEquivalent().to_string().to_lowercase();
        (!own.is_empty() && own == key && item.keyEquivalentModifierMask() & keys == held)
            || item.submenu().is_some_and(|m| in_menu(&m, event))
    })
}

/// 快速鍵。只處理一般視窗的，用過的就不再傳給網頁。
fn watch_shortcuts() {
    let pressed = RcBlock::new(|event: NonNull<NSEvent>| -> *mut NSEvent {
        let pass = event.as_ptr();
        let Some(mtm) = MainThreadMarker::new() else { return pass };
        let event = unsafe { event.as_ref() };
        let Some(window) = event.window(mtm) else { return pass };
        if !MODEL.with(|m| m.borrow().windows.iter().any(|w| std::ptr::eq(w.window, &*window))) {
            return pass;
        }
        if NSApplication::sharedApplication(mtm).mainMenu().is_some_and(|m| in_menu(&m, event)) {
            return pass; // 擴充功能不能搶走 ⌘T、⌘W 這些
        }
        let contexts: Vec<_> = CONTEXTS.with(|c| c.borrow().values().cloned().collect());
        let used = contexts.iter().any(|c| unsafe {
            // 這個名字的快速鍵等於按下按鈕
            if c.commandForEvent(event).is_some_and(|c| c.identifier().to_string() == "_execute_action") {
                let active = MODEL.with(|m| m.borrow().windows.iter().find(|w| std::ptr::eq(w.window, &*window)).and_then(|w| w.tabs.get(w.active)).map(|t| t.id));
                prepare_popup(c, active.and_then(tab_object).as_deref());
            }
            c.performCommandForEvent(event)
        });
        if used { null_mut() } else { pass }
    });
    // 一直用到程式結束，不用留著拿來取消的物件
    std::mem::forget(unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(NSEventMask::KeyDown, &pressed) });
}

// ---------- 視窗和分頁的快照 ----------

#[derive(Default)]
pub struct Model {
    pub windows: Vec<WindowState>,
    /// 最近使用的是私密視窗時是 None
    pub focused: Option<WindowId>,
}

pub struct WindowState {
    pub id: WindowId,
    /// 只用來比對，不能拿來用
    pub window: *const NSWindow,
    pub tabs: Vec<TabState>,
    pub active: usize,
    pub frame: NSRect,
    pub screen: NSRect,
    pub state: WKWebExtensionWindowState,
}

pub struct TabState {
    pub id: u64,
    pub view: Option<Weak<WKWebView>>,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub pinned: bool,
    pub muted: bool,
    pub playing: bool,
    pub zoom: f64,
}

thread_local! {
    /// WebKit 用物件的位址認視窗和分頁，所以同一個要一直是同一個物件
    static WINDOW_OBJECTS: RefCell<HashMap<WindowId, Retained<WindowObject>>> = RefCell::default();
    static TAB_OBJECTS: RefCell<HashMap<u64, Retained<TabObject>>> = RefCell::default();
}

fn window_object(id: WindowId) -> Option<Retained<Window>> {
    let object = WINDOW_OBJECTS.with(|o| o.borrow().get(&id).cloned())?;
    Some(ProtocolObject::from_retained(object))
}

fn tab_object(id: u64) -> Option<Retained<Tab>> {
    let object = TAB_OBJECTS.with(|o| o.borrow().get(&id).cloned())?;
    Some(ProtocolObject::from_retained(object))
}

/// 在快照裡找分頁。`f` 裡面不能呼叫 WebKit：它可能馬上又問回來。
fn with_tab<R>(id: u64, f: impl FnOnce(&WindowState, usize) -> R) -> Option<R> {
    MODEL.with(|m| {
        let model = m.borrow();
        let (w, i) = model.windows.iter().find_map(|w| Some((w, w.tabs.iter().position(|t| t.id == id)?)))?;
        Some(f(w, i))
    })
}

fn with_window<R>(id: WindowId, f: impl FnOnce(&WindowState) -> R) -> Option<R> {
    MODEL.with(|m| m.borrow().windows.iter().find(|w| w.id == id).map(f))
}

/// 兩份快照之間發生的事，照要通知的順序。
#[derive(Debug, PartialEq)]
enum Change {
    WindowOpened(WindowId),
    TabOpened(u64),
    /// 分頁、原本的位置、原本的視窗
    TabMoved(u64, usize, WindowId),
    TabActivated(u64, Option<u64>),
    TabChanged(u64, Changed),
    TabClosed(u64, bool),
    WindowClosed(WindowId),
    Focused(Option<WindowId>),
}

fn changes(old: &Model, new: &Model) -> Vec<Change> {
    let place = |model: &Model, id: u64| {
        model.windows.iter().find_map(|w| Some((w.id, w.tabs.iter().position(|t| t.id == id)?)))
    };
    let mut out = Vec::new();
    let mut activated = Vec::new();
    for w in &new.windows {
        let before = old.windows.iter().find(|o| o.id == w.id);
        if before.is_none() {
            out.push(Change::WindowOpened(w.id));
        }
        for t in &w.tabs {
            match place(old, t.id) {
                None => out.push(Change::TabOpened(t.id)),
                Some((window, index)) if window != w.id => out.push(Change::TabMoved(t.id, index, window)),
                Some(_) => {}
            }
        }
        if let Some(before) = before {
            for id in moved(before, w) {
                let index = before.tabs.iter().position(|t| t.id == id).unwrap_or(0);
                out.push(Change::TabMoved(id, index, w.id));
            }
        }
        let active = |w: &WindowState| w.tabs.get(w.active).map(|t| t.id);
        let previous = before.and_then(active);
        if let Some(now) = active(w).filter(|now| Some(*now) != previous) {
            let still_open = previous.filter(|id| place(new, *id).is_some());
            activated.push(Change::TabActivated(now, still_open));
        }
    }
    out.extend(activated);
    for t in new.windows.iter().flat_map(|w| &w.tabs) {
        let Some(o) = old.windows.iter().flat_map(|w| &w.tabs).find(|o| o.id == t.id) else { continue };
        let mut changed = Changed::None;
        for (differs, what) in [
            (o.url != t.url, Changed::URL),
            (o.title != t.title, Changed::Title),
            (o.loading != t.loading, Changed::Loading),
            (o.pinned != t.pinned, Changed::Pinned),
            (o.muted != t.muted, Changed::Muted),
            (o.playing != t.playing, Changed::PlayingAudio),
            (o.zoom != t.zoom, Changed::ZoomFactor),
        ] {
            if differs {
                changed |= what;
            }
        }
        if changed != Changed::None {
            out.push(Change::TabChanged(t.id, changed));
        }
    }
    for w in &old.windows {
        let closing = !new.windows.iter().any(|n| n.id == w.id);
        let gone = w.tabs.iter().filter(|t| place(new, t.id).is_none());
        out.extend(gone.map(|t| Change::TabClosed(t.id, closing)));
        if closing {
            out.push(Change::WindowClosed(w.id));
        }
    }
    if old.focused != new.focused {
        out.push(Change::Focused(new.focused));
    }
    out
}

/// 同一個視窗裡換了順序的分頁。旁邊開了或關了分頁而跟著移位的不算。
fn moved(old: &WindowState, new: &WindowState) -> Vec<u64> {
    let ids = |w: &WindowState, other: &WindowState| -> Vec<u64> {
        w.tabs.iter().map(|t| t.id).filter(|id| other.tabs.iter().any(|t| t.id == *id)).collect()
    };
    let (mut before, mut after) = (ids(old, new), ids(new, old));
    let mut found = Vec::new();
    // 每次拿掉位置差最多的那一個，直到剩下的順序一樣
    while before != after {
        let distance = |id: &u64| {
            let at = |list: &[u64]| list.iter().position(|x| x == id).unwrap_or(0);
            at(&before).abs_diff(at(&after))
        };
        let Some(id) = after.iter().copied().max_by_key(distance) else { break };
        before.retain(|x| *x != id);
        after.retain(|x| *x != id);
        found.push(id);
    }
    found
}

/// 換成新的快照，並把差別通知 WebKit。
pub fn update(new: Model, mtm: MainThreadMarker) {
    let Some(controller) = controller() else { return };
    let changes = MODEL.with(|m| {
        let changes = changes(&m.borrow(), &new);
        *m.borrow_mut() = new;
        changes
    });
    // 從這裡開始 WebKit 可能隨時問回來，所以上面的借用要先結束，問得到的都是新的
    let (mut closed_tabs, mut closed_windows) = (Vec::new(), Vec::new());
    for change in &changes {
        match change {
            Change::WindowOpened(id) => {
                let object = unsafe { msg_send![super(WindowObject::alloc(mtm).set_ivars(*id)), init] };
                WINDOW_OBJECTS.with(|o| o.borrow_mut().insert(*id, object));
            }
            Change::TabOpened(id) => {
                let object = unsafe { msg_send![super(TabObject::alloc(mtm).set_ivars(*id)), init] };
                TAB_OBJECTS.with(|o| o.borrow_mut().insert(*id, object));
            }
            _ => {}
        }
    }
    for change in changes {
        let tab = |id| tab_object(id).expect("開分頁時就建立了");
        unsafe {
            match change {
                Change::WindowOpened(id) => controller.didOpenWindow(&window_object(id).expect("剛建立")),
                Change::TabOpened(id) => controller.didOpenTab(&tab(id)),
                Change::TabMoved(id, index, window) => {
                    controller.didMoveTab_fromIndex_inWindow(&tab(id), index, window_object(window).as_deref())
                }
                Change::TabActivated(id, previous) => {
                    controller.didActivateTab_previousActiveTab(&tab(id), previous.map(tab).as_deref())
                }
                Change::TabChanged(id, what) => controller.didChangeTabProperties_forTab(what, &tab(id)),
                Change::TabClosed(id, window_closing) => {
                    controller.didCloseTab_windowIsClosing(&tab(id), window_closing);
                    closed_tabs.push(id);
                }
                Change::WindowClosed(id) => {
                    controller.didCloseWindow(&window_object(id).expect("開視窗時就建立了"));
                    closed_windows.push(id);
                }
                Change::Focused(id) => controller.didFocusWindow(id.and_then(window_object).as_deref()),
            }
        }
    }
    TAB_OBJECTS.with(|o| o.borrow_mut().retain(|id, _| !closed_tabs.contains(id)));
    WINDOW_OBJECTS.with(|o| o.borrow_mut().retain(|id, _| !closed_windows.contains(id)));
}

pub fn is_tracking() -> bool {
    MODEL.with(|m| !m.borrow().windows.is_empty())
}

// ---------- 給 WebKit 的物件 ----------

/// 排進主迴圈，做完再告訴擴充功能。`job` 回傳 false 表示分頁或視窗已經不在了。
fn act(done: &Done, job: impl FnOnce(&mut App) -> bool + 'static) {
    let done = done.copy();
    later(move |app, _| {
        if job(app) {
            app.sync_extensions(); // 接下來它問到的要是改過之後的樣子
            done.call((null_mut(),));
        } else {
            done.call((Retained::as_ptr(&failed("分頁或視窗已經關掉了")) as *mut NSError,));
        }
    });
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenExtensionTab"]
    #[ivars = u64]
    struct TabObject;

    unsafe impl NSObjectProtocol for TabObject {}

    unsafe impl WKWebExtensionTab for TabObject {
        #[unsafe(method_id(windowForWebExtensionContext:))]
        fn window(&self, _context: &WKWebExtensionContext) -> Option<Retained<Window>> {
            self.with(|w, _| w.id).and_then(window_object)
        }

        #[unsafe(method(indexInWindowForWebExtensionContext:))]
        fn index(&self, _context: &WKWebExtensionContext) -> usize {
            self.with(|_, i| i).unwrap_or(isize::MAX as usize)
        }

        /// 內部頁面（設定、密碼、歷程記錄）不給，擴充功能就沒辦法在上面執行程式。
        #[unsafe(method_id(webViewForWebExtensionContext:))]
        fn web_view(&self, context: &WKWebExtensionContext) -> Option<Retained<WKWebView>> {
            self.open_to(context, |tab| tab.view.as_ref()?.load()).flatten()
        }

        #[unsafe(method_id(titleForWebExtensionContext:))]
        fn title(&self, context: &WKWebExtensionContext) -> Option<Retained<NSString>> {
            self.open_to(context, |tab| text(&tab.title))
        }

        #[unsafe(method_id(urlForWebExtensionContext:))]
        fn url(&self, context: &WKWebExtensionContext) -> Option<Retained<NSURL>> {
            self.open_to(context, |tab| text(&tab.url)).and_then(|url| NSURL::URLWithString(&url))
        }

        #[unsafe(method(isPinnedForWebExtensionContext:))]
        fn is_pinned(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| w.tabs[i].pinned).unwrap_or(false)
        }

        #[unsafe(method(isMutedForWebExtensionContext:))]
        fn is_muted(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| w.tabs[i].muted).unwrap_or(false)
        }

        #[unsafe(method(isPlayingAudioForWebExtensionContext:))]
        fn is_playing(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| w.tabs[i].playing).unwrap_or(false)
        }

        #[unsafe(method(isLoadingCompleteForWebExtensionContext:))]
        fn is_loaded(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| !w.tabs[i].loading).unwrap_or(true)
        }

        #[unsafe(method(isSelectedForWebExtensionContext:))]
        fn is_selected(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| i == w.active).unwrap_or(false)
        }

        #[unsafe(method(zoomFactorForWebExtensionContext:))]
        fn zoom(&self, _context: &WKWebExtensionContext) -> f64 {
            self.with(|w, i| w.tabs[i].zoom).unwrap_or(1.0)
        }

        /// 使用者按了擴充功能的按鈕，就讓它用這一頁，不用再問一次。
        #[unsafe(method(shouldGrantPermissionsOnUserGestureForWebExtensionContext:))]
        fn grants_on_gesture(&self, _context: &WKWebExtensionContext) -> bool {
            self.with(|w, i| !off_limits(&w.tabs[i].url)).unwrap_or(false)
        }

        #[unsafe(method(loadURL:forWebExtensionContext:completionHandler:))]
        fn load_url(&self, url: &NSURL, context: &WKWebExtensionContext, done: &Done) {
            let Some(url) = openable(url, context) else { return refuse(done) };
            self.act(done, move |b, i| b.load_in_tab(i, &url));
        }

        #[unsafe(method(reloadFromOrigin:forWebExtensionContext:completionHandler:))]
        fn reload(&self, from_origin: bool, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, move |b, i| b.reload_tab(i, from_origin));
        }

        #[unsafe(method(goBackForWebExtensionContext:completionHandler:))]
        fn go_back(&self, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, |b, i| drop(b.tabs[i].view.as_ref().map(|v| v.go_back())));
        }

        #[unsafe(method(goForwardForWebExtensionContext:completionHandler:))]
        fn go_forward(&self, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, |b, i| drop(b.tabs[i].view.as_ref().map(|v| v.go_forward())));
        }

        #[unsafe(method(activateForWebExtensionContext:completionHandler:))]
        fn activate(&self, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, |b, i| b.select(i));
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn close(&self, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, |b, i| b.close_tab(i));
        }

        #[unsafe(method(setPinned:forWebExtensionContext:completionHandler:))]
        fn set_pinned(&self, pinned: bool, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, move |b, i| b.set_pinned(i, pinned));
        }

        #[unsafe(method(setMuted:forWebExtensionContext:completionHandler:))]
        fn set_muted(&self, muted: bool, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, move |b, i| b.set_muted(i, muted));
        }

        #[unsafe(method(setZoomFactor:forWebExtensionContext:completionHandler:))]
        fn set_zoom(&self, zoom: f64, _context: &WKWebExtensionContext, done: &Done) {
            self.act(done, move |b, i| b.apply_zoom(i, crate::tabstrip::valid_zoom(zoom)));
        }
    }
);

impl TabObject {
    fn with<R>(&self, f: impl FnOnce(&WindowState, usize) -> R) -> Option<R> {
        with_tab(*self.ivars(), f)
    }

    /// 這個擴充功能可以碰的分頁。內部頁面和別的擴充功能的頁面，連是什麼都不說。
    fn open_to<R>(&self, context: &WKWebExtensionContext, f: impl FnOnce(&TabState) -> R) -> Option<R> {
        let me = id_of(context);
        self.with(|w, i| {
            let tab = &w.tabs[i];
            let theirs = tab.url.strip_prefix(SCHEME).and_then(|u| u.strip_prefix("://"));
            let own = theirs.is_none_or(|u| u.split(['/', '?', '#']).next() == Some(&me));
            (own && !tab.url.starts_with(ui::ORIGIN)).then(|| f(tab))
        })
        .flatten()
    }

    fn act(&self, done: &Done, job: impl FnOnce(&mut crate::Browser, usize) + 'static) {
        let id = *self.ivars();
        act(done, move |app| {
            let found = app.windows.iter_mut().find_map(|w| w.tab_index(id).map(|i| (w, i)));
            found.map(|(browser, i)| job(browser, i)).is_some()
        });
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenExtensionWindow"]
    #[ivars = WindowId]
    struct WindowObject;

    unsafe impl NSObjectProtocol for WindowObject {}

    unsafe impl WKWebExtensionWindow for WindowObject {
        #[unsafe(method_id(tabsForWebExtensionContext:))]
        fn tabs(&self, _context: &WKWebExtensionContext) -> Retained<NSArray<Tab>> {
            let ids = with_window(*self.ivars(), |w| w.tabs.iter().map(|t| t.id).collect::<Vec<_>>());
            let tabs: Vec<_> = ids.unwrap_or_default().into_iter().filter_map(tab_object).collect();
            NSArray::from_retained_slice(&tabs)
        }

        #[unsafe(method_id(activeTabForWebExtensionContext:))]
        fn active_tab(&self, _context: &WKWebExtensionContext) -> Option<Retained<Tab>> {
            with_window(*self.ivars(), |w| w.tabs.get(w.active).map(|t| t.id)).flatten().and_then(tab_object)
        }

        #[unsafe(method(windowTypeForWebExtensionContext:))]
        fn kind(&self, _context: &WKWebExtensionContext) -> WKWebExtensionWindowType {
            WKWebExtensionWindowType::Normal
        }

        #[unsafe(method(windowStateForWebExtensionContext:))]
        fn state(&self, _context: &WKWebExtensionContext) -> WKWebExtensionWindowState {
            with_window(*self.ivars(), |w| w.state).unwrap_or(WKWebExtensionWindowState::Normal)
        }

        #[unsafe(method(isPrivateForWebExtensionContext:))]
        fn is_private(&self, _context: &WKWebExtensionContext) -> bool {
            false
        }

        #[unsafe(method(frameForWebExtensionContext:))]
        fn frame(&self, _context: &WKWebExtensionContext) -> NSRect {
            with_window(*self.ivars(), |w| w.frame).unwrap_or(NSRect::ZERO)
        }

        #[unsafe(method(screenFrameForWebExtensionContext:))]
        fn screen_frame(&self, _context: &WKWebExtensionContext) -> NSRect {
            with_window(*self.ivars(), |w| w.screen).unwrap_or(NSRect::ZERO)
        }

        #[unsafe(method(focusForWebExtensionContext:completionHandler:))]
        fn focus(&self, _context: &WKWebExtensionContext, done: &Done) {
            let id = *self.ivars();
            act(done, move |app| {
                app.windows.iter().find(|w| w.window.id() == id).map(|w| w.window.set_focus()).is_some()
            });
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn close(&self, _context: &WKWebExtensionContext, done: &Done) {
            let id = *self.ivars();
            act(done, move |app| {
                app.request_close_window(id);
                true
            });
        }
    }
);

/// 擴充功能可以開的網址：一般網頁和它自己的頁面。不能開內部頁面、本機檔案或別的擴充功能的。
fn openable(url: &NSURL, context: &WKWebExtensionContext) -> Option<String> {
    let url = url.absoluteString()?.to_string();
    (is_web(&url) || url == "about:blank" || owner(&url).is_some_and(|id| id == id_of(context))).then_some(url)
}

fn refuse(done: &Done) {
    done.call((Retained::as_ptr(&failed("Lumen 不讓擴充功能開這個網址")) as *mut NSError,));
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenExtensionDelegate"]
    #[ivars = ()]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl WKWebExtensionControllerDelegate for Delegate {
        /// 最近使用的要在第一個。
        #[unsafe(method_id(webExtensionController:openWindowsForExtensionContext:))]
        fn open_windows(
            &self,
            _controller: &WKWebExtensionController,
            _context: &WKWebExtensionContext,
        ) -> Retained<NSArray<Window>> {
            let mut ids: Vec<_> = MODEL.with(|m| {
                let model = m.borrow();
                model.windows.iter().map(|w| (Some(w.id) != model.focused, w.id)).collect()
            });
            ids.sort_by_key(|(behind, _)| *behind);
            let windows: Vec<_> = ids.into_iter().filter_map(|(_, id)| window_object(id)).collect();
            NSArray::from_retained_slice(&windows)
        }

        #[unsafe(method_id(webExtensionController:focusedWindowForExtensionContext:))]
        fn focused_window(
            &self,
            _controller: &WKWebExtensionController,
            _context: &WKWebExtensionContext,
        ) -> Option<Retained<Window>> {
            MODEL.with(|m| m.borrow().focused).and_then(window_object)
        }

        #[unsafe(method(webExtensionController:openNewTabUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_tab(
            &self,
            _controller: &WKWebExtensionController,
            config: &WKWebExtensionTabConfiguration,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut Tab, *mut NSError)>,
        ) {
            let url = match unsafe { config.url() } {
                Some(url) => openable(&url, context),
                None => Some(ui::NEWTAB_URL.to_string()),
            };
            let Some(url) = url else {
                return done.call((null_mut(), Retained::as_ptr(&failed("Lumen 不讓擴充功能開這個網址")) as *mut NSError));
            };
            let window = unsafe { config.window() }.and_then(|w| {
                let wanted = Retained::as_ptr(&w).cast::<()>();
                WINDOW_OBJECTS.with(|o| {
                    o.borrow().iter().find(|(_, object)| Retained::as_ptr(object).cast::<()>() == wanted).map(|(id, _)| *id)
                })
            });
            let (index, active, pinned, muted) = unsafe {
                (config.index(), config.shouldBeActive(), config.shouldBePinned(), config.shouldBeMuted())
            };
            let done = done.copy();
            later(move |app, target| {
                let id = app.open_for_extension(target, window, &url, active, |browser, id| {
                    if pinned && let Some(i) = browser.tab_index(id) {
                        browser.set_pinned(i, true);
                    }
                    if muted && let Some(i) = browser.tab_index(id) {
                        browser.set_muted(i, true);
                    }
                    if index < browser.tabs.len() {
                        browser.move_tab(id, index);
                    }
                });
                app.sync_extensions();
                let tab = tab_object(id);
                done.call((tab.as_ref().map_or(null_mut(), |t| Retained::as_ptr(t).cast_mut()), null_mut()));
            });
        }

        /// 小視窗（`type: "popup"`）也開成一般的視窗。
        #[unsafe(method(webExtensionController:openNewWindowUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_window(
            &self,
            _controller: &WKWebExtensionController,
            config: &WKWebExtensionWindowConfiguration,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut Window, *mut NSError)>,
        ) {
            let asked = unsafe { config.tabURLs() }.to_vec();
            let mut urls: Vec<String> = asked.iter().filter_map(|u| openable(u, context)).collect();
            // 私密視窗裡沒有擴充功能，不能假裝開了
            if urls.len() < asked.len() || unsafe { config.shouldBePrivate() } {
                return done.call((null_mut(), Retained::as_ptr(&failed("Lumen 不讓擴充功能開這個視窗")) as *mut NSError));
            }
            if urls.is_empty() {
                urls.push(ui::NEWTAB_URL.to_string());
            }
            let done = done.copy();
            later(move |app, target| {
                let window = app.open_window_for_extension(target, &urls);
                app.sync_extensions();
                let window = window_object(window);
                done.call((window.as_ref().map_or(null_mut(), |w| Retained::as_ptr(w).cast_mut()), null_mut()));
            });
        }

        #[unsafe(method(webExtensionController:openOptionsPageForExtensionContext:completionHandler:))]
        fn open_options(&self, _controller: &WKWebExtensionController, context: &WKWebExtensionContext, done: &Done) {
            let id = id_of(context);
            act(done, move |app| app.open_extension_options(&id));
        }

        #[unsafe(method(webExtensionController:promptForPermissions:inTab:forExtensionContext:completionHandler:))]
        fn ask_permissions(
            &self,
            _controller: &WKWebExtensionController,
            permissions: &NSSet<NSString>,
            _tab: Option<&Tab>,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(NonNull<NSSet<NSString>>, *mut NSDate)>,
        ) {
            let names = permissions.to_vec().iter().map(|p| p.to_string()).collect();
            ask(context, names, Vec::new(), permissions, done);
        }

        #[unsafe(method(webExtensionController:promptForPermissionMatchPatterns:inTab:forExtensionContext:completionHandler:))]
        fn ask_patterns(
            &self,
            _controller: &WKWebExtensionController,
            patterns: &NSSet<WKWebExtensionMatchPattern>,
            _tab: Option<&Tab>,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(NonNull<NSSet<WKWebExtensionMatchPattern>>, *mut NSDate)>,
        ) {
            let names = patterns.to_vec().iter().map(|p| unsafe { p.string() }.to_string()).collect();
            ask(context, Vec::new(), names, patterns, done);
        }

        #[unsafe(method(webExtensionController:promptForPermissionToAccessURLs:inTab:forExtensionContext:completionHandler:))]
        fn ask_urls(
            &self,
            _controller: &WKWebExtensionController,
            urls: &NSSet<NSURL>,
            _tab: Option<&Tab>,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(NonNull<NSSet<NSURL>>, *mut NSDate)>,
        ) {
            // 沒有主機的（例如 file:）照原樣，使用者才看得到它要什麼
            let pattern = |u: Retained<NSURL>| {
                let site = u.scheme().zip(u.host()).map(|(scheme, host)| format!("{scheme}://{host}/*"));
                site.or_else(|| u.absoluteString().map(|s| s.to_string())).unwrap_or_default()
            };
            let names = urls.to_vec().into_iter().map(pattern).collect();
            ask(context, Vec::new(), names, urls, done);
        }

        #[unsafe(method(webExtensionController:didUpdateAction:forExtensionContext:))]
        fn action_changed(
            &self,
            _controller: &WKWebExtensionController,
            _action: &WKWebExtensionAction,
            _context: &WKWebExtensionContext,
        ) {
            touch();
            later(|_, _| {}); // 處理完事件就會更新工具列
        }

        #[unsafe(method(webExtensionController:presentPopupForAction:forExtensionContext:completionHandler:))]
        fn show_popup(
            &self,
            _controller: &WKWebExtensionController,
            action: &WKWebExtensionAction,
            context: &WKWebExtensionContext,
            done: &Done,
        ) {
            let (action, id, done) = (action.retain(), id_of(context), done.copy());
            POPUP.with(|p| p.replace(Some((action.clone(), Weak::default()))));
            later(move |app, _| {
                let Some(browser) = app.front_normal() else {
                    return done.call((Retained::as_ptr(&failed("沒有開著的視窗")) as *mut NSError,));
                };
                // 按鈕在哪裡只有外框知道
                let chrome: Retained<WKWebView> = Retained::into_super(wry::WebViewExtMacOS::webview(&browser.chrome));
                let script = format!("window.lumen && lumen.extensionAnchor({})", serde_json::json!(id));
                let view = chrome.clone();
                page::run_quietly(&chrome, &script, move |rect| {
                    let [x, y, w, h] = serde_json::from_str(&rect).unwrap_or([0.0, 0.0, 1.0, 1.0]);
                    let rect = NSRect::new(objc2_foundation::NSPoint::new(x, y), NSSize::new(w, h));
                    if let (Some(popover), Some(_)) = (unsafe { action.popupPopover() }, view.window()) {
                        // WKWebView 的座標往下為正，所以「最大的 Y」是下面
                        popover.showRelativeToRect_ofView_preferredEdge(rect, &view, NSRectEdge::MaxY);
                        POPUP.with(|p| p.replace(Some((action.clone(), Weak::from_retained(&popover)))));
                    }
                    done.call((null_mut(),));
                });
            });
        }
    }
);

/// 執行中的擴充功能要更多權限。只有全部同意和全部拒絕兩種。
fn ask<T: Message + 'static>(
    context: &WKWebExtensionContext,
    permissions: Vec<String>,
    hosts: Vec<String>,
    wanted: &NSSet<T>,
    done: &DynBlock<dyn Fn(NonNull<NSSet<T>>, *mut NSDate)>,
) {
    if hosts.iter().any(|p| off_limits(p)) || (permissions.is_empty() && hosts.is_empty()) {
        return done.call((NonNull::from(&*NSSet::new()), null_mut()));
    }
    let (id, wanted, done) = (id_of(context), wanted.retain(), done.copy());
    let asked = id.clone();
    later(move |app, _| {
        app.ask_extension_permissions(&id, permissions, hosts, move |allowed| {
            let granted = if allowed { wanted } else { NSSet::new() };
            done.call((NonNull::from(&*granted), null_mut()));
            // 等 WebKit 套用完這次的授權
            later(move |_, _| {
                if let Some((context, mtm)) = self::context(&asked).zip(MainThreadMarker::new()) {
                    forbid(&context, mtm);
                }
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn some_sites_cannot_be_granted() {
        for bad in ["https://chromewebstore.google.com/*", "*://chrome.google.com/webstore/*", "*://ChromeWebStore.google.com/*", "chrome-extension://*/*"] {
            assert!(off_limits(bad), "{bad}");
        }
        for fine in ["<all_urls>", "*://*/*", "https://google.com/*", "https://www.google.com/*"] {
            assert!(!off_limits(fine), "{fine}");
        }
    }

    fn tab(id: u64) -> TabState {
        TabState {
            id,
            view: None,
            url: format!("https://{id}.example/"),
            title: String::new(),
            loading: false,
            pinned: false,
            muted: false,
            playing: false,
            zoom: 1.0,
        }
    }

    fn window(id: WindowId, tabs: &[u64], active: usize) -> WindowState {
        WindowState {
            id,
            window: std::ptr::null(),
            tabs: tabs.iter().copied().map(tab).collect(),
            active,
            frame: NSRect::ZERO,
            screen: NSRect::ZERO,
            state: WKWebExtensionWindowState::Normal,
        }
    }

    fn model(windows: Vec<WindowState>) -> Model {
        Model { focused: windows.first().map(|w| w.id), windows }
    }

    #[test]
    fn tells_what_happened_to_tabs() {
        use Change::*;
        // 測試裡沒辦法建立兩個不同的視窗編號，跨視窗的部分由端對端測試檢查
        let w = unsafe { WindowId::dummy() };
        let base = || model(vec![window(w, &[1, 2, 3], 0)]);
        let to = |tabs: &[u64], active| changes(&base(), &model(vec![window(w, tabs, active)]));
        assert_eq!(
            changes(&Model::default(), &base()),
            [WindowOpened(w), TabOpened(1), TabOpened(2), TabOpened(3), TabActivated(1, None), Focused(Some(w))]
        );
        assert_eq!(changes(&base(), &base()), []);
        // 插入和關掉分頁時，後面跟著移位的不算移動
        assert_eq!(to(&[1, 4, 2, 3], 1), [TabOpened(4), TabActivated(4, Some(1))]);
        assert_eq!(to(&[2, 3], 0), [TabActivated(2, None), TabClosed(1, false)]);
        // 把第一個拖到最後，只有它移動了
        assert_eq!(to(&[2, 3, 1], 2), [TabMoved(1, 0, w)]);
        assert_eq!(to(&[3, 1, 2], 1), [TabMoved(3, 2, w)]);
        assert_eq!(
            changes(&base(), &Model::default()),
            [TabClosed(1, true), TabClosed(2, true), TabClosed(3, true), WindowClosed(w), Focused(None)]
        );
        let mut loading = base();
        loading.windows[0].tabs[1].loading = true;
        loading.windows[0].tabs[1].url = "https://new.example/".into();
        assert_eq!(changes(&base(), &loading), [TabChanged(2, Changed::Loading | Changed::URL)]);
    }
}
