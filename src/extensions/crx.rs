//! 從 Chrome 線上應用程式商店拿擴充功能：下載、驗證簽章、解開。這裡不碰 WebKit，在背景執行緒跑。
//!
//! 商店給的檔案是 CRX3：`Cr24`、版本、檔頭長度、檔頭（protobuf）、zip。檔頭裡有兩個簽章，都要對：
//! - 開發者的：擴充功能的編號就是這把公鑰的雜湊，所以對得上編號，才確定拿到的是要的那一個；
//! - Google 的：證明是商店發出的。只有前者的話，開發者的金鑰外洩時擋不住商店以外的版本。

use ring::{digest, signature};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

const UPDATE_URL: &str = "https://clients2.google.com/service/update2/crx";
/// 商店照「Chrome 的版本」決定給不給。我們不是 Chrome，寫一個夠大的，不讓它因為版本太舊而拒絕
const CHROME_VERSION: &str = "9999.0.0.0";
const TIMEOUT: Duration = Duration::from_secs(300);
/// 套件和解開後的上限。目前看過最大的約 40 MB，解開後 114 MB
const MAX_PACKAGE: u64 = 256 << 20;
const MAX_UNPACKED: u64 = 1 << 30;

/// 商店簽章用的公鑰（SHA-256）。和 Chromium 原始碼裡寫死的是同一把
const STORE_KEY: [u8; 32] = [
    0x61, 0xf7, 0xf2, 0xa6, 0xbf, 0xcf, 0x74, 0xcd, 0x0b, 0xc1, 0xfe, 0x24, 0x97, 0xcc, 0x9b, 0x04, 0x25, 0x4c, 0x65,
    0x8f, 0x79, 0xf2, 0x14, 0x53, 0x92, 0x86, 0x7e, 0xa8, 0x36, 0x63, 0x67, 0xcf,
];

/// 測試用的商店：(網址, 簽章公鑰的雜湊)
#[cfg(feature = "selftest")]
pub static TEST_STORE: std::sync::Mutex<Option<(String, [u8; 32])>> = std::sync::Mutex::new(None);

/// 測試時也可以指定連真的商店
#[cfg(feature = "selftest")]
pub fn real_store() -> (String, [u8; 32]) {
    (UPDATE_URL.into(), STORE_KEY)
}

#[cfg(feature = "selftest")]
fn store() -> Result<(String, [u8; 32]), String> {
    TEST_STORE.lock().unwrap().clone().ok_or("測試不連外部網路".into())
}

#[cfg(not(feature = "selftest"))]
fn store() -> Result<(String, [u8; 32]), String> {
    Ok((UPDATE_URL.into(), STORE_KEY))
}

/// 擴充功能的編號：32 個 a–p 的字母。會用在檔案路徑和網址裡，所以外面來的一定要先檢查。
pub fn is_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// 商店裡某個擴充功能的頁面 → 編號。
pub fn id_from_store_url(url: &str) -> Option<&str> {
    let path = url
        .strip_prefix("https://chromewebstore.google.com/detail/")
        .or_else(|| url.strip_prefix("https://chrome.google.com/webstore/detail/"))?;
    let path = path.split(['?', '#']).next()?;
    // `<名稱>/<編號>`，名稱可以沒有；後面可能還有 `/reviews` 之類的
    path.split('/').take(2).find(|part| is_id(part))
}

// ---------- 下載 ----------

fn get(url: &str, limit: u64) -> Result<Vec<u8>, String> {
    let mut response = ureq::get(url)
        .config()
        .https_only(!cfg!(feature = "selftest"))
        .timeout_global(Some(TIMEOUT))
        .build()
        .call()
        .map_err(|e| e.to_string())?;
    if response.status().as_u16() != 200 {
        return Err("商店沒有提供這個擴充功能，可能已經下架，或不開放下載".into());
    }
    response.body_mut().with_config().limit(limit).read_to_vec().map_err(|e| e.to_string())
}

