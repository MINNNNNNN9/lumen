//! 記憶體節省的另一半：請 WebKit 把網頁程序裡用不到的記憶體還給系統。
//!
//! WebKit 平常不急著還，要等整台電腦記憶體吃緊才會清。實測一支 YouTube 影片放半分鐘，
//! 約 1 GB 裡有四成是這種暫存。所以某個分頁用太多時，就送出 WebKit 自己在聽的「記憶體
//! 不足」通知，讓它照吃緊時的方式清理（快取、閒置的已編譯 JavaScript、垃圾回收）。
//! 網頁照常運作，影片不會中斷；代價是之後按上一頁可能要重新載入。
//!
//! 這個通知是整台電腦共用的，其他用 WebKit 的 App 也會跟著清一次快取；WebKit 沒有只針對
//! 單一程序的作法。所以只在真的需要時才送，見 [`Trimmer`]。

use objc2::runtime::{AnyObject, Sel};
use objc2::{msg_send, sel};
use objc2_web_kit::WKWebView;
use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_void};
use std::time::{Duration, Instant};

/// 多久看一次用量
pub const CHECK: Duration = Duration::from_secs(10);
/// 兩次清理至少隔這麼久
const INTERVAL: Duration = Duration::from_secs(30);
const MB: u64 = 1024 * 1024;
/// 一個網頁程序用到這麼多才清，也算是「重」
pub const HIGH: u64 = 250 * MB;
/// 清過之後又多了這麼多才再清。有些網頁本來就需要很多，一直清只會變慢
const GROWTH: u64 = 60 * MB;

/// 決定什麼時候該清。
#[derive(Default)]
pub struct Trimmer {
    last: Option<Instant>,
    /// 剛清過，下次看到的用量就是清完剩下的
    settling: bool,
    /// 每個網頁程序清完之後的用量
    floor: HashMap<c_int, u64>,
}

impl Trimmer {
    /// `usage` 是目前每個網頁程序的用量。回傳現在該不該清。
    pub fn check(&mut self, now: Instant, usage: &HashMap<c_int, u64>) -> bool {
        if std::mem::take(&mut self.settling) {
            self.floor = usage.clone();
            return false;
        }
        self.floor.retain(|pid, _| usage.contains_key(pid));
        // 同一個程序換到比較小的網頁，就從新的用量算起
        for (pid, floor) in &mut self.floor {
            *floor = (*floor).min(usage[pid]);
        }
        let high = usage.iter().any(|(pid, n)| *n >= HIGH && self.floor.get(pid).is_none_or(|f| *n >= f + GROWTH));
        if !high || self.last.is_some_and(|t| now.duration_since(t) < INTERVAL) {
            return false;
        }
        self.last = Some(now);
        self.settling = true;
        true
    }
}

/// 請 WebKit 清理。
pub fn trim() {
    unsafe extern "C" {
        fn notify_post(name: *const c_char) -> u32;
    }
    const LOW_MEMORY: &CStr = c"org.WebKit.lowMemory";
    // SAFETY: 系統的函式，只讀取這個以零結尾的字串
    unsafe { notify_post(LOW_MEMORY.as_ptr()) };
}

/// 這個 WebView 的網頁程序和它的用量（和「活動監視器」的算法相同）。查不到就是 None。
pub fn usage(webview: &WKWebView) -> Option<(c_int, u64)> {
    let pid = web_process(webview)?;
    footprint(pid).map(|n| (pid, n))
}

/// 這個物件回報的程序編號。都不是公開的介面，哪天沒有了就只是量不到、不清理。
///
/// SAFETY: `name` 要是不帶參數、回傳 `pid_t` 的方法
unsafe fn process(object: &AnyObject, name: Sel) -> Option<c_int> {
    let known: bool = unsafe { msg_send![object, respondsToSelector: name] };
    let pid: c_int = if known { unsafe { objc2::runtime::MessageReceiver::send_message(object, name, ()) } } else { 0 };
    (pid > 0).then_some(pid)
}

/// 顯示這個 WebView 的網頁程序；還沒載入或當掉了就沒有。
pub fn web_process(webview: &WKWebView) -> Option<c_int> {
    unsafe { process(webview, sel!(_webProcessIdentifier)) }
}

/// WebKit 給所有網頁共用的程序：繪圖和影音、網路。
pub fn shared_processes(webview: &WKWebView) -> impl Iterator<Item = c_int> {
    unsafe {
        let store = webview.configuration().websiteDataStore();
        [process(webview, sel!(_gpuProcessIdentifier)), process(&store, sel!(_networkProcessIdentifier))]
    }
    .into_iter()
    .flatten()
}

/// 給人看的大小，單位和「活動監視器」相同。
pub fn label(bytes: u64) -> String {
    let mb = (bytes as f64 / MB as f64).round();
    if mb < 1000.0 { format!("{mb} MB") } else { format!("{:.1} GB", bytes as f64 / (1024 * MB) as f64) }
}

pub fn footprint(pid: c_int) -> Option<u64> {
    /// `<sys/resource.h>` 的 `rusage_info_v0`
    #[repr(C)]
    #[derive(Default)]
    struct Usage {
        uuid: [u8; 16],
        /// 使用者時間、系統時間、兩種喚醒次數、換頁、固定住的、常駐的
        other: [u64; 7],
        phys_footprint: u64,
        start_end: [u64; 2],
    }
    unsafe extern "C" {
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    }
    let mut usage = Usage::default();
    // SAFETY: 格式 0 對應上面的結構，大小相同
    let ok = unsafe { proc_pid_rusage(pid, 0, (&raw mut usage).cast()) } == 0;
    ok.then_some(usage.phys_footprint)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trims_only_when_it_helps() {
        let start = Instant::now();
        let at = |secs| start + Duration::from_secs(secs);
        let mb = |list: &[(c_int, u64)]| list.iter().map(|(p, n)| (*p, n * MB)).collect::<HashMap<_, _>>();
        let mut t = Trimmer::default();
        assert!(!t.check(at(0), &mb(&[(1, 100), (2, 249)])), "都不大");
        assert!(t.check(at(20), &mb(&[(1, 100), (2, 900)])));
        assert!(!t.check(at(40), &mb(&[(1, 90), (2, 500)])), "這次只記下清完剩多少");
        assert!(!t.check(at(200), &mb(&[(1, 90), (2, 550)])), "本來就需要這麼多，不再清");
        assert!(t.check(at(220), &mb(&[(1, 90), (2, 570)])), "又長回來了");
        t.check(at(240), &mb(&[(2, 500)]));
        assert!(!t.check(at(245), &mb(&[(2, 900)])), "離上次太近");
        assert!(t.check(at(280), &mb(&[(2, 900)])));
        t.check(at(300), &mb(&[(2, 500)]));
        // 換到小網頁再換回大的，要重新算
        assert!(!t.check(at(400), &mb(&[(2, 120)])));
        assert!(t.check(at(420), &mb(&[(2, 300)])));
        t.check(at(440), &mb(&[(2, 280)]));
        assert!(t.check(at(600), &mb(&[(3, 260)])), "新的程序");
    }

    #[test]
    fn labels() {
        assert_eq!([0, 139 * MB, 999 * MB, 1000 * MB, 1638 * MB].map(label), ["0 MB", "139 MB", "999 MB", "1.0 GB", "1.6 GB"]);
    }

    #[test]
    fn reads_own_footprint() {
        let n = footprint(std::process::id() as c_int).unwrap();
        assert!((MB..10_000 * MB).contains(&n), "{n}");
        assert!(footprint(-1).is_none());
    }
}
