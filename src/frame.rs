//! 視窗的位置與大小：記進工作階段，還原時拉回目前的螢幕裡。
//!
//! 座標一律是邏輯座標（點），原點在主螢幕左上角、往下為正，和 tao 相同。

use serde::{Deserialize, Serialize};

pub const DEFAULT_SIZE: (f64, f64) = (1280.0, 840.0);
pub const MIN_SIZE: (f64, f64) = (480.0, 320.0);
/// 新視窗和原本的視窗錯開多少
const CASCADE: f64 = 24.0;

#[derive(Serialize, Deserialize, Clone, Copy, PartialEq, Debug)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl Frame {
    fn overlap(&self, other: &Self) -> f64 {
        let w = (self.x + self.w).min(other.x + other.w) - self.x.max(other.x);
        let h = (self.y + self.h).min(other.y + other.h) - self.y.max(other.y);
        w.max(0.0) * h.max(0.0)
    }

    /// 從這個視窗開新視窗時的位置：同樣大小，往右下錯開。
    pub fn cascade(self) -> Self {
        Self { x: self.x + CASCADE, y: self.y + CASCADE, ..self }
    }

    /// 整個視窗都看得到（可以橫跨多個螢幕）就不動；有一部分在外面時，例如拔掉了外接
    /// 螢幕，縮小並移進重疊最多的那個螢幕。`screens` 是每個螢幕扣掉選單列和 Dock 後
    /// 可以用的範圍，第一個是主螢幕。
    pub fn fitted(self, screens: &[Self]) -> Self {
        let frame = Self { w: self.w.max(MIN_SIZE.0), h: self.h.max(MIN_SIZE.1), ..self };
        let visible: f64 = screens.iter().map(|s| frame.overlap(s)).sum();
        // 螢幕互相不重疊，所以加起來就是看得到的面積；留一點誤差給小數
        if visible >= frame.w * frame.h - 1.0 {
            return frame;
        }
        let mut best = None;
        for screen in screens {
            let area = frame.overlap(screen);
            if best.is_none_or(|(most, _)| area > most) {
                best = Some((area, screen));
            }
        }
        let Some((_, screen)) = best else { return frame };
        let (w, h) = (frame.w.min(screen.w), frame.h.min(screen.h));
        Self {
            x: frame.x.min(screen.x + screen.w - w).max(screen.x),
            y: frame.y.min(screen.y + screen.h - h).max(screen.y),
            w,
            h,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 1440×900 扣掉上面的選單列和下面的 Dock，以及 2560×1440 扣掉選單列
    const LAPTOP: Frame = Frame { x: 0.0, y: 38.0, w: 1440.0, h: 782.0 };
    const EXTERNAL: Frame = Frame { x: 1440.0, y: -170.0, w: 2560.0, h: 1410.0 };

    fn frame(x: f64, y: f64, w: f64, h: f64) -> Frame {
        Frame { x, y, w, h }
    }

    #[test]
    fn visible_windows_stay_put() {
        let f = frame(100.0, 60.0, 1000.0, 700.0);
        assert_eq!(f.fitted(&[LAPTOP]), f);
        // 橫跨兩個螢幕也算整個看得到
        let f = frame(1200.0, 60.0, 1000.0, 700.0);
        assert_eq!(f.fitted(&[LAPTOP, EXTERNAL]), f);
    }

    #[test]
    fn windows_from_a_missing_screen_come_back() {
        let f = frame(2000.0, 100.0, 1000.0, 700.0);
        assert_eq!(f.fitted(&[LAPTOP, EXTERNAL]), f);
        assert_eq!(f.fitted(&[LAPTOP]), frame(440.0, 100.0, 1000.0, 700.0));
        // 左上角跑出去的也一樣，而且要避開選單列
        assert_eq!(frame(-3000.0, -500.0, 1000.0, 700.0).fitted(&[LAPTOP]), frame(0.0, 38.0, 1000.0, 700.0));
    }

    #[test]
    fn too_big_windows_shrink() {
        assert_eq!(frame(0.0, 0.0, 2500.0, 1300.0).fitted(&[LAPTOP]), frame(0.0, 38.0, 1440.0, 782.0));
        // 移進重疊最多的那個螢幕，不是主螢幕
        let f = frame(3000.0, 0.0, 1500.0, 700.0).fitted(&[LAPTOP, EXTERNAL]);
        assert_eq!(f, frame(2500.0, 0.0, 1500.0, 700.0));
    }

    #[test]
    fn odd_values_are_tolerated() {
        // 檔案被改壞也不能開出看不見的視窗
        assert_eq!(frame(10.0, 50.0, 0.0, -5.0).fitted(&[LAPTOP]), frame(10.0, 50.0, 480.0, 320.0));
        let f = frame(10.0, 50.0, 600.0, 400.0);
        assert_eq!(f.fitted(&[]), f);
    }

    #[test]
    fn cascading_keeps_the_size() {
        assert_eq!(frame(10.0, 50.0, 600.0, 400.0).cascade(), frame(34.0, 74.0, 600.0, 400.0));
        // 沒有空間錯開時不能壓到 Dock
        assert_eq!(LAPTOP.cascade().fitted(&[LAPTOP]), LAPTOP);
    }
}
