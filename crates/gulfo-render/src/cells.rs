//! Irregular grids: cells' polygons in an image's CRS, and the cell each pixel shows.
//!
//! A pixel shows the cell its centre is in. Edges are crossed the same way whichever cell
//! they're drawn for, so cells that share an edge leave no gap and don't overlap along it,
//! at any scale, and polygons need no simplifying for small scales: edges that pass between
//! pixel centres cost next to nothing.

use gulfo::Result;
use gulfo::grid::IrregularGrid;
use gulfo::topology::{MultiPolygon, from_wkb};

use crate::crs::Transform;
use crate::frame::Frame;
use crate::{NONE, clip};

/// Cells whose boxes are kept together, to skip them at once: grids store neighbouring
/// cells near each other.
const BLOCK: usize = 64;

/// The polygons of one level of a grid, in some CRS.
pub struct Cells {
    points: Vec<[f64; 2]>,
    /// Where each ring's points start, with the end of the last.
    rings: Vec<u32>,
    /// Whether each ring is the outside of a polygon; the holes in it follow.
    outer: Vec<bool>,
    /// Where each cell's rings start, with the end of the last.
    cells: Vec<u32>,
    /// Bounding boxes of the cells, and of each `BLOCK` of them; empty ones are inverted.
    boxes: Vec<[f64; 4]>,
    blocks: Vec<[f64; 4]>,
}

const EMPTY: [f64; 4] = [f64::INFINITY, f64::INFINITY, f64::NEG_INFINITY, f64::NEG_INFINITY];

fn join(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    [a[0].min(b[0]), a[1].min(b[1]), a[2].max(b[2]), a[3].max(b[3])]
}

fn meet(a: &[f64; 4], b: &[f64; 4]) -> bool {
    a[0] <= b[2] && a[2] >= b[0] && a[1] <= b[3] && a[3] >= b[1]
}

impl Cells {
    /// The cells of `grid` at `level`, taken to the image's CRS by `t`.
    pub fn build(grid: &IrregularGrid, level: usize, t: &Transform) -> Result<Cells> {
        if grid.geometry_encoding == "topology" {
            return Ok(Cells::new(grid.topology_geometries(level)?.into_iter(), t));
        }
        let g = grid.geometries_wkb(level)?.into_iter().map(|b| b.map(|b| from_wkb(&b)).transpose()).collect::<Result<Vec<_>>>()?;
        Ok(Cells::new(g.into_iter(), t))
    }

