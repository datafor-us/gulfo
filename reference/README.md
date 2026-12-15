# gulfo-reference

The reference implementation of GULFo (Geospatial Unified Lattice Format): a Python prototype, imported as `gulfo_reference`, with the `gulfo-reference` command. It defines the format's behaviour alongside [SPEC.md](../SPEC.md). The Rust implementation and its Python module `gulfo` (in [crates/](../crates)) are checked against it, and write the same bytes.

The module to use is `gulfo`. This package is for checking implementations, rebuilding the [conformance corpus](../conformance), and the few things `gulfo` doesn't do yet, such as writing collection indexes (see the [README](../README.md)).

```sh
cd reference
uv run pytest
uv run --project reference python conformance/generate.py   # from the repository root
```
