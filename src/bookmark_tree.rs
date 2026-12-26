//! 書籤樹的操作：位置、版本、新增、修改、搬移、刪除、復原、併入匯入的書籤。
//! 純邏輯，不碰畫面。
//!
//! 位置寫成 `bar/0/3`（書籤列第 1 個資料夾裡的第 4 個）。位置會因為別處的修改而
//! 指到別的書籤，所以畫面送來的操作都要帶著它看到的版本（[`Bookmarks::revision`]，
//! 由內容算出來的），版本不同就不做。用內容算而不用計數器，是因為不管誰改了書籤都
//! 一定會變，不可能有哪裡忘了加一。（和 store 模組的存檔計數是兩回事，那個不管內容。）

use crate::store::{Bookmark, Bookmarks, count_urls, without_known};
use std::fmt;
use std::hash::{DefaultHasher, Hash, Hasher};

/// 資料夾最多巢狀幾層。serde_json 最多讀 128 層，每層資料夾用掉兩層；存得進去卻
/// 讀不回來的話，下次開啟會被當成檔案損毀，書籤就不見了。
pub const MAX_DEPTH: usize = 40;
/// 名稱最長幾個字。標題由網頁決定，可能長得離譜。
const MAX_TITLE: usize = 500;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Root {
    Bar,
    Other,
}

/// 書籤或資料夾的位置。`at` 是空的時候指書籤列或其他書籤本身。
/// 排序等於畫面上由上到下的順序，資料夾排在它的內容前面。
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct Path {
    pub root: Root,
    pub at: Vec<usize>,
}

impl Path {
    pub fn parse(text: &str) -> Option<Self> {
        let mut parts = text.split('/');
        let root = match parts.next()? {
            "bar" => Root::Bar,
            "other" => Root::Other,
            _ => return None,
        };
        let at = parts.map(|p| p.parse().ok()).collect::<Option<Vec<usize>>>()?;
        Some(Self { root, at })
    }

    /// 上一層與在其中的順序；書籤列、其他書籤本身沒有上一層。
    pub fn split(&self) -> Option<(Path, usize)> {
        let (last, parent) = self.at.split_last()?;
        Some((Path { root: self.root, at: parent.to_vec() }, *last))
    }

    pub fn child(&self, index: usize) -> Path {
        let mut at = self.at.clone();
        at.push(index);
        Path { root: self.root, at }
    }

    /// 是不是同一個、或在它裡面
    pub fn is_within(&self, folder: &Path) -> bool {
        self.root == folder.root && self.at.starts_with(&folder.at)
    }
}

impl fmt::Display for Path {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.root {
            Root::Bar => "bar",
            Root::Other => "other",
        })?;
        self.at.iter().try_for_each(|i| write!(f, "/{i}"))
    }
}

#[derive(PartialEq, Debug)]
pub enum Error {
    /// 位置不存在，或不是資料夾
    Missing,
    /// 要把資料夾搬進它自己裡面
    IntoItself,
    TooDeep,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Error::Missing => "找不到這個書籤或資料夾",
            Error::IntoItself => "不能把資料夾放進它自己裡面",
            Error::TooDeep => "資料夾太多層了",
        })
    }
}

/// 可以從書籤開啟、也可以從檔案匯入的網址。只列允許的：`javascript:` 會在目前的
/// 網頁裡執行，`data:` 可以裝任何內容，其他瀏覽器的 `chrome://` 之類在這裡也沒有用。
pub fn openable(url: &str) -> bool {
    ["http://", "https://", "file://"].iter().any(|scheme| {
        url.len() > scheme.len() && url.is_char_boundary(scheme.len()) && url[..scheme.len()].eq_ignore_ascii_case(scheme)
    })
}

/// 名稱整理成一行、去掉頭尾空白。
pub fn clean_title(title: &str) -> String {
    let one_line: String = title.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    one_line.trim().chars().take(MAX_TITLE).collect()
}

pub fn title_of(item: &Bookmark) -> &str {
    match item {
        Bookmark::Url { title, url } if title.is_empty() => url,
        Bookmark::Url { title, .. } | Bookmark::Folder { title, .. } => title,
    }
}

