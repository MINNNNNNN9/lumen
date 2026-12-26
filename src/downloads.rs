//! 下載：接手 WebKit 的下載，提供進度、暫停／續傳、取消，以及完成後的檔案位置。
//!
//! wry 也有下載回呼，但在 macOS 上完成時不給檔案路徑，也沒有進度與取消；而且它的
//! 下載 delegate 跟著分頁走，分頁一關就收不到結果。所以這裡用自己的 delegate：
//! 整個程式共用兩個（一般視窗和私密視窗），下載和開始它的分頁脫鉤。
//!
//! 接手的方式是把 wry navigation delegate 的兩個 `didBecomeDownload` 方法換成我們的
//! 實作。不像 `dialogs` 那樣包一層代理，是因為 wry 的 navigation delegate 會抓住
//! WKWebView，代理再掛回 WebView 身上就成了循環，關掉的分頁永遠不會釋放。
//!
//! WebKit 沒有真正的「暫停」：暫停是取消並留下續傳資料，續傳是用那份資料開一個新的
//! WKDownload 接著寫同一個檔案。連線中斷而失敗時 WebKit 也會給續傳資料，一樣可以接著抓。
//! 續傳資料裡有原本的請求標頭（可能含 cookie），所以只放在記憶體，不寫進磁碟。
//!
//! 設定成每次詢問儲存位置時，WebKit 會等我們回覆檔案要放哪裡。面板不會卡住主迴圈，
//! 等待中的下載排在 `ASKING`，一次問一個；不管使用者選了、取消了、下載自己失敗了、
//! 還是 Lumen 要結束了，每一個都一定要回覆，否則 WebKit 會丟例外。

use crate::panels;
use crate::private::is_private;
use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSApplication, NSSavePanel, NSWindow};
use objc2_foundation::{
    NSData, NSError, NSFileManager, NSHTTPURLResponse, NSProgressReporting, NSString, NSURL, NSURLRequest, NSURLResponse,
};
use objc2_web_kit::{WKDownload, WKDownloadDelegate, WKWebView};
use std::cell::{Cell, RefCell};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};

/// NSURLErrorCancelled
const CANCELLED: isize = -999;

pub enum Event {
    /// `replaces` 是「重新下載」時，原本那筆紀錄的編號；`moved` 表示使用者選的資料夾
    /// 不見了，改存到系統的下載資料夾；`private` 是從私密視窗開始的
    Started { id: u64, url: String, path: PathBuf, replaces: Option<u64>, moved: bool, private: bool },
    Paused { id: u64 },
    Resumed { id: u64 },
    Finished { id: u64 },
    /// `id` 是 None 表示還沒決定存到哪裡就失敗了（不會有 `Started`）
    Failed { id: Option<u64>, error: String },
}

struct Active {
    id: u64,
    path: PathBuf,
    download: Retained<WKDownload>,
    /// 伺服器支援續傳，所以可以暫停
    can_pause: bool,
    /// 已經要求暫停，等 WebKit 交出續傳資料
    pausing: bool,
    /// 續傳前就收到的（已收到, 總大小）；沒續傳過是 (0, None)
    base: (u64, Option<u64>),
}

/// 停下來、手上有續傳資料的下載：使用者暫停的，或連線中斷而失敗的。
struct Halted {
    id: u64,
    path: PathBuf,
    data: Retained<NSData>,
    progress: (u64, Option<u64>),
    /// 已經要求續傳，等 WebKit 開始
    resuming: bool,
}

/// WebKit 問了要存到哪裡、還沒回覆的下載。只能用 [`Pending::start`] 或
/// [`Pending::cancel`] 結束，兩者都會回覆 WebKit。
struct Pending {
    download: Retained<WKDownload>,
    /// 整理過、可以放心放進資料夾的檔名
    name: String,
    dir: PathBuf,
    url: String,
    can_pause: bool,
    replaces: Option<u64>,
    moved: bool,
    private: bool,
    done: RcBlock<dyn Fn(*mut NSURL)>,
}

