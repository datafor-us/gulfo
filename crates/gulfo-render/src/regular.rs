//! Regular grids: which cells an image's pixels show.

use gulfo::RegularGrid;

use crate::NONE;
use crate::crs::Transform;
use crate::frame::Frame;

/// The cells to read for an image, and where each pixel finds its value among them.
#[derive(Debug, Default)]
pub struct Samples {
    /// Rows and columns to read at the level sampled, increasing.
    pub rows: Vec<usize>,
    pub cols: Vec<usize>,
    /// Per pixel, the element of the `rows` × `cols` read it shows, or `NONE`.
    pub index: Vec<u32>,
}

impl Samples {
    /// Whether no pixel shows a cell.
    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }
}

/// The cells of `grid` at `level` under the pixels of `frame`; `t` takes the image's CRS to
/// the grid's.
///
/// Zoomed out beyond the coarsest level, cells are skipped so that no more than about two
/// are read per pixel in each direction.
pub fn sample(grid: &RegularGrid, level: usize, frame: &Frame, t: &Transform) -> Samples {
    let [a, b, c, d, e, f] = grid.transform;
    let det = a * e - b * d;
    if det == 0.0 {
        return Samples::default();
    }
    let (h, w) = (grid.shape.0 as f64, grid.shape.1 as f64);
    // a longitude outside the grid may be inside it a turn away, as on grids from 0° to 360°
    let wrap = grid_is_degrees(grid);
    let mut at = vec![[NONE; 2]; frame.width * frame.height];
    let (mut lo, mut hi) = ([u32::MAX; 2], [0u32; 2]);
    frame.positions(t, &mut |i, x, y| {
        let cell = |x: f64| {
            let (dx, dy) = (x - c, y - f);
            let (col, row) = ((e * dx - b * dy) / det, (a * dy - d * dx) / det);
            (col >= 0.0 && col < w && row >= 0.0 && row < h).then_some((row, col))
        };
        let hit = cell(x).or_else(|| if wrap { cell(x + 360.0).or_else(|| cell(x - 360.0)) } else { None });
        if let Some((row, col)) = hit {
            // coarser cells start at the grid's corner, and the last may reach past its edge
            let p = [(row as usize >> level) as u32, (col as usize >> level) as u32];
            at[i] = p;
            for k in 0..2 {
                lo[k] = lo[k].min(p[k]);
                hi[k] = hi[k].max(p[k]);
            }
        }
    });
    if lo[0] == u32::MAX {
        return Samples::default();
    }
    let most = 2 * frame.width.max(frame.height);
    let mut place: [Vec<u32>; 2] = Default::default();
    let mut used: [Vec<usize>; 2] = Default::default();
    let mut step = [1usize; 2];
    for k in 0..2 {
        let mut hit = vec![false; (hi[k] - lo[k]) as usize + 1];
        for p in at.iter().filter(|p| p[0] != NONE) {
            hit[(p[k] - lo[k]) as usize] = true;
        }
        step[k] = hit.iter().filter(|h| **h).count().div_ceil(most).max(1);
        for (j, run) in hit.chunks(step[k]).enumerate() {
            place[k].push(used[k].len() as u32);
            if run.contains(&true) {
                used[k].push(lo[k] as usize + j * step[k]);
            }
        }
    }
    let nc = used[1].len() as u32;
    let index = at
        .iter()
        .map(|p| {
            if p[0] == NONE {
                return NONE;
            }
            let [row, col] = std::array::from_fn(|k| place[k][(p[k] - lo[k]) as usize / step[k]]);
            row * nc + col
        })
        .collect();
    let [rows, cols] = used;
    Samples { rows, cols, index }
}

fn grid_is_degrees(g: &RegularGrid) -> bool {
    gulfo::grid::is_geographic_crs(&g.crs) || crate::Crs::parse(&g.crs).is_geographic()
}