/// 給原生選單用的文字：一行、不太長。muda 把單獨的 `&` 當成快速鍵標記吃掉，要寫兩個。
pub fn menu_label(text: &str) -> String {
    const MAX: usize = 60;
    let one_line = clean_title(text);
    let mut label: String = one_line.chars().take(MAX).collect();
    if one_line.chars().count() > MAX {
        label.push('…');
    }
    label.replace('&', "&&")
}

/// 裡面可以開啟的網址與名稱，依順序。
pub fn openable_urls(items: &[Bookmark]) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for item in items {
        match item {
            Bookmark::Url { title, url } if openable(url) => out.push((url.clone(), title.clone())),
            Bookmark::Url { .. } => {}
            Bookmark::Folder { children, .. } => out.extend(openable_urls(children)),
        }
    }
    out
}

fn depth(item: &Bookmark) -> usize {
    match item {
        Bookmark::Url { .. } => 0,
        Bookmark::Folder { children, .. } => 1 + children.iter().map(depth).max().unwrap_or(0),
    }
}

/// 超過 `levels` 層的資料夾拆掉，內容留在上一層。
fn flatten_below(items: Vec<Bookmark>, levels: usize) -> Vec<Bookmark> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        match item {
            Bookmark::Url { .. } => out.push(item),
            Bookmark::Folder { children, .. } if levels == 0 => out.extend(flatten_below(children, 0)),
            Bookmark::Folder { title, children } => {
                out.push(Bookmark::Folder { title, children: flatten_below(children, levels - 1) });
            }
        }
    }
    out
}

/// 拿掉不能開啟的網址，回傳（剩下的, 拿掉幾個）。
fn without_unsupported(items: Vec<Bookmark>) -> (Vec<Bookmark>, usize) {
    let mut dropped = 0;
    let items = items
        .into_iter()
        .filter_map(|item| match item {
            Bookmark::Url { ref url, .. } if !openable(url) => {
                dropped += 1;
                None
            }
            Bookmark::Url { .. } => Some(item),
            Bookmark::Folder { title, children } => {
                let (children, n) = without_unsupported(children);
                dropped += n;
                Some(Bookmark::Folder { title, children })
            }
        })
        .collect();
    (items, dropped)
}

fn hash_items(items: &[Bookmark], h: &mut DefaultHasher) {
    items.len().hash(h);
    for item in items {
        match item {
            Bookmark::Url { title, url } => (0u8, title, url).hash(h),
            Bookmark::Folder { title, children } => {
                (1u8, title).hash(h);
                hash_items(children, h);
            }
        }
    }
}

fn find_in(items: &[Bookmark], here: &Path, target: &str, out: &mut Vec<Path>) {
    for (i, item) in items.iter().enumerate() {
        match item {
            Bookmark::Url { url, .. } if url == target => out.push(here.child(i)),
            Bookmark::Url { .. } => {}
            Bookmark::Folder { children, .. } => find_in(children, &here.child(i), target, out),
        }
    }
}

fn folders_in(items: &[Bookmark], here: &Path, out: &mut Vec<(Path, String)>) {
    for (i, item) in items.iter().enumerate() {
        if let Bookmark::Folder { title, children } = item {
            let path = here.child(i);
            out.push((path.clone(), title.clone()));
            folders_in(children, &path, out);
        }
    }
}

/// 去掉重複的、以及上層已經在名單裡的，照畫面順序排好。
fn outermost(paths: &[Path]) -> Vec<Path> {
    let mut sorted: Vec<Path> = paths.iter().filter(|p| !p.at.is_empty()).cloned().collect();
    sorted.sort();
    let mut out: Vec<Path> = Vec::new();
    for path in sorted {
        // 排序後，上層一定緊接在前面
        if !out.last().is_some_and(|last| path.is_within(last)) {
            out.push(path);
        }
    }
    out
}

/// 併入匯入的書籤之後的結果
#[derive(PartialEq, Debug, Default)]
pub struct Merged {
    pub added: usize,
    /// 已經有的，略過
    pub known: usize,
    /// 不能開啟的（例如 `javascript:`），沒有匯入
    pub unsupported: usize,
}

impl Bookmarks {
    /// 由內容算出來的版本。只在這次執行期間比對用，不存檔。
    pub fn revision(&self) -> String {
        let mut h = DefaultHasher::new();
        hash_items(&self.bar, &mut h);
        hash_items(&self.other, &mut h);
        format!("{:016x}", h.finish())
    }

