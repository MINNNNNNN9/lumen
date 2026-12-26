//! 書籤用的系統視窗：改名／新增資料夾的輸入表單、確認、開檔與存檔面板，全部附在
//! 視窗上。檔案路徑只會從這裡的系統面板來，不接受頁面給的。

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSAlert, NSAlertFirstButtonReturn, NSModalResponse, NSModalResponseAbort, NSModalResponseOK, NSOpenPanel, NSPasteboard,
    NSPasteboardNameDrag, NSSavePanel, NSTextField, NSView, NSWindow,
};
use objc2_foundation::{NSArray, NSPoint, NSRect, NSSize, NSString};
use std::cell::RefCell;
use std::path::PathBuf;

const LABEL_W: f64 = 40.0;
const FIELD_W: f64 = 300.0;
const FIELD_H: f64 = 24.0;
const ROW_H: f64 = 32.0;

thread_local! {
    /// 開著的：(視窗的位址, 表單或面板)。一個視窗一次只能有一張，後來的會排隊，所以不重複開
    static OPEN: RefCell<Vec<(usize, Retained<NSWindow>)>> = const { RefCell::new(Vec::new()) };
}

fn address(window: &NSWindow) -> usize {
    window as *const NSWindow as usize
}

fn sheet_on(window: &NSWindow) -> Option<Retained<NSWindow>> {
    OPEN.with(|o| o.borrow().iter().find(|(owner, _)| *owner == address(window)).map(|(_, sheet)| sheet.clone()))
}

pub fn is_open(window: &NSWindow) -> bool {
    sheet_on(window).is_some()
}

fn opened(window: &NSWindow, sheet: Retained<NSWindow>) {
    OPEN.with(|o| o.borrow_mut().push((address(window), sheet)));
}

fn closed(window: usize) {
    // 先拿出來再放掉，放掉視窗時可能又跑到這裡
    let gone: Vec<_> = OPEN.with(|o| o.borrow_mut().extract_if(.., |(owner, _)| *owner == window).collect());
    drop(gone);
}

/// 視窗要關了，或有更要緊的事要問（結束程式）：開著的當成按了取消。
pub fn cancel(window: &NSWindow) {
    let Some(sheet) = sheet_on(window) else { return };
    match sheet.downcast::<NSSavePanel>() {
        Ok(panel) => unsafe { panel.cancel(None) },
        Err(sheet) => window.endSheet_returnCode(&sheet, NSModalResponseAbort),
    }
    // 視窗關掉後不一定等得到回呼，之後別的視窗可能用到同一個位址
    closed(address(window));
}

fn text(s: &str) -> Retained<NSString> {
    NSString::from_str(s)
}

/// 顯示一個帶輸入框的表單。`fields` 是（標籤, 預設內容）。按「好」時把內容交給 `done`。
pub fn form(
    window: &NSWindow,
    title: &str,
    info: &str,
    fields: &[(&str, &str)],
    mtm: MainThreadMarker,
    done: impl Fn(Vec<String>) + 'static,
) {
    if is_open(window) {
        return;
    }
    let size = NSSize::new(LABEL_W + FIELD_W, ROW_H * fields.len() as f64);
    let view = NSView::initWithFrame(NSView::alloc(mtm), NSRect::new(NSPoint::new(0.0, 0.0), size));
    let mut inputs: Vec<Retained<NSTextField>> = Vec::new();
    for (i, (label, value)) in fields.iter().enumerate() {
        // AppKit 的原點在左下角，第一個要放最上面
        let y = ROW_H * (fields.len() - 1 - i) as f64;
        let name = NSTextField::labelWithString(&text(label), mtm);
        name.setFrame(NSRect::new(NSPoint::new(0.0, y + 3.0), NSSize::new(LABEL_W, FIELD_H - 6.0)));
        let frame = NSRect::new(NSPoint::new(LABEL_W, y), NSSize::new(FIELD_W, FIELD_H));
        let input = NSTextField::initWithFrame(NSTextField::alloc(mtm), frame);
        input.setStringValue(&text(value));
        view.addSubview(&name);
        view.addSubview(&input);
        inputs.push(input);
    }
    // Tab 在輸入框之間循環
    for (i, input) in inputs.iter().enumerate() {
        unsafe { input.setNextKeyView(Some(&inputs[(i + 1) % inputs.len()])) };
    }
    let alert = new_alert(title, info, "好", mtm);
    alert.setAccessoryView(Some(&view));
    alert.window().setInitialFirstResponder(inputs.first().map(|f| -> &NSView { f }));
    #[cfg(feature = "selftest")]
    testing::FIELDS.with(|f| *f.borrow_mut() = inputs.clone());
    show(&alert, window, move |accepted| {
        if accepted {
            done(inputs.iter().map(|f| f.stringValue().to_string()).collect());
        }
    });
}

/// 問一個可以取消的問題，按了 `ok` 才呼叫 `done`。
pub fn confirm(window: &NSWindow, title: &str, info: &str, ok: &str, mtm: MainThreadMarker, done: impl Fn() + 'static) {
    if is_open(window) {
        return;
    }
    show(&new_alert(title, info, ok, mtm), window, move |accepted| {
        if accepted {
            done();
        }
    });
}

