# Lumen

輕量的 macOS 瀏覽器：Rust 寫外殼，網頁交給系統內建的 WebKit（和 Safari 同一個引擎）。

> 獨立的個人專案，和文中提到的其他公司與產品沒有關係；提到的名稱只用來說明相容性、搜尋服務與所用套件。

## 功能

- 多視窗（⌘N）與私密視窗（⇧⌘N），下次開啟時還原每個視窗的分頁
- 分頁：釘選、靜音、複製、移到新視窗、搜尋分頁（⇧⌘A）、重新開啟已關閉的分頁（⇧⌘T）
- 網址列建議：歷程、書籤、開著的分頁，只在本機比對；可以換搜尋引擎，或用 `g 貓` 這樣的關鍵字指定
- 重量：網址列直接顯示這一頁用了多少記憶體，按一下可以清掉用不到的部分、讓其他分頁休眠。新分頁列出每個分頁的重量和整個 Lumen 的合計（和「活動監視器」同一種算法，含 WebKit 共用的程序與擴充功能）
- 不載入廣告：用開源的 `adblock-rust` 把 EasyList／EasyPrivacy 轉成 WebKit 內容封鎖規則，廣告與追蹤器不會下載。預設開啟，可以單獨為某個網站關掉，也可以加選中文網站與干擾內容的清單
- Chrome 擴充功能（macOS 15.4 以上）：在 Chrome 線上應用程式商店打開想要的，按網址列上的「加到 Lumen」。安裝前會列出它能做什麼；之後自動更新，新版要更多權限時會再問一次
- 書籤管理頁（⌥⌘B）、書籤列、匯入匯出 HTML 書籤檔（各家瀏覽器通用）
- 歷程記錄頁（⌘Y）：搜尋、多選移除、移除整個網站、依時間清除
- 頁內尋找（⌘F），顯示第幾個／共幾個
- 下載項目頁（⌥⌘L）與工具列下載進度，可暫停、繼續、取消、在 Finder 中顯示
- 列印（⌘P）、另存新檔（⌘S）、儲存為 PDF
- 網站要用相機、麥克風時先問；網頁有未儲存的內容時，離開前先確認
- 設定頁（⌘,）：啟動、首頁、深色／淺色外觀、下載位置、清除瀏覽資料等
- 記憶體節省：分頁用太多時請 WebKit 清掉用不到的部分，並釋放久未使用的分頁

## 建置與執行

需要 macOS 與 Rust（`brew install rustup && rustup default stable`）。

```bash
cargo build --release
./target/release/lumen            # 開新分頁
./target/release/lumen github.com # 直接開網址
```

打包成 `Lumen.app` 才有圖示，也才能設為預設瀏覽器：

```bash
scripts/bundle.sh --install       # 安裝到「應用程式」資料夾
```

## 測試

```bash
cargo test                      # 單元測試
cargo run --features selftest   # 端對端測試：會開視窗幾分鐘，不動到你的設定與下載資料夾
```

只跑其中幾段：`LUMEN_SELFTEST=tabs,windows cargo run --features selftest`。

推送程式碼時，GitHub Actions 會在 macOS 上跑這兩項（`.github/workflows/macos.yml`）。

## 架構

| 檔案 | 內容 |
|---|---|
| `src/app.rs` | 整個程式：所有視窗、共用的狀態，把事件分派給所屬的視窗 |
| `src/main.rs` | 一個視窗（`Browser`）與它的分頁；外框和分頁都是 WKWebView，事件經 `EventLoopProxy` 回到主迴圈 |
| `src/private.rs` | 私密視窗只放在記憶體的網站資料 |
| `src/tabs.rs`、`src/tabstrip.rs`、`src/audio.rs` | 分頁的選單、釘選、靜音、重新開啟、每個網站的縮放 |
| `src/omnibox.rs`、`src/suggest.rs`、`src/search.rs` | 網址列建議、搜尋分頁、搜尋引擎 |
| `src/shields.rs`、`src/filters.rs` | 下載過濾清單、轉換成內容封鎖規則並拆成幾份、交給 WebKit 編譯並套用 |
| `src/extensions/` | 擴充功能：下載並驗證商店的套件（`crx.rs`）、把權限寫成看得懂的話（`permissions.rs`）、接上 WebKit（`host.rs`）、安裝與更新（`mod.rs`） |
| `src/bookmarks.rs`、`src/bookmark_*.rs`、`src/netscape.rs` | 書籤的操作與表單、匯入匯出 HTML 書籤檔 |
| `src/history.rs` | 歷程記錄，每次造訪一行（`history.jsonl`） |
| `src/find.rs`、`ui/find.js` | 頁內尋找的「第幾個／共幾個」 |
| `src/settings.rs`、`src/sitedata.rs`、`src/panels.rs` | 設定頁的後端、網站資料、系統的選檔面板 |
| `src/store.rs` | 書籤、下載紀錄、設定、工作階段的存檔（JSON，存在 `~/Library/Application Support/Lumen/`） |
| `src/menu.rs` | 選單列、快速鍵、彈出選單 |
| `src/ui.rs`、`ui/` | `lumen://app/...` 內部頁面：外框（`chrome.html`）、新分頁、書籤、歷程記錄、下載項目、擴充功能、設定 |
| `src/dialogs.rs` | 網頁的 `alert`／`confirm`／`prompt` 對話框，以及結束前的確認 |
| `src/page.rs`、`src/siteprompts.rs`、`src/leaving.rs`、`src/login.rs` | 相機與麥克風權限、網頁當掉、離開前確認、HTTP 驗證 |
| `src/navigation.rs`、`src/errorpage.rs`、`ui/error.html` | 網頁打不開時的錯誤頁 |
| `src/weight.rs` | 重量：網址列、新分頁的清單和變輕的選單 |
| `src/memory.rs` | 量每個程序的用量；記憶體節省：太高時請 WebKit 清理 |
| `src/output.rs`、`src/context_menu.rs` | 列印、另存新檔、網頁的右鍵選單 |
| `src/downloads.rs` | 接手 WebKit 的下載：決定檔名、進度、暫停／續傳、取消 |
| `src/selftest.rs`、`src/selftest/` | 端對端測試，每個功能一段，只在 `--features selftest` 時編譯 |
| `src/internal.rs` | 內部頁面向 Rust 要資料的通道，一般網頁碰不到 |