    /// 某個資料夾（或書籤列、其他書籤）的內容
    pub fn children(&self, folder: &Path) -> Option<&Vec<Bookmark>> {
        let mut items = match folder.root {
            Root::Bar => &self.bar,
            Root::Other => &self.other,
        };
        for i in &folder.at {
            items = match items.get(*i)? {
                Bookmark::Folder { children, .. } => children,
                Bookmark::Url { .. } => return None,
            };
        }
        Some(items)
    }

    fn children_mut(&mut self, folder: &Path) -> Option<&mut Vec<Bookmark>> {
        let mut items = match folder.root {
            Root::Bar => &mut self.bar,
            Root::Other => &mut self.other,
        };
        for i in &folder.at {
            items = match items.get_mut(*i)? {
                Bookmark::Folder { children, .. } => children,
                Bookmark::Url { .. } => return None,
            };
        }
        Some(items)
    }

    pub fn get(&self, path: &Path) -> Option<&Bookmark> {
        let (parent, index) = path.split()?;
        self.children(&parent)?.get(index)
    }

    /// 某個網址的所有位置（同一個網址可以放在好幾個資料夾）
    pub fn find(&self, url: &str) -> Vec<Path> {
        let mut out = Vec::new();
        find_in(&self.bar, &Path { root: Root::Bar, at: Vec::new() }, url, &mut out);
        find_in(&self.other, &Path { root: Root::Other, at: Vec::new() }, url, &mut out);
        out
    }

    /// 所有可以放書籤的地方，含書籤列與其他書籤本身，照畫面順序。
    pub fn folders(&self) -> Vec<(Path, String)> {
        let mut out = Vec::new();
        for root in [Root::Bar, Root::Other] {
            let path = Path { root, at: Vec::new() };
            out.push((path.clone(), root_title(root).to_string()));
            folders_in(self.children(&path).unwrap(), &path, &mut out);
        }
        out
    }

    /// 資料夾的名稱（含書籤列與其他書籤本身）
    pub fn folder_title(&self, folder: &Path) -> Option<&str> {
        match self.get(folder) {
            Some(Bookmark::Folder { title, .. }) => Some(title),
            Some(Bookmark::Url { .. }) => None,
            None => folder.at.is_empty().then(|| root_title(folder.root)),
        }
    }

    /// 選到的東西（上層也選了就不重複算）。只要有一個位置不存在就是找不到。
    pub fn selected(&self, paths: &[Path]) -> Result<Vec<Bookmark>, Error> {
        let missing = paths.is_empty() || paths.iter().any(|p| self.get(p).is_none());
        if missing { Err(Error::Missing) } else { Ok(outermost(paths).iter().filter_map(|p| self.get(p).cloned()).collect()) }
    }

    /// 放進 `folder` 的第 `index` 個，超過就放最後。回傳新的位置。
    pub fn insert(&mut self, folder: &Path, index: usize, item: Bookmark) -> Result<Path, Error> {
        if folder.at.len() + depth(&item) > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        let items = self.children_mut(folder).ok_or(Error::Missing)?;
        let index = index.min(items.len());
        items.insert(index, item);
        Ok(folder.child(index))
    }

    /// 改名稱與網址（資料夾只有名稱）。
    pub fn edit(&mut self, path: &Path, new_title: &str, new_url: Option<&str>) -> Result<(), Error> {
        let (parent, index) = path.split().ok_or(Error::Missing)?;
        match self.children_mut(&parent).and_then(|items| items.get_mut(index)).ok_or(Error::Missing)? {
            Bookmark::Folder { title, .. } => *title = new_title.to_string(),
            Bookmark::Url { title, url } => {
                *title = new_title.to_string();
                if let Some(new_url) = new_url {
                    *url = new_url.to_string();
                }
            }
        }
        Ok(())
    }

    /// 刪除，回傳刪掉的東西。只要有一個位置不存在，就全部不刪。
    pub fn remove(&mut self, paths: &[Path]) -> Result<Vec<Bookmark>, Error> {
        if paths.is_empty() || paths.iter().any(|p| self.get(p).is_none()) {
            return Err(Error::Missing);
        }
        let mut removed = Vec::new();
        // 從後面開始，前面的位置才不會變
        for path in outermost(paths).iter().rev() {
            let (parent, index) = path.split().ok_or(Error::Missing)?;
            removed.push(self.children_mut(&parent).ok_or(Error::Missing)?.remove(index));
        }
        removed.reverse();
        Ok(removed)
    }

