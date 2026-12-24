//! An image's place on the map.

use crate::crs::Transform;

/// A north-up image of `width` × `height` pixels over `bbox` (`[xmin, ymin, xmax, ymax]`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Frame {
    pub bbox: [f64; 4],
    pub width: usize,
    pub height: usize,
}

/// Blocks of pixels start this wide, and are halved until interpolating is close enough.
const BLOCK: usize = 64;
/// How far, in pixels, an interpolated position may be from the exact one.
const TOLERANCE: f64 = 0.125;

impl Frame {
    /// Map units per pixel, across and down.
    pub fn pixel(&self) -> [f64; 2] {
        let b = self.bbox;
        [(b[2] - b[0]) / self.width as f64, (b[3] - b[1]) / self.height as f64]
    }

    /// The centre of a pixel.
    pub fn centre(&self, col: usize, row: usize) -> [f64; 2] {
        let [px, py] = self.pixel();
        [self.bbox[0] + (col as f64 + 0.5) * px, self.bbox[3] - (row as f64 + 0.5) * py]
    }

    /// Call `f(pixel, x, y)` with the position of each pixel's centre (pixels in row-major
    /// order of blocks) in the target of `t`, leaving out those it isn't defined for.
    ///
    /// Positions between exactly transformed points are interpolated, within an eighth of a
    /// pixel, as transforming each would dominate the drawing time.
    pub fn positions(&self, t: &Transform, f: &mut impl FnMut(usize, f64, f64)) {
        if t.is_identity() {
            for r in 0..self.height {
                for c in 0..self.width {
                    let [x, y] = self.centre(c, r);
                    f(r * self.width + c, x, y);
                }
            }
            return;
        }
        for r in (0..self.height).step_by(BLOCK) {
            for c in (0..self.width).step_by(BLOCK) {
                self.block(t, [c, r, (c + BLOCK).min(self.width) - 1, (r + BLOCK).min(self.height) - 1], f);
            }
        }
    }

    /// The pixels `[col0, row0, col1, row1]`, inclusive.
    fn block(&self, t: &Transform, b: [usize; 4], f: &mut impl FnMut(usize, f64, f64)) {
        let exact = |c: usize, r: usize| {
            let [x, y] = self.centre(c, r);
            t.point(x, y)
        };
        let [c0, r0, c1, r1] = b;
        let (w, h) = (c1 - c0, r1 - r0);
        if w.max(h) >= 4
            && let (Some(tl), Some(tr), Some(bl), Some(br)) = (exact(c0, r0), exact(c1, r0), exact(c0, r1), exact(c1, r1))
        {
            let lerp = |c: usize, r: usize| -> [f64; 2] {
                let u = if w == 0 { 0.0 } else { (c - c0) as f64 / w as f64 };
                let v = if h == 0 { 0.0 } else { (r - r0) as f64 / h as f64 };
                std::array::from_fn(|k| (tl[k] * (1.0 - u) + tr[k] * u) * (1.0 - v) + (bl[k] * (1.0 - u) + br[k] * u) * v)
            };
            let dist = |a: [f64; 2], b: [f64; 2]| (a[0] - b[0]).hypot(a[1] - b[1]);
            // the size of a pixel here, in target units
            let px = (dist(tl, br) / (w as f64).hypot(h as f64)).min(dist(tr, bl) / (w as f64).hypot(h as f64));
            let (cm, rm) = (c0 + w / 2, r0 + h / 2);
            let close = [(cm, rm), (cm, r0), (cm, r1), (c0, rm), (c1, rm)]
                .iter()
                .all(|&(c, r)| exact(c, r).is_some_and(|p| dist(p, lerp(c, r)) <= TOLERANCE * px));
            if close {
                for r in r0..=r1 {
                    for c in c0..=c1 {
                        let [x, y] = lerp(c, r);
                        f(r * self.width + c, x, y);
                    }
                }
                return;
            }
        } else if w.max(h) < 4 {
            for r in r0..=r1 {
                for c in c0..=c1 {
                    if let Some([x, y]) = exact(c, r) {
                        f(r * self.width + c, x, y);
                    }
                }
            }
            return;
        }
        let (cm, rm) = (c0 + w / 2, r0 + h / 2);
        let cols = if w > 0 { vec![(c0, cm), (cm + 1, c1)] } else { vec![(c0, c1)] };
        let rows = if h > 0 { vec![(r0, rm), (rm + 1, r1)] } else { vec![(r0, r1)] };
        for &(ra, rb) in &rows {
            for &(ca, cb) in &cols {
                self.block(t, [ca, ra, cb, rb], f);
            }
        }
    }

    /// The width of a pixel at the image's middle in the units of the target of `t`, or None
    /// where the transform isn't defined.
    pub fn pixel_in(&self, t: &Transform) -> Option<f64> {
        self.pixel_at(t, [(self.bbox[0] + self.bbox[2]) / 2.0, (self.bbox[1] + self.bbox[3]) / 2.0])
    }

    /// The same at the point `[x, y]` of the image's CRS: transforms distort much away from
    /// where they're meant for.
    pub fn pixel_at(&self, t: &Transform, [x, y]: [f64; 2]) -> Option<f64> {
        let [px, py] = self.pixel();
        let (a, b, c) = (t.point(x, y)?, t.point(x + px, y)?, t.point(x, y + py)?);
        Some((a[0] - b[0]).hypot(a[1] - b[1]).min((a[0] - c[0]).hypot(a[1] - c[1])))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crs::Crs;

    #[test]
    fn positions_are_close_and_complete() {
        let (utm, merc) = (Crs::parse("EPSG:32615"), Crs::web_mercator());
        let t = Transform::new(&merc, &utm).unwrap();
        // from a street to a continent
        for size in [500.0, 50_000.0, 5_000_000.0] {
            let f = Frame { bbox: [-10_100_000.0, 3_400_000.0, -10_100_000.0 + size, 3_400_000.0 + size], width: 200, height: 131 };
            let mut seen = vec![0u8; f.width * f.height];
            f.positions(&t, &mut |i, x, y| {
                seen[i] += 1;
                let [cx, cy] = f.centre(i % f.width, i / f.width);
                let e = t.point(cx, cy).unwrap();
                let px = f.pixel_in(&t).unwrap();
                assert!((x - e[0]).hypot(y - e[1]) < 0.3 * px, "size {size} pixel {i}");
            });
            assert!(seen.iter().all(|&n| n == 1), "every pixel once");
        }
    }
}