/// 正在問（或排隊等著問）使用者要存到哪裡的下載。
struct Asking {
    key: u64,
    pending: Pending,
    /// 已經輪到它，面板開出去了
    shown: bool,
    /// 面板附在哪個視窗。視窗一藏起來面板就脫離了，所以要自己記
    window: Option<Retained<NSWindow>>,
    panel: Option<Retained<NSSavePanel>>,
}

/// 下載要放哪裡，由設定決定。
#[derive(Default)]
struct Place {
    /// 使用者選的資料夾；None 是系統的下載資料夾
    dir: Option<PathBuf>,
    ask: bool,
    /// 上次在面板選的資料夾，連續存好幾個檔案時不用每次重選
    last: Option<PathBuf>,
}

type Callback = Box<dyn Fn(Event)>;

thread_local! {
    static CALLBACK: RefCell<Option<Callback>> = const { RefCell::new(None) };
    /// （一般視窗的, 私密視窗的）
    static DELEGATES: RefCell<Option<(Retained<Delegate>, Retained<Delegate>)>> = const { RefCell::new(None) };
    static ACTIVE: RefCell<Vec<Active>> = const { RefCell::new(Vec::new()) };
    static HALTED: RefCell<Vec<Halted>> = const { RefCell::new(Vec::new()) };
    /// 使用者按「重新下載」、還沒決定存檔位置的：(新的下載, 原本紀錄的編號)
    static RETRIES: RefCell<Vec<(Retained<WKDownload>, u64)>> = const { RefCell::new(Vec::new()) };
    static ASKING: RefCell<Vec<Asking>> = const { RefCell::new(Vec::new()) };
    static PLACE: RefCell<Place> = RefCell::default();
    static NEXT_ID: Cell<u64> = const { Cell::new(1) };
    static HOOKED: Cell<bool> = const { Cell::new(false) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "LumenDownloadDelegate"]
    #[ivars = bool]
    /// 記的是「從私密視窗開始的」。要在接手時就分好：之後分頁可能已經關了，問不到
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl WKDownloadDelegate for Delegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide_destination(
            &self,
            download: &WKDownload,
            response: &NSURLResponse,
            suggested: &NSString,
            done: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let replaces = take_retry(download);
            // 不擋的話，404 的錯誤頁會被存成檔案，還顯示「下載完成」
            if let Some(status) = http_error(response) {
                done.call((std::ptr::null_mut(),));
                // 原因已經知道了，不需要 WebKit 再回報一次「已取消」
                unsafe { download.setDelegate(None) };
                emit(Event::Failed { id: None, error: format!("網站回應錯誤 {status}") });
                return;
            }
            let request = unsafe { download.originalRequest() };
            let (chosen, ask, last) = PLACE.with(|p| {
                let p = p.borrow();
                (p.dir.clone(), p.ask, p.last.clone())
            });
            let (dir, moved) = folder(chosen.as_deref());
            let pending = Pending {
                download: download.retain(),
                name: clean_name(&suggested.to_string()),
                can_pause: request.as_ref().is_some_and(|r| can_pause(r, response)),
                url: request
                    .and_then(|r| r.URL())
                    .and_then(|u| u.absoluteString())
                    .map(|s| s.to_string())
                    .unwrap_or_default(),
                dir: dir.clone(),
                replaces,
                moved,
                private: *self.ivars(),
                done: done.copy(),
            };
            if ask {
                let dir = last.filter(|d| d.is_dir()).unwrap_or(dir);
                let key = NEXT_ID.with(|n| n.replace(n.get() + 1));
                let pending = Pending { dir, ..pending };
                ASKING.with(|a| a.borrow_mut().push(Asking { key, pending, shown: false, window: None, panel: None }));
                ask_next();
            } else {
                let _ = std::fs::create_dir_all(&dir);
                let path = free_path(&dir, &pending.name);
                pending.start(path);
            }
        }

        #[unsafe(method(downloadDidFinish:))]
        fn did_finish(&self, download: &WKDownload) {
            // 找不到表示已經被取消，不用再通知。正要暫停時剛好下載完也會走到這裡，算完成。
            if let Some(d) = take(|d| std::ptr::eq(&*d.download, download)) {
                emit(Event::Finished { id: d.id });
            }
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn did_fail(&self, download: &WKDownload, error: &NSError, resume: Option<&NSData>) {
            take_retry(download);
            // 還在問要存到哪裡就斷線了：面板沒有意義了，收掉
            if let Some(asking) = take_asking(|a| std::ptr::eq(&*a.pending.download, download)) {
                asking.close();
                ask_next();
                if error.code() != CANCELLED {
                    emit(Event::Failed { id: None, error: error.localizedDescription().to_string() });
                }
                return;
            }
            let failed = take(|d| std::ptr::eq(&*d.download, download));
            // 使用者取消的已經處理過了
            if failed.is_none() && error.code() == CANCELLED {
                return;
            }
            let id = failed.as_ref().map(|d| d.id);
            if let (Some(d), Some(data)) = (failed, resume) {
                halt(d, data);
            }
            emit(Event::Failed { id, error: error.localizedDescription().to_string() });
        }
    }
);

