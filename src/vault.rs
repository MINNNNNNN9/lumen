//! 密碼庫：帳號密碼存在 macOS 鑰匙圈（每筆一個「一般密碼」項目），
//! Lumen 自己不落地任何密碼。
//!
//! - 服務名稱 `lumen:<主機>`，帳號就是登入名稱，標籤統一為 [`LABEL`]，
//!   在「鑰匙圈存取」裡搜尋「Lumen」就能看到全部。
//! - 列出帳號只讀屬性、不讀密碼，不會觸發鑰匙圈授權視窗；真正取密碼時才會。
//! - 這個執行檔沒有簽章，鑰匙圈用執行檔雜湊辨識程式，所以重新編譯後第一次取密碼，
//!   macOS 會問一次是否允許（選「永遠允許」即可）。

use security_framework::item::{ItemClass, ItemSearchOptions, Limit};
use security_framework::passwords::{
    PasswordOptions, delete_generic_password, generic_password, set_generic_password_options,
};

pub const LABEL: &str = "Lumen 密碼";
const SERVICE_PREFIX: &str = "lumen:";

fn service(host: &str) -> String {
    format!("{SERVICE_PREFIX}{host}")
}

/// 鑰匙圈項目的鍵。主機名稱沿用瀏覽器顯示的主機（含 `www.` 會先去掉），
/// 讓 `www.github.com` 和 `github.com` 共用。
pub fn normalize_host(host: &str) -> String {
    host.trim().trim_start_matches("www.").to_lowercase()
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub host: String,
    pub account: String,
}

fn search(service: Option<&str>) -> Vec<Entry> {
    let mut options = ItemSearchOptions::new();
    options
        .class(ItemClass::generic_password())
        .label(LABEL)
        .load_attributes(true)
        .limit(Limit::All);
    if let Some(service) = service {
        options.service(service);
    }
    let Ok(results) = options.search() else { return Vec::new() };
    let mut entries: Vec<Entry> = results
        .iter()
        .filter_map(|r| r.simplify_dict())
        .filter_map(|attrs| {
            let host = attrs.get("svce")?.strip_prefix(SERVICE_PREFIX)?.to_string();
            let account = attrs.get("acct").cloned().unwrap_or_default();
            Some(Entry { host, account })
        })
        .collect();
    entries.sort_by(|a, b| a.host.cmp(&b.host).then(a.account.cmp(&b.account)));
    entries.dedup();
    entries
}

/// 這個網站存了哪些帳號（不讀密碼）。
pub fn accounts(host: &str) -> Vec<String> {
    search(Some(&service(&normalize_host(host))))
        .into_iter()
        .map(|e| e.account)
        .collect()
}

/// 全部已儲存的帳號（不讀密碼），給「管理密碼」選單用。
pub fn all() -> Vec<Entry> {
    search(None)
}

/// 取出密碼。可能跳出鑰匙圈授權視窗（會卡住呼叫端直到使用者回應）。
pub fn get(host: &str, account: &str) -> Option<String> {
    let options = PasswordOptions::new_generic_password(&service(&normalize_host(host)), account);
    let bytes = generic_password(options).ok()?;
    String::from_utf8(bytes).ok()
}

/// 新增或更新。
pub fn set(host: &str, account: &str, password: &str) -> Result<(), String> {
    let mut options = PasswordOptions::new_generic_password(&service(&normalize_host(host)), account);
    options.set_label(LABEL);
    options.set_comment("由 Lumen 瀏覽器儲存");
    set_generic_password_options(password.as_bytes(), options).map_err(|e| e.to_string())
}

pub fn delete(host: &str, account: &str) -> Result<(), String> {
    delete_generic_password(&service(&normalize_host(host)), account).map_err(|e| e.to_string())
}

/// 已經存了一模一樣的帳號密碼？（用來決定要不要問「儲存密碼」）
/// 只有同帳號已存在時才讀密碼，避免為了比對而一直跳授權視窗。
pub enum Known {
    New,
    Same,
    Changed,
}

pub fn compare(host: &str, account: &str, password: &str) -> Known {
    if !accounts(host).iter().any(|a| a == account) {
        return Known::New;
    }
    match get(host, account) {
        Some(saved) if saved == password => Known::Same,
        _ => Known::Changed,
    }
}

// ---------- CSV 匯入 ----------

/// 解析 CSV（支援雙引號欄位、欄位內的逗號、跳脫的雙引號與換行）。
pub fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.trim_start_matches('\u{feff}').chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            match c {
                '"' if chars.peek() == Some(&'"') => {
                    field.push('"');
                    chars.next();
                }
                '"' => quoted = false,
                _ => field.push(c),
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' => {}
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            _ => field.push(c),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows.retain(|r| r.iter().any(|f| !f.is_empty()));
    rows
}

pub struct CsvLogin {
    pub host: String,
    pub account: String,
    pub password: String,
}

/// 從 Apple「密碼」App（Title,URL,Username,Password,...）或 Chrome 系瀏覽器
/// （name,url,username,password,...）匯出的 CSV 取出帳號密碼。依標題列找欄位。
pub fn logins_from_csv(text: &str) -> Result<Vec<CsvLogin>, String> {
    let rows = parse_csv(text);
    let header = rows.first().ok_or("CSV 是空的")?;
    let col = |name: &str| header.iter().position(|h| h.trim().eq_ignore_ascii_case(name));
    let url_col = col("url").ok_or("找不到 URL 欄位")?;
    let user_col = col("username").ok_or("找不到 Username 欄位")?;
    let pass_col = col("password").ok_or("找不到 Password 欄位")?;
    let mut logins = Vec::new();
    for row in rows.iter().skip(1) {
        let get = |i: usize| row.get(i).map(|s| s.trim().to_string()).unwrap_or_default();
        let (url, account, password) = (get(url_col), get(user_col), row.get(pass_col).cloned().unwrap_or_default());
        // 只收網站帳號；瀏覽器匯出的 android:// 之類跳過
        let lower = url.to_lowercase();
        let Some(rest) = lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")) else {
            continue;
        };
        let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
        let authority = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
        let host = authority.split(':').next().unwrap_or_default().to_string();
        if host.is_empty() || password.is_empty() {
            continue;
        }
        logins.push(CsvLogin {
            host: normalize_host(&host),
            account,
            password,
        });
    }
    Ok(logins)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn csv_handles_quotes_commas_and_newlines() {
        let rows = parse_csv("a,b,c\n\"x, y\",\"he said \"\"hi\"\"\",\"line1\nline2\"\n");
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1], vec!["x, y", "he said \"hi\"", "line1\nline2"]);
    }

    #[test]
    fn reads_apple_and_browser_exports() {
        let apple = "Title,URL,Username,Password,Notes,OTPAuth\nGitHub,https://github.com/login,me@x.com,p@ss,,\n";
        let logins = logins_from_csv(apple).unwrap();
        assert_eq!(logins.len(), 1);
        assert_eq!(logins[0].host, "github.com");
        assert_eq!(logins[0].account, "me@x.com");
        assert_eq!(logins[0].password, "p@ss");

        let browser = "name,url,username,password,note\nexample,https://www.Example.com:8443/a,bob,\"pa,ss\",\nempty,https://e.com,,,\napp,android://abc@com.app/,x,y,\nui,https://u:p@site.org/,z,w,\n";
        let logins = logins_from_csv(browser).unwrap();
        assert_eq!(logins.len(), 2, "沒有密碼的列、android:// 要略過");
        assert_eq!(logins[1].host, "site.org");
        assert_eq!(logins[0].host, "example.com");
        assert_eq!(logins[0].password, "pa,ss");
    }
}