fn new_alert(title: &str, info: &str, ok: &str, mtm: MainThreadMarker) -> Retained<NSAlert> {
    let alert = NSAlert::new(mtm);
    // 表單開著時也要能結束程式、登出
    alert.window().setPreventsApplicationTerminationWhenModal(false);
    alert.setMessageText(&text(title));
    alert.setInformativeText(&text(info));
    alert.addButtonWithTitle(&text(ok));
    let cancel = alert.addButtonWithTitle(&text("取消"));
    cancel.setKeyEquivalent(&text("\u{1b}"));
    alert
}

fn show(alert: &NSAlert, window: &NSWindow, done: impl Fn(bool) + 'static) {
    opened(window, alert.window());
    let owner = address(window);
    let finished = RcBlock::new(move |response: NSModalResponse| {
        closed(owner);
        done(response == NSAlertFirstButtonReturn);
    });
    alert.beginSheetModalForWindow_completionHandler(window, Some(&finished));
}

/// 只列出 HTML 檔。新的寫法要多一個 crate（UniformTypeIdentifiers），舊的仍然有效。
#[allow(deprecated)]
fn only_html(panel: &NSSavePanel) {
    panel.setAllowedFileTypes(Some(&NSArray::from_retained_slice(&[text("html"), text("htm")])));
}

/// 選一個要匯入的書籤檔。
pub fn pick_file(window: &NSWindow, mtm: MainThreadMarker, done: impl Fn(PathBuf) + 'static) {
    let panel = NSOpenPanel::openPanel(mtm);
    panel.setMessage(Some(&text("選擇從瀏覽器匯出的書籤檔（HTML）")));
    panel.setPrompt(Some(&text("匯入")));
    only_html(&panel);
    run_panel(Retained::into_super(panel), window, done);
}

/// 選匯出要存在哪裡（已有同名檔案時，系統會先問要不要取代）。
pub fn pick_destination(window: &NSWindow, name: &str, mtm: MainThreadMarker, done: impl Fn(PathBuf) + 'static) {
    let panel = NSSavePanel::savePanel(mtm);
    panel.setMessage(Some(&text("匯出成 HTML 書籤檔，其他瀏覽器都能匯入")));
    panel.setPrompt(Some(&text("匯出")));
    panel.setNameFieldStringValue(&text(name));
    only_html(&panel);
    run_panel(panel, window, done);
}

fn run_panel(panel: Retained<NSSavePanel>, window: &NSWindow, done: impl Fn(PathBuf) + 'static) {
    if is_open(window) {
        return;
    }
    // AppKit 用完會放掉 block，所以它抓著面板不會變成循環引用
    let shown = panel.clone();
    opened(window, Retained::into_super(Retained::into_super(panel.clone())));
    let owner = address(window);
    let finished = RcBlock::new(move |response: NSModalResponse| {
        closed(owner);
        if response == NSModalResponseOK
            && let Some(path) = shown.URL().and_then(|url| url.path())
        {
            done(PathBuf::from(path.to_string()));
        }
    });
    panel.beginSheetModalForWindow_completionHandler(window, &finished);
}

/// 剛拖進來的連結的文字。HTML 的拖放介面只給網址，連結文字要從系統的拖放剪貼簿拿；
/// 網址對不上（拿到的是別次拖放）就不用。
pub fn dragged_title(url: &str) -> Option<String> {
    let board = NSPasteboard::pasteboardWithName(unsafe { NSPasteboardNameDrag });
    let same = board.stringForType(&text("public.url")).is_some_and(|u| u.to_string() == url);
    let title = board.stringForType(&text("public.url-name"))?.to_string();
    (same && !title.trim().is_empty()).then_some(title)
}

/// 代替使用者操作表單與面板
#[cfg(feature = "selftest")]
pub mod testing {
    use super::*;

    thread_local! {
        /// 最近一次打開的表單裡的輸入框，照順序
        pub static FIELDS: RefCell<Vec<Retained<NSTextField>>> = const { RefCell::new(Vec::new()) };
    }

    /// 真的出現在視窗上了沒（前一張還在收起來的話，新的會先排隊）
    pub fn is_shown(window: &NSWindow) -> bool {
        let sheet = sheet_on(window);
        sheet.is_some() && window.attachedSheet() == sheet
    }

    pub fn values() -> Vec<String> {
        FIELDS.with(|f| f.borrow().iter().map(|f| f.stringValue().to_string()).collect())
    }

    /// 把 `values` 打進輸入框，再按「好」。
    pub fn accept(window: &NSWindow, values: &[&str]) {
        FIELDS.with(|f| f.borrow().iter().zip(values).for_each(|(field, value)| field.setStringValue(&text(value))));
        window.endSheet_returnCode(&sheet_on(window).expect("沒有開著的表單"), NSAlertFirstButtonReturn);
    }
}
