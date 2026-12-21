//! Master-stack: one master window takes the left share (`mfact`, default
//! 0.5 — two apps get an exact half/half), the rest stack in the remaining
//! column, each with its own height share. Our own implementation of the
//! classic layout (concept only; no code taken from MangoWM/dwl).
//!
//! Order is insertion order: first window is master. `swap` exchanges
//! places (swap with master = promote). Resizing the master's right edge or
//! a stack window's left edge moves `mfact`; resizing a stack window's
//! top/bottom edge moves its height share against its neighbour.

use smithay::utils::{Logical, Point, Rectangle};

use super::{inset_inner_edges, Edge, Layout, Rect};
use crate::wm::WindowId;

const MIN_MFACT: f64 = 0.1;
const MAX_MFACT: f64 = 0.9;
const MIN_SHARE: f64 = 0.05;

#[derive(Debug)]
pub struct Master {
    windows: Vec<WindowId>,
    /// Height shares of the stack windows (windows[1..]), normalized on use.
    shares: Vec<f64>,
    mfact: f64,
}

impl Default for Master {
    fn default() -> Self {
        Self { windows: Vec::new(), shares: Vec::new(), mfact: 0.5 }
    }
}

impl Master {
    fn boxes(&self, area: Rect) -> Vec<(WindowId, Rect)> {
        let n = self.windows.len();
        if n == 0 {
            return Vec::new();
        }
        if n == 1 {
            return vec![(self.windows[0], area)];
        }
        let master_w = ((area.size.w as f64) * self.mfact).round() as i32;
        let mut out = vec![(
            self.windows[0],
            Rectangle::new(area.loc, (master_w, area.size.h).into()),
        )];
        let stack_x = area.loc.x + master_w;
        let stack_w = area.size.w - master_w;
        // Cumulative rounding: each boundary at round(cum/total*H), last
        // exactly at the area bottom — independent rounding let the stack
        // overflow the area (301 windows: last at y=1196 in 1080).
        let total: f64 = self.shares.iter().sum::<f64>();
        let total = if total.is_finite() && total > 0.0 { total } else { self.shares.len() as f64 };
        let mut cum = 0.0f64;
        let mut y = area.loc.y;
        for (i, id) in self.windows[1..].iter().enumerate() {
            cum += if self.shares[i].is_finite() { self.shares[i] } else { 1.0 };
            let bottom = area.loc.y
                + ((area.size.h as f64) * (cum / total)).round() as i32;
            let bottom = bottom.clamp(y, area.loc.y + area.size.h);
            out.push((*id, Rectangle::new((stack_x, y).into(), (stack_w, (bottom - y).max(0)).into())));
            y = bottom;
        }
        out
    }
}

