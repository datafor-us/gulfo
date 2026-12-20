# gulfo-reference

An independent reader and checker for Gulfo (Geospatial Unified Lattice Format), written in Python from [SPEC.md](../SPEC.md) alone, imported as `gulfo_reference`, with the `gulfo-reference` command. It never writes files. It shares no code with the Rust implementation in [crates/](../crates), so the two cross-check each other: the [conformance corpus](../conformance) is written by the Rust implementation, its expected values come from this reader, and both must pass it.

The module to use for real work is `gulfo`. This package is for:

- checking that a file follows the specification beyond what a reader needs to decode it: recomputed grid fingerprints (§3.6), chunk, slice and column statistics, canonical coverage boxes, parent maps and id indexes;
- the expected values of the conformance corpus, and checking it with only this reader installed.

```sh
uv run --project reference gulfo-reference check FILE... [--grid GRIDFILE]...   # errors and warnings
uv run --project reference gulfo-reference info FILE
uv run --project reference pytest reference/tests
uv run --project reference python conformance/generate.py --check
```

```python
import gulfo_reference

with gulfo_reference.open("data.gulfo", grids=["grid.gulfo"]) as f:
    data = f["depth"].read(level=0).data
report = gulfo_reference.check("data.gulfo", grids=["grid.gulfo"])  # .errors, .warnings
```

It is written for clarity rather than speed: it reads whole arrays, and has no remote reading, no record-walk reader for streams being written (§7) and no recomputation of overviews. It reads core and extension pipeline steps (pcodec through the `pcodec` package).