impl Delegate {
    fn new(private: bool, mtm: MainThreadMarker) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(private);
        unsafe { msg_send![super(this), init] }
    }
}

fn emit(event: Event) {
    CALLBACK.with(|c| {
        if let Some(callback) = &*c.borrow() {
            callback(event);
        }
    });
}

fn take(matches: impl Fn(&Active) -> bool) -> Option<Active> {
    ACTIVE.with(|a| {
        let mut active = a.borrow_mut();
        active.iter().position(matches).map(|i| active.remove(i))
    })
}

fn take_retry(download: &WKDownload) -> Option<u64> {
    RETRIES.with(|r| {
        let mut retries = r.borrow_mut();
        retries.iter().position(|(d, _)| std::ptr::eq(&**d, download)).map(|i| retries.remove(i).1)
    })
}

/// 實際要用的下載資料夾。使用者選的不見了（刪掉、外接硬碟沒接上）就退回系統的下載
/// 資料夾，第二個值是 true。不重新建立：硬碟沒接上時，那會在 /Volumes 底下建出假的資料夾。
pub fn folder(chosen: Option<&Path>) -> (PathBuf, bool) {
    match chosen {
        Some(dir) if dir.is_dir() => (dir.to_path_buf(), false),
        _ => (system_folder(), chosen.is_some()),
    }
}

pub fn system_folder() -> PathBuf {
    dirs::download_dir().unwrap_or_else(std::env::temp_dir)
}

/// 啟動時與設定改變時呼叫。
pub fn configure(dir: Option<PathBuf>, ask: bool) {
    PLACE.with(|p| {
        let mut p = p.borrow_mut();
        if p.dir != dir {
            p.last = None;
        }
        (p.dir, p.ask) = (dir, ask);
    });
}

/// 還沒下載完的檔案佔著的位置，不能拿來存別的東西。
fn in_use(path: &Path) -> bool {
    ACTIVE.with(|a| a.borrow().iter().any(|d| d.path == path))
        || HALTED.with(|h| h.borrow().iter().any(|d| d.path == path))
}

/// 沒有人用的檔名。剛決定位置的下載可能還沒在磁碟上建立檔案，所以也要避開進行中的。
fn free_path(dir: &Path, name: &str) -> PathBuf {
    unique_path(dir, name, |p| p.symlink_metadata().is_ok() || in_use(p))
}

