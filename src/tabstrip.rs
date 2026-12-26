//! 分頁列的規則：釘選的位置、關閉一批分頁、最近關閉的分頁、縮放的級距。
//! 純邏輯，不碰 WebView。
//!
//! 釘選的分頁一定連續排在最左邊。函式收的 `pinned` 是整排分頁「是否釘選」的清單。

fn pinned_count(pinned: &[bool]) -> usize {
    pinned.iter().take_while(|p| **p).count()
}

/// 把想放的位置 `at`（0 到分頁數）限制在同一類的範圍裡，釘選與未釘選不會混在一起。
pub fn slot(pinned: &[bool], at: usize, is_pinned: bool) -> usize {
    let n = pinned_count(pinned);
    if is_pinned { at.min(n) } else { at.clamp(n, pinned.len()) }
}

/// 把 `from` 拖到 `to` 時，實際要移到的索引（移除原本那個之後的位置）。
pub fn move_target(pinned: &[bool], from: usize, to: usize) -> usize {
    let mut rest = pinned.to_vec();
    let is_pinned = rest.remove(from);
    slot(&rest, to, is_pinned)
}

/// 「關閉其他分頁」要關的，由右到左。釘選的不關。
pub fn others(pinned: &[bool], keep: usize) -> Vec<usize> {
    (0..pinned.len()).rev().filter(|i| *i != keep && !pinned[*i]).collect()
}

/// 「關閉右側的分頁」要關的，由右到左。釘選的不關。
pub fn right_of(pinned: &[bool], idx: usize) -> Vec<usize> {
    others(pinned, idx).into_iter().filter(|i| *i > idx).collect()
}

/// 還原工作階段時的順序：釘選的排到前面，其餘順序不變。檔案可能被改過，不能假設它是對的。
pub fn pinned_first(pinned: &[bool]) -> Vec<usize> {
    let mut order: Vec<usize> = (0..pinned.len()).collect();
    order.sort_by_key(|i| !pinned[*i]);
    order
}

// ---------- 最近關閉的分頁 ----------

/// 最多記幾個。每個都帶著上一頁／下一頁的紀錄，不能無限累積。
const MAX_CLOSED: usize = 25;
/// 選單最多列幾個
pub const CLOSED_IN_MENU: usize = 10;

/// `S` 是 WebKit 的瀏覽狀態（上一頁／下一頁）。裡面可能有表單內容，只放記憶體。
pub struct Closed<S> {
    /// 選單和外框用這個編號指名要開哪一個
    pub id: u64,
    pub url: String,
    pub title: String,
    pub pinned: bool,
    /// 關閉時的位置
    pub index: usize,
    pub state: Option<S>,
}

pub struct ClosedTabs<S> {
    /// 新的在後面
    items: Vec<Closed<S>>,
    next_id: u64,
}

impl<S> ClosedTabs<S> {
    pub fn new() -> Self {
        Self { items: Vec::new(), next_id: 1 }
    }

    pub fn push(&mut self, url: &str, title: &str, pinned: bool, index: usize, state: Option<S>) {
        let id = self.next_id;
        self.next_id += 1;
        self.items.push(Closed { id, url: url.into(), title: title.into(), pinned, index, state });
        if self.items.len() > MAX_CLOSED {
            self.items.remove(0);
        }
    }

    /// 最近關閉的那一個
    pub fn pop(&mut self) -> Option<Closed<S>> {
        self.items.pop()
    }

    pub fn take(&mut self, id: u64) -> Option<Closed<S>> {
        let i = self.items.iter().position(|c| c.id == id)?;
        Some(self.items.remove(i))
    }

    /// 忘掉某個網址；None 是全部。
    pub fn forget(&mut self, url: Option<&str>) {
        self.items.retain(|c| url.is_some_and(|u| c.url != u));
    }

    /// 最近關閉的在前
    pub fn recent(&self) -> impl Iterator<Item = &Closed<S>> {
        self.items.iter().rev()
    }
}

/// 選單項目的文字：太長的截掉；`&` 在 muda 裡有特殊意義，要寫成兩個。
pub fn menu_label(title: &str, url: &str) -> String {
    let text = if title.trim().is_empty() { url } else { title };
    let short: String = text.chars().take(60).collect();
    let more = if text.chars().count() > 60 { "…" } else { "" };
    format!("{short}{more}").replace('&', "&&")
}

// ---------- 縮放 ----------

const ZOOM_LEVELS: [f64; 17] =
    [0.25, 0.33, 0.5, 0.67, 0.75, 0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75, 2.0, 2.5, 3.0, 4.0, 5.0];

/// 放大或縮小一級，已經到底就不動。
pub fn zoom_step(current: f64, larger: bool) -> f64 {
    let next = if larger {
        ZOOM_LEVELS.iter().find(|z| **z > current + 0.001)
    } else {
        ZOOM_LEVELS.iter().rev().find(|z| **z < current - 0.001)
    };
    next.copied().unwrap_or(current)
}

