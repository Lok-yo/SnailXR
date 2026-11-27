//! Panel-space geometry: pixels, origin top-left, y down.

/// A point in panel pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

/// An axis-aligned rectangle in panel pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Rect {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
}

impl Rect {
    pub const fn new(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { x, y, w, h }
    }

    pub fn right(self) -> f32 {
        self.x + self.w
    }

    pub fn bottom(self) -> f32 {
        self.y + self.h
    }

    pub fn center(self) -> Point {
        Point::new(self.x + self.w * 0.5, self.y + self.h * 0.5)
    }

    /// Half-open containment: left/top edges inside, right/bottom outside.
    pub fn contains(self, point: Point) -> bool {
        point.x >= self.x && point.y >= self.y && point.x < self.right() && point.y < self.bottom()
    }

    pub fn is_empty(self) -> bool {
        !(self.w > 0.0
            && self.h > 0.0
            && self.x.is_finite()
            && self.y.is_finite()
            && self.w.is_finite()
            && self.h.is_finite())
    }

    /// Shrinks every side by `amount` (never below zero size).
    pub fn inset(self, amount: f32) -> Self {
        self.inset_xy(amount, amount)
    }

    pub fn inset_xy(self, dx: f32, dy: f32) -> Self {
        Self::new(
            self.x + dx,
            self.y + dy,
            (self.w - 2.0 * dx).max(0.0),
            (self.h - 2.0 * dy).max(0.0),
        )
    }

    pub fn intersect(self, other: Self) -> Self {
        if self.is_empty() || other.is_empty() {
            return Self::default();
        }
        let x = self.x.max(other.x);
        let y = self.y.max(other.y);
        let right = self.right().min(other.right());
        let bottom = self.bottom().min(other.bottom());
        Self::new(x, y, (right - x).max(0.0), (bottom - y).max(0.0))
    }

    /// Smallest rectangle holding both; an empty one does not count.
    pub fn union(self, other: Self) -> Self {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return self;
        }
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Self::new(
            x,
            y,
            self.right().max(other.right()) - x,
            self.bottom().max(other.bottom()) - y,
        )
    }

    pub fn translate(self, dx: f32, dy: f32) -> Self {
        Self::new(self.x + dx, self.y + dy, self.w, self.h)
    }

    /// Removes a strip of height `h` from the top and returns it.
    pub fn take_top(&mut self, h: f32) -> Self {
        let h = h.clamp(0.0, self.h);
        let strip = Self::new(self.x, self.y, self.w, h);
        self.y += h;
        self.h -= h;
        strip
    }

    /// Removes a strip of height `h` from the bottom and returns it.
    pub fn take_bottom(&mut self, h: f32) -> Self {
        let h = h.clamp(0.0, self.h);
        self.h -= h;
        Self::new(self.x, self.y + self.h, self.w, h)
    }

    /// Removes a strip of width `w` from the left and returns it.
    pub fn take_left(&mut self, w: f32) -> Self {
        let w = w.clamp(0.0, self.w);
        let strip = Self::new(self.x, self.y, w, self.h);
        self.x += w;
        self.w -= w;
        strip
    }

    /// Removes a strip of width `w` from the right and returns it.
    pub fn take_right(&mut self, w: f32) -> Self {
        let w = w.clamp(0.0, self.w);
        self.w -= w;
        Self::new(self.x + self.w, self.y, w, self.h)
    }

    /// `n` equal columns separated by `gap`.
    pub fn columns<const N: usize>(self, gap: f32) -> [Self; N] {
        let n = N as f32;
        let w = ((self.w - gap * (n - 1.0)) / n).max(0.0);
        core::array::from_fn(|i| Self::new(self.x + (w + gap) * i as f32, self.y, w, self.h))
    }

    /// `n` equal rows separated by `gap`.
    pub fn rows<const N: usize>(self, gap: f32) -> [Self; N] {
        let n = N as f32;
        let h = ((self.h - gap * (n - 1.0)) / n).max(0.0);
        core::array::from_fn(|i| Self::new(self.x, self.y + (h + gap) * i as f32, self.w, h))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn take_and_split_partition_the_rect() {
        let mut area = Rect::new(0.0, 0.0, 100.0, 50.0);
        let top = area.take_top(10.0);
        let left = area.take_left(30.0);
        assert_eq!(top, Rect::new(0.0, 0.0, 100.0, 10.0));
        assert_eq!(left, Rect::new(0.0, 10.0, 30.0, 40.0));
        assert_eq!(area, Rect::new(30.0, 10.0, 70.0, 40.0));
        let [a, b] = area.columns::<2>(10.0);
        assert_eq!(a, Rect::new(30.0, 10.0, 30.0, 40.0));
        assert_eq!(b, Rect::new(70.0, 10.0, 30.0, 40.0));
        let mut overflow = Rect::new(0.0, 0.0, 10.0, 10.0);
        assert_eq!(overflow.take_bottom(20.0).h, 10.0);
        assert!(overflow.is_empty());
    }

    #[test]
    fn containment_is_half_open() {
        let rect = Rect::new(10.0, 10.0, 10.0, 10.0);
        assert!(rect.contains(Point::new(10.0, 10.0)));
        assert!(!rect.contains(Point::new(20.0, 15.0)));
        assert_eq!(
            rect.intersect(Rect::new(15.0, 0.0, 100.0, 12.0)),
            Rect::new(15.0, 10.0, 5.0, 2.0)
        );
    }
}
