//! 打包成 `Lumen.app` 後才有的行為：從別的 App 開連結。直接執行編譯出來的執行檔時略過。

use super::{Test, home};
use crate::default_browser;
use objc2_foundation::NSBundle;
use std::process::Command;

pub fn run(t: &Test) {
    if !t.on(|_| default_browser::in_bundle()) {
        println!("[selftest] 略過：不是從 Lumen.app 執行");
        return;
    }
    let app = t.on(|_| NSBundle::mainBundle().bundleURL().path().unwrap().to_string());
    let open = |target: &str| {
        let out = Command::new("open").args(["-a", &app, target]).output().expect("執行 open");
        assert!(out.status.success(), "open 失敗：{}", String::from_utf8_lossy(&out.stderr));
    };
    let active_url = || t.on(|b| b.tabs[b.active].url.clone());

    t.step("從別的 App 開網頁連結，會在執行中的 Lumen 開新分頁");
    let url = t.server.url("/page?from=outside");
    let before = t.on(|b| b.tabs.len());
    open(&url);
    t.wait("外部連結開成新分頁", || active_url() == url);
    assert_eq!(t.on(|b| b.tabs.len()), before + 1);

    t.step("從 Finder 開 HTML 檔");
    let file = home().join("本機 檔案.html");
    std::fs::write(&file, "<!DOCTYPE html><meta charset=utf-8><title>本機頁面</title>內容").unwrap();
    open(file.to_str().unwrap());
    t.wait("HTML 檔開成新分頁", || t.on(|b| b.tabs[b.active].title.clone()) == "本機頁面");

    t.step("外部開不了內部頁面");
    t.on(|b| {
        let before = b.tabs.len();
        b.open_external(&["lumen://app/history".into(), "javascript:alert(1)".into()]);
        assert_eq!(b.tabs.len(), before);
    });
}