/// 下載、驗證，解開到 `parent` 底下的一個新資料夾，回傳它的路徑。
pub fn fetch(id: &str, parent: &Path) -> Result<PathBuf, String> {
    if !is_id(id) {
        return Err("擴充功能的編號不正確".into());
    }
    let (url, store_key) = store()?;
    let url = format!(
        "{url}?response=redirect&prodversion={CHROME_VERSION}&acceptformat=crx3&x=id%3D{id}%26installsource%3Dondemand%26uc"
    );
    let package = get(&url, MAX_PACKAGE)?;
    let zip = verify(&package, id, &store_key)?;
    unpack(zip, parent)
}

/// 問商店有沒有新的版本。`installed` 是 (編號, 版本)；回傳有更新的 (編號, 新版本)。
pub fn updates(installed: &[(String, String)]) -> Result<Vec<(String, String)>, String> {
    let (url, _) = store()?;
    let mut found = Vec::new();
    // 一次問太多個，網址會太長
    for some in installed.chunks(20) {
        let asks: String =
            some.iter().map(|(id, version)| format!("&x=id%3D{id}%26v%3D{version}%26uc")).collect();
        let url =
            format!("{url}?response=updatecheck&prodversion={CHROME_VERSION}&acceptformat=crx3{asks}");
        let reply = get(&url, 1 << 20)?;
        let newer = parse_updates(&String::from_utf8_lossy(&reply));
        found.extend(newer.into_iter().filter(|(id, version)| {
            some.iter().any(|(ours, current)| ours == id && is_newer(version, current))
        }));
    }
    Ok(found)
}

fn parse_updates(xml: &str) -> Vec<(String, String)> {
    let attribute = |tag: &str, name: &str| {
        let rest = &tag[tag.find(&format!(" {name}=\""))? + name.len() + 3..];
        Some(rest[..rest.find('"')?].to_string())
    };
    let apps = xml.split("<app ").skip(1).filter_map(|app| {
        let id = attribute(&format!(" {app}"), "appid")?;
        let check = &app[app.find("<updatecheck")?..];
        let check = &check[..check.find('>')?];
        Some((id, attribute(check, "version")?))
    });
    apps.filter(|(id, _)| is_id(id)).collect()
}

/// 版本是最多四段的數字，例如 `2026.1223.54`。
fn is_newer(version: &str, than: &str) -> bool {
    let parts = |v: &str| {
        let mut parts: Vec<u64> = v.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        parts.resize(4, 0);
        parts
    };
    parts(version) > parts(than)
}

// ---------- 簽章 ----------

fn sha256(bytes: &[u8]) -> [u8; 32] {
    digest::digest(&digest::SHA256, bytes).as_ref().try_into().expect("SHA-256 是 32 bytes")
}

fn id_of(key: &[u8]) -> String {
    sha256(key)[..16].iter().flat_map(|b| [b >> 4, b & 15]).map(|n| (b'a' + n) as char).collect()
}

/// 檢查簽章，回傳裡面的 zip。
fn verify<'a>(package: &'a [u8], id: &str, store_key: &[u8; 32]) -> Result<&'a [u8], String> {
    let (header, zip) = split(package).ok_or("下載到的不是擴充功能套件")?;
    let bad = || "套件的簽章不正確，沒有安裝".to_string();
    let fields = fields(header).ok_or_else(bad)?;
    let signed = fields.iter().find(|(number, _)| *number == 10000).map(|(_, data)| *data).ok_or_else(bad)?;
    let mut message = b"CRX3 SignedData\0".to_vec();
    message.extend((signed.len() as u32).to_le_bytes());
    message.extend(signed);
    message.extend(zip);

    let (mut from_developer, mut from_store) = (false, false);
    for (number, proof) in fields {
        // 2 是 RSA，3 是 ECDSA，其他是以後才有的
        if number != 2 && number != 3 {
            continue;
        }
        let proof = self::fields(proof).ok_or_else(bad)?;
        let part = |wanted| proof.iter().find(|(number, _)| *number == wanted).map(|(_, data)| *data);
        let (key, signature) = part(1).zip(part(2)).ok_or_else(bad)?;
        let (developer, store) = (id_of(key) == id, sha256(key) == *store_key);
        if !developer && !store {
            continue;
        }
        let raw = raw_key(key).ok_or_else(bad)?;
        let algorithm: &dyn signature::VerificationAlgorithm = match number {
            // 有些很早以前上架的還在用 1024 位元的金鑰
            2 => &signature::RSA_PKCS1_1024_8192_SHA256_FOR_LEGACY_USE_ONLY,
            _ => &signature::ECDSA_P256_SHA256_ASN1,
        };
        signature::UnparsedPublicKey::new(algorithm, raw).verify(&message, signature).map_err(|_| bad())?;
        from_developer |= developer;
        from_store |= store;
    }
    if from_developer && from_store { Ok(zip) } else { Err(bad()) }
}