/// 使用者在面板選好的位置 → 可以交給 WebKit 的位置（不能已經有檔案）。
fn prepare(path: PathBuf) -> Result<PathBuf, String> {
    if in_use(&path) {
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        return Ok(free_path(path.parent().unwrap_or(Path::new("/")), &name));
    }
    if path.symlink_metadata().is_err() {
        return Ok(path);
    }
    // 使用者在面板按了「取代」。下載可能失敗，所以舊檔放進垃圾桶，不直接刪掉；
    // 沒有垃圾桶的磁碟（例如網路磁碟）才刪，而且只刪檔案，不刪資料夾。
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    if NSFileManager::defaultManager().trashItemAtURL_resultingItemURL_error(&url, None).is_err() {
        std::fs::remove_file(&path).map_err(|e| format!("無法取代原本的檔案：{e}"))?;
    }
    Ok(path)
}

impl Pending {
    /// 開始下載到 `path`。
    fn start(self, path: PathBuf) {
        // 資料夾不存在或檔案已經存在的話，WebKit 會丟例外
        if !path.parent().is_some_and(Path::is_dir) || path.symlink_metadata().is_ok() {
            emit(Event::Failed { id: None, error: format!("無法存到 {}", path.display()) });
            return self.cancel();
        }
        let id = NEXT_ID.with(|n| n.replace(n.get() + 1));
        ACTIVE.with(|a| {
            a.borrow_mut().push(Active {
                id,
                path: path.clone(),
                download: self.download,
                can_pause: self.can_pause,
                pausing: false,
                base: (0, None),
            })
        });
        let file = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), false);
        let Self { url, replaces, moved, private, .. } = self;
        emit(Event::Started { id, url, path, replaces, moved, private });
        self.done.call((Retained::as_ptr(&file) as *mut NSURL,));
    }

    /// 不下載了。重新下載時按取消的話，原本那筆紀錄留著，可以再試一次。
    fn cancel(self) {
        // 原因已經知道了，不需要 WebKit 再回報一次「已取消」
        unsafe { self.download.setDelegate(None) };
        self.done.call((std::ptr::null_mut(),));
    }
}

impl Asking {
    /// 收掉面板並取消下載。
    fn close(self) {
        // 先回覆 WebKit 再關面板：關面板會觸發它的回呼，那時已經找不到這一筆，就不會重複回覆
        self.pending.cancel();
        if let Some(panel) = self.panel {
            unsafe { panel.cancel(None) };
        }
    }
}

fn take_asking(matches: impl Fn(&Asking) -> bool) -> Option<Asking> {
    ASKING.with(|a| {
        let mut asking = a.borrow_mut();
        asking.iter().position(matches).map(|i| asking.remove(i))
    })
}

/// 問排在最前面的下載要存到哪裡；已經在問了就等它。
fn ask_next() {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let next = ASKING.with(|a| {
        let mut asking = a.borrow_mut();
        let first = asking.first_mut().filter(|a| !a.shown)?;
        first.shown = true;
        // 開始下載的分頁可能已經關了，那就問在目前的視窗上
        first.window = unsafe { first.pending.download.webView() }
            .and_then(|v| v.window())
            .or_else(|| NSApplication::sharedApplication(mtm).mainWindow());
        Some((first.key, first.pending.dir.clone(), first.pending.name.clone(), first.window.clone()))
    });
    let Some((key, dir, name, window)) = next else { return };
    let panel = panels::save_as(window, &dir, &name, mtm, move |path| {
        // 找不到表示已經因為斷線或要結束而收掉了
        let Some(asking) = take_asking(|a| a.key == key) else { return };
        match path.map(prepare) {
            Some(Ok(path)) => {
                PLACE.with(|p| p.borrow_mut().last = path.parent().map(Path::to_path_buf));
                asking.pending.start(path);
            }
            Some(Err(error)) => {
                asking.pending.cancel();
                emit(Event::Failed { id: None, error });
            }
            None => asking.pending.cancel(),
        }
        ask_next();
    });
    ASKING.with(|a| {
        if let Some(asking) = a.borrow_mut().iter_mut().find(|a| a.key == key) {
            asking.panel = panel;
        }
    });
}

/// 收掉所有還在問的下載。結束程式前呼叫。
pub fn dismiss_asking() {
    // 一次全部拿出來，關掉前一個時才不會又開出下一個
    let all: Vec<Asking> = ASKING.with(|a| a.borrow_mut().drain(..).collect());
    all.into_iter().for_each(Asking::close);
}

