//! Materializing an analysis (ANALYSIS §11.2): its outputs evaluated and written to a Gulfo
//! file whose overviews the normal writer builds, and fresh results used by exact reads.

use std::path::Path;
use std::sync::Arc;

use serde_json::Value;

use crate::array::{ArraySpec, AxisSpec, Decimals};
use crate::error::Result;
use crate::file::{File, Grids, NewGrid};
use crate::grid::Grid;

use super::doc;
use super::err;
use super::plan::Analysis;

/// Regular-grid level-0 cells evaluated and written at a time, per entry and axis position.
const WINDOW: usize = 1 << 22;

impl Analysis {
    /// The file name of the analysis's result in a cache: its pipeline hash, and for an
    /// analysis with parameters, the hash of their values.
    pub fn cache_name(&self) -> Result<String> {
        let h = self.hash.trim_start_matches("sha256:");
        Ok(if self.params.is_empty() {
            format!("{h}.gulfo")
        } else {
            let p = doc::hash(&Value::Object(self.params.clone()))?;
            format!("{h}-{}.gulfo", &p.trim_start_matches("sha256:")[..16])
        })
    }

    /// Evaluate every output at level 0 and write them to a new Gulfo file at `path`, which
    /// builds their overviews with each output's method (ANALYSIS §11.2). The manifest attrs
    /// are the analysis's, with its identity under `analysis`.
    pub fn materialize(&self, path: &Path) -> Result<()> {
        let grid = self.nodes[self.outputs[0].node].schema.grid.clone();
        for o in &self.outputs {
            if self.nodes[o.node].schema.grid.fingerprint() != grid.fingerprint() {
                return Err(err(format!("output {:?} is on another grid than {:?}: a file has one grid", o.name, self.outputs[0].name)));
            }
        }
        let new_grid = match &*grid {
            Grid::Subset(..) => NewGrid::Embed(grid.clone()),
            _ => NewGrid::Reference(grid.clone()),
        };
        if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let mut attrs = self.attrs.clone();
        attrs.insert("analysis".into(), self.identity());
        let mut f = File::create(path, new_grid, Value::Object(attrs), false)?;
        for o in &self.outputs {
            let s = &self.nodes[o.node].schema;
            let mut spec = ArraySpec::new(s.dtype, &s.chunks);
            spec.axes = s
                .axes
                .iter()
                .map(|a| AxisSpec {
                    name: a.name.clone(),
                    values: a.values.clone(),
                    sorted: Some(a.sorted),
                    bounds: a.bounds.clone(),
                    attrs: a.attrs.clone(),
                })
                .collect();
            spec.fill_value = s.fill;
            spec.overview = Some(o.method);
            spec.overview_levels = Some(s.levels);
            spec.overview_decimals = o.decimals.map_or(Decimals::None, |d| Decimals::Places(d as i32));
            spec.attrs = s.attrs.clone();
            let a = f.create_array(&o.name, spec)?;
            a.append(&s.catalog, None)?;
            let shape = s.shape(0);
            let n_lead = 1 + s.axes.len();
            let all = |n: usize| (0..n).collect::<Vec<usize>>();
            let entry_step = s.chunks[0].max(1);
            for e0 in (0..shape[0]).step_by(entry_step) {
                let mut idx = vec![(e0..(e0 + entry_step).min(shape[0])).collect::<Vec<_>>()];
                idx.extend(shape[1..n_lead].iter().map(|&n| all(n)));
                match &*grid {
                    Grid::Regular(_) => {
                        let (h, w) = (shape[n_lead], shape[n_lead + 1]);
                        let per: usize = idx.iter().map(Vec::len).product::<usize>().max(1);
                        let (ch, cw) = (s.chunks[n_lead].max(1), s.chunks[n_lead + 1].max(1));
                        // windows of whole chunks, at most WINDOW values
                        let budget = (WINDOW / per).max(1);
                        let rows = (budget / w.max(1) / ch * ch).max(ch);
                        let cols = if rows * w <= budget { w } else { (budget / ch / cw * cw).max(cw) };
                        for r0 in (0..h).step_by(rows) {
                            for c0 in (0..w).step_by(cols) {
                                let mut i = idx.clone();
                                i.push((r0..(r0 + rows).min(h)).collect());
                                i.push((c0..(c0 + cols).min(w)).collect());
                                let nd = self.eval_positions(o, &i, 0)?;
                                f.array_mut(&o.name).unwrap().write(&nd, e0, &[], (r0, c0))?;
                            }
                        }
                    }
                    _ => {
                        let mut i = idx.clone();
                        i.push(all(shape[n_lead]));
                        let nd = self.eval_positions(o, &i, 0)?;
                        f.array_mut(&o.name).unwrap().write(&nd, e0, &[], (0, 0))?;
                    }
                }
            }
        }
        f.close()
    }

    /// Whether `file` is a fresh materialized result of this analysis: its recorded identity
    /// is the analysis's (ANALYSIS §11.2).
    pub fn is_fresh(&self, file: &File) -> bool {
        file.attrs().get("analysis") == Some(&self.identity())
    }

    /// Use the result materialized at `path` for exact reads if it is fresh; returns whether
    /// it was. A missing or unreadable file is not fresh.
    pub fn use_materialized(&self, path: &Path) -> bool {
        let grids = Grids::new(vec![]);
        for o in &self.outputs {
            grids.add(&self.nodes[o.node].schema.grid);
        }
        match File::open(path, &grids) {
            Ok(f) if self.is_fresh(&f) => {
                *self.materialized.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(f));
                true
            }
            _ => false,
        }
    }
}