/// (檔頭, zip)
fn split(package: &[u8]) -> Option<(&[u8], &[u8])> {
    let number = |at: usize| Some(u32::from_le_bytes(package.get(at..at + 4)?.try_into().ok()?));
    if package.get(..4)? != b"Cr24" || number(4)? != 3 {
        return None;
    }
    package.get(12..)?.split_at_checked(number(8)? as usize)
}

/// 拆開一段 protobuf。簽章的檔頭只用到「長度＋內容」這種欄位，有別的就是壞的。
fn fields(mut data: &[u8]) -> Option<Vec<(u64, &[u8])>> {
    fn varint(data: &mut &[u8]) -> Option<u64> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let (byte, rest) = data.split_first()?;
            *data = rest;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Some(value);
            }
        }
        None
    }
    let mut found = Vec::new();
    while !data.is_empty() {
        let tag = varint(&mut data)?;
        if tag & 7 != 2 {
            return None;
        }
        let length = usize::try_from(varint(&mut data)?).ok()?;
        let (content, rest) = data.split_at_checked(length)?;
        found.push((tag >> 3, content));
        data = rest;
    }
    Some(found)
}

/// 讀一個 DER 項目，回傳 (內容, 後面剩下的)。
fn der(tag: u8, data: &[u8]) -> Option<(&[u8], &[u8])> {
    let (&[found, length], rest) = data.split_first_chunk::<2>()?;
    if found != tag {
        return None;
    }
    if length < 0x80 {
        return rest.split_at_checked(length.into());
    }
    let (bytes, rest) = rest.split_at_checked((length & 0x7f).into())?;
    if bytes.len() > 4 {
        return None;
    }
    rest.split_at_checked(bytes.iter().fold(0, |n, b| n << 8 | usize::from(*b)))
}

/// 套件裡的公鑰外面包了一層演算法的說明（SubjectPublicKeyInfo），ring 只要裡面的。
fn raw_key(key: &[u8]) -> Option<&[u8]> {
    let (info, _) = der(0x30, key)?;
    let (_algorithm, rest) = der(0x30, info)?;
    let (bits, _) = der(0x03, rest)?;
    bits.strip_prefix(&[0])
}

// ---------- 解開 ----------

fn unpack(zip: &[u8], parent: &Path) -> Result<PathBuf, String> {
    let unique = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let dir = parent.join(format!("new-{unique}"));
    let result = fs::create_dir_all(&dir).map_err(|e| format!("沒辦法解開套件：{e}")).and_then(|()| extract(zip, &dir, MAX_UNPACKED));
    match result {
        Ok(()) if dir.join("manifest.json").is_file() => Ok(dir),
        other => {
            let _ = fs::remove_dir_all(&dir);
            Err(other.err().unwrap_or("套件裡沒有 manifest.json".into()))
        }
    }
}

fn number<const N: usize>(data: &[u8], at: usize) -> Option<usize> {
    let bytes = data.get(at..at.checked_add(N)?)?;
    Some(bytes.iter().rev().fold(0, |n, b| n << 8 | usize::from(*b)))
}