/// 視窗要關了：取消正在這個視窗上問的下載（系統不保證還會回呼），接著問下一個。
pub fn window_closing(window: &NSWindow) {
    let here = |a: &Asking| a.window.as_ref().is_some_and(|w| **w == *window);
    if let Some(asking) = take_asking(here) {
        asking.close();
        ask_next();
    }
}

/// 留下續傳資料，之後可以用 [`resume`] 接著下載。
fn halt(active: Active, data: &NSData) {
    let progress = active.bytes();
    let halted = Halted { id: active.id, path: active.path, data: data.retain(), progress, resuming: false };
    HALTED.with(|h| h.borrow_mut().push(halted));
}

fn take_halted(id: u64) -> Option<Halted> {
    HALTED.with(|h| {
        let mut halted = h.borrow_mut();
        halted.iter().position(|d| d.id == id).map(|i| halted.remove(i))
    })
}

fn http_error(response: &NSURLResponse) -> Option<isize> {
    response.downcast_ref::<NSHTTPURLResponse>().map(|r| r.statusCode()).filter(|s| *s >= 400)
}

/// 系統只有在這些條件下才給得出續傳資料。先判斷好，不支援的就不提供暫停，
/// 否則按了暫停等於取消，已經下載的部分全部白費。
fn can_pause(request: &NSURLRequest, response: &NSURLResponse) -> bool {
    let Some(response) = response.downcast_ref::<NSHTTPURLResponse>() else { return false };
    let header = |name: &str| {
        response.valueForHTTPHeaderField(&NSString::from_str(name)).map(|v| v.to_string()).unwrap_or_default()
    };
    let method = request.HTTPMethod().map(|m| m.to_string()).unwrap_or_default();
    resumable(&method, &header("Accept-Ranges"), &header("ETag"), &header("Last-Modified"))
}

fn resumable(method: &str, accept_ranges: &str, etag: &str, last_modified: &str) -> bool {
    method.eq_ignore_ascii_case("GET")
        && accept_ranges.trim().eq_ignore_ascii_case("bytes")
        && !(etag.is_empty() && last_modified.is_empty())
}

/// 啟動時呼叫一次。`next_id` 要大於紀錄裡用過的編號。
pub fn init(mtm: MainThreadMarker, next_id: u64, callback: impl Fn(Event) + 'static) {
    NEXT_ID.with(|n| n.set(next_id));
    CALLBACK.with(|c| *c.borrow_mut() = Some(Box::new(callback)));
    DELEGATES.with(|d| *d.borrow_mut() = Some((Delegate::new(false, mtm), Delegate::new(true, mtm))));
}

/// 讓我們的 delegate 處理這個下載。
pub fn adopt(download: &WKDownload, private: bool) {
    DELEGATES.with(|d| {
        if let Some((normal, secret)) = &*d.borrow() {
            let delegate = if private { secret } else { normal };
            // delegate 是弱引用，由 DELEGATES 保管
            unsafe { download.setDelegate(Some(ProtocolObject::from_ref(&**delegate))) };
        }
    });
}

/// 取代 wry 的 `webView:navigationAction:didBecomeDownload:` 與
/// `webView:navigationResponse:didBecomeDownload:`（兩者參數型別相同）。
unsafe extern "C-unwind" fn did_become_download(
    _this: *mut AnyObject,
    _sel: Sel,
    webview: *mut WKWebView,
    _source: *mut AnyObject,
    download: *mut WKDownload,
) {
    if let Some(download) = unsafe { download.as_ref() } {
        // 問不到就當成私密的，寧可少記
        adopt(download, unsafe { webview.as_ref() }.is_none_or(is_private));
    }
}