/// 設定檔裡的比例可能被改過，不合理的當成沒設定。
pub fn valid_zoom(zoom: f64) -> f64 {
    if (ZOOM_LEVELS[0]..=ZOOM_LEVELS[16]).contains(&zoom) { zoom } else { 1.0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: bool = true;
    const N: bool = false;

    #[test]
    fn pinned_and_normal_never_mix() {
        let tabs = [P, P, N, N, N];
        // 新分頁放在作用中分頁後面；作用中的是釘選分頁時，放在釘選那一段的後面
        assert_eq!(slot(&tabs, 1, N), 2);
        assert_eq!(slot(&tabs, 4, N), 4);
        assert_eq!(slot(&tabs, 99, N), 5);
        assert_eq!(slot(&tabs, 5, P), 2);
        assert_eq!(slot(&tabs, 0, P), 0);
        assert_eq!(slot(&[], 3, N), 0);
        assert_eq!(slot(&[], 3, P), 0);
    }

    #[test]
    fn dragging_stays_in_its_group() {
        let tabs = [P, P, N, N, N];
        assert_eq!(move_target(&tabs, 0, 1), 1);
        assert_eq!(move_target(&tabs, 0, 4), 1, "釘選的拖到右邊，停在釘選那一段的最後");
        assert_eq!(move_target(&tabs, 4, 0), 2, "一般的拖到左邊，停在釘選的後面");
        assert_eq!(move_target(&tabs, 2, 4), 4);
        assert_eq!(move_target(&tabs, 4, 3), 3);
        assert_eq!(move_target(&[N], 0, 0), 0);
    }

    #[test]
    fn closing_groups_keeps_pinned() {
        let tabs = [P, N, N, N];
        assert_eq!(others(&tabs, 2), [3, 1]);
        assert_eq!(others(&tabs, 0), [3, 2, 1]);
        assert_eq!(right_of(&tabs, 1), [3, 2]);
        assert_eq!(right_of(&[P, P, N], 0), [2], "右側的釘選分頁不關");
        assert!(right_of(&tabs, 3).is_empty());
    }

    #[test]
    fn restores_pinned_first() {
        assert_eq!(pinned_first(&[N, P, N, P]), [1, 3, 0, 2]);
        assert_eq!(pinned_first(&[P, N]), [0, 1]);
        assert!(pinned_first(&[]).is_empty());
    }

    #[test]
    fn closed_tabs_are_a_capped_stack() {
        let mut closed = ClosedTabs::<()>::new();
        for i in 0..30 {
            closed.push(&format!("https://a.com/{i}"), "", false, i, None);
        }
        let ids: Vec<u64> = closed.recent().map(|c| c.id).collect();
        assert_eq!(ids.len(), MAX_CLOSED);
        assert_eq!((ids[0], ids[MAX_CLOSED - 1]), (30, 6));
        // 從中間拿走一個，不影響其他的順序；同一個不能拿兩次
        assert_eq!(closed.take(29).unwrap().url, "https://a.com/28");
        assert!(closed.take(29).is_none());
        assert_eq!(closed.pop().unwrap().index, 29);
        assert_eq!(closed.pop().unwrap().index, 27);
        closed.forget(Some("https://a.com/25"));
        assert_eq!(closed.pop().unwrap().index, 26);
        assert_eq!(closed.pop().unwrap().index, 24);
        closed.forget(None);
        assert!(closed.pop().is_none());
    }

    #[test]
    fn menu_labels() {
        assert_eq!(menu_label("A & B", "https://a.com"), "A && B");
        assert_eq!(menu_label("  ", "https://a.com"), "https://a.com");
        assert_eq!(menu_label(&"長".repeat(61), ""), format!("{}…", "長".repeat(60)));
        assert_eq!(menu_label(&"長".repeat(60), ""), "長".repeat(60));
    }

    #[test]
    fn zoom_levels() {
        assert_eq!(zoom_step(1.0, true), 1.1);
        assert_eq!(zoom_step(1.1, false), 1.0);
        assert_eq!(zoom_step(5.0, true), 5.0);
        assert_eq!(zoom_step(0.25, false), 0.25);
        // 不在級距上的（舊版每次加 0.1）也能接著調
        assert_eq!(zoom_step(1.2, true), 1.25);
        assert_eq!(zoom_step(1.2, false), 1.1);
        assert_eq!(valid_zoom(1.5), 1.5);
        assert_eq!(valid_zoom(0.0), 1.0);
        assert_eq!(valid_zoom(-3.0), 1.0);
        assert_eq!(valid_zoom(f64::NAN), 1.0);
        assert_eq!(valid_zoom(900.0), 1.0);
    }
}