impl Layout for Master {
    fn name(&self) -> &'static str {
        "master"
    }
    fn contains(&self, id: WindowId) -> bool {
        self.windows.contains(&id)
    }
    fn windows(&self) -> Vec<WindowId> {
        self.windows.clone()
    }
    fn insert(
        &mut self,
        id: WindowId,
        _area: Rect,
        _near: Option<WindowId>,
        _cursor: Option<Point<f64, Logical>>,
    ) {
        if self.contains(id) {
            return;
        }
        if !self.windows.is_empty() {
            self.shares.push(1.0);
        }
        self.windows.push(id);
    }
    fn remove(&mut self, id: WindowId) -> bool {
        let Some(pos) = self.windows.iter().position(|w| *w == id) else {
            return false;
        };
        self.windows.remove(pos);
        if pos == 0 {
            // New master leaves the stack; its share goes with it.
            if !self.shares.is_empty() {
                self.shares.remove(0);
            }
        } else {
            self.shares.remove(pos - 1);
        }
        true
    }
    fn arrange(&self, area: Rect, gaps_in: i32) -> Vec<(WindowId, Rect)> {
        self.boxes(area)
            .into_iter()
            .map(|(id, r)| (id, inset_inner_edges(r, area, gaps_in)))
            .collect()
    }
    fn resize_edge(&mut self, id: WindowId, edge: Edge, delta: i32, area: Rect) -> bool {
        let Some(pos) = self.windows.iter().position(|w| *w == id) else {
            return false;
        };
        if self.windows.len() < 2 || area.size.w <= 0 {
            return false;
        }
        match (pos, edge) {
            (0, Edge::Right) => {
                self.mfact = (self.mfact + delta as f64 / area.size.w as f64)
                    .clamp(MIN_MFACT, MAX_MFACT);
                true
            }
            (_, Edge::Left) if pos > 0 => {
                self.mfact = (self.mfact + delta as f64 / area.size.w as f64)
                    .clamp(MIN_MFACT, MAX_MFACT);
                true
            }
            (_, Edge::Bottom) if pos > 0 && pos + 1 < self.windows.len() => {
                self.adjust_share(pos - 1, delta, area);
                true
            }
            (_, Edge::Top) if pos > 1 => {
                self.adjust_share(pos - 2, -delta, area);
                true
            }
            _ => false,
        }
    }
    fn can_resize_edge(&self, id: WindowId, edge: Edge) -> bool {
        let Some(pos) = self.windows.iter().position(|w| *w == id) else {
            return false;
        };
        if self.windows.len() < 2 {
            return false;
        }
        match (pos, edge) {
            (0, Edge::Right) => true,
            (_, Edge::Left) if pos > 0 => true,
            (_, Edge::Bottom) if pos > 0 && pos + 1 < self.windows.len() => true,
            (_, Edge::Top) if pos > 1 => true,
            _ => false,
        }
    }
    fn move_next_to(
        &mut self,
        id: WindowId,
        target: WindowId,
        _area: Rect,
        _cursor: Point<f64, Logical>,
    ) {
        if id == target || !self.contains(id) || !self.contains(target) {
            return;
        }
        // Capture BEFORE removal: dragging the master onto window #2 made
        // the target pos 0 after removal and reinserted the master as
        // master — a no-op drop.
        let target_was_master = self.windows.first() == Some(&target);
        self.remove(id);
        let pos = self.windows.iter().position(|w| *w == target).unwrap();
        if target_was_master && !self.windows.is_empty() {
            // Dropping on the master takes the master place.
            self.windows.insert(0, id);
            self.shares.insert(0, 1.0);
        } else {
            self.windows.insert(pos + 1, id);
            self.shares.insert(pos, 1.0);
        }
    }
    fn swap(&mut self, a: WindowId, b: WindowId) {
        let (Some(pa), Some(pb)) = (
            self.windows.iter().position(|w| *w == a),
            self.windows.iter().position(|w| *w == b),
        ) else {
            return;
        };
        self.windows.swap(pa, pb);
    }
}