## 已知限制

- 不支援同步、AI 助理
- 擴充功能由 WebKit 執行，不是每一個都能用：
  - 用真的商店套件試過：Dark Reader、沉浸式翻譯、uBlock Origin Lite 可以用（uBlock 安裝後約十幾秒才開始擋）；Bitwarden 打得開，還沒試過登入
  - Tampermonkey 不能用：它啟動時的檢查遇到 WebKit 和 Chrome 不同的地方，會自己停掉
  - 網頁裡正嵌著擴充功能的畫面時（例如 Bitwarden 的填寫選單），停用再啟用它，它可能沒有反應；重新開啟 Lumen 就會好。這時它偶爾也會漏掉一次訊息。這是 WebKit 的問題
  - 已經能用某些網站的擴充功能，之後要求「所有網站」時，WebKit 不會問你，也不會給，還會跟它說成功了
  - 只能從 Chrome 線上應用程式商店安裝；私密視窗裡沒有作用
- 結束 Lumen 會中斷還沒下載完的檔案（暫停中的也一樣），下次要從頭下載；從 Dock 結束、登出或關機時不會先提醒
- 「重新下載」一律用 GET 重抓網址，原本靠送出表單取得的檔案可能抓到不同的內容
- 網頁的對話框（`alert`／`confirm`／`prompt`）只在正在看的分頁顯示，背景分頁的會直接當成取消
- 用 ⌘Q 結束時，不會問網頁有沒有未儲存的內容（關分頁、關視窗會問）
- 沒有阻擋彈出視窗；`mailto:` 之類的連結不會交給別的 App，只顯示提示
- 不支援要用憑證登入的網站
- 尋找的個數是 Lumen 自己數的（WebKit 只回報有沒有找到）：別的網站的 iframe 裡的不算進去，不確定是第幾個時不顯示
- 不重新載入就換頁的網站（單頁應用程式），會在標題變更時補記新網址到歷程；若網址改變但標題未變動則不另外紀錄
- 上一頁／下一頁的紀錄不會保留到下次開啟
- 清除任何一段時間的歷程，都會清空「最近關閉的分頁」
- 網頁開的新視窗（`window.open`、`target=_blank`）一律開成新分頁（保留 `window.opener`，登入用的彈出視窗可以和原本的網頁互傳訊息；還沒用真正的 OAuth 登入試過）
- 重量是整個網頁程序的用量：互相開啟的同網站分頁可能共用一個程序，這時每一個都顯示同一個數字，合計只算一次。網址列每 10 秒更新一次
- 讓分頁休眠後，切回去會重新載入，還沒送出的表單內容會消失，不會先問

## 密碼

帳號密碼存在 macOS 鑰匙圈，在「鑰匙圈存取」搜尋「Lumen 密碼」就能看到全部。登入時 Lumen 會問要不要儲存；之後網址列出現鑰匙圖示，點它就能填入（需要 Touch ID）。

從「密碼」App 或其他瀏覽器搬過來：先匯出 CSV，再執行

```bash
lumen --import-passwords ~/Downloads/密碼.csv
```

匯入後請立刻刪除那個 CSV 並清空垃圾桶。執行檔沒有簽章，每次重新編譯後第一次填入，macOS 會問是否允許 Lumen 讀取鑰匙圈，選「永遠允許」即可。

## 讓 AI agent 讀網頁

右上角選單勾選「允許 AI agent 讀取網頁」，再把 Lumen 註冊成 agent 的 MCP 伺服器（指令是 `lumen --mcp`）。以 Claude Code 為例：

```bash
claude mcp add lumen -- /path/to/lumen/target/release/lumen --mcp
```

工具有四個：`list_tabs`、`read_page`（支援 `offset` 與 `max_chars` 分段讀取長文）、`open_url`、`close_tab`（僅能關閉 agent 自行開啟的分頁）。agent 讀得到你已登入網站的頁面文字，也可能被網頁上的文字誤導，所以不用時請把開關關掉。

## 授權

可任選 [MIT](LICENSE-MIT) 或 [Apache License 2.0](LICENSE-APACHE)。