/// The bounding box of a grid, in its CRS.
pub fn bounds(g: &RegularGrid) -> [f64; 4] {
    let [a, b, c, d, e, f] = g.transform;
    let (h, w) = (g.shape.0 as f64, g.shape.1 as f64);
    let xs = [c, c + a * w, c + b * h, c + a * w + b * h];
    let ys = [f, f + d * w, f + e * h, f + d * w + e * h];
    let min = |v: &[f64]| v.iter().copied().fold(f64::INFINITY, f64::min);
    let max = |v: &[f64]| v.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    [min(&xs), min(&ys), max(&xs), max(&ys)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crs::Crs;

    fn grid(crs: &str, t: [f64; 6], shape: (usize, usize)) -> RegularGrid {
        RegularGrid::new(crs, t, shape, None, None).unwrap()
    }

    fn same(c: &str) -> Transform {
        Transform::new(&Crs::parse(c), &Crs::parse(c)).unwrap()
    }

    #[test]
    fn native_pixels_are_cells() {
        let g = grid("EPSG:32615", [10.0, 0.0, 1000.0, 0.0, -10.0, 5000.0], (30, 20));
        let f = Frame { bbox: bounds(&g), width: 20, height: 30 };
        let s = sample(&g, 0, &f, &same("EPSG:32615"));
        assert_eq!((s.rows.len(), s.cols.len()), (30, 20));
        assert_eq!(s.index, (0..600).collect::<Vec<u32>>());
        // level 2: cells of 4 x 4, the last ones partly outside
        let s = sample(&g, 2, &f, &same("EPSG:32615"));
        assert_eq!((s.rows.len(), s.cols.len()), (8, 5));
        assert_eq!(s.index[29 * 20 + 19], 7 * 5 + 4);
        // half outside to the west
        let f = Frame { bbox: [900.0, 4900.0, 1100.0, 5000.0], width: 20, height: 10 };
        let s = sample(&g, 0, &f, &same("EPSG:32615"));
        assert_eq!(s.cols, (0..10).collect::<Vec<_>>());
        assert_eq!((s.index[9], s.index[10]), (NONE, 0));
        let f = Frame { bbox: [0.0, 0.0, 100.0, 100.0], width: 10, height: 10 };
        assert!(sample(&g, 0, &f, &same("EPSG:32615")).is_empty());
    }

    #[test]
    fn rotated_and_south_up() {
        // rows run east and columns north
        let g = grid("EPSG:32615", [0.0, 10.0, 0.0, 10.0, 0.0, 0.0], (4, 3));
        let f = Frame { bbox: bounds(&g), width: 4, height: 3 };
        let s = sample(&g, 0, &f, &same("EPSG:32615"));
        // the top left pixel is row 0, column 2
        assert_eq!(s.index[0], 2);
        assert_eq!(s.index[2 * 4 + 3], 3 * 3);
    }

    #[test]
    fn zoomed_out_reads_are_bounded() {
        let g = grid("EPSG:32615", [1.0, 0.0, 0.0, 0.0, -1.0, 0.0], (100_000, 100_000));
        let f = Frame { bbox: bounds(&g), width: 100, height: 100 };
        let s = sample(&g, 0, &f, &same("EPSG:32615"));
        assert!(s.rows.len() <= 200 && s.cols.len() <= 200);
        assert!(s.index.iter().all(|&i| i != NONE));
    }

    #[test]
    fn longitudes_wrap() {
        let g = grid("EPSG:4326", [1.0, 0.0, 0.0, 0.0, -1.0, 90.0], (180, 360));
        let f = Frame { bbox: [-10.0, 0.0, 10.0, 10.0], width: 20, height: 10 };
        let s = sample(&g, 0, &f, &same("EPSG:4326"));
        assert!(s.index.iter().all(|&i| i != NONE));
        assert_eq!(s.cols[0], 0);
        assert_eq!(*s.cols.last().unwrap(), 359);
        assert_eq!(s.cols[(s.index[0] as usize) % s.cols.len()], 350);
    }
}