    /// Cells from their geometries. One that isn't wholly defined in the target CRS, or that
    /// it splits (across the antimeridian), is left out.
    pub fn new(geometries: impl Iterator<Item = Option<MultiPolygon>>, t: &Transform) -> Cells {
        let mut c = Cells { points: vec![], rings: vec![0], outer: vec![], cells: vec![0], boxes: vec![], blocks: vec![] };
        // edges are straight in the grid's CRS: long ones need points between to stay so
        let long = if t.is_identity() {
            f64::INFINITY
        } else if t.degrees().0 {
            0.01
        } else {
            1000.0
        };
        let tolerance = if t.degrees().1 { 2e-6 } else { 0.25 };
        for g in geometries {
            let (np, nr) = (c.points.len(), c.rings.len());
            let mut b = EMPTY;
            let mut whole = true;
            let rings = g.iter().flatten().flat_map(|polygon| polygon.iter().enumerate());
            'cell: for (k, ring) in rings {
                let mut prev: Option<([f64; 2], [f64; 2])> = None;
                for &p in ring {
                    let Some(q) = t.point(p[0], p[1]) else {
                        whole = false;
                        break 'cell;
                    };
                    if let Some((p0, q0)) = prev
                        && (p[0] - p0[0]).abs().max((p[1] - p0[1]).abs()) > long
                    {
                        bend(t, (p0, q0), (p, q), tolerance, 12, &mut c.points);
                    }
                    c.points.push(q);
                    prev = Some((p, q));
                }
                c.rings.push(c.points.len() as u32);
                c.outer.push(k == 0);
            }
            for p in &c.points[np..] {
                b = join(b, [p[0], p[1], p[0], p[1]]);
            }
            if !whole || (t.degrees().1 && !t.degrees().0 && b[2] - b[0] > 180.0) {
                c.points.truncate(np);
                c.rings.truncate(nr);
                c.outer.truncate(nr - 1);
                b = EMPTY;
            }
            c.cells.push(c.rings.len() as u32 - 1);
            c.boxes.push(b);
        }
        c.points.shrink_to_fit();
        c.blocks = c.boxes.chunks(BLOCK).map(|b| b.iter().copied().fold(EMPTY, join)).collect();
        c
    }

    pub fn len(&self) -> usize {
        self.boxes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.boxes.is_empty()
    }

    /// Bytes of memory it takes.
    pub fn bytes(&self) -> usize {
        self.points.len() * 16 + self.outer.len() + (self.rings.len() + self.cells.len()) * 4 + (self.boxes.len() + self.blocks.len()) * 32
    }

    /// The bounding box of some cells (all of them without `only`); None when none has
    /// geometry.
    pub fn bounds(&self, only: Option<&[usize]>) -> Option<[f64; 4]> {
        let b = match only {
            Some(c) => c.iter().map(|&i| self.boxes[i]).fold(EMPTY, join),
            None => self.blocks.iter().copied().fold(EMPTY, join),
        };
        (b[0] <= b[2]).then_some(b)
    }

    /// The cell under each pixel's centre, row-major, or `NONE`. Where cells overlap, the
    /// last one shows.
    pub fn rasterize(&self, f: &Frame) -> Vec<u32> {
        let mut out = vec![NONE; f.width * f.height];
        self.spans(f, |cell, pixels| out[pixels].fill(cell));
        out
    }

    /// The cells whose bounding boxes meet `bbox`, in order.
    pub fn meeting<'a>(&'a self, bbox: &'a [f64; 4]) -> impl Iterator<Item = usize> + 'a {
        self.blocks.iter().enumerate().filter(|(_, b)| meet(b, bbox)).flat_map(|(k, _)| {
            let lo = k * BLOCK;
            (lo..(lo + BLOCK).min(self.boxes.len())).filter(|&i| meet(&self.boxes[i], bbox))
        })
    }

    /// The bounding box of a cell; None without geometry.
    pub fn bbox(&self, cell: usize) -> Option<[f64; 4]> {
        Some(self.boxes[cell]).filter(|b| b[0] <= b[2])
    }

    /// A cell's rings, each with whether it's the outside of a polygon, whose holes follow.
    pub fn rings(&self, cell: usize) -> impl Iterator<Item = (bool, &[[f64; 2]])> {
        let rings = self.cells[cell] as usize..self.cells[cell + 1] as usize;
        rings.map(|r| (self.outer[r], &self.points[self.rings[r] as usize..self.rings[r + 1] as usize]))
    }

    /// Whether a cell's area meets that of `bbox`.
    pub fn touches(&self, cell: usize, bbox: &[f64; 4]) -> bool {
        let area = |(outer, ring): (bool, &[[f64; 2]])| {
            let a = clip::area(&clip::clip(ring.to_vec(), *bbox)).abs();
            if outer { a } else { -a }
        };
        self.rings(cell).map(area).sum::<f64>() > 0.0
    }

    /// Call `fill` with each cell and the runs of pixels (of the row-major image) in it.
    fn spans(&self, f: &Frame, mut fill: impl FnMut(u32, std::ops::Range<usize>)) {
        let [px, py] = f.pixel();
        let mut crossings: Vec<(u32, f64)> = Vec::new();
        let place = |p: [f64; 2]| [(p[0] - f.bbox[0]) / px, (f.bbox[3] - p[1]) / py];
        for i in self.meeting(&f.bbox) {
            crossings.clear();
            for (_, ring) in self.rings(i) {
                let Some(&last) = ring.last() else { continue };
                let mut a = place(last);
                for &p in ring {
                    let b = place(p);
                    cross(a, b, f.height, &mut crossings);
                    a = b;
                }
            }
            crossings.sort_unstable_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
            for pair in crossings.as_chunks::<2>().0 {
                let row = pair[0].0 as usize * f.width;
                let (lo, hi) = (first_centre(pair[0].1, f.width), first_centre(pair[1].1, f.width));
                fill(i as u32, row + lo..row + hi.max(lo));
            }
        }
    }
}

