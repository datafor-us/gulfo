//! Choosing an overview level for a map scale.

use gulfo::Grid;

/// The typical cell size of each level `0..=levels` of `grid`, in its CRS units: a regular
/// grid's pixel width, and the square root of an irregular grid's mean cell area.
pub fn cell_sizes(grid: &Grid, levels: usize) -> gulfo::Result<Vec<f64>> {
    match grid {
        Grid::Regular(g) => {
            let t = g.level_transform(0);
            let w = (t[0] * t[0] + t[3] * t[3]).sqrt().max((t[1] * t[1] + t[4] * t[4]).sqrt());
            Ok((0..=levels).map(|k| w * f64::from(1u32 << k.min(31))).collect())
        }
        Grid::Irregular(g) => (0..=levels.min(g.levels()))
            .map(|k| {
                let a = g.area(k)?;
                let n = a.iter().filter(|x| **x > 0.0).count().max(1);
                Ok((a.iter().filter(|x| **x > 0.0).sum::<f64>() / n as f64).sqrt())
            })
            .collect(),
        Grid::Subset(_) => Ok(vec![0.0]),
    }
}

/// The coarsest level whose cells are no wider than `min_pixels` screen pixels of
/// `pixel_size` map units, so drawing loses no detail; level 0 when even its cells are wider.
pub fn level_for(sizes: &[f64], pixel_size: f64, min_pixels: f64) -> usize {
    let limit = pixel_size * min_pixels * (1.0 + 1e-9);
    sizes.iter().rposition(|&s| s > 0.0 && s <= limit).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels() {
        let s = [10.0, 20.0, 40.0, 80.0];
        assert_eq!(level_for(&s, 5.0, 1.0), 0);
        assert_eq!(level_for(&s, 20.0, 1.0), 1);
        assert_eq!(level_for(&s, 39.0, 1.0), 1);
        assert_eq!(level_for(&s, 1000.0, 1.0), 3);
        assert_eq!(level_for(&s, 10.0, 4.0), 2);
    }

    #[test]
    fn sizes_cover_every_level() {
        let topo = concat!(env!("CARGO_MANIFEST_DIR"), "/../../conformance/files/topo.grid.gulfo");
        let g = gulfo::File::open(topo, &gulfo::Grids::none()).unwrap().grid.clone();
        assert!(g.levels() > 0);
        let s = cell_sizes(&g, g.levels()).unwrap();
        assert_eq!(s.len(), g.levels() + 1);
        assert!(s.windows(2).all(|w| w[0] < w[1]), "{s:?}");
    }
}