/// 解開 zip，只產生一般的檔案和資料夾，都在 `dir` 裡面，加起來不超過 `limit`。
///
/// 自己解而不用系統的 `ditto`：它會照著建立捷徑，也要全部寫完才知道多大。
fn extract(zip: &[u8], dir: &Path, limit: u64) -> Result<(), String> {
    const BROKEN: &str = "套件的格式不正確";
    // 目錄的位置寫在最後面，之後只可能有一段註解
    let end = (0..=zip.len().checked_sub(22).ok_or(BROKEN)?)
        .rev()
        .take(1 << 16)
        .find(|&i| zip[i..].starts_with(b"PK\x05\x06") && number::<2>(zip, i + 20) == Some(zip.len() - i - 22))
        .ok_or(BROKEN)?;
    let count = number::<2>(zip, end + 10).ok_or(BROKEN)?;
    let mut at = number::<4>(zip, end + 16).ok_or(BROKEN)?;
    let mut left = limit;
    for _ in 0..count {
        let entry = zip.get(at..).filter(|e| e.starts_with(b"PK\x01\x02")).ok_or(BROKEN)?;
        let short = |i| number::<2>(entry, i).ok_or(BROKEN);
        let long = |i| number::<4>(entry, i).ok_or(BROKEN);
        let (made_by, flags, method, packed) = (short(4)?, short(8)?, short(10)?, long(20)?);
        let (name_len, mode, start) = (short(28)?, long(38)? >> 16, long(42)?);
        let name = String::from_utf8_lossy(entry.get(46..46 + name_len).ok_or(BROKEN)?).to_string();
        at += 46 + name_len + short(30)? + short(32)?;

        // 捷徑可以指到使用者自己的檔案，讓擴充功能讀到
        if made_by >> 8 == 3 && !matches!(mode & 0o170000, 0 | 0o100000 | 0o040000) {
            return Err("套件裡有捷徑".into());
        }
        let path = Path::new(&name);
        if name.is_empty() || path.components().any(|c| !matches!(c, std::path::Component::Normal(_))) {
            return Err("套件裡的檔案會寫到別的地方".into());
        }
        let path = dir.join(path);
        let write = |e: std::io::Error| format!("沒辦法解開套件：{e}");
        if name.ends_with('/') {
            fs::create_dir_all(&path).map_err(write)?;
            continue;
        }
        let local = zip.get(start..).filter(|l| l.starts_with(b"PK\x03\x04")).ok_or(BROKEN)?;
        let data = 30 + number::<2>(local, 26).ok_or(BROKEN)? + number::<2>(local, 28).ok_or(BROKEN)?;
        let data = local.get(data..data + packed).filter(|_| flags & 1 == 0).ok_or(BROKEN)?;
        let mut content: Box<dyn Read> = match method {
            0 => Box::new(data),
            8 => Box::new(flate2::read::DeflateDecoder::new(data)),
            _ => return Err(BROKEN.into()),
        };
        fs::create_dir_all(path.parent().expect("在 dir 裡面")).map_err(write)?;
        let mut file = fs::File::create(&path).map_err(write)?;
        // 檔頭寫的大小可以造假，看實際解出多少
        let written = std::io::copy(&mut content.by_ref().take(left + 1), &mut file).map_err(write)?;
        left = left.checked_sub(written).ok_or("這個擴充功能太大了")?;
    }
    Ok(())
}

// ---------- 測試用的套件 ----------

/// 自己當開發者和商店，做一個簽好的套件：(套件, 編號, 商店公鑰的雜湊)。
#[cfg(any(test, feature = "selftest"))]
pub struct Signer {
    developer: signature::EcdsaKeyPair,
    store: signature::EcdsaKeyPair,
}

#[cfg(any(test, feature = "selftest"))]
impl Signer {
    pub fn new() -> Self {
        let rng = ring::rand::SystemRandom::new();
        let algorithm = &signature::ECDSA_P256_SHA256_ASN1_SIGNING;
        let [developer, store] = [(); 2].map(|()| {
            let key = signature::EcdsaKeyPair::generate_pkcs8(algorithm, &rng).unwrap();
            signature::EcdsaKeyPair::from_pkcs8(algorithm, key.as_ref(), &rng).unwrap()
        });
        Self { developer, store }
    }

