# Gulfo conformance corpus

Files that exercise the Gulfo 0.1 format (see [SPEC.md](../SPEC.md)), with the values a reader must decode from them and the files it must reject. Any implementation can run the corpus without the Python package. The expected values are JSON and NumPy `.npy` files, which most languages can read (in Rust, `serde_json` and `npyz`).

- `cases.json`: the list of cases.
- `files/`: the Gulfo files, grid files, collection indexes and journals.
- `expected/`: what a reader must produce.
- `generate.py`: rebuilds the corpus from seeded synthetic data with the reference writer (`uv run --project reference python conformance/generate.py`), or checks the reference reader against it (`--check`).

The reference writer is deterministic, so a rebuild reproduces these files byte for byte; `reference/tests/test_conformance.py` checks that. If a format or writer change makes it fail on purpose, rebuild the corpus and commit the result with the change.

## Cases

Every case has a `name`, a `kind`, a `path` relative to this directory and an `about` line saying what it exercises. Some cases modify files (journal replay), so readers should run each case on a copy.

A case whose files reference their grid by fingerprint (§1.5) has `grids`: `{"<fingerprint>": "<grid file path relative to this directory>"}`, which is where the reader should find each grid, as a library would tell it. A reader must check that the grid file it opens has that fingerprint.

| `kind` | What a reader must do |
|---|---|
| `file` | Open `path` and decode everything in `expect` (below). |
| `collection` | Open the collection index at `path` and read each array at each level; the union read must equal `arrays.<name>.data[level]` in `expect`. |
| `collection_stale` | Open the index at `path`. Reading `readable.entries` of `array` at level 0 must give `readable.data`. Reading `rejected.entries` must fail, because the index is stale for that member (§8.2). |
| `error` | Fail with an error. `stage` says when: `open`, or `read` (opening succeeds, reading `array` at `level` fails). |
| `journal` | Copy `path` and `journal` (as `<copy>.gulfo-journal`), then open the copy. A reader must first replay the journal if `journal_valid` is true, or delete it if not (§4.3). Afterwards the journal must be gone, the file's SHA-256 must equal `sha256_after`, and array `v` at level 0 must equal `data`. A read-only reader that can't replay journals should report these cases as unsupported rather than read the file without replaying. |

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
  - irregular: `{"count", "cells": <table>, "parent": [...] (levels ≥ 1), "geometry": [...] (topology only)}`. `cells` includes `faces` (topology) or the WKB `geometry` column (polygons). `geometry` gives each cell's decoded polygons as `null` or a list of polygons, each a list of rings (exterior first), each a list of `[x, y]` coordinates with the closing vertex repeated, in the order the faces list them. Coordinates are bit-exact (§3.5).