    /// 把 `paths` 搬到 `folder` 裡，放在目前第 `index` 個的前面。回傳新的位置。
    pub fn relocate(&mut self, paths: &[Path], folder: &Path, index: usize) -> Result<Vec<Path>, Error> {
        let moving = outermost(paths);
        if moving.iter().any(|p| folder.is_within(p)) {
            return Err(Error::IntoItself);
        }
        let target_len = self.children(folder).ok_or(Error::Missing)?.len();
        let deepest = moving.iter().filter_map(|p| self.get(p)).map(depth).max().unwrap_or(0);
        if folder.at.len() + deepest > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        // 拿走東西之後，目的地的位置也會往前移
        let (mut target, mut index) = (folder.clone(), index.min(target_len));
        for path in moving.iter().rev() {
            let (parent, i) = path.split().ok_or(Error::Missing)?;
            let level = parent.at.len();
            if target == parent {
                index -= usize::from(i < index);
            } else if target.is_within(&parent) && target.at[level] > i {
                target.at[level] -= 1;
            }
        }
        let items = self.remove(&moving)?;
        let mut placed = Vec::new();
        for (n, item) in items.into_iter().enumerate() {
            placed.push(self.insert(&target, index + n, item)?);
        }
        Ok(placed)
    }

    /// 併入別的瀏覽器的書籤。不能開啟的不收；已經有的網址略過，所以重複匯入不會
    /// 產生重複書籤。還沒有任何書籤時直接沿用原本的結構，已經有書籤時放進書籤列的
    /// 「`folder`」資料夾，避免打亂原有排列。
    pub fn merge(&mut self, bar: Vec<Bookmark>, other: Vec<Bookmark>, folder: &str) -> Merged {
        // 下面最多會再包兩層資料夾
        let (bar, bad_bar) = without_unsupported(flatten_below(bar, MAX_DEPTH - 2));
        let (other, bad_other) = without_unsupported(flatten_below(other, MAX_DEPTH - 2));
        let total = count_urls(&bar) + count_urls(&other);
        let mut merged = Merged { added: total, known: 0, unsupported: bad_bar + bad_other };
        if self.bar.is_empty() && self.other.is_empty() {
            if total > 0 {
                (self.bar, self.other) = (bar, other);
            }
            return merged;
        }
        let known = |url: &str| self.contains(url);
        let (mut children, other) = (without_known(bar, &known), without_known(other, &known));
        merged.added = count_urls(&children) + count_urls(&other);
        merged.known = total - merged.added;
        if !other.is_empty() {
            children.push(Bookmark::Folder { title: root_title(Root::Other).into(), children: other });
        }
        if merged.added > 0 {
            self.bar.push(Bookmark::Folder { title: folder.into(), children });
        }
        merged
    }
}

pub fn root_title(root: Root) -> &'static str {
    match root {
        Root::Bar => "書籤列",
        Root::Other => "其他書籤",
    }
}

/// 可以復原的最近一次大動作（刪除、搬移、匯入）。只在記憶體裡。
pub struct Undo {
    /// 給使用者看的，例如「已刪除 3 個項目」
    pub label: String,
    before: Bookmarks,
    /// 動作做完時的版本
    after: String,
    /// 刪掉的東西（只有刪除才有）
    removed: Vec<Bookmark>,
}

#[derive(PartialEq, Debug)]
pub enum Undone {
    /// 回到動作之前的樣子
    Restored,
    /// 書籤後來又變過，不能直接蓋回去；刪掉的東西放回其他書籤最後面
    PutBack,
    /// 後來又變過，也沒有東西可以放回去
    TooLate,
}

impl Undo {
    pub fn new(label: String, before: Bookmarks, now: &Bookmarks, removed: Vec<Bookmark>) -> Self {
        Self { label, before, after: now.revision(), removed }
    }

    /// 每個動作不同，頁面用來分辨是不是新的
    pub fn after(&self) -> &str {
        &self.after
    }

