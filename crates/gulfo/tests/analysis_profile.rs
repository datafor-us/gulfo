//! A harness for profiling the analysis engine without Python: reads output `out` of the
//! analysis in `GULFO_ANALYSIS` (a YAML file, its hrefs relative to the file) `GULFO_REPS`
//! times (default 5), at level `GULFO_LEVEL` (default 0), and prints each time. For example,
//! with the files benchmarks/analysis_cases.py writes:
//!
//! ```sh
//! GULFO_ANALYSIS=/tmp/gulfo-bench/analysis/c.yaml cargo test --release -p gulfo \
//!     --features analysis --test analysis_profile -- --ignored --nocapture
//! ```
//!
//! and run the binary cargo prints under a profiler.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use serde_json::Map;

use gulfo::Grids;
use gulfo::analysis::{doc, plan};

#[test]
#[ignore = "a profiling harness: needs GULFO_ANALYSIS"]
fn profile() {
    let path = PathBuf::from(std::env::var("GULFO_ANALYSIS").expect("set GULFO_ANALYSIS to an analysis file"));
    let env = |k: &str, d: usize| std::env::var(k).map_or(d, |v| v.parse().expect("a number"));
    let (reps, level) = (env("GULFO_REPS", 5), env("GULFO_LEVEL", 0));
    let d = doc::parse(&std::fs::read_to_string(&path).unwrap(), false).unwrap();
    let dir = path.parent().unwrap().to_path_buf();
    let a = plan::build(d, &plan::Paths::new(dir, Arc::new(Grids::none()), None), &Map::new()).unwrap();
    for _ in 0..reps {
        let t = Instant::now();
        let r = a.read("out", level).unwrap();
        println!("{:.3} s", t.elapsed().as_secs_f64());
        drop(r);
    }
}
