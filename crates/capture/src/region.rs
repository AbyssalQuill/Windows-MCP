//! Tiny rectangle-list region (disjoint rects), enough for window stacks.

use wm_core::Rect;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Region {
    pub rects: Vec<Rect>,
}

/// Push the parts of `r` outside `cut` (at most 4 rects).
fn split(r: Rect, cut: &Rect, out: &mut Vec<Rect>) {
    let i = r.intersect(cut);
    if i.is_empty() {
        out.push(r);
        return;
    }
    if i.top > r.top {
        out.push(Rect::new(r.left, r.top, r.right, i.top));
    }
    if i.bottom < r.bottom {
        out.push(Rect::new(r.left, i.bottom, r.right, r.bottom));
    }
    if i.left > r.left {
        out.push(Rect::new(r.left, i.top, i.left, i.bottom));
    }
    if i.right < r.right {
        out.push(Rect::new(i.right, i.top, r.right, i.bottom));
    }
}

impl Region {
    pub fn from_rect(r: Rect) -> Self {
        Region { rects: if r.is_empty() { vec![] } else { vec![r] } }
    }
    pub fn is_empty(&self) -> bool {
        self.rects.is_empty()
    }
    #[allow(dead_code)]
    pub fn area(&self) -> i64 {
        self.rects.iter().map(|r| r.area()).sum()
    }
    pub fn bbox(&self) -> Rect {
        self.rects.iter().fold(Rect::default(), |a, r| a.union(r))
    }
    pub fn subtract(&mut self, cut: &Rect) {
        if cut.is_empty() || !self.rects.iter().any(|r| r.intersects(cut)) {
            return;
        }
        let mut out = Vec::with_capacity(self.rects.len() + 4);
        for r in self.rects.drain(..) {
            split(r, cut, &mut out);
        }
        self.rects = out;
    }
    /// Union with `r` (keeps rects disjoint).
    pub fn add(&mut self, r: Rect) {
        let mut part = Region::from_rect(r);
        for e in &self.rects {
            part.subtract(e);
        }
        self.rects.extend(part.rects);
    }
    pub fn add_region(&mut self, o: &Region) {
        for r in &o.rects {
            self.add(*r);
        }
    }
    pub fn intersect(&self, r: &Rect) -> Region {
        Region { rects: self.rects.iter().map(|x| x.intersect(r)).filter(|x| !x.is_empty()).collect() }
    }
    /// Merge vertically/horizontally adjacent rects with identical spans
    /// (cosmetic: fewer rects in CaptureInfo.hidden).
    pub fn coalesce(&mut self) {
        let mut changed = true;
        while changed {
            changed = false;
            'outer: for i in 0..self.rects.len() {
                for j in 0..self.rects.len() {
                    if i == j {
                        continue;
                    }
                    let (a, b) = (self.rects[i], self.rects[j]);
                    let merged = if a.left == b.left && a.right == b.right && a.bottom == b.top {
                        Some(Rect::new(a.left, a.top, a.right, b.bottom))
                    } else if a.top == b.top && a.bottom == b.bottom && a.right == b.left {
                        Some(Rect::new(a.left, a.top, b.right, a.bottom))
                    } else {
                        None
                    };
                    if let Some(m) = merged {
                        self.rects[i] = m;
                        self.rects.swap_remove(j);
                        changed = true;
                        break 'outer;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn subtract_and_add() {
        let mut r = Region::from_rect(Rect::new(0, 0, 100, 100));
        r.subtract(&Rect::new(25, 25, 75, 75));
        assert_eq!(r.area(), 10000 - 2500);
        assert!(r.rects.iter().all(|x| !x.intersects(&Rect::new(25, 25, 75, 75))));
        r.add(Rect::new(50, 50, 150, 150));
        // overlap of the new square with the holed region: 50x50 minus the 25x25 hole part
        assert_eq!(r.area(), 7500 + 10000 - (2500 - 625));
        // disjointness
        for (i, a) in r.rects.iter().enumerate() {
            for b in &r.rects[i + 1..] {
                assert!(!a.intersects(b));
            }
        }
        let i = r.intersect(&Rect::new(0, 0, 10, 10));
        assert_eq!(i.area(), 100);
        let mut c = Region { rects: vec![Rect::new(0, 0, 10, 5), Rect::new(0, 5, 10, 10)] };
        c.coalesce();
        assert_eq!(c.rects, vec![Rect::new(0, 0, 10, 10)]);
    }
}