/// 讓分頁的下載改由我們處理。所有分頁的 navigation delegate 是同一個類別，
/// 換一次就夠，之後的呼叫不做事。
pub fn install(webview: &WKWebView) {
    if HOOKED.with(|h| h.get()) {
        return;
    }
    let Some(delegate) = (unsafe { webview.navigationDelegate() }) else { return };
    let object: &AnyObject = (*delegate).as_ref();
    let class = object.class();
    type Method = unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut WKWebView, *mut AnyObject, *mut WKDownload);
    let imp: Imp = unsafe { std::mem::transmute::<Method, Imp>(did_become_download) };
    for selector in [
        sel!(webView:navigationAction:didBecomeDownload:),
        sel!(webView:navigationResponse:didBecomeDownload:),
    ] {
        match class.instance_method(selector) {
            Some(method) => {
                unsafe { method.set_implementation(imp) };
            }
            None => eprintln!("[downloads] wry 沒有實作 {selector}，這類下載無法處理"),
        }
    }
    HOOKED.with(|h| h.set(true));
}

impl Active {
    /// （已收到, 總大小）；總大小不明時是 None。
    fn bytes(&self) -> (u64, Option<u64>) {
        let progress = self.download.progress();
        // 續傳剛開始、還沒收到新資料時，進度是 0，先沿用停下來時的數字
        let received = (progress.completedUnitCount().max(0) as u64).max(self.base.0);
        (received, u64::try_from(progress.totalUnitCount()).ok().filter(|t| *t > 0).or(self.base.1))
    }
}

/// 進行中或停下來的下載收到多少、總共多少位元組。
pub fn progress(id: u64) -> Option<(u64, Option<u64>)> {
    ACTIVE
        .with(|a| a.borrow().iter().find(|d| d.id == id).map(Active::bytes))
        .or_else(|| HALTED.with(|h| h.borrow().iter().find(|d| d.id == id).map(|d| d.progress)))
}

pub fn can_pause_now(id: u64) -> bool {
    ACTIVE.with(|a| a.borrow().iter().any(|d| d.id == id && d.can_pause && !d.pausing))
}

pub fn can_resume(id: u64) -> bool {
    HALTED.with(|h| h.borrow().iter().any(|d| d.id == id && !d.resuming))
}

pub fn active_count() -> usize {
    ACTIVE.with(|a| a.borrow().len())
}

/// 全部進行中的下載合計完成的比例；有任何一個大小不明就回傳 None。
pub fn overall() -> Option<f64> {
    ACTIVE.with(|a| {
        let all: Vec<_> = a.borrow().iter().map(Active::bytes).collect();
        overall_fraction(&all)
    })
}

/// 暫停。結果用事件通知：`Paused`、剛好下載完的 `Finished`，或拿不到續傳資料的 `Failed`。
pub fn pause(id: u64) {
    let download = ACTIVE.with(|a| {
        let mut active = a.borrow_mut();
        let d = active.iter_mut().find(|d| d.id == id && d.can_pause && !d.pausing)?;
        d.pausing = true;
        Some(d.download.clone())
    });
    let Some(download) = download else { return };
    let done = RcBlock::new(move |data: *mut NSData| {
        // 等待期間可能剛好下載完，或使用者又按了取消；那邊已經處理過了
        let Some(active) = take(|d| d.id == id) else { return };
        match unsafe { data.as_ref() } {
            Some(data) => {
                halt(active, data);
                emit(Event::Paused { id });
            }
            None => emit(Event::Failed { id: Some(id), error: "這個網站不支援續傳".into() }),
        }
    });
    unsafe { download.cancel(Some(&done)) };
}