/// The first pixel whose centre is at or right of `x`, within `0..=width`.
fn first_centre(x: f64, width: usize) -> usize {
    (x - 0.5).ceil().clamp(0.0, width as f64) as usize
}

/// Add where the edge `a`-`b` crosses the centre line of each pixel row. An edge holds its
/// upper end but not its lower, and is computed from the same end in both directions.
fn cross(a: [f64; 2], b: [f64; 2], height: usize, out: &mut Vec<(u32, f64)>) {
    let (a, b) = if (a[1], a[0]) <= (b[1], b[0]) { (a, b) } else { (b, a) };
    let lo = first_centre(a[1], height);
    let hi = first_centre(b[1], height);
    if lo >= hi {
        return;
    }
    let slope = (b[0] - a[0]) / (b[1] - a[1]);
    out.extend((lo..hi).map(|r| (r as u32, a[0] + (r as f64 + 0.5 - a[1]) * slope)));
}

/// Add the points between two ends of an edge (each in both CRSs) that keep it within
/// `tolerance` of straight in the grid's CRS. The points are the same in both directions.
fn bend(t: &Transform, a: ([f64; 2], [f64; 2]), b: ([f64; 2], [f64; 2]), tolerance: f64, depth: usize, out: &mut Vec<[f64; 2]>) {
    let mid = [(a.0[0] + b.0[0]) / 2.0, (a.0[1] + b.0[1]) / 2.0];
    let Some(m) = t.point(mid[0], mid[1]) else { return };
    let off = (m[0] - (a.1[0] + b.1[0]) / 2.0).hypot(m[1] - (a.1[1] + b.1[1]) / 2.0);
    if off <= tolerance || depth == 0 {
        return;
    }
    bend(t, a, (mid, m), tolerance, depth - 1, out);
    out.push(m);
    bend(t, (mid, m), b, tolerance, depth - 1, out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crs::Crs;

    fn identity() -> Transform {
        Transform::new(&Crs::lon_lat(), &Crs::lon_lat()).unwrap()
    }

    /// Wobbly quads that share every corner, `n` × `n` over the unit square times 1000 at
    /// UTM-like coordinates; the outer corners stay on the square.
    fn mesh(n: usize) -> Vec<Option<MultiPolygon>> {
        let at = |i: usize, j: usize| {
            let edge = |k: usize| k == 0 || k == n;
            let s = 1000.0 / n as f64;
            let w = |k: usize| (((i * 7919 + j * 104_729 + k * 31) % 997) as f64 / 997.0 - 0.5) * 0.8;
            let x = i as f64 + if edge(i) { 0.0 } else { w(1) };
            let y = j as f64 + if edge(j) { 0.0 } else { w(2) };
            [700_000.0 + x * s, 3_300_000.0 + y * s]
        };
        let mut out = Vec::new();
        for j in 0..n {
            for i in 0..n {
                let mut r = vec![at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1), at(i, j)];
                if (i + j) % 2 == 1 {
                    r.reverse(); // neighbours run along the shared edge in either direction
                }
                out.push(Some(vec![vec![r]]));
            }
        }
        out
    }

    #[test]
    fn shared_edges_have_no_gaps_or_overlaps() {
        let g = mesh(30);
        for (t, name) in [
            (identity(), "native"),
            (Transform::new(&Crs::parse("EPSG:32615"), &Crs::web_mercator()).unwrap(), "mercator"),
            (Transform::new(&Crs::parse("EPSG:32615"), &Crs::lon_lat()).unwrap(), "lon/lat"),
        ] {
            let all = Cells::new(g.iter().cloned(), &t);
            let b = all.bounds(None).unwrap();
            let (cx, cy) = ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0);
            let (rx, ry) = ((b[2] - b[0]) * 0.45, (b[3] - b[1]) * 0.45);
            // inside the mesh, from well below a cell to several per pixel
            for (zoom, size) in [(1.0, 7usize), (1.0, 64), (1.0, 400), (0.1, 256), (0.003, 256)] {
                let f = Frame { bbox: [cx - rx * zoom, cy - ry * zoom, cx + rx * zoom, cy + ry * zoom], width: size, height: size };
                let mut times = vec![0u8; size * size];
                all.spans(&f, |_, px| times[px].iter_mut().for_each(|n| *n += 1));
                assert!(times.iter().all(|&n| n == 1), "{name} zoom {zoom} size {size}: a gap or an overlap");
            }
        }
    }

    #[test]
    fn holes_and_parts() {
        let sq = |x: f64, y: f64, s: f64| vec![[x, y], [x + s, y], [x + s, y + s], [x, y + s], [x, y]];
        let ring = vec![vec![sq(0.0, 0.0, 6.0), sq(2.0, 2.0, 2.0)], vec![sq(8.0, 8.0, 2.0)]];
        let c = Cells::new([None, Some(ring), Some(vec![vec![sq(2.0, 2.0, 2.0)]])].into_iter(), &identity());
        let f = Frame { bbox: [0.0, 0.0, 10.0, 10.0], width: 10, height: 10 };
        let img = c.rasterize(&f);
        let at = |x: usize, y: usize| img[(9 - y) * 10 + x];
        assert_eq!((at(0, 0), at(2, 2), at(3, 3), at(8, 8), at(7, 7)), (1, 2, 2, 1, NONE));
        assert_eq!(img.iter().filter(|&&i| i == 1).count(), 36 - 4 + 4);
        assert_eq!(c.bounds(None), Some([0.0, 0.0, 10.0, 10.0]));
        assert_eq!(c.bounds(Some(&[2])), Some([2.0, 2.0, 4.0, 4.0]));
        assert_eq!(c.bounds(Some(&[0])), None);
        let touches = |i: usize, b: [f64; 4]| c.touches(i, &b);
        assert!(touches(1, [5.0, 5.0, 9.0, 9.0]) && touches(1, [-1.0, -1.0, 20.0, 20.0]) && touches(1, [1.0, 1.0, 3.0, 3.0]));
        assert!(!touches(1, [2.5, 2.5, 3.5, 3.5]) && !touches(1, [6.5, 1.0, 7.0, 9.0]) && !touches(0, [0.0, 0.0, 9.0, 9.0]));
    }

    #[test]
    fn long_edges_follow_the_grid() {
        // 200 km along a parallel of UTM bulges in Web Mercator
        let t = Transform::new(&Crs::parse("EPSG:32615"), &Crs::web_mercator()).unwrap();
        let (y, y2) = (4_000_000.0, 4_010_000.0);
        let r = vec![[600_000.0, y], [800_000.0, y], [800_000.0, y2], [600_000.0, y2], [600_000.0, y]];
        let c = Cells::new([Some(vec![vec![r]])].into_iter(), &t);
        let inside = |x: f64, y: f64| {
            let p = t.point(x, y).unwrap();
            c.rasterize(&Frame { bbox: [p[0] - 0.5, p[1] - 0.5, p[0] + 0.5, p[1] + 0.5], width: 1, height: 1 })[0] == 0
        };
        assert!(inside(700_000.0, y + 2.0) && !inside(700_000.0, y - 2.0));
        assert!(inside(700_000.0, y2 - 2.0) && !inside(700_000.0, y2 + 2.0));
    }
}
