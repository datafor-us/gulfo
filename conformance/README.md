# Gulfo conformance corpus

Files that exercise the Gulfo 0.1 format (see [SPEC.md](../SPEC.md)), with the values a reader must decode from them and the files it must reject. Any implementation can run the corpus without the Python package. The expected values are JSON and NumPy `.npy` files, which most languages can read (in Rust, `serde_json` and `npyz`).

- `cases.json`: the list of cases.
- `files/`: the Gulfo files, grid files, collection indexes and journals.
- `expected/`: what a reader must produce.
- `generate.py`: rebuilds the corpus from seeded synthetic data (`uv run --project crates/gulfo-py python conformance/generate.py`), or checks the reference reader against it (`uv run --project reference python conformance/generate.py --check`).

The files are written by the Rust implementation, through its Python module `gulfo`. The expected values of the format cases come from the independent reader in [reference/](../reference), which shares no code with it, and both must pass the corpus: `cargo test -p gulfo --test conformance` for Rust, the `--check` above for the reader. `--check` also runs the reader's checker on every `file` case, so the files must follow the specification beyond what decoding needs (recomputed fingerprints, statistics, canonical coverage). The writer is deterministic, so a rebuild with the same version of `gulfo` reproduces these files byte for byte (the manifests record the writer's version). After a format or writer change, rebuild the corpus and commit the result with the change. `crates/gulfo-py/tests/test_conformance.py` runs the cases against the Python module.

## Cases

Every case has a `name`, a `kind`, a `path` relative to this directory and an `about` line saying what it exercises. Readers never modify files, but a test of a writer's journal replay does, so run `journal` cases on a copy.

A case whose files reference their grid by fingerprint (§1.5) has `grids`: `{"<fingerprint>": "<grid file path relative to this directory>"}`, which is where the reader should find each grid, as a library would tell it. A reader must check that the grid file it opens has that fingerprint.

| `kind` | What a reader must do |
|---|---|
| `file` | Open `path` and decode everything in `expect` (below). |
| `collection` | Open the collection index at `path` and read each array at each level; the union read must equal `arrays.<name>.data[level]` in `expect`. |
| `collection_stale` | Open the index at `path`. Reading `readable.entries` of `array` at level 0 must give `readable.data`. Reading `rejected.entries` must fail, because the index is stale for that member (§8.2). |
| `error` | Fail with an error. `stage` says when: `open`, or `read` (opening succeeds, reading `array` at `level` fails). With `"collection": true`, `path` is a collection index: opening it or reading every entry of `array` at `level` must fail. |
| `analysis` | Build the analysis document at `path` (an `href` is relative to its directory) with the parameters `params`, if given, and read each output at each level, 0 first, with exact reads (ANALYSIS.md §10). The outputs must match `expect` (below). |
| `analysis_error` | Fail to build the analysis document at `path`. |
| `journal` | Copy `path` and `journal` (as `<copy>.gulfo-journal`), then open the copy and read array `v` at level 0, which must equal `data`: a reader reads the file through a valid journal (`journal_valid` true) and ignores an invalid one (§4.3). Neither file may change. A writer, once it takes the lock, must replay a valid journal or delete an invalid one; afterwards the journal is gone and the file's SHA-256 equals `sha256_after`. |

## Expected values for `file` cases

`expect` is a JSON file:

```
{
  "grid": ...,
  "arrays": {
    "<name>": {
      "dtype": "int16", "dims": [...], "fill_value": <as in the manifest>,
      "shape": [[...], ...],          // one per level, 0 first
      "catalog": <table>, "axes": {"<axis>": <column>},
      "coverage": [[entry_start, entry_stop, lo, hi, ...], ...],   // rows of the coverage BLOB (§2.4)
      "data": ["expected/x.L0.npy", ...]           // the whole array at each level
    }
  }
}
```

- **Arrays** are `.npy` files with the array's dtype (`bool` as `|b1`), little-endian, C order. Compare floats bit for bit, so NaN payloads and -0.0 count.
- **Tables** are `{"<column>": {"type": "<table type>", "values": [...]}}` (§2.5). Values are JSON: `null` for nulls, `"NaN"`, `"Infinity"` and `"-Infinity"` for non-finite floats, lowercase hex for `binary`, the stored integer for `date32`, `timestamp[u]` and `duration[u]`, and nested lists for `list<T>`.
- **The grid** is `{"fingerprint"}` for a data file that references its grid; the grid file is its own case. A reference to a cell subset adds `"cells"`: the subset's level-0 storage indexes into that grid, in order. The arrays' `shape` and `data` then cover those cells only. An embedded grid or a grid file gives `type`, `fingerprint` (readers should recompute it, §3.6) and `levels`, one per level, 0 first:
  - regular: `{"shape": [h, w], "mask": "expected/....npy" | null}`;
  - irregular: `{"count", "cells": <table>, "parent": [...] (levels ≥ 1), "group_bounds": [...] (grouped tables only), "geometry": [...] (topology only)}`. `group_bounds` is each row group's `[xmin, ymin, xmax, ymax]` from the cells table's statistics, `null` for a group of cells without geometry. `cells` includes `faces` (topology) or the WKB `geometry` column (polygons). `geometry` gives each cell's decoded polygons as `null` or a list of polygons, each a list of rings (exterior first), each a list of `[x, y]` coordinates with the closing vertex repeated, in the order the faces list them. Coordinates are bit-exact (§3.5).

## Expected values for `analysis` cases

These cases exercise the analysis engine ([ANALYSIS.md](../ANALYSIS.md)), which the reference reader does not implement: `--check` skips them. Their expected values are computed by `generate.py` with NumPy from the input values, independently of the engine. `expect` is a JSON file:

```
{
  "outputs": {
    "<name>": {
      "dtype": "float64", "dims": [...], "fill_value": <as in a manifest>,
      "overview": "mean",             // the output's overview method (§10)
      "levels": 2,
      "catalog": <table>, "axes": {"<axis>": <column>},
      "data": ["expected/x.L0.npy", ...]           // the whole output at each level
    }
  }
}
```

Arrays and tables are as for `file` cases. Missing values are the output's fill value. At level k ≥ 1 the data are the overviews of level 0 with the output's method, as a materialized result holds them: `mean` sums the valid children in f64 in row-major order of the 2×2 block, and `nearest` takes the upper-left child.

## Fingerprint vectors

Every grid in the corpus carries a fingerprint that a reader can recompute (§3.6), and `--check` does: `regular.gulfo` embeds a masked regular grid, `topo.grid.gulfo` an irregular grid in the `topology` encoding, and `polygons.gulfo` one in the `polygons` encoding with cells without geometry. The unmasked example of §3.6 is in `reference/tests/test_reader.py`.