/// 接著下載。`webview` 只是用來發出請求，任何一個分頁的都可以，但私密視窗的下載要用
/// 私密視窗的分頁，一般視窗的用一般視窗的：續傳資料裡有 cookie。
pub fn resume(id: u64, webview: &WKWebView) {
    let data = HALTED.with(|h| {
        let mut halted = h.borrow_mut();
        let d = halted.iter_mut().find(|d| d.id == id && !d.resuming)?;
        d.resuming = true;
        Some(d.data.clone())
    });
    let Some(data) = data else { return };
    let private = is_private(webview);
    let done = RcBlock::new(move |download: *mut WKDownload| {
        // 還沒開始分頁就關了，WebKit 會給空的；續傳資料還在，可以再按一次
        let Some(download) = (unsafe { download.as_ref() }) else {
            HALTED.with(|h| {
                if let Some(d) = h.borrow_mut().iter_mut().find(|d| d.id == id) {
                    d.resuming = false;
                }
            });
            return;
        };
        // 等待期間使用者按了取消：檔案已經刪了，把剛開始的下載也停掉
        let Some(halted) = take_halted(id) else {
            unsafe { download.cancel(None) };
            return;
        };
        adopt(download, private);
        ACTIVE.with(|a| {
            a.borrow_mut().push(Active {
                id,
                path: halted.path,
                download: download.retain(),
                can_pause: true,
                pausing: false,
                base: halted.progress,
            })
        });
        emit(Event::Resumed { id });
    });
    // 續傳資料有問題時 WebKit 會丟 Objective-C 例外，不接住整個程式會結束。
    // 直接送訊息而不用綁定好的方法，是因為它把 block 參數宣告成不可能是空的。
    let sent = objc2::exception::catch(AssertUnwindSafe(|| unsafe {
        let _: () = msg_send![webview, resumeDownloadFromResumeData: &*data, completionHandler: &*done];
    }));
    if sent.is_err() {
        take_halted(id);
        emit(Event::Failed { id: Some(id), error: "續傳資料無法使用".into() });
    }
}

/// 下載正在看的檔案（PDF、圖片）。
pub fn start(url: &str, webview: &WKWebView) {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else { return };
    let request = NSURLRequest::requestWithURL(&url);
    let private = is_private(webview);
    let done = RcBlock::new(move |download: *mut WKDownload| {
        if let Some(download) = unsafe { download.as_ref() } {
            adopt(download, private);
        }
    });
    unsafe {
        let _: () = msg_send![webview, startDownloadUsingRequest: &*request, completionHandler: &*done];
    }
}

/// 從頭重新下載。開始後會有新的 `Started` 事件，帶著原本的編號 `replaces`。
pub fn retry(replaces: u64, url: &str, webview: &WKWebView) {
    let Some(url) = NSURL::URLWithString(&NSString::from_str(url)) else { return };
    let request = NSURLRequest::requestWithURL(&url);
    let private = is_private(webview);
    let done = RcBlock::new(move |download: *mut WKDownload| {
        if let Some(download) = unsafe { download.as_ref() } {
            RETRIES.with(|r| r.borrow_mut().push((download.retain(), replaces)));
            adopt(download, private);
        }
    });
    unsafe {
        let _: () = msg_send![webview, startDownloadUsingRequest: &*request, completionHandler: &*done];
    }
}

/// 不再需要續傳這筆（紀錄被移除了）。已經下載的部分留在磁碟上。
pub fn forget(id: u64) {
    take_halted(id);
}

/// 取消並刪掉下載到一半的檔案。回傳是否真的有取消（可能剛好已經結束）。
pub fn cancel(id: u64) -> bool {
    // 只有確定 WebKit 寫過資料才刪：決定位置時這個檔名不存在，所以收過資料的話，
    // 那個檔案就是這次下載建立的；沒收過資料的話，同名檔案可能是別人剛放的。
    let remove = |path: PathBuf, received: u64| {
        if received > 0 {
            let _ = std::fs::remove_file(path);
        }
    };
    if let Some(d) = take_halted(id) {
        remove(d.path, d.progress.0);
        return true;
    }
    let Some(active) = take(|d| d.id == id) else { return false };
    let received = active.bytes().0;
    let path = active.path;
    // 等 WebKit 停止寫入後才刪
    let done = RcBlock::new(move |_resume: *mut NSData| remove(path.clone(), received));
    unsafe { active.download.cancel(Some(&done)) };
    true
}

