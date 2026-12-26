//! 分頁有沒有在播放聲音，以及把整個分頁靜音。
//!
//! WebKit 沒有公開的 API，只有私有的 `_isPlayingAudio`（可以用 KVO 觀察）和 `_setPageMuted:`。
//! 私有方法隨時可能消失，而呼叫不存在的方法會讓整個程式當掉，所以每次都先確認它存在，
//! 不存在就當作沒有這個功能：不顯示喇叭圖示、選單裡沒有靜音。

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject, NSObjectProtocol};
use objc2::{AnyThread, ClassType, DefinedClass, define_class, msg_send, sel};
use objc2_foundation::{
    NSDictionary, NSKeyValueChangeKey, NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration,
    NSString, ns_string,
};
use objc2_web_kit::WKWebView;
use std::ffi::c_void;
use std::ptr::null_mut;

/// `_WKMediaMutedState`：只靜音喇叭，不動網頁的麥克風和螢幕錄製（視訊會議靜音分頁時，
/// 對方要還聽得到你說話）
const NONE_MUTED: usize = 0;
const AUDIO_MUTED: usize = 1 << 0;

pub fn can_mute() -> bool {
    WKWebView::class().responds_to(sel!(_setPageMuted:))
}

fn can_detect() -> bool {
    WKWebView::class().responds_to(sel!(_isPlayingAudio))
}

pub fn set_muted(view: &WKWebView, muted: bool) {
    if can_mute() {
        let state = if muted { AUDIO_MUTED } else { NONE_MUTED };
        let () = unsafe { msg_send![view, _setPageMuted: state] };
    }
}

pub fn is_playing(view: &WKWebView) -> bool {
    can_detect() && unsafe { msg_send![view, _isPlayingAudio] }
}

pub struct Ivars {
    view: Retained<WKWebView>,
    changed: Box<dyn Fn()>,
}

define_class!(
    /// 觀察一個 WebView 開始或停止播放聲音。放掉就停止觀察；要比 WebView 先放掉，
    /// 因為它會抓著 WebView。
    #[unsafe(super(NSObject))]
    #[name = "LumenAudioObserver"]
    #[ivars = Ivars]
    pub struct Observer;

    impl Observer {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            _key_path: Option<&NSString>,
            _object: Option<&AnyObject>,
            _change: Option<&NSDictionary<NSKeyValueChangeKey, AnyObject>>,
            _context: *mut c_void,
        ) {
            (self.ivars().changed)();
        }
    }

    unsafe impl NSObjectProtocol for Observer {}
);

impl Observer {
    /// WebKit 沒有這個屬性時回傳 None。
    pub fn new(view: Retained<WKWebView>, changed: impl Fn() + 'static) -> Option<Retained<Self>> {
        if !can_detect() {
            return None;
        }
        let this = Self::alloc().set_ivars(Ivars { view, changed: Box::new(changed) });
        let this: Retained<Self> = unsafe { msg_send![super(this), init] };
        unsafe {
            this.ivars().view.addObserver_forKeyPath_options_context(
                &this,
                ns_string!("_isPlayingAudio"),
                NSKeyValueObservingOptions::empty(),
                null_mut(),
            );
        }
        Some(this)
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        unsafe { self.ivars().view.removeObserver_forKeyPath(self, ns_string!("_isPlayingAudio")) };
    }
}