impl Master {
    fn adjust_share(&mut self, idx: usize, delta: i32, area: Rect) {
        if idx + 1 >= self.shares.len() || area.size.h <= 0 {
            return;
        }
        // Preserve the pair sum: clamping b up without reducing a grew the
        // total every resize until shares hit inf/NaN and the layout broke
        // permanently (red-team fuzz, 1006 bounded grows).
        let total: f64 = self.shares.iter().sum();
        if !total.is_finite() || total <= 0.0 {
            self.shares.fill(1.0);
            return;
        }
        let pair = self.shares[idx] + self.shares[idx + 1];
        // Cap at half the pair: with >~21 stack windows MIN_SHARE*total
        // exceeds pair/2 and the clamp forced the neighbour negative.
        let min = (MIN_SHARE * total).min(pair / 2.0);
        let d = delta as f64 / area.size.h as f64 * total;
        let a = (self.shares[idx] + d).clamp(min, (pair - min).max(min));
        self.shares[idx] = a;
        self.shares[idx + 1] = pair - a;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn area() -> Rect {
        Rectangle::new((0, 0).into(), (1920, 1080).into())
    }
    fn layout(ids: &[WindowId]) -> Master {
        let mut m = Master::default();
        for id in ids {
            m.insert(*id, area(), None, None);
        }
        m
    }

    #[test]
    fn two_apps_exact_half_half() {
        let m = layout(&[1, 2]);
        let boxes = m.arrange(area(), 0);
        assert_eq!(boxes[0].1.size.w, 960);
        assert_eq!(boxes[1].1.size.w, 960);
        assert_eq!(boxes[1].1.loc.x, 960);
    }

    #[test]
    fn stack_splits_remaining_column() {
        let m = layout(&[1, 2, 3]);
        let boxes = m.arrange(area(), 0);
        assert_eq!(boxes[1].1.size.h, 540);
        assert_eq!(boxes[2].1.size.h, 540);
        assert_eq!(boxes[2].1.loc.y, 540);
    }

    #[test]
    fn gaps_inset_inner_edges_only() {
        let m = layout(&[1, 2]);
        let boxes = m.arrange(area(), 2);
        assert_eq!(boxes[0].1.loc.x, 0);
        assert_eq!(boxes[0].1.size.w, 958);
        assert_eq!(boxes[1].1.loc.x, 962);
    }

    #[test]
    fn remove_master_promotes_next() {
        let mut m = layout(&[1, 2, 3]);
        assert!(m.remove(1));
        let boxes = m.arrange(area(), 0);
        assert_eq!(boxes[0].0, 2);
        assert_eq!(boxes[0].1.size.w, 960);
        assert_eq!(boxes[1].1.size.h, 1080);
    }

    #[test]
    fn resize_master_edge_moves_mfact_clamped() {
        let mut m = layout(&[1, 2]);
        assert!(m.resize_edge(1, Edge::Right, 192, area()));
        assert_eq!(m.arrange(area(), 0)[0].1.size.w, 1152);
        assert!(m.resize_edge(1, Edge::Right, 100_000, area()));
        assert_eq!(m.arrange(area(), 0)[0].1.size.w, 1728);
        assert!(!m.resize_edge(1, Edge::Left, 10, area()));
        assert!(!m.resize_edge(2, Edge::Right, 10, area()));
    }

    #[test]
    fn resize_stack_share() {
        let mut m = layout(&[1, 2, 3]);
        assert!(m.resize_edge(2, Edge::Bottom, 108, area()));
        let boxes = m.arrange(area(), 0);
        assert_eq!(boxes[1].1.size.h, 648);
        assert_eq!(boxes[2].1.size.h, 432);
    }

    #[test]
    fn swap_with_master_promotes() {
        let mut m = layout(&[1, 2, 3]);
        m.swap(1, 3);
        assert_eq!(m.windows(), vec![3, 2, 1]);
    }

    #[test]
    fn repeated_bounded_grow_never_breaks_shares() {
        let mut m = layout(&[1, 2, 3]);
        for _ in 0..5000 {
            m.resize_edge(2, Edge::Bottom, 1080, area());
        }
        for _ in 0..5000 {
            m.resize_edge(2, Edge::Bottom, -1080, area());
        }
        let boxes = m.arrange(area(), 0);
        assert!(boxes.iter().all(|(_, r)| r.loc.y >= 0 && r.loc.y + r.size.h <= 1080));
        assert_eq!(boxes[1].1.size.h + boxes[2].1.size.h, 1080);
    }

    #[test]
    fn many_windows_stay_inside_area() {
        let ids: Vec<WindowId> = (1..=301).collect();
        let m = layout(&ids);
        for (_, r) in m.arrange(area(), 0) {
            assert!(r.loc.y >= 0 && r.loc.y + r.size.h <= 1080, "{r:?}");
        }
    }

    #[test]
    fn move_master_onto_second_window_demotes_it() {
        let mut m = layout(&[1, 2, 3]);
        m.move_next_to(1, 2, area(), (0.0, 0.0).into());
        assert_eq!(m.windows(), vec![2, 1, 3]);
        // Dropping a stack window on the master still takes master place.
        m.move_next_to(3, 2, area(), (0.0, 0.0).into());
        assert_eq!(m.windows(), vec![3, 2, 1]);
    }

    #[test]
    fn resize_share_with_many_stack_windows_stays_nonnegative() {
        let ids: Vec<WindowId> = (1..=40).collect();
        let mut m = layout(&ids);
        for _ in 0..100 {
            m.resize_edge(2, Edge::Bottom, 1080, area());
            m.resize_edge(2, Edge::Bottom, -1080, area());
        }
        assert!(m.shares.iter().all(|s| s.is_finite() && *s >= 0.0));
        for (_, r) in m.arrange(area(), 0) {
            assert!(r.loc.y >= 0 && r.loc.y + r.size.h <= 1080, "{r:?}");
        }
    }

    #[test]
    fn single_window_full_area_and_no_resize() {
        let mut m = layout(&[7]);
        assert_eq!(m.arrange(area(), 0)[0].1, area());
        assert!(!m.resize_edge(7, Edge::Right, 10, area()));
        assert!(!m.can_resize_edge(7, Edge::Right));
    }
}