fn overall_fraction(all: &[(u64, Option<u64>)]) -> Option<f64> {
    let received: u64 = all.iter().map(|(r, _)| r).sum();
    let total = all.iter().map(|(_, t)| *t).sum::<Option<u64>>()?;
    (total > 0).then(|| (received as f64 / total as f64).min(1.0))
}

/// 網站建議的檔名 → 可以安全放進下載資料夾的檔名：不能跑出資料夾，也不能是隱藏檔。
pub fn clean_name(suggested: &str) -> String {
    let name: String = suggested
        .chars()
        .map(|c| if c == '/' || c == ':' || c.is_control() { '_' } else { c })
        .collect();
    let name = name.trim().trim_start_matches('.').trim_start();
    if name.is_empty() { "下載".to_string() } else { name.to_string() }
}

/// 已經有同名檔案時，在副檔名前面加上「 (1)」「 (2)」…
fn unique_path(dir: &Path, suggested: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let name = clean_name(suggested);
    let first = dir.join(&name);
    if !taken(&first) {
        return first;
    }
    let (stem, ext) = split_ext(&name);
    (1u32..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|p| !taken(p))
        .expect("總有沒用過的編號")
}

/// 切成主檔名與副檔名（含點）。`a.tar.gz` 的副檔名是 `.tar.gz`，`v1.2.zip` 是 `.zip`。
fn split_ext(name: &str) -> (&str, &str) {
    let Some(dot) = name.rfind('.').filter(|i| *i > 0) else { return (name, "") };
    let stem = &name[..dot];
    let dot = match stem.strip_suffix(".tar") {
        Some(rest) if !rest.is_empty() => rest.len(),
        _ => dot,
    };
    name.split_at(dot)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_stay_inside_the_folder() {
        assert_eq!(clean_name("報告.pdf"), "報告.pdf");
        assert_eq!(clean_name("../../.zshrc"), "_.._.zshrc");
        assert_eq!(clean_name(".bash_profile"), "bash_profile");
        assert_eq!(clean_name("a\n/b:c.txt"), "a__b_c.txt");
        assert_eq!(clean_name(".."), "下載");
        assert_eq!(clean_name("  "), "下載");
    }

    #[test]
    fn duplicates_get_numbered_before_the_extension() {
        let dir = Path::new("/d");
        let used = |list: &'static [&'static str]| move |p: &Path| list.iter().any(|u| Path::new(u) == p);
        let name = |s: &str, u: &'static [&'static str]| unique_path(dir, s, used(u)).display().to_string();
        assert_eq!(name("a.zip", &[]), "/d/a.zip");
        assert_eq!(name("a.zip", &["/d/a.zip"]), "/d/a (1).zip");
        assert_eq!(name("a.zip", &["/d/a.zip", "/d/a (1).zip"]), "/d/a (2).zip");
        assert_eq!(name("v1.2.zip", &["/d/v1.2.zip"]), "/d/v1.2 (1).zip");
        assert_eq!(name("a.tar.gz", &["/d/a.tar.gz"]), "/d/a (1).tar.gz");
        assert_eq!(name("README", &["/d/README"]), "/d/README (1)");
    }

    #[test]
    fn pausing_needs_a_resumable_response() {
        assert!(resumable("GET", "bytes", "\"abc\"", ""));
        assert!(resumable("GET", "Bytes", "", "Wed, 21 Oct 2026 07:28:00 GMT"));
        // 沒有版本資訊就無法確認檔案沒變過
        assert!(!resumable("GET", "bytes", "", ""));
        assert!(!resumable("GET", "none", "\"abc\"", ""));
        assert!(!resumable("GET", "", "\"abc\"", ""));
        assert!(!resumable("POST", "bytes", "\"abc\"", ""));
    }

    #[test]
    fn overall_needs_every_size() {
        assert_eq!(overall_fraction(&[(50, Some(100)), (0, Some(100))]), Some(0.25));
        assert_eq!(overall_fraction(&[(50, Some(100)), (10, None)]), None);
        assert_eq!(overall_fraction(&[]), None);
    }
}