    pub fn apply(self, now: &mut Bookmarks) -> Undone {
        if now.revision() == self.after {
            *now = self.before;
            Undone::Restored
        } else if self.removed.is_empty() {
            Undone::TooLate
        } else {
            now.other.extend(self.removed);
            Undone::PutBack
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(name: &str) -> Bookmark {
        Bookmark::Url { title: name.into(), url: format!("https://{name}.com/") }
    }
    fn folder(name: &str, children: Vec<Bookmark>) -> Bookmark {
        Bookmark::Folder { title: name.into(), children }
    }
    fn p(text: &str) -> Path {
        Path::parse(text).unwrap()
    }
    /// 寫成好讀的樣子：`a F(b c)|d`
    fn show(b: &Bookmarks) -> String {
        fn items(list: &[Bookmark]) -> String {
            let text: Vec<String> = list
                .iter()
                .map(|b| match b {
                    Bookmark::Url { title, .. } => title.clone(),
                    Bookmark::Folder { title, children } => format!("{title}({})", items(children)),
                })
                .collect();
            text.join(" ")
        }
        format!("{}|{}", items(&b.bar), items(&b.other))
    }
    /// a F(b G(c) d) e|x H(y)
    fn sample() -> Bookmarks {
        Bookmarks {
            bar: vec![url("a"), folder("F", vec![url("b"), folder("G", vec![url("c")]), url("d")]), url("e")],
            other: vec![url("x"), folder("H", vec![url("y")])],
        }
    }
    fn moved(paths: &[&str], to: &str, index: usize) -> (String, Vec<String>) {
        let mut b = sample();
        let paths: Vec<Path> = paths.iter().map(|t| p(t)).collect();
        let placed = b.relocate(&paths, &p(to), index).unwrap();
        // 回傳的位置要真的指到搬過去的東西
        let names = placed.iter().map(|p| title_of(b.get(p).unwrap()).to_string()).collect();
        (show(&b), names)
    }

    #[test]
    fn paths_parse_and_print() {
        for text in ["bar", "other", "bar/0", "other/12/3/0"] {
            assert_eq!(p(text).to_string(), text);
        }
        for bad in ["", "bar/", "bar/x", "bar/-1", "0/3", "root/1", "bar//1", "BAR"] {
            assert!(Path::parse(bad).is_none(), "{bad:?}");
        }
        assert!(p("bar/1/2").is_within(&p("bar/1")) && p("bar/1").is_within(&p("bar/1")));
        assert!(p("bar/1").is_within(&p("bar")));
        assert!(!p("bar/10").is_within(&p("bar/1")) && !p("other/1/2").is_within(&p("bar/1")));
    }

    #[test]
    fn lookup() {
        let b = sample();
        assert_eq!(title_of(b.get(&p("bar/1/1/0")).unwrap()), "c");
        assert_eq!(title_of(b.get(&p("other/1/0")).unwrap()), "y");
        for missing in ["bar", "bar/9", "bar/0/0", "bar/1/1/0/0", "other/2"] {
            assert!(b.get(&p(missing)).is_none(), "{missing}");
        }
        assert_eq!(b.find("https://c.com/"), [p("bar/1/1/0")]);
        assert!(b.find("https://nope.com/").is_empty());
        let folders: Vec<String> = b.folders().iter().map(|(p, t)| format!("{p} {t}")).collect();
        assert_eq!(folders, ["bar 書籤列", "bar/1 F", "bar/1/1 G", "other 其他書籤", "other/1 H"]);
        assert_eq!(b.folder_title(&p("bar/1/1")), Some("G"));
        assert_eq!(b.folder_title(&p("other")), Some("其他書籤"));
        assert_eq!(b.folder_title(&p("bar/0")), None);
        assert_eq!(b.folder_title(&p("bar/7")), None);
        let picked = b.selected(&[p("other/0"), p("bar/1/0"), p("bar/1")]).unwrap();
        assert_eq!(picked.iter().map(title_of).collect::<Vec<_>>(), ["F", "x"]);
        assert_eq!(b.selected(&[p("bar/0"), p("bar/9")]), Err(Error::Missing));
    }

    #[test]
    fn revision_follows_content() {
        let b = sample();
        assert_eq!(b.revision(), sample().revision());
        let mut seen = std::collections::HashSet::from([b.revision()]);
        let mut changed = |change: &dyn Fn(&mut Bookmarks)| {
            let mut b = sample();
            change(&mut b);
            assert!(seen.insert(b.revision()), "內容變了版本沒變：{}", show(&b));
        };
        changed(&|b| b.edit(&p("bar/0"), "A", None).unwrap());
        changed(&|b| b.edit(&p("bar/0"), "a", Some("https://a.com/2")).unwrap());
        changed(&|b| b.edit(&p("bar/1"), "f", None).unwrap());
        changed(&|b| b.bar.swap(0, 2));
        // 同樣的東西換到別的資料夾、別的根
        changed(&|b| drop(b.relocate(&[p("bar/1/1")], &p("bar"), 2)));
        changed(&|b| drop(b.relocate(&[p("bar/2")], &p("other"), 0)));
        changed(&|b| drop(b.insert(&p("bar/1/1"), 9, folder("", vec![]))));
        let empty = Bookmarks::default().revision();
        let empty_folder = Bookmarks { bar: vec![folder("", vec![])], other: vec![] }.revision();
        assert_ne!(empty, empty_folder);
    }

    #[test]
    fn insert_edit_remove() {
        let mut b = sample();
        assert_eq!(b.insert(&p("bar/1"), 1, url("n")).unwrap(), p("bar/1/1"));
        assert_eq!(b.insert(&p("other"), 99, url("z")).unwrap(), p("other/2"));
        assert_eq!(show(&b), "a F(b n G(c) d) e|x H(y) z");
        assert_eq!(b.insert(&p("bar/0"), 0, url("n")), Err(Error::Missing));
        b.edit(&p("bar/1"), "F2", Some("https://ignored.com")).unwrap();
        b.edit(&p("bar/0"), "a2", Some("https://a2.com/")).unwrap();
        assert_eq!(show(&b), "a2 F2(b n G(c) d) e|x H(y) z");
        assert_eq!(b.find("https://a2.com/"), [p("bar/0")]);
        assert_eq!(b.edit(&p("bar"), "x", None), Err(Error::Missing));
        assert_eq!(b.edit(&p("bar/9"), "x", None), Err(Error::Missing));

        // 上層也選了就只算一次；順序照畫面，不照點選順序
        let gone = b.remove(&[p("other/1"), p("bar/1/2/0"), p("bar/1/2"), p("bar/0"), p("bar/0")]).unwrap();
        assert_eq!(gone.iter().map(title_of).collect::<Vec<_>>(), ["a2", "G", "H"]);
        assert_eq!(show(&b), "F2(b n d) e|x z");
        // 有一個不存在就全部不刪
        assert_eq!(b.remove(&[p("bar/0"), p("bar/7")]), Err(Error::Missing));
        assert_eq!(b.remove(&[]), Err(Error::Missing));
        assert_eq!(b.remove(&[p("bar")]), Err(Error::Missing));
        assert_eq!(show(&b), "F2(b n d) e|x z");
    }

    #[test]
    fn move_within_and_across() {
        // 同一層往後、往前、原地
        assert_eq!(moved(&["bar/0"], "bar", 3).0, "F(b G(c) d) e a|x H(y)");
        assert_eq!(moved(&["bar/0"], "bar", 2).0, "F(b G(c) d) a e|x H(y)");
        assert_eq!(moved(&["bar/2"], "bar", 0).0, "e a F(b G(c) d)|x H(y)");
        assert_eq!(moved(&["bar/1"], "bar", 1).0, "a F(b G(c) d) e|x H(y)");
        assert_eq!(moved(&["bar/1"], "bar", 2).0, "a F(b G(c) d) e|x H(y)");
        // 前面的東西搬走，目的資料夾自己的位置會跟著變
        assert_eq!(moved(&["bar/0"], "bar/1", 0).0, "F(a b G(c) d) e|x H(y)");
        assert_eq!(moved(&["bar/0", "bar/1/0"], "bar/1/1", 1).0, "F(G(c a b) d) e|x H(y)");
        // 書籤列和其他書籤互搬，整個資料夾一起
        assert_eq!(moved(&["bar/1"], "other", 1).0, "a e|x F(b G(c) d) H(y)");
        assert_eq!(moved(&["other/0", "other/1"], "bar/1", 99).0, "a F(b G(c) d x H(y)) e|");
        // 多選：順序照畫面；選了資料夾又選裡面的，只搬資料夾
        let (tree, names) = moved(&["other/0", "bar/2", "bar/1/1", "bar/1/1/0", "bar/0"], "other/1", 0);
        assert_eq!((tree.as_str(), names), ("F(b d)|H(a G(c) e x y)", vec!["a".into(), "G".into(), "e".into(), "x".into()]));
        // 搬到自己後面不遠處，混著目的地前後的東西
        assert_eq!(moved(&["bar/0", "bar/2"], "bar", 1).0, "a e F(b G(c) d)|x H(y)");
    }

    #[test]
    fn move_rejects_nonsense() {
        let mut b = sample();
        assert_eq!(b.relocate(&[p("bar/1")], &p("bar/1/1"), 0), Err(Error::IntoItself));
        assert_eq!(b.relocate(&[p("bar/1")], &p("bar/1"), 0), Err(Error::IntoItself));
        assert_eq!(b.relocate(&[p("bar/0")], &p("bar/2"), 0), Err(Error::Missing));
        assert_eq!(b.relocate(&[p("bar/9")], &p("other"), 0), Err(Error::Missing));
        assert_eq!(b.relocate(&[p("bar/0"), p("bar/9")], &p("other"), 0), Err(Error::Missing));
        assert_eq!(show(&b), show(&sample()), "失敗時不能只做一半");
    }

    /// 隨機亂搬：東西不會變多變少，回傳的位置都指得到搬過去的東西
    #[test]
    fn random_moves_lose_nothing() {
        fn all(items: &[Bookmark], here: &Path, out: &mut Vec<(Path, String)>) {
            for (i, item) in items.iter().enumerate() {
                out.push((here.child(i), title_of(item).to_string()));
                if let Bookmark::Folder { children, .. } = item {
                    all(children, &here.child(i), out);
                }
            }
        }
        let list = |b: &Bookmarks| {
            let mut out = Vec::new();
            all(&b.bar, &p("bar"), &mut out);
            all(&b.other, &p("other"), &mut out);
            out
        };
        let mut b = sample();
        let mut names: Vec<String> = list(&b).into_iter().map(|(_, t)| t).collect();
        names.sort();
        let mut seed = 7u64;
        let mut rand = |n: usize| {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (seed >> 33) as usize % n
        };
        let mut done = 0;
        for _ in 0..5000 {
            let items = list(&b);
            let picked: Vec<_> = (0..1 + rand(3)).map(|_| items[rand(items.len())].clone()).collect();
            let folders = b.folders();
            let target = &folders[rand(folders.len())].0;
            let paths: Vec<Path> = picked.iter().map(|(p, _)| p.clone()).collect();
            let expected: Vec<String> = outermost(&paths).iter().map(|p| title_of(b.get(p).unwrap()).to_string()).collect();
            if let Ok(placed) = b.relocate(&paths, target, rand(6)) {
                done += 1;
                let got: Vec<String> = placed.iter().map(|p| title_of(b.get(p).unwrap()).to_string()).collect();
                assert_eq!(got, expected);
            }
            let mut now: Vec<String> = list(&b).into_iter().map(|(_, t)| t).collect();
            now.sort();
            assert_eq!(now, names);
        }
        assert!(done > 1000, "只成功搬了 {done} 次");
    }

    #[test]
    fn only_safe_urls_open() {
        for ok in ["http://a.com", "https://a.com/x?y", "HTTPS://A.com/", "file:///Users/me/a.html"] {
            assert!(openable(ok), "{ok}");
        }
        for bad in [
            "", "https://", "javascript:alert(1)", "JavaScript:https://a.com", " https://a.com", "\tjavascript:1",
            "java\nscript:1", "data:text/html,<script>1</script>", "vbscript:x", "blob:https://a.com/1", "about:blank",
            "chrome://settings", "lumen://app/chrome", "place:sort=8", "https:/a.com", "書籤",
        ] {
            assert!(!openable(bad), "{bad}");
        }
        let items = vec![url("a"), Bookmark::Url { title: "壞".into(), url: "javascript:1".into() }, folder("F", vec![url("b")])];
        assert_eq!(openable_urls(&items).iter().map(|(_, t)| t.as_str()).collect::<Vec<_>>(), ["a", "b"]);
    }

    #[test]
    fn titles_become_one_line() {
        assert_eq!(clean_title("  a\n\tb  "), "a  b");
        assert_eq!(clean_title("\u{0}\u{7}"), "");
        assert_eq!(clean_title(&"字".repeat(9999)).chars().count(), MAX_TITLE);
        assert_eq!(menu_label("Q&A\n&&"), "Q&&A &&&&");
        assert_eq!(menu_label(&"&".repeat(61)), format!("{}…", "&&".repeat(60)));
    }

    #[test]
    fn merge_into_empty_keeps_structure() {
        let mut b = Bookmarks::default();
        let script = Bookmark::Url { title: "s".into(), url: "javascript:alert(1)".into() };
        let got = b.merge(sample().bar, vec![script, folder("空", vec![])], "匯入");
        assert_eq!(got, Merged { added: 5, known: 0, unsupported: 1 });
        assert_eq!(show(&b), "a F(b G(c) d) e|空()");
    }

    #[test]
    fn merge_into_existing_skips_known() {
        let mut b = Bookmarks { bar: vec![url("c")], other: vec![url("x")] };
        let got = b.merge(sample().bar, sample().other, "匯入");
        assert_eq!(got, Merged { added: 5, known: 2, unsupported: 0 });
        // G 只有 c，已經有了，所以整個資料夾不出現
        assert_eq!(show(&b), "c 匯入(a F(b d) e 其他書籤(H(y)))|x");
        // 再來一次什麼都不會多
        let again = b.merge(sample().bar, sample().other, "匯入");
        assert_eq!((again.added, again.known), (0, 7));
        assert_eq!(show(&b), "c 匯入(a F(b d) e 其他書籤(H(y)))|x");
        // 只有不支援的網址：不留下空資料夾
        let bad = vec![Bookmark::Url { title: "s".into(), url: "data:text/html,x".into() }];
        assert_eq!(b.merge(bad, vec![], "匯入"), Merged { added: 0, known: 0, unsupported: 1 });
        assert_eq!(b.bar.len(), 2);
    }

    #[test]
    fn depth_is_limited_and_survives_json() {
        let nest = |levels: usize| (0..levels).fold(url("deep"), |inner, i| folder(&format!("{i}"), vec![inner]));
        // 匯入太深的：書籤留著，太深的資料夾拆掉
        for mut b in [Bookmarks::default(), Bookmarks { bar: vec![url("a")], other: vec![] }] {
            assert_eq!(b.merge(vec![nest(500)], vec![nest(300)], "匯入").added, 2);
            let json = serde_json::to_vec_pretty(&b).unwrap();
            let back: Bookmarks = serde_json::from_slice(&json).expect("存進去要讀得回來");
            assert!(back == b);
            assert_eq!(b.find("https://deep.com/").len(), 2);
        }
        // 手動搬到極限也一樣讀得回來，再深就拒絕
        let mut b = Bookmarks { bar: vec![nest(MAX_DEPTH)], other: vec![folder("F", vec![])] };
        serde_json::from_slice::<Bookmarks>(&serde_json::to_vec(&b).unwrap()).unwrap();
        assert_eq!(b.relocate(&[p("bar/0")], &p("other/0"), 0), Err(Error::TooDeep));
        let deepest = Path { root: Root::Bar, at: vec![0; MAX_DEPTH] };
        assert_eq!(b.insert(&deepest, 0, folder("N", vec![])), Err(Error::TooDeep));
        assert!(b.insert(&deepest, 0, url("n")).is_ok());
    }

    #[test]
    fn undo_restores_or_puts_back() {
        let delete = |b: &mut Bookmarks| {
            let before = b.clone();
            let removed = b.remove(&[p("bar/1"), p("other/0")]).unwrap();
            Undo::new("已刪除".into(), before, b, removed)
        };
        // 沒有別的變動：完全回到原樣
        let mut b = sample();
        let undo = delete(&mut b);
        assert_eq!(show(&b), "a e|H(y)");
        assert_eq!(undo.apply(&mut b), Undone::Restored);
        assert!(b == sample());
        // 刪除後又加了書籤：新加的不能不見，刪掉的放回其他書籤
        let undo = delete(&mut b);
        b.insert(&p("bar"), 9, url("new")).unwrap();
        assert_eq!(undo.apply(&mut b), Undone::PutBack);
        assert_eq!(show(&b), "a e new|H(y) F(b G(c) d) x");
        // 搬移之後又變動：不能蓋回去
        let before = b.clone();
        b.relocate(&[p("bar/0")], &p("other"), 0).unwrap();
        let undo = Undo::new("已搬移".into(), before, &b, vec![]);
        b.edit(&p("bar/0"), "e2", None).unwrap();
        let now = show(&b);
        assert_eq!(undo.apply(&mut b), Undone::TooLate);
        assert_eq!(show(&b), now);
    }
}