    fn public(key: &signature::EcdsaKeyPair) -> Vec<u8> {
        use signature::KeyPair;
        // P-256 公鑰的 SubjectPublicKeyInfo 開頭都一樣
        let mut spki = vec![
            0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08, 0x2a, 0x86, 0x48,
            0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
        ];
        spki.extend(key.public_key().as_ref());
        spki
    }

    pub fn id(&self) -> String {
        id_of(&Self::public(&self.developer))
    }

    pub fn store_key(&self) -> [u8; 32] {
        sha256(&Self::public(&self.store))
    }

    pub fn sign(&self, zip: &[u8]) -> Vec<u8> {
        fn field(number: u64, data: &[u8]) -> Vec<u8> {
            let mut out = Vec::new();
            for mut n in [number << 3 | 2, data.len() as u64] {
                while n > 0x7f {
                    out.push(n as u8 | 0x80);
                    n >>= 7;
                }
                out.push(n as u8);
            }
            out.extend(data);
            out
        }
        let signed = field(1, &sha256(&Self::public(&self.developer))[..16]);
        let mut message = b"CRX3 SignedData\0".to_vec();
        message.extend((signed.len() as u32).to_le_bytes());
        message.extend(&signed);
        message.extend(zip);
        let rng = ring::rand::SystemRandom::new();
        let mut header = Vec::new();
        for key in [&self.developer, &self.store] {
            let proof = [field(1, &Self::public(key)), field(2, key.sign(&rng, &message).unwrap().as_ref())].concat();
            header.extend(field(3, &proof));
        }
        header.extend(field(10000, &signed));
        let mut package = b"Cr24".to_vec();
        package.extend(3u32.to_le_bytes());
        package.extend((header.len() as u32).to_le_bytes());
        package.extend(header);
        package.extend(zip);
        package
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DARK_READER: &str = "eimadpbcbfnmbkopoojfekhnkhdbieeh";

    #[test]
    fn finds_the_id_in_store_urls() {
        let id = Some(DARK_READER);
        for url in [
            "https://chromewebstore.google.com/detail/dark-reader/eimadpbcbfnmbkopoojfekhnkhdbieeh",
            "https://chromewebstore.google.com/detail/eimadpbcbfnmbkopoojfekhnkhdbieeh?hl=zh-TW",
            "https://chromewebstore.google.com/detail/dark-reader/eimadpbcbfnmbkopoojfekhnkhdbieeh/reviews",
            "https://chrome.google.com/webstore/detail/dark-reader/eimadpbcbfnmbkopoojfekhnkhdbieeh#x",
        ] {
            assert_eq!(id_from_store_url(url), id, "{url}");
        }
        for url in [
            "https://chromewebstore.google.com/category/extensions",
            "https://chromewebstore.google.com.evil.example/detail/x/eimadpbcbfnmbkopoojfekhnkhdbieeh",
            "https://chromewebstore.google.com/detail/dark-reader/../../etc/passwd",
        ] {
            assert_eq!(id_from_store_url(url), None, "{url}");
        }
        assert!(!is_id("../../../../../../../../etc/pass") && !is_id("eimadpbcbfnmbkopoojfekhnkhdbieez"));
    }

    #[test]
    fn only_accepts_packages_signed_by_both() {
        let (signer, other) = (Signer::new(), Signer::new());
        let (id, key) = (signer.id(), signer.store_key());
        let package = signer.sign(b"PK zip");
        assert_eq!(verify(&package, &id, &key), Ok(&b"PK zip"[..]));
        // 別的擴充功能、不是商店簽的
        assert!(verify(&package, &other.id(), &key).is_err());
        assert!(verify(&package, &id, &other.store_key()).is_err());
        // 內容或檔頭被改過、被截斷
        for at in [12, 40, package.len() - 1] {
            let mut changed = package.clone();
            changed[at] ^= 1;
            assert!(verify(&changed, &id, &key).is_err(), "改了第 {at} 個 byte");
        }
        for end in [0, 3, 11, 40, package.len() - 1] {
            assert!(verify(&package[..end], &id, &key).is_err(), "只有 {end} bytes");
        }
    }

    #[test]
    fn reads_the_update_reply() {
        let xml = r#"<?xml version="1.0"?><gupdate><app appid="eimadpbcbfnmbkopoojfekhnkhdbieeh" status="ok">
            <updatecheck codebase="https://x/a.crx" size="1" status="ok" version="4.9.138"/></app>
            <app appid="ddkjiahejlhfcafbddmgiahcphecmpfh" status="ok"><updatecheck status="noupdate"/></app></gupdate>"#;
        assert_eq!(parse_updates(xml), [(DARK_READER.to_string(), "4.9.138".to_string())]);
        assert!(parse_updates("<html>error</html>").is_empty());
        assert!(is_newer("4.9.138", "4.9.99") && is_newer("4.10", "4.9.1") && is_newer("1.0.0.1", "1.0"));
        assert!(!is_newer("4.9", "4.9.0") && !is_newer("4.8.200", "4.9.1"));
    }

    #[test]
    fn unpacks_only_plain_files_inside() {
        use std::process::Command;
        let base = std::env::temp_dir().join(format!("lumen-crx-{}", std::process::id()));
        let from = base.join("from");
        fs::create_dir_all(&from).unwrap();
        fs::write(from.join("manifest.json"), "{}").unwrap();
        let zip = |name: &str| {
            let file = base.join(name);
            let done = Command::new("/usr/bin/ditto").args(["-c", "-k"]).arg(&from).arg(&file).status().unwrap();
            assert!(done.success());
            fs::read(file).unwrap()
        };
        let good = unpack(&zip("good.zip"), &base).unwrap();
        assert_eq!(fs::read_to_string(good.join("manifest.json")).unwrap(), "{}");
        std::os::unix::fs::symlink("/etc/passwd", from.join("secret")).unwrap();
        assert!(unpack(&zip("bad.zip"), &base).unwrap_err().contains("捷徑"));
        assert!(unpack(b"not a zip", &base).is_err());
        fs::remove_file(from.join("secret")).unwrap();

        // 同樣長度的檔名，直接改 zip 裡的位元組
        fs::write(from.join("aa_bbbbbb"), "x").unwrap();
        let escape = zip("escape.zip");
        let renamed = |to: &[u8; 9]| {
            let mut zip = escape.clone();
            for i in 0..zip.len() - 9 {
                if zip[i..].starts_with(b"aa_bbbbbb") {
                    zip[i..i + 9].copy_from_slice(to);
                }
            }
            zip
        };
        assert!(unpack(&renamed(b"ok/inside"), &base).unwrap().join("ok/inside").is_file());
        for bad in [b"../escape", b"/tmp/evil", b"a/../../b"] {
            assert!(unpack(&renamed(bad), &base).unwrap_err().contains("別的地方"));
        }
        assert!(!base.join("escape").exists());

        // 壓得很小、解開很大的
        fs::write(from.join("zeros"), vec![0; 3 << 20]).unwrap();
        let bomb = zip("bomb.zip");
        assert!(bomb.len() < 100_000);
        let out = base.join("bomb");
        assert!(extract(&bomb, &out, 1 << 20).unwrap_err().contains("太大"));
        assert!(fs::metadata(out.join("zeros")).unwrap().len() <= (1 << 20) + 1);
        extract(&bomb, &out, 4 << 20).unwrap();
        fs::remove_dir_all(base).unwrap();
    }

    /// 真的商店套件，格式和簽章都要認得。需要網路，平常不跑。
    #[test]
    #[ignore]
    #[cfg(not(feature = "selftest"))]
    fn real_store_package() {
        let base = std::env::temp_dir().join(format!("lumen-crx-real-{}", std::process::id()));
        let dir = fetch(DARK_READER, &base).unwrap();
        assert!(dir.join("manifest.json").is_file());
        assert_eq!(updates(&[(DARK_READER.into(), "1.0".into())]).unwrap().len(), 1);
        assert!(updates(&[(DARK_READER.into(), "9999".into())]).unwrap().is_empty());
        fs::remove_dir_all(base).unwrap();
    }
}
