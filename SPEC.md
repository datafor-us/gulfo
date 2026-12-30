# Gulfo File Format Specification

**Version 0.1 (draft)**, 2026-12-13

Gulfo (Geospatial Unified Lattice Format) is a single-file format for data on a fixed grid. One file holds:

- a **grid**: either regular (a raster, optionally masked) or irregular (polygons or a mesh topology), with overview levels;
- one or more **arrays** of values on that grid, each with a **catalog** that describes its entries (simulation runs, scenarios, species, …);
- **chunks** of compressed values, each addressable with one read.

The format is built for workloads that write once and read many times. A typical example is an ensemble of thousands of simulation runs on one grid, read as maps (one run, one time, all cells) and as ensemble time series (all runs, all times, one cell).

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are used as in [BCP 14](https://www.rfc-editor.org/info/bcp14) (RFC 2119, RFC 8174) when, and only when, they appear in capitals.

Indented notes headed **Rationale** or **Reference writer** are non-normative. They give the reasons for a design choice, measurements on synthetic data (made with the scripts in the repository's `benchmarks/` directory), and the choices of the reference writer where the specification leaves them open. The reference writer is the Rust implementation in the repository (`crates/gulfo`, also used through its Python, C and Fortran bindings); the repository's Python reader (`reference/`) checks its files independently. They contain no requirements. Paragraphs headed **Guidance** are advice to writers.

---

## 1. Data model

### 1.1 Grid

A grid defines a fixed, ordered set of **cells**. Every array in a file is stored on the same grid.

| Grid type | Spatial dimensions | Cells defined by |
|---|---|---|
| `regular` | `(y, x)` | CRS, affine transform and shape; an optional static **mask** marks which cells exist |
| `irregular` | `(cell,)` | an arc-node **topology** of a polygon coverage (`topology`, §3.5), or one geometry per cell (`polygons`) |

**Storage order.** The cells of an irregular grid are stored in **storage order**: sorted by the Hilbert index of each cell's representative point (§3.3). Each cell also has a stable integer **id**, unique within the grid, which is how users refer to cells. Readers map ids to storage indexes, with the grid's id index for large grids (§3.2). Storage order puts cells that are close in space close in the file, so a spatial chunk of cells covers a compact area.

**Overview levels.** Level 0 is the native grid, and each level above it is a coarser grid that nests in the level below:

- *Regular:* level `k` has shape `ceil(H / 2^k) × ceil(W / 2^k)`, and each cell covers a 2×2 block of level `k-1` cells, as in COG. The levels follow from the shape, so the grid doesn't record how many there are: they go up to the first level of shape 1×1, and each array chooses how many it stores (§1.6).
- *Irregular:* the grid has levels `0..L`, and level `k` is itself an irregular cell set, defined in the grid as a **parent** array that maps every level `k-1` cell to one level `k` cell, plus geometry for each level `k` cell. Overview cells are part of the grid definition, so every array on the grid shares them and an external grid file (§1.5) carries them.

Wherever the format records a number of `levels` (an array's overview, a collection index, a library record), it is `L`, the number of overview levels above level 0: an array with `"levels": 3` stores levels 0, 1, 2 and 3. An irregular grid's `levels` list has one element per overview level.

### 1.2 Arrays

An array is an N-dimensional block of values with dimensions

```
(entry, <axes>, <spatial dims of the grid>)
```

- **entry**: one row of the array's catalog. An entry is one combination of the catalog's columns, such as `run_id=500, scenario_id=7, statistic=mean`. The entry axis grows when data is appended.
- **axes**: zero or more named dimensions shared by every entry, such as `calendar_day`, `calendar_year` or `asset_type`. Each axis has a list of values, its **coordinate** (§1.4). Axes are normally declared in full when the array is created, and entries are filled in over time (§4.2). Each array records which positions along its axes each entry has data for (its **coverage**, §2.4), so a reader can list, for example, exactly the years a run has. An array with no axes stores one map per entry.
- **spatial**: `(y, x)` for regular grids and `(cell,)` for irregular grids. **One entry at one position on every axis always covers every cell**, and cells are never listed in the catalog.

Example: flood damage for one run, five asset types and six decades on 100,000 polygons. Its dims are `(entry, asset_type, calendar_year, cell)` with shape `(1, 5, 6, 100000)` and a one-row catalog. Daily model output is `(entry, calendar_day, cell)`; an annual habitat raster is `(entry, calendar_year, y, x)`; a land-cover class map is `(entry, y, x)`.

Each array has one **dtype** (`int8|16|32|64`, `uint8|16|32|64`, `float32|64`, `bool`) and a **fill value**. Cells that are missing, masked out, or in chunks that were never written read back as the fill value.

**NaN is never data.** In a float array, a NaN value means "no value" whatever the fill value is: coverage (§2.4), overviews (§1.6) and projection (§3.9) treat it as they treat the fill value. NaN values are still stored bit-exactly.

**Names.** Array names, axis names, catalog column names and table column names are non-empty UTF-8 strings in Unicode Normalization Form C, without control characters (U+0000–U+001F and U+007F–U+009F). They are case-sensitive and compared byte for byte. Axis names MUST NOT be `entry`, `y`, `x` or `cell`, and catalog column names MUST NOT start with `__`, which the collection index uses (§8.2). Names within one table, and the axes of one array, MUST be unique.

### 1.3 Catalog

The catalog is a table with exactly one row per entry, where row `i` describes entry `i`. Its columns are the dimensions that identify an entry, of any table column type (integer, float, string, date, …; §2.5). The format reserves only names that start with `__` (§1.2). The catalog is stored as a table BLOB (§2.5, §4.5). Readers SHOULD load the whole catalog when a file is opened; catalogs are small (one row per entry, not per cell or axis position). A catalog MAY have no columns, for an array whose entries need no description, such as a static field with one entry: it is then a table of `rows` rows and no columns (§2.5). The catalog is append-only: once committed, a row never changes, so entry `i` keeps its meaning and streaming readers (§7) see every row once. Catalog column names MUST differ from the array's axis names, so a selection like `scenario_id=7, calendar_year=2050` is unambiguous.

**Catalog column or axis?** A dimension SHOULD be an axis when (1) its values are shared by the entries and known up front, or extended only at the end; (2) nearly every entry has data for every value, independent of the other catalog columns; (3) the values measure the same quantity in the same units (different variables are separate arrays); and (4) reads slice across it, such as time series or all asset types at one cell. Everything else, such as run identifiers, scenarios and sparse combinations, belongs in the catalog.

> **Rationale.** Why not put time in the catalog? Time is a dense axis that is read in ranges and compresses well with delta coding (§5). A catalog row per day would multiply the catalog by tens of thousands of rows. It would also stop chunks from grouping "several runs × a year of days", which balanced reads depend on. The same holds for any dense axis.

### 1.4 Axes

An axis is a name, a one-column table (§2.5) of **values** (integers, dates, timestamps, strings, …) and a `sorted` flag. Position `i` along the dimension is described by row `i` of the table, just as entry `i` is described by catalog row `i`. Association is purely positional; nothing else links values to data.

- A **sorted** axis has strictly increasing values. Readers can select ranges (`2030 ≤ year ≤ 2050`) by binary search. It can only be extended with values greater than the last.
- An **unsorted** (categorical) axis has unique values in any order, selected by value. It can be extended with any new values.

Extending an axis appends values at the end and never moves existing positions, so chunks already written stay valid (§2.3, §4.2).

Axis values have no nulls, and float axes have no NaN. Values compare as numbers (integers, floats, and the counts of dates, timestamps and durations, §2.5), or byte by byte as unsigned bytes for strings (in UTF-8) and binaries. Uniqueness uses the same comparison, so a float axis can't hold both -0.0 and +0.0.

### 1.5 External grids and cell subsets

A grid can be embedded in the data file or stored in a separate **grid file**: a Gulfo file with a grid and no arrays. A data file that uses an external grid references it by the grid's **fingerprint** (§3.6) alone (§3.7). The file doesn't say where the grid is: the application does, from a library (§8.3), a directory of grid files or its own configuration. Readers MUST check that the grid they find has the referenced fingerprint, because storage order and overview definitions have to be identical, and MUST fail if they can't find one. Any Gulfo file that embeds the grid can serve as its grid file.

Without a location in the file, a reference doesn't break when files move, are served from another host, or are sent as an HTTP response from a temporary path.

A reference to an irregular grid MAY name a **cell subset**: some of the grid's level-0 cells, in storage order. The file's arrays then cover those cells only. The spatial dimension `cell` has one position per subset cell, position `i` being the subset's `i`-th cell, and arrays have no overview levels (`overview.levels` is 0). A response to a query for a few hundred cells can then name its cells exactly, without carrying the grid or padding the arrays to every cell of it.

### 1.6 Overviews of arrays

An array MAY store overview levels `1..L`: on a regular grid up to the first level of shape 1×1, and on an irregular grid up to the grid's `L`. Overview values are computed when the data is written, by aggregating level `k-1` values into level `k` cells with the array's **overview method**:

| Method | Regular grid | Irregular grid |
|---|---|---|
| `mean` | mean of valid children | mean of valid children weighted by cell area |
| `sum`, `min`, `max` | over valid children | over valid children |
| `mode` | most frequent valid child value (for categorical data) | most frequent, weighted by area |
| `nearest` | the upper-left child, valid or not | the child with the largest area, valid or not |

A child is **valid** if it is not the fill value, not NaN, and (for regular grids) not masked. A parent with no valid children gets the fill value, and so does a `nearest` parent whose chosen child is invalid: `nearest` samples the level below, so its overviews keep the gaps of the data rather than filling them from neighbouring children. On a regular grid, level `k` cell `(r, c)` is then level-0 cell `(2^k·r, 2^k·c)`, as in GDAL's nearest overviews. A parent's value doesn't record how much of it was valid: at the next level up, a coastal parent with one valid child out of four counts as much as one with four (or, on an irregular grid, as much as its whole area). Where partial coverage matters, a writer can store a companion array of the number of valid level-0 cells (or of their area) with overview method `sum`; its overview values then give the valid count under every overview cell, and a reader can use them as weights. Irregular cells without geometry have no parent (§3.2) and don't contribute to overviews. Integer arrays round `mean` results to the nearest integer, ties to even.

So that two writers store the same overviews:

- *Ties.* On a regular grid, `mode` picks, among the most frequent values, the one that comes first in the child order upper-left, upper-right, lower-left, lower-right. On an irregular grid, `mode` picks the smallest of the values with the largest total area, and `nearest` the child with the lowest storage index among those with the largest area.
- *Arithmetic.* `mean` and `sum` are computed in float64, adding children in child order (upper-left to lower-right, or storage order). Writers MAY add them in another order, such as pairwise, which can change the last bits of float results; `decimals` (below) removes such differences in practice. Integer results are rounded as above, then clamped to the range of the dtype, so a `sum` that overflows its dtype stores the dtype's minimum or maximum. Writers SHOULD give `sum` arrays a dtype wide enough for the sums of the top level. Integer `mean` and `sum` results beyond 2^53 lose precision in float64. `min`, `max`, `mode` and `nearest` involve no arithmetic: they compare values exactly in the array's dtype and store the chosen child's value as it is (a -0.0 child stays -0.0).

Float arrays whose overview declares `decimals` d (§2.4) round `mean` and `sum` results the same way, to d decimal places: `rint(v · 10^d) / 10^d`, computed in float64 with ties to even, before the cast to the array dtype. A result of -0 is stored as +0, so `decimal` (§5) needn't mask it. Parents that get the fill value are not rounded. Writers SHOULD set `decimals` to the decimal places of the data.

> **Reference writer.** It sets `decimals` to the `decimal` exponent (§5) it detects in the first data written.
>
> **Rationale.** Digits beyond the data's own are float noise, and they make a mean incompressible: on the synthetic daily dataset of the README, rounding to the data's 2 decimals took the overview levels from 29.4 MB to 6.9 MB, because `decimal` then applies to them as it does to level 0. Lossless codecs can't recover this, since the low bits of an exact mean are effectively random: re-encoding each exact overview chunk with the smallest of the default pipelines and three extra ones (`xor` then `pcodec`; `pcodec` at level 12; `xor`, byte `shuffle` and `zstd` at level 19) gave 28.0 MB (`benchmarks/daily_figures.py`). So the format rounds rather than adding overview-specific pipelines.

### 1.7 Crosswalks

A **crosswalk** relates the cells of two grids, a **source** and a **target**, so that values on one can be **projected** onto the other (§3.9). Examples are summarizing a polygon dataset by another set of zones (counties, basins), summarizing a raster by polygons, and resampling a raster to a coarser one. A crosswalk is a set of **pairs**: a source cell, a target cell, and the area of their overlap, which is positive. There are three kinds:

| Kind | Source → target | Pairs | Stored |
|---|---|---|---|
| `overlay` | irregular → irregular | cells whose polygons overlap, with the area of the intersection | as a table in a crosswalk file (§3.8) |
| `zones` | regular → irregular | each pixel and the cell that holds its centre, with the pixel's area | as a raster of target cell indexes in a crosswalk file (§3.8) |
| `resample` | regular → regular, same CRS | pixels whose rectangles overlap, with the area of the overlap | not stored: it follows from the two grid definitions (§3.8) |

Each crosswalk also serves the other direction: swapping source and target in every pair gives the target → source crosswalk.

Crosswalks are about grids, not data, so data files don't hold them. A **crosswalk file** holds one stored crosswalk and references both grids by fingerprint, so it applies to exactly those grids, wherever their files are.

Storing the overlap area rather than a fraction keeps both fractions: a pair's share of the source cell is the area divided by the source cell's area, and its share of the target cell is the area divided by the target cell's area. Projection uses the first for allocating totals (`sum`) and the area itself to weight means (§3.9).

---

## 2. File layout

```
+--------------------+  offset 0
| Header (64 bytes)  |
+--------------------+
| Record             |  GRID, BLOB, SCHM, CATL, CHNK, SLCE, ... in any order
| Record             |
| ...                |
| FOOT record        |  manifest: everything needed to read the file
+--------------------+
| Trailer (32 bytes) |
+--------------------+  EOF
```

All binary integers and floats (headers, records, BLOBs, and the `bytes` serializer of §5) are **little-endian**, and floats are IEEE 754. Nothing depends on the machine that wrote a file: its byte order, word size or alignment.

**CRC-32** everywhere in this specification (records, the header, the compaction journal, collection indexes) is CRC-32/ISO-HDLC, the CRC of zlib, gzip and PNG: polynomial `0x04C11DB7` in reflected form (`0xEDB88320`), initial value and final XOR `0xFFFFFFFF`. The CRC of the ASCII bytes `123456789` is `0xCBF43926`. It is in the standard library of most languages (Python's `zlib.crc32`, Java's `java.util.zip.CRC32`, Go's `hash/crc32.ChecksumIEEE`).

**Zstandard** data (the `FOOT` payload, table headers, `decimal` side data and the `zstd` step of §5) is exactly one Zstandard frame ([RFC 8878](https://www.rfc-editor.org/rfc/rfc8878)), with no dictionary and nothing before or after it, such as skippable frames. Writers SHOULD record the content size in the frame header.

### 2.1 Header

| Offset | Size | Field |
|---|---|---|
| 0 | 8 | magic `47 55 4C 46 00 0D 0A 1A` (`"GULF\0\r\n\x1a"`; the CR-LF and Ctrl-Z bytes detect text-mode corruption, as in PNG) |
| 8 | 2 | `u16` major version (0) |
| 10 | 2 | `u16` minor version (1) |
| 12 | 4 | `u32` required flags (§2.6; none defined yet, so writers write 0) |
| 16 | 8 | `u64` offset of the committed FOOT record (0 = written as a stream, §7) |
| 24 | 8 | `u64` length of the committed FOOT record (record header included) |
| 32 | 4 | `u32` CRC-32 of the FOOT record payload |
| 36 | 28 | reserved, zero |

The **trailer** is the last 32 bytes of the file: `u64` FOOT record offset, `u64` FOOT record length, `u64` **open offset**, and the 8-byte magic `GULF_END`. The open offset is where the commit's open block starts (§2.4): a reader that fetches from it to the end of the file has the manifest and every BLOB that opening the file needs, except those of an embedded grid or a cell subset. A writer that doesn't follow the placement rule of §2.4 writes the FOOT record's offset. The header's footer pointer and the trailer at EOF point to the same footer. A reader with random access SHOULD use the header. A reader that only sees the end of the file, such as an HTTP client using a suffix range, MAY use the trailer. If the two disagree (for example, the writer crashed during an append), the **header wins**, because it is updated last (§6).

A zero footer pointer means the file was written as a stream and its header never updated (§7). The reader then uses the trailer at EOF. If there is none, the stream was cut off, and the reader uses its last commit point (§7), or reports that the file has no committed footer if it has none.

### 2.2 Records

Everything after the header is a sequence of records:

| Size | Field |
|---|---|
| 4 | record type (ASCII FourCC) |
| 8 | `u64` payload length `n` |
| 4 | `u32` CRC-32 of the payload |
| n | payload |

| Type | Payload | Purpose |
|---|---|---|
| `GRID` | UTF-8 JSON grid definition (§3) | grid; refers to earlier BLOBs |
| `BLOB` | opaque bytes | grid geometry, masks, parent maps, catalogs, index pages |
| `SCHM` | UTF-8 JSON array definition (§2.4, §7) | declares an array before any of its chunks |
| `CATL` | `u16` array id, `u64` first entry, table payload (§2.5) | catalog rows for streaming readers |
| `CHNK` | chunk key + encoded chunk (§2.3) | data |
| `SLCE` | chunk key + box + encoded box (§2.3) | part of a chunk, until compaction merges it (§4.2) |
| `FOOT` | zstd-compressed UTF-8 JSON manifest (§2.4) | index of the file |
| `FREE` | zeros | padding and reserved space (below) |

A `FREE` record holds no data. Writers MAY write one to align the record that follows (for example a chunk, to 4,096 bytes for direct or memory-mapped I/O), to reserve space to fill in later, or to mark a region as dead. Its payload SHOULD be zeros, and its CRC is computed as for any record. Nothing references it, so compaction drops it (§4.3); a writer that wants alignment writes the padding again. The smallest `FREE` record is 16 bytes, so a writer that needs a gap of fewer bytes pads to the following boundary instead.

Readers MUST skip record types they don't recognize (§2.6). BLOBs and other records are referenced by `{"offset": o, "length": n}`, where `o` is the absolute offset of the record header and `n` is the full record length (16 + payload length). Every referenced item can therefore be fetched with one read. Record headers have no checksum of their own, so a reader that follows a reference MUST check that the record there has the type the reference calls for (`BLOB` for a table, for example) and that 16 plus its payload length equals the reference's `length`, and MUST report a mismatch as an error. A JSON object with exactly the keys `offset` and `length`, both integers, is always such a reference, wherever it appears in the file's JSON (§2.6).

### 2.3 Chunk records

A `CHNK` payload is:

| Size | Field |
|---|---|
| 2 | `u16` array id |
| 1 | `u8` overview level |
| 1 | `u8` number of dimensions `d` |
| 4·d | `u32` chunk coordinates (position in the chunk grid) |
| 1 | `u8` pipeline index (§5) |
| … | encoded bytes |

A chunk holds the values of a hyper-rectangle of the array in C order: entry, then the axes in order, then the spatial dimensions. Edge chunks along the spatial axes are **not padded**; their shape is clipped to the array's bounds. Along the **entry axis and the named axes**, which can grow, chunks **always have the full chunk size**. Positions past the current entry count or axis length hold the fill value. A chunk's decoded shape therefore doesn't depend on how many entries or axis values existed when it was written (§4.1).

A `SLCE` (slice) payload holds part of a chunk: a box in the chunk's own coordinates.

| Size | Field |
|---|---|
| 2 | `u16` array id |
| 1 | `u8` overview level |
| 1 | `u8` number of dimensions `d` |
| 4·d | `u32` chunk coordinates |
| 4·d | `u32` box start, relative to the chunk's first element |
| 4·d | `u32` box shape |
| 1 | `u8` pipeline index (§5) |
| … | encoded bytes of the box's values, in C order |

A chunk's value is its `CHNK` record (or the fill value if it has none) with its pending slices (§4.6) applied in order, each replacing the values in its box. Later slices win where boxes overlap.

### 2.4 Footer manifest

The FOOT record payload is a zstd frame containing a JSON object:

```json
{
  "format": "gulfo",
  "version": [0, 1],
  "uuid": "0193c4e2-7a51-7c3e-9f0a-5b8d2e61f4a7",
  "generation": 12,
  "created_by": "gulfo-rs/0.2.0",
  "written_by": "gulfo-rs/0.2.1 (python 3.12)",
  "created": "2026-12-01T08:00:00Z",
  "committed": "2026-12-14T10:00:00Z",
  "grid": { ... } | {"fingerprint": "gulfo1-sha256:..."},
  "arrays": {
    "sal": {
      "id": 0,
      "dtype": "float32",
      "fill_value": "NaN",
      "dims": ["entry", "calendar_day", "cell"],
      "axes": [{"name": "calendar_day", "dtype": "date32", "sorted": true,
                "values": {"offset": 123, "length": 4400}, "attrs": {"long_name": "Model day"}}],
      "shape": [4, 1096, 2000],
      "chunks": [1, 366, 256],
      "catalog": {"offset": 456, "length": 2048},
      "coverage": {"offset": 500, "length": 40},
      "pipelines": [[{"name": "decimal", "exponent": 4, "mask": true}, {"name": "delta", "axis": 1}, {"name": "pcodec", "level": 8}],
                    [{"name": "bytes"}, {"name": "zstd", "level": 5}]],
      "codec_selection": "ranked",
      "overview": {"method": "mean", "levels": 3, "decimals": 4},
      "index": [{"offset": 789, "length": 61}, ...],
      "attrs": {"long_name": "Daily mean salinity", "units": "1e-3", "cell_methods": "calendar_day: mean"}
    }
  },
  "attrs": {"title": "Salinity, 4 runs", "license": "CC-BY-4.0"}
}
```

- `fill_value` is a JSON number, one of the strings `"NaN"`, `"Infinity"` or `"-Infinity"` (float dtypes), `true` or `false` (`bool`), or `null` for no fill value. For `int64` and `uint64` it MAY also be a string of decimal digits with an optional leading `-`, and writers MUST use that form for values outside ±2^53, which many JSON parsers can't hold exactly. The value MUST be representable in the dtype. Without a fill value, positions never written read as zero (`false` for `bool`), values at masked-out cells of a regular grid are stored as written, and overviews treat every value at an existing cell as valid.
- `format` is always `"gulfo"`. `version` is `[major, minor]`, as in the header (§2.6).
- `uuid`, `generation`, `created_by` and `written_by` identify the file and its history. Writers MUST write them.
  - `uuid` identifies the file: a random UUID ([RFC 9562](https://www.rfc-editor.org/rfc/rfc9562), version 4 or 7) in lowercase hyphenated form, chosen when the file is created. Every later commit keeps it, including compaction (§4.3), and so does copying the file. Software that writes a new file from another file's content (a cell subset, a conversion, a query response) MUST choose a new one. A writer MAY take the UUID from its caller, so that tests can write identical files.
  - `generation` counts commits: 1 for the file's first commit, and one more than the previous manifest's for each later one, compaction included. Together, `uuid` and `generation` identify a state of the file: two manifests with the same pair describe the same data, unless a file was copied and the copies were then written separately.
  - `created_by` names the software that created the file, and `written_by` the software that wrote this manifest. Both are product tokens as in an HTTP `User-Agent` ([RFC 9110 §10.1.5](https://www.rfc-editor.org/rfc/rfc9110#section-10.1.5)): `name/version`, optionally followed by comments in parentheses. Later commits keep `created_by`. Readers MAY use these to work around known bugs of particular writers, and MUST NOT otherwise read a file differently because of them.
  - `created` and `committed` (optional) are the UTC times of the file's first commit and of this one, in [RFC 3339](https://www.rfc-editor.org/rfc/rfc3339) form with a `Z` suffix. Writers that need reproducible output leave them out.
- `dims` names every dimension: `entry`, then the axes in order, then the grid's spatial dims. `shape` and `chunks` follow the same order.
- `axes` lists the named axes in dimension order (it MAY be empty). `values` points to a table BLOB (§2.5) with one column, named after the axis, holding the axis values. `dtype` is that column's type, for information. An axis MAY have `bounds`, a table BLOB with one row per value and columns `start` and `end` of the axis's type, giving the interval each value stands for (a water year from October to September, say); a writer that extends the axis writes new bounds too. An axis MAY have `attrs` (§2.7).
- `overview` gives the overview method and number of levels (§1.6). For float arrays with `mean` or `sum`, it MAY have `decimals`, the decimal places the results are rounded to (§1.6); when it is absent or `null` they are not rounded. Writers that choose `decimals` from the first data (§7) use `null` to record that the choice was made and the results are exact, and leave the key out until then. Readers don't need it, since overview values are stored.
- `codec_selection` is how writers choose among `pipelines` for new and merged chunks: `"ranked"`, `"smallest"` or `"first"` (§5). It only matters to writers; readers MAY ignore it.
- `fallback` (optional) is the index of the pipeline writers use when no other applies (§5); when it is absent, the last pipeline is the fallback. It only matters to writers.
- `index[k]` points to the page directory BLOB of overview level `k`, which locates its chunk and slice indexes (§4.6).
- `stats` (optional) is `{"min": v, "max": v}`, bounds on the valid values (§1.6) of level 0 in the form of `fill_value`, or `null` for both when there are none. Every valid value lies between them. Writers SHOULD write them, and MUST keep them true: a commit widens them to include every value it wrote. After overwrites they can be wider than the data; a compaction MAY recompute them exactly, for example from the chunk statistics (§4.6) once no slices are pending. Clients use them for a colour ramp or a legend before reading any data.
- `shared_chunks` (optional, default `false`) says that index entries may share a `CHNK` record (§4.6). Writers set it when they might share one, before they know whether they will.
- A crosswalk file (§3.8) also has a `crosswalk` key.
- `requires` (optional, at the top level and in each array) lists the features a reader or writer must support to use the file or the array (§2.6).
- `coverage` points to a table BLOB (§2.5) of boxes. It says exactly which **positions** (an entry and a position on every axis) hold data. A position holds data if at least one of its values, at a cell that isn't masked out, is not the fill value and not NaN. Positions that hold no data read as fill, whether they were written or not.
  - Each row is a box: entries `[start_0, stop_0)`, then a half-open range `[start_i, stop_i)` of positions along each axis, where `i` is the axis's position in `dims`. The positions holding data are the union of the boxes. An array without axes has only `start_0` and `stop_0`, the entries with data.
  - The boxes are in a canonical form, so the same set of positions is always stored the same way. Along the entry dimension, a run of consecutive entries whose positions along the axes are identical, and not empty, forms one range. Within it, the first axis is split the same way: consecutive positions whose positions along the remaining axes are identical and not empty form one range, and so on down to the last axis, whose ranges are runs of consecutive positions. Rows are in that order. An entry with data at every position has one row, and so do consecutive entries that all do.
  - Writers MUST keep coverage exact for writes that cover every cell of the positions they write, which is how the reference writer writes: those positions hold data exactly if the write gave one of them a value. A write of only some cells can't tell whether the cells it didn't write hold data, so it can only add positions, and coverage may then include a position whose cells were all overwritten with fill. Compaction MAY recompute it exactly.

**Placement.** At each commit, writers SHOULD write immediately before the FOOT record, in this order, the index pages the commit changed, then the **open block**: every other BLOB that opening the file needs, which is the axis values, catalog, coverage and page directories of every array. The trailer records where the open block starts (§2.1). The open block includes fresh copies of axis values written earlier. Earlier SCHM records keep pointing at the earlier copies. Index pages a commit didn't change stay where they were written. A copy compaction (§4.3) SHOULD write all of the file's index pages before the open block, contiguously: array by array, level by level, and within a level entry chunk by entry chunk, each chunk index page followed by its slice index page. A read that needs the pages of many entries, such as a time series across an ensemble, then fetches them with one request (§6.1). A tail rewrite keeps the order for what it writes. A remote reader can then open a file with one read of its last few hundred kilobytes, and with two whatever the size of the open block (§6.1). The grid is the exception: an embedded grid's BLOBs and a cell subset's `cells` BLOB stay where they were written, before the `GRID` record (§7), and an external grid is a separate file.

### 2.5 Tables

Catalogs, axis values, `CATL` rows, grid cell tables, the collection index and every auxiliary BLOB (below) are columnar **tables**. They use gulfo's own encoding, built from the chunk codecs (§5), so a reader needs no Parquet or Arrow library. A table payload (the whole payload of a table BLOB, or the rest of a `CATL` payload) is:

| Size | Field |
|---|---|
| 4 | `u32` header length `h` |
| h | zstd frame holding the UTF-8 JSON header |
| … | the parts of every column, in column order |

```jsonc
{"rows": 4,
 "columns": [{"name": "run_id", "type": "int64", "parts": [[12, [{"name": "delta", "axis": 0}, {"name": "pcodec", "level": 8}]]]},
             {"name": "label", "type": "string", "nulls": true,
              "parts": [[9, [{"name": "bytes"}, {"name": "zstd", "level": 9}]], [14, ...], [20, ...]]}]}
```

Each part is a 1-D array encoded with a pipeline (§5) and stored as `[byte length, pipeline]`. Its element count isn't stored; it follows from the group's row count and the parts before it. A part with 0 elements has length 0 and pipeline `[bytes]`. A column MAY have `attrs` (§2.7), such as a catalog column's `description` and `units`.

**Row groups.** A header MAY have `"group_rows": B`, an integer with `0 < B < rows`. The rows are then split into groups of `B` (the last one holds the rest), and each column's `parts` list holds the parts of group 0, then those of group 1, and so on, each group's parts encoding just its rows. Every group has the same parts (a column with `"nulls": true` has a validity part in every group). Without `group_rows` the table is one group of `rows` rows. A column's bytes are still contiguous, and so are each group's within it, so a reader can fetch some groups of some columns. Writers use groups only for large tables that readers query in parts, such as the cells tables of large grids (§3.2).

**Column statistics.** A column MAY have `"stats": {"min": [...], "max": [...]}`, with one value per row group (one in all for a table without groups): the smallest and largest of the group's non-null values, NaN excluded and -0 ordered before +0, or `null` when there are none. Values are written as `fill_value` is (§2.4) for numeric and `bool` columns, as their integer values for date, time, timestamp and duration columns, and as JSON strings, compared by their UTF-8 bytes, for `string` columns; other columns have no statistics. A reader looking for rows in a range of values fetches only the groups whose range can meet it. The spatial index and id index of irregular grids (§3.2) work this way, and so can lookups in large catalogs.

The parts of a group are, in order:

1. **validity**, only when `"nulls": true`: a `uint8` bit array of one bit per row of the group, 1 = valid, most significant bit first, padded with zeros to a whole byte (like the mask of `decimal` in §5);
2. the **values** for the column's type:
   - `bool`: `uint8` 0 or 1, one per row;
   - `int8` … `int64`, `uint8` … `uint64`, `float32`, `float64`: one value per row;
   - `date32`: `int32` days since 1970-01-01;
   - `timestamp[u]`, `duration[u]` with unit `u` in `s`, `ms`, `us`, `ns`: `int64` counts of the unit since 1970-01-01T00:00:00 UTC (timestamps) or of elapsed time. A timestamp column MAY have a `"tz"` key with an IANA zone name or offset, for display only;
   - `string` (UTF-8), `binary`: `int32` byte lengths, one per row, then the `uint8` bytes of all rows concatenated;
   - `list<T>`: `int32` lengths, one per row, then the parts of the child values of type `T` (with as many elements as the lengths sum to; `T` may itself be a list);
   - `null`: no parts.

Null rows still have a value slot, which holds 0, an empty string or an empty list. Nulls are only allowed at the top level of a column: list elements can't be null. Floats are stored bit-exactly, so NaN and -0.0 are kept.

A header MAY have `requires` (§2.6). A reader skips a column of a type it doesn't recognize.

Writers choose each part's pipeline. Writers SHOULD normalize types with the same content onto the types above: dictionary-encoded columns to their value type, large or view strings, binaries and lists to `string`, `binary` and `list`.

> **Reference writer.** It tries `[delta(axis 0), pcodec]`, `[pcodec]`, `[decimal, pcodec]` (floats with a decimal exponent), `[bytes, shuffle, zstd]` and `[bytes, zstd]` for each part and keeps the smallest, and uses `[bytes, zstd]` for 1-byte parts.

Because part sizes are in the header, a reader can fetch a subset of columns (and of row groups) with two range reads: the start of the payload (header), then those byte ranges. Such a partial read doesn't check the record's CRC, which covers the whole payload.

**Auxiliary tables.** The BLOBs that hold a file's masks, maps and indexes are tables with these columns, none of which has nulls except the statistics columns of index pages. Each section defines the order of the rows.

| BLOB | Columns | One row per | § |
|---|---|---|---|
| regular grid `mask` | `bits`: `uint8` | byte of the mask bits | 3.1 |
| `parent` | `parent`: `int32` | cell of the level below | 3.2 |
| `id_index` | `id`: `int64`, `cell`: `int32` | level-0 cell, by id | 3.2 |
| cell subset `cells` | `cell`: `int32` | subset cell | 3.7 |
| zones `pixels` | `pixels`: `int64` | target level-0 cell | 3.8 |
| axis `bounds` | `start`, `end`: the axis's type | axis value | 2.4 |
| `coverage` | `start_0`, `stop_0`, then `start_i`, `stop_i` for each axis: `int64` | box | 2.4 |
| page directory | `chunks_offset`, `chunks_length`, `slices_offset`, `slices_length`, then `n_i` for each axis: `int64` | entry chunk | 4.6 |
| chunk index page | `offset`, `length`: `uint64`; optionally `min`, `max`: the array's dtype, and `valid`: `int64` | chunk | 4.6 |
| slice index page | `chunk_i`, then `start_i`, then `shape_i` for every dimension, then `offset`, `length`: `int64`; optionally `min`, `max` and `valid` as for chunk index pages | slice | 4.6 |

A suffix `_i` stands for one column per dimension `i` in the order of the array's `dims` (§2.4), numbered from 0 for `entry`. Readers find columns by name and MUST reject a table that lacks one of these or gives it another type. They ignore other columns, so a later version can add some. A feature whose columns writers must maintain goes in the `write` list of the array's `requires` (§2.6), since a writer that doesn't know it would rewrite pages without the columns. Writers choose the pipelines as for any table; `delta` and `pcodec` suit the increasing offsets of the indexes. The topology `arcs` BLOB (§3.5) keeps its own layout, since its two arrays have different lengths.

> **Rationale: why not Parquet.** On a synthetic 100,000-cell topology grid (`benchmarks/grid_figures.py`), the level-0 `cells` table is 2.69 MB in this encoding (in row groups of 8,192 cells) against 6.98 MB as Parquet with zstd (5.61 MB with Parquet's byte-stream-split and delta encodings), and the Rust implementation decodes it in about 10 ms, against 11 ms for Parquet with pyarrow. All six levels (0–5) take 3.01 MB against 7.87 MB. Catalogs of a few rows are 280–370 bytes against about 1.5 KB, since Parquet's own metadata dominates. Parquet and Arrow would also be large dependencies for small readers such as WASM builds.

### 2.6 Compatibility and extensions

The format grows by adding JSON keys, record types, codec steps, BLOBs and enumeration values. Most additions are safe for software that doesn't know them to ignore. Some aren't: ignoring them would return wrong values (as a reader that skipped `SLCE` records would), or a writer that doesn't know them would leave them wrong when it modifies the file. These rules say which is which, so that software written for one version handles files written for a later one.

**Versions.** A file's version, `major.minor`, is stored twice: in the header (§2.1) and as `version` in the manifest (§2.4), since a reader that starts at the end of the file (§6.1) may never read the header.

- The **major** version changes only for incompatible changes: to the header, the trailer or the record framing, to how the manifest is encoded, or to the meaning of anything an earlier version defined. Readers MUST reject a file whose major version they don't support, and a file whose header and manifest give different major versions.
- The **minor** version changes when this specification adds something: keys, record types, codec steps, enumeration values or features (below). It records which edition of the specification the writer followed, for information only. Readers MUST NOT reject a file because of its minor version; they rely on `requires` and the required flags instead. A writer puts its own minor version in each manifest it writes, and MAY leave the header's unchanged, so the two can differ: for example, after newer software appends to a file that older software created.
- **Drafts.** While the major version is 0, this specification is a draft. A new minor version MAY make incompatible changes, and readers MAY reject minor versions they don't support. The rules above apply in full from version 1.0.

**Required flags.** The header's required flags (§2.1) are for features of the container that a reader needs before it reads any JSON, such as a change in how records are framed. A reader MUST reject a file with a bit set that it doesn't support. Writers set a bit only in files that use its feature.

**`requires`.** An extensible JSON object MAY have a `requires` key:

```json
"requires": {"read": ["feature_a"], "write": ["feature_b"]}
```

- `read` lists the features a reader MUST support to use the object. A writer MUST support them too.
- `write` lists further features a writer MUST support to modify the file: to append to it, compact it or write a new manifest. A feature belongs here when a reader can ignore it but a writer that ignored it would leave it wrong, for example statistics that an append would make stale.
- Empty lists, and an empty `requires`, are left out.

The extensible objects, and what an unsupported feature in their `requires` blocks:

| Object | Blocks |
|---|---|
| manifest (§2.4) | the file |
| grid definition or reference (§3), in the manifest or a `GRID` record | the file |
| array definition, in the manifest or a `SCHM` record (§7) | that array |
| table header (§2.5) | that table |
| `crosswalk` (§3.8) | the crosswalk |
| `collection` (§8.2) | the collection index |
| library (§8.3) | the library |

A reader that meets an unsupported feature MUST report it by name, and MAY still read what it doesn't block, such as the file's other arrays. Writers list a feature only while the object uses it, so a file that stops using a feature is readable by older software again: a feature needed only while an array has pending slices, for example, is dropped from the array's `requires` when compaction merges them. Features of version 0.1 are never listed.

**Unknown keys.** Readers MUST ignore keys they don't recognize in the extensible objects and the objects inside them, except in pipeline steps (below). Writers MUST carry unknown keys over unchanged when they write a new manifest, `SCHM` or `GRID` record. Every record that an unknown key references (with an `{"offset", "length"}` object, §2.2) is live, and compaction updates the reference when it moves the record (§4.3). An extension that these rules don't keep correct MUST be in `write`: one whose BLOBs reference other records, which compaction can't see, or whose values an append would make stale. Unknown keys at the top level of a grid definition enter its fingerprint (§3.6). Keys inside `attrs` belong to the user and aren't covered by these rules.

**Unknown records.** Readers skip record types they don't recognize (§2.2). Compaction drops records that nothing references (§4.3), so an extension's records MUST be referenced from its keys, or the extension MUST be in `write`. The record types of this specification are four uppercase ASCII letters; an extension's record type MUST contain a lowercase letter.

**Pipeline steps.** A step with a name or a parameter that a reader doesn't recognize is unsupported, since a parameter can change the decoding (as `decimal`'s `mask` does, §5). A reader MUST fail to decode a chunk, slice or table part that uses such a step, and MAY still decode the others. A writer MUST NOT modify an array that has a pipeline with an unsupported step, since merging decodes chunks. Steps therefore never appear in `requires`.

**Enumerations.** Later versions add values to the sets below, such as new grid types or dtypes. Software detects a value it doesn't support by the value itself, so a new value needs no `requires` entry. An unknown value has this effect:

| Value | Defined in | Effect of an unknown value |
|---|---|---|
| grid `type` | §3 | blocks the file |
| `geometry_encoding` | §3.2 | blocks the file |
| array `dtype` | §1.2 | blocks the array |
| `fill_value` string | §2.4 | blocks the array |
| crosswalk `kind` | §3.8 | blocks the crosswalk |
| table column `type`, including timestamp and duration units and list element types | §2.5 | makes the column unreadable; the reader skips its parts, whose byte lengths are in the header |
| overview `method` | §1.6 | none for readers, since overview values are stored; a writer MUST NOT modify the array |
| `codec_selection` | §2.4 | none for readers; a writer MAY choose pipelines any way it likes |
| `order.curve` | §3.3 | none: readers use the order as recorded, and grids are never modified |
| library record `kind` | §8.3 | the client skips the record |

**Names.** Features, keys, codec steps and enumeration values defined by this specification use only `a`–`z`, `0`–`9` and `_`. Extensions put a reverse-DNS prefix on theirs, such as `org.example.chunk_stats`, so they can't collide with each other or with later versions of this specification.

**Features.** The features this specification defines, with the version that added each, the list it goes in and the objects it is allowed in. Everything in version 0.1 is supported by every reader, so none are defined yet.

| Feature | Added in | List | Allowed in | Meaning |
|---|---|---|---|---|
| (none yet) | | | | |

### 2.7 Attributes

`attrs` objects (in the manifest, each array, each axis, and each table column) hold metadata for people and applications. Readers needn't interpret them. The keys below have the meanings given here, adapted from the [CF conventions](https://cfconventions.org) and [STAC](https://stacspec.org). Writers SHOULD use these keys for these things and MUST NOT use them for anything else. Other keys are free for users.

*File* (manifest `attrs`):

| Key | Value |
|---|---|
| `title`, `description` | short title and longer description, plain text |
| `keywords` | list of strings |
| `license` | [SPDX](https://spdx.org/licenses/) license expression, such as `"CC-BY-4.0"` |
| `institution` | who produced the data |
| `attribution` | whom to credit where the data is shown, such as in the corner of a map (see below) |
| `source` | how it was produced: model name and version, or instrument |
| `history` | list of processing steps, oldest first, one string each |
| `references` | list of citations or URLs that describe the data or the method |

*Array* (array `attrs`):

| Key | Value |
|---|---|
| `long_name` | descriptive name, such as `"Daily mean salinity"` |
| `units` | units of the values as a [UDUNITS-2](https://docs.unidata.ucar.edu/udunits/current/) string, as in CF (`"m"`, `"kg m-2 s-1"`, `"1"` for dimensionless) |
| `standard_name` | a [CF standard name](https://cfconventions.org/Data/cf-standard-names/current/build/cf-standard-name-table.html) |
| `cell_methods` | how each value summarizes its cell and axis interval, in CF syntax with axis names, such as `"calendar_year: maximum"` or `"cell: mean"` |
| `valid_min`, `valid_max` | the range of meaningful values |
| `categories` | for categorical arrays, the legend: a list of `{"value", "label"}` objects, optionally with `description` and `color` (`"#rrggbb"`), in display order |
| `attribution` | whom to credit for this array, in place of the file's `attribution` |
| `vertical_crs` | for heights, depths and stages: the vertical CRS or datum of the values, in the form of `crs` (§3) |
| `dimensions` | for selection interfaces: the catalog columns and axes in the order a user chooses them, with display names and value labels (§2.8) |
| `default` | for selection interfaces: the selection shown first, an object from catalog column and axis names to values (§2.8) |
| `style` | default symbology for continuous values (§2.8) |
| `styles` | other styles a client can offer, by name (§2.8) |
| `display` | the units to show the values in, if not those they're stored in (§2.8) |

An `attribution` is a string, or an object with `text` and optionally `url`, a web page to link the text to, or a list of these. The text is plain, not HTML, and short enough for the edge of a map: a full citation goes in `references`. Applications that show the data on a map SHOULD show it there. They MUST NOT link to a `url` that isn't an `http` or `https` one. For example:

```json
{"attribution": {"text": "Example Geological Survey", "url": "https://doi.org/10.1234/example"}}
```

*Axis* (the `attrs` of an entry in an array's `axes`, §2.4):

| Key | Value |
|---|---|
| `long_name`, `units`, `standard_name` | as for arrays |
| `calendar` | a CF calendar (`"standard"`, `"noleap"`, `"360_day"`, …) for a time axis stored as integer offsets |
| `positive` | `"up"` or `"down"`, for vertical axes |

A time axis on a calendar that `date32` and timestamps can't represent (models often use `noleap` or `360_day`) stores integer offsets with `units` in CF form (`"days since 2000-01-01"`) and a `calendar`.

*Table column* (the `attrs` of a column in a table header, §2.5, such as a catalog column): `description`, `units` and `long_name` (a short display name).

*File* `attrs` MAY also have `facets`, which classify the file among the datasets of a library (§8.3).

### 2.8 Display metadata

These array `attrs` let a client present an array as a series of choices, one per catalog column and axis, and draw the selected map with a default legend. Readers needn't interpret them, and they never change what is read.

**Dimensions.** `dimensions` is a list with one item per catalog column or axis that a client asks for, in the order it asks. An item is the column's or axis's name, or an object with `name` and optionally:

- `long_name`: the display name. Without one, a client uses the `long_name` in the axis's or catalog column's `attrs`, else the name;
- `description`: longer help text;
- `labels`: a list of `{"value", "label"}` objects, optionally with `description` and `group`, in display order. `group` is a heading a client MAY show the value under, with the other values of that group; groups are shown in the order they first occur, and values without one come first. `value` is written as catalog values are in a library (§8.3): numbers for numeric and boolean values, strings for strings, and ISO 8601 strings for dates and timestamps. A client shows `label` in place of the value. Values without a label are shown as themselves, after the labelled ones, and labels of values that don't occur are ignored.

A client asks for each item in turn, offering the values that occur in the catalog rows matching the choices made so far (for catalog columns), or that the chosen entry has data for at the positions chosen so far (for axes, from its coverage, §2.4). A column or axis left out is not asked for when the choices made so far determine it (a run id that follows from a scenario, say); one left out that still has several possible values is asked for after the listed ones, columns before axes. Without `dimensions`, a client asks for every catalog column in catalog order, then every axis in array order, skipping those with only one possible value.

The display metadata lives in the array's `attrs`, not in the catalog, because the catalog is append-only (§1.3): labels for values added later, such as new scenarios, are added by updating `dimensions`.

**Default.** `default` is an object from catalog column and axis names to values (written as label values are), giving the selection a client shows first. A client uses as much of it as matches the data, then takes the first available value of each remaining choice.

**Style.** `style` describes a default legend for continuous values; categorical arrays use `categories` (§2.7) instead. It is an object with a `type`:

- `"ramp"`: `"stops"`, a list of at least two `[value, "#rrggbb"]` pairs in increasing order of value, between which colors are interpolated linearly. Values outside the stops take the nearest end color unless `"clip": true`, which leaves them transparent.
- `"classes"`: `"breaks"`, a list of `n + 1` increasing values, and `"colors"`, a list of `n` `"#rrggbb"` colors: class `i` holds the values `v` with `breaks[i] ≤ v < breaks[i+1]`, the last class also holding `breaks[n]`. An optional `"labels"` gives `n` legend labels. Values outside every class are transparent.

- `"stretch"`: `"colors"`, a list of at least two colors spread evenly from `"min"` to `"max"`. A client takes a bound that isn't given from the data: at `"percentiles"`, `[low, high]` with 0 ≤ low < high ≤ 100, of its valid values, or its smallest and largest values without them. Percentiles such as `[2, 98]` keep a few extreme values from compressing the colors of the rest. A client uses its own ramp without `colors`. With `"center"`, the range is widened to be symmetric about that value, as for differences. Values outside the range take the nearest end color.

In `styles` only, a fourth type is allowed:

- `"categories"`: `"categories"`, a list like the attribute of that name (§2.7), with a `label` and `color` each MAY leave out. A label left out is that of the same value in the array's own `categories`.

All MAY have `"opacity"` (from 0 to 1, default 1). Colors MAY be `"#rrggbbaa"`. Missing values are never drawn.

**Other styles.** `styles` is an object from names to styles that a client MAY offer besides the array's own, for any array, categorical ones too. Each is an object as `style` is, optionally with a `"title"` to show in place of the name:

```json
"styles": {
  "change": {"title": "Loss and gain", "type": "stretch", "colors": ["#d53e4f", "#ffffff", "#3288bd"], "center": 0}
}
```

`"default"`, in any case, is reserved for the array's own style. Names MUST NOT be empty, start or end with a space, or start with `{`, and SHOULD NOT hold a comma, which separates names in WMS requests. A client leaves out a style that breaks these rules.

**Units.** `display` gives the units a client shows the values in, when they aren't the `units` the values are stored in: heights stored as whole millimetres, say, that people read in metres. It is an object with, optionally:

- `units`: the units shown, as text for people to read. Unlike `units`, it needn't be a UDUNITS-2 string: `"ppt"` for `1e-3`, say, or `"m above datum"`. Without it, they are the array's `units`;
- `scale`: a positive number to multiply a stored value by for the value shown. The default is 1;
- `decimals`: how many decimals to show, from 0 to 12. Without it, a client chooses.

For example, `"units": "mm", "display": {"units": "m", "scale": 0.001, "decimals": 2}` shows 1234 as 1.23 m. It applies to what people read: legends, titles and the value at a point. Reads give the values as stored, and the other attributes are in the stored units: `valid_min`, `valid_max` and the values in `style` and `styles`. Labels in styles are shown as they are, so they are written in the units shown. A client ignores a `display` that breaks these rules, and any on a categorical array.

---

## 3. Grid definition

**CRS.** `crs` is the CRS of the grid's coordinates, in one of two forms. A CRS that an authority defines is the string `AUTHORITY:CODE`, with the authority in upper case and no spaces, such as `"EPSG:32615"`, and writers MUST use this form for such a CRS. Any other CRS, such as a model's local projection, is a [PROJJSON](https://proj.org/specifications/projjson.html) object. Two grids are in the same CRS (§3.8) when their `crs` values are equal: the same string, or PROJJSON objects with the same canonical JSON (§3.6). A grid MAY also have `crs_epoch`, the coordinate epoch of a dynamic CRS as a decimal year (for example `2024.5`).

**Edges.** The edges of cells are straight lines in the CRS's coordinates (planar), also when the CRS is geographic: an edge between two longitude–latitude vertices is a straight line in longitude and latitude, not a great-circle arc. Point-in-polygon tests, overlay areas (§3.8) and cell areas use planar geometry.

**Areas.** Every area in the format is planar and in the CRS's units squared: the `area` of irregular cells (§3.2), the pixel area `|a·e − b·d|` of regular grids, and the areas of crosswalk pairs (§3.8). Overviews (§1.6) and projection (§3.9) weight by these areas, or, for regular overviews, weight pixels equally. In a geographic CRS they are square degrees, and the true area of a square degree shrinks with the cosine of the latitude, so area-weighted results there are biased toward high latitudes: the top overview level of a global longitude–latitude raster is the plain mean of its pixels, not the area-weighted mean. Writers SHOULD use a projected CRS for data whose overviews or projections are area-weighted (`mean`, `sum`, `mode`), preferably an equal-area one for continental or global extents, and MAY warn when they compute such overviews or crosswalks on a geographic grid.

### 3.1 Regular

```json
{
  "type": "regular",
  "crs": "EPSG:32615",
  "transform": [100.0, 0.0, 500000.0, 0.0, -100.0, 3260000.0],
  "shape": [600, 1000],
  "mask": {"offset": ..., "length": ...} | null,
  "fingerprint": "gulfo1-sha256:..."
}
```

`transform` is the GDAL-style affine `[a, b, c, d, e, f]`, which maps (col, row) to (x, y) as `x = a·col + b·row + c`, `y = d·col + e·row + f`, at the cell's upper-left corner. `mask` is a table BLOB (§2.5) whose `bits` column holds the level-0 mask as a bit array, where 1 means the cell exists: one bit per cell in row-major order, most significant bit first, as one stream padded with zeros to a whole byte (rows aren't padded). Masks for overview levels are derived: a cell exists if any of its children exists. A grid in which every cell exists has `"mask": null`; writers MUST NOT write a mask of all ones.

### 3.2 Irregular

```json
{
  "type": "irregular",
  "crs": "EPSG:32615",
  "geometry_encoding": "topology",
  "topology": {"quantum": 0.01, "origin": [499947.9, 3199948.69]},
  "count": 100000,
  "bbox": [499950.0, 3199950.0, 560020.0, 3260040.0],
  "cells": {"offset": ..., "length": ...},
  "arcs": {"offset": ..., "length": ...},
  "id_index": {"offset": ..., "length": ...},
  "order": {"curve": "hilbert", "bits": 16, "bounds": [x0, y0, x1, y1]},
  "levels": [
    {"count": 9267, "parent": {"offset": ..., "length": ...},
     "cells": {"offset": ..., "length": ...}, "arcs": {"offset": ..., "length": ...}},
    ...
  ],
  "fingerprint": "gulfo1-sha256:..."
}
```

`cells` (for level 0 and for each overview level) is a table BLOB (§2.5) in storage order with these columns:

| Column | Type | Notes |
|---|---|---|
| `id` | int64 | stable cell id (level 0), or the storage index (overview levels) |
| `faces` | list<list<list<int32>>> | `topology` only: polygons → rings → signed arc references (§3.5); null for cells with no geometry |
| `geometry` | binary (WKB) | `polygons` only (ISO WKB, no SRID, little-endian; the CRS is the grid's); null for cells with no geometry |
| `area` | float64 | used for area-weighted aggregation |
| `x`, `y` | float64 | representative point (inside the polygon); with `topology`, writers SHOULD put it on the quantum grid where that keeps it inside |
| `xmin`, `ymin`, `xmax`, `ymax` | float64 | bounding box, used for spatial queries |

A `cells` table MAY have further columns of attributes, such as zone names or basin codes. Readers ignore those they don't use, and they aren't part of the grid's identity (§3.6): two files of the same grid MAY carry different attributes, and correcting one doesn't change the fingerprint, so data on the grid stays valid. Values that vary by scenario or time belong in arrays.

With `topology`, the bounds lie on the quantum grid, and so does the representative point when the writer follows the advice above. The `decimal` filter (§5) then stores these columns as small integers.

> **Rationale.** On the synthetic 100,000-cell grid, snapping the representative point took `x` and `y` from 0.80 MB to 0.41 MB, and the level-0 table from 3.08 MB to 2.69 MB. Integer columns would save under 0.1% more, so the columns stay float64.

With `topology`, `arcs` (per level) is a BLOB of the arcs that `faces` refer to (§3.5). The `polygons` encoding has no `arcs` and stores each cell's polygon independently; it is for grids that aren't valid coverages.

`bbox` is `[xmin, ymin, xmax, ymax]` over the bounding boxes of the level-0 cells, so a client can place the grid without reading its tables. Writers MUST write it.

**Spatial index.** A `cells` table with row groups (§2.5) MUST have column statistics for `xmin`, `ymin`, `xmax` and `ymax`. A group's box is then the smallest `xmin` and `ymin` and the largest `xmax` and `ymax` of its cells, and is null for a group whose cells all lack geometry. Because storage order follows a Hilbert curve (§3.3), the boxes are compact, and together they act as a one-level packed R-tree. A reader finds the cells intersecting a box by testing the group boxes in the table header, then fetching only the hit groups' `xmin`…`ymax` columns (and any other columns it needs for those cells, such as `id` or `geometry`). The topology `arcs` aren't grouped: a reader that draws cells decodes a level's arcs whole, and draws large areas from an overview level.

> **Reference writer.** It uses groups of 8,192 cells. On the synthetic 100,000-cell topology grid (`benchmarks/grid_figures.py`), a 2 km box query that finds 48 cells and their ids needs 172 kB (the table header, then the bounds and `id` columns of the groups whose boxes meet the query), against 1,028 kB without groups, and the cells tables of all levels grow from 2.99 MB to 3.01 MB. Groups of 4,096 cells need 132 kB for 3.08 MB; groups of 16,384 need 509 kB for 3.00 MB.

**Id index.** Mapping an id to its cell otherwise means reading the whole level-0 `id` column, which for a grid of millions of cells is a large first read for a remote client that wants a few cells. A grid MAY have an `id_index` (level 0 only), and writers SHOULD write one when the level-0 `cells` table has row groups. `id_index` is a table BLOB (§2.5) of every level-0 cell sorted by id, with columns `id` (`int64`) and `cell` (`int32`, the storage index), in row groups, with column statistics for `id`. A reader finds an id's group by binary search in the groups' ranges in the table header, then fetches only that group.

`parent` is a table BLOB (§2.5) with one row per cell of the level below, in storage order, whose `parent` column gives the parent's storage index in this level. A value of `-1` means the cell has no parent; level-0 cells without geometry are like this. Every cell of level 1 or above has a parent at the next level.

### 3.3 Storage order

Writers MUST order irregular cells by the Hilbert index (order `bits`, from 1 to 31, so the index fits in 62 bits) of each cell's representative point, scaled into the square `bounds`. Ties are broken by id. Cells without geometry go last, ordered by id. Grids of many small cells SHOULD use more `bits` than the reference writer's 16, which give 65,536 positions per axis, so that few cells share a Hilbert index.

**Size limits.** Storage indexes are `int32` wherever they are stored (`parent` maps, cell subsets, id indexes, crosswalk pairs and zones arrays), so each level of an irregular grid has fewer than 2^31 cells. A `zones` crosswalk (§3.8) is limited by its target grid only: its raster may be of any size. Regular grids and arrays are limited only by the `u32` chunk coordinates and 64-bit offsets and counts. Readers rely only on the order as recorded; they never recompute it.

### 3.4 Overview hierarchy of irregular grids

Writers MAY use any nesting `parent` maps, and MAY generalize the geometry of overview cells in any way. The geometry of an overview cell is for **display**; the `area` column always holds the **exact sum of child areas**, so area-weighted aggregation does not depend on how the geometry was generalized. With `topology`, each overview level is a coverage too (§3.5), so it tiles exactly with no gaps or overlaps. With `polygons`, overview cells MAY overlap slightly and need not tile exactly. An overview cell whose generalized geometry vanishes (all its parts were slivers) has null geometry but keeps its area.

> **Reference writer.** It builds a **Hilbert quadtree hierarchy**: the cells of level `k` are the distinct values of `hilbert_index >> (2·s_k)`. Each shift `s_k` is the smallest one larger than `s_{k-1}` that reduces the cell count by at least a factor of 3. This has two useful properties:
>
> - children of a parent are **contiguous** in storage order, so aggregation is a segmented reduction and an overview chunk maps to a contiguous range of level-0 chunks;
> - overview cells are compact quadtree regions, so they form natural display tiles.
>
> *Topology grids.* For each level, it:
>
> 1. dissolves each parent's children with a coverage union (taken from the previous level's generalized, unsimplified geometry);
> 2. drops polygon parts and holes smaller than 1/400 of the level's mean cell area;
> 3. runs a coverage clean with gap width `2·tol`, which gives the dropped areas to the neighbour with the longest shared border;
> 4. runs a coverage simplification with tolerance `tol = sqrt(mean cell area) / 50`, which simplifies each shared boundary once, so neighbours stay matched.
>
> On the synthetic 100,000-polygon grid this gives valid coverages at all six levels (0–5). The top level has 40 cells, 3,105 vertices and 1.3% area displacement (the area of the symmetric difference from the union of the cell's level-0 cells).
>
> *Polygon grids.* It takes the union of its children's geometry, applies a morphological closing (buffer by `+tol` then `-tol`) and simplifies with tolerance `tol = sqrt(mean cell area at that level) / 50`. The closing removes slivers, small parts and holes, which otherwise dominate the vertex count of coarse levels. On the same grid it cut the five overview levels from 3.35 MB to 2.56 MB, and the 40-cell top level from 0.41 MB to 0.02 MB.

### 3.5 Topology encoding

A **coverage** is a set of polygons that don't overlap and whose shared boundaries have identical vertices (GEOS `CoverageValidator`). The `topology` encoding stores a coverage's boundaries once each, as in TopoJSON:

- **Quantization.** Coordinates are integers `n` in units of `quantum`, relative to `origin`: `x = (round(origin_x / quantum) + n) · quantum`. When `quantum` is `10^-d`, decoders MUST compute `(round(origin/quantum) + n) / 10^d` in float64. That is the double nearest the decimal value, so coordinates that came from text with `d` decimals round-trip bit for bit. Writers choose `quantum` as the input's decimal precision (for example 0.0001 m), which makes the encoding **lossless**.
- **Arcs.** The boundary is split into arcs at **nodes**: vertices where three or more boundary edges meet, or where the pair of cells on either side of the boundary changes. A ring with no node is a single closed arc. The `arcs` BLOB is `u64 n_arcs`, `u64 n_vertices`, `u64 len(L)`, then `L` (the vertex count of each arc, as `int64` encoded with the pipeline `[pcodec]`), then `C` (all arc vertices concatenated, as a `(2, n_vertices)` `int64` array, x row then y row, encoded with `[delta(axis 1), pcodec]`). Codec steps are as in §5.
- **Faces.** A cell's `faces` value lists its polygons, each a list of rings (exterior first, then holes), and each ring a list of arc references. Reference `i ≥ 0` means arc `i` forward; `i < 0` means arc `~i` (`-i-1`) reversed. A ring is the concatenation of its arcs, with each arc's last vertex dropped (it is the next arc's first) and the ring closed at the end. Exteriors are counter-clockwise and holes clockwise.

**Cleaning.** Polygon layers are often *not* valid coverages: editing leaves cells slightly out of line with their neighbours, and slivers overlapping them. Making them valid is a **preprocessing** step done before the dataset is created, and its output becomes the canonical grid.

> **Reference writer.** Its `clean_coverage` runs GEOS `CoverageCleaner`, which gives overlaps and narrow gaps to the neighbour with the longest shared border, then snaps to `quantum`. In a synthetic test, the 100,000-polygon grid with 0.5% of its cells shifted by 5–50 cm and 100 slivers of under 1 m² added has 2,224 cells with mismatched edges. Cleaning leaves the boundaries of over 95% of the cells unchanged. The 100 slivers (0.04–0.92 m²) vanish; vanished cells are kept as cells with no geometry, so their ids stay valid.

> **Rationale: sizes.** Shared boundaries are stored once (here 2.23 million vertices against 3.95 million in independent polygons), and integer deltas compress well. On the synthetic 100,000-cell grid (levels 0–5) the grid file shrinks from 24.0 MB with `polygons` to 11.7 MB; level-0 arcs are 7.1 MB, about 3.2 bytes per vertex. A synthetic 2,000-cell grid shrinks from 2.85 MB to 0.92 MB. Decoding all of the larger grid's level 0 to shapely takes about 0.4 s.

### 3.6 Fingerprint

The writer computes the fingerprint and stores it in the grid definition's `fingerprint` field. Readers compare it as an opaque string and needn't recompute it; one that doesn't trust the grid's source MAY (§6.3).

**What it identifies.** The fingerprint covers what data on the grid depends on: the cells, their order, their geometry and area, and the overview hierarchy. It doesn't cover how the grid is encoded: the compressor, pipelines and row groups, the geometry encoding (`topology` or `polygons`), the quantization origin, or how a topology splits and numbers its arcs. Nor does it cover what a writer derives for display or search: representative points, bounding boxes, spatial and id indexes, and the geometry of overview cells (§3.4). So a grid keeps its fingerprint when it is re-encoded in any of these ways, by any implementation: two grids with the same fingerprint have the same cells in the same storage order, the same level-0 geometry and the same areas and parent maps, and data written on one is valid on the other. The converse doesn't hold for irregular grids: building a grid again from the same source data, with another implementation or another version of a geometry library, can give other representative points (so another storage order), other areas or another hierarchy, and so another grid.

**Scheme.** A fingerprint is `<scheme>:<hex digest>`. This specification defines the scheme `gulfo1-sha256`, a SHA-256 digest of the inputs below. A later version that changes the inputs defines a new scheme rather than changing this one. Grids are never modified, so a grid keeps the scheme it was written with, and references compare the whole string. Writers MUST compute fingerprints of new grids with a scheme of this specification.

- *Regular:* the digest of the canonical JSON of the definition without `fingerprint`, with `mask` given as the hex SHA-256 of the mask's `bits` column (§3.1), or `null`.
- *Irregular:* the digest of the canonical JSON of `{"def": D, "counts": C, "digests": H}`:
  - `D` is the definition without `bbox`, `cells`, `arcs`, `id_index`, `levels`, `count`, `geometry_encoding`, `topology`, `order` and `fingerprint`: its `type`, its `crs` and any top-level keys an extension added (§2.6).
  - `C` is the list of cell counts, level 0 first.
  - `H` is a list of hex SHA-256 digests: of the level-0 `id` column, the level-0 `area` column and the level-0 geometry (below), then, for each overview level, of its `parent` column and its `area` column. A column's digest is taken over its values as little-endian bytes, without any header.

**Geometry digest.** The geometry digest is the SHA-256 of the level-0 cells' geometry in a canonical form, which is the same whatever encoding or arcs the grid uses. The coordinates are the decoded float64 values (§3.5), with -0.0 replaced by +0.0. Each cell's polygons are put in canonical form:

1. Each ring loses its closing vertex and any vertex equal to the one before it.
2. Exterior rings are made counter-clockwise and holes clockwise, by the sign of the shoelace area computed in float64, reversing rings as needed.
3. Each ring is rotated to the rotation whose vertex sequence is lexicographically smallest, comparing vertices by x, then y.
4. Each polygon's holes are sorted by their vertex sequences, and the cell's polygons by the vertex sequences of their exterior rings, in the same lexicographic order.

The digest input is, for each level-0 cell in storage order, a `u32` polygon count (`0xFFFFFFFF` for a cell without geometry), then for each polygon a `u32` ring count, then for each ring a `u32` vertex count and the vertices as `float64` x, y pairs, all little-endian.

**Canonical JSON** is [RFC 8785](https://www.rfc-editor.org/rfc/rfc8785) (JCS), applied after replacing non-finite floats with the strings `"NaN"`, `"Infinity"` and `"-Infinity"`: keys sorted by UTF-16 code units, no whitespace, UTF-8, strings escaping only `"`, `\` and control characters, and numbers as ECMAScript writes them. Integers in a definition MUST be at most 2^53 in magnitude. Two details are easy to get wrong: numbers (`[1e21, 1e-7, -0.0, 0.1, 500000.0]` is written `[1e+21,1e-7,0,0.1,500000]`), and key order, which follows UTF-16, not code points (`{"ﬀ": 1, "😀": 2, "é": 3}` is written with the keys `é`, `😀`, `ﬀ`, in that order).

**Example.** The regular grid

```json
{"type": "regular", "crs": "EPSG:32615", "transform": [100.0, 0.0, 500000.0, 0.0, -100.0, 3260000.0],
 "shape": [600, 1000], "mask": null}
```

has the canonical JSON

```
{"crs":"EPSG:32615","mask":null,"shape":[600,1000],"transform":[100,0,500000,0,-100,3260000],"type":"regular"}
```

and the fingerprint `gulfo1-sha256:d03b987efa4021befd6fffc6214a414ad08e57c59f87a935d454c1805e76ce22`. The `conformance/` directory has fingerprint vectors for masked regular grids and for irregular grids with both geometry encodings.

### 3.7 Grid references

A manifest `grid` entry without `type` is a reference to an external grid (§1.5):

```json
"grid": {"fingerprint": "gulfo1-sha256:...", "count": 40, "cells": {"offset": 64, "length": 92}}
```

- `fingerprint` is the referenced grid's (§3.6).
- `cells` (optional, irregular grids only) makes the file a cell subset. It points to a table BLOB (§2.5) whose `cell` column holds level-0 storage indexes into the grid, strictly increasing; `count` is how many. Readers MUST reject a subset whose indexes aren't strictly increasing or lie outside the grid's level-0 cells, and one whose arrays have overview levels.
- The fingerprint identifies the grid, not the subset: files on different subsets of a grid reference the same fingerprint.

The `GRID` record (§7) holds the same JSON as the manifest entry.

### 3.8 Crosswalk files

A crosswalk file is a Gulfo file whose `grid` is a reference (§3.7) to the crosswalk's source grid, with no cell subset, and whose manifest has a `crosswalk` key. The target grid is referenced by fingerprint in `target`, and readers find it as they find any referenced grid (§1.5). Both grids MUST be in the same CRS. Readers MUST check both fingerprints, and MUST reject a crosswalk whose kind doesn't match the grid types.

**`overlay`** (irregular → irregular). The file has no arrays.

```json
"crosswalk": {"kind": "overlay", "target": "gulfo1-sha256:...", "count": 1500, "pairs": {"offset": ..., "length": ...}}
```

`pairs` is a table BLOB (§2.5) of `count` rows:

| Column | Type | Notes |
|---|---|---|
| `source` | int32 | level-0 storage index in the source grid |
| `target` | int32 | level-0 storage index in the target grid |
| `area` | float64 | area of the intersection of the two cells' polygons, in CRS units; positive |

Rows are sorted by `source`, then `target`, with no duplicates, so the pairs of a source cell are contiguous. There is a row for every pair of level-0 cells whose polygons, as decoded from the grids, intersect with positive area. Pairs that only touch along a boundary or at a point are left out, as are cells without geometry. Where a source cell lies in the target grid's coverage, its areas sum to the cell's `area`, up to floating-point error. Where it lies partly outside, they sum to less.

**`zones`** (regular → irregular). The file has one array, named by `array`: `int32`, fill value `-1`, one entry and no axes, with either no overview levels or `nearest` overviews (§1.6). Its catalog has one row (the reference writer stores the target fingerprint in a `target` column).

```json
"crosswalk": {"kind": "zones", "target": "gulfo1-sha256:...", "array": "zone", "pixels": {"offset": ..., "length": ...}}
```

- The array's value at a pixel is the level-0 storage index of the target cell whose polygon holds the pixel's centre, boundary included. If several do (on a shared edge, or where polygons overlap), the value is the lowest of their storage indexes. If none does, or the pixel is masked out, it is `-1`. Partly covered pixels are not split: a pixel belongs whole to one cell or to none.
- `pixels` is a table BLOB (§2.5) with one row per target level-0 cell, in storage order, whose `pixels` column says how many pixels have that cell's index.
- Writers SHOULD use the chunk shape of the data the crosswalk will be used with (its last two `chunks`), so a reader can pair chunk *k* of the zones with chunk *k* of the data.
- `nearest` overviews give, at each overview pixel, the zone of the level-0 pixel it samples, so a reader projecting onto overview pixels can read them instead of sampling level 0. Every other use reads level 0.

A pixel-to-cell `overlay` would hold exact partial areas, but it would need a row per pixel. As a raster, the zones compress like any categorical map, and a reader reads them chunk by chunk with the data.

**`resample`** (regular → regular). Not stored. Both grids MUST be in the same CRS and unrotated (`b` = `d` = 0 in the transform). Pixel column `j` of a grid covers the interval between `c + a·j` and `c + a·(j + 1)` along x, and row `i` the interval between `f + e·i` and `f + e·(i + 1)` along y. A source pixel and a target pixel form a pair when their x intervals overlap with positive length and so do their y intervals. The pair's area is the product of the two overlap lengths, computed in float64. Masks don't remove pairs. Masked pixels are missing values on the source side (§3.9), and the target fill value on the target side. When one grid's pixels are whole blocks of the other's and the grids are aligned, each pair is a whole pixel of the finer grid, so a mean is a plain block mean.

### 3.9 Projection

Projecting values from the source grid to the target grid computes, for each target cell `t`, a summary of the valid source values `v_s` paired with it. A value is **valid** if it isn't the fill value, isn't NaN and isn't at a masked-out pixel. Over the pairs `(s, t, a)` with a valid `v_s`, with `A_s` the area of source cell `s`:

| Method | Result |
|---|---|
| `mean` | `Σ a·v_s / Σ a`: the mean over the part of `t` that valid sources cover, taking each source value as uniform over its cell |
| `sum` | `Σ (a / A_s)·v_s`: each source total is split among targets by area, so the target totals add up to the source totals that the target grid covers |
| `min`, `max` | the smallest or largest `v_s` |
| `count` | the number of pairs |
| `mode` | the value with the largest total `a`; ties go to the smallest value |

A target cell with no such pair gets the fill value (`count` gives 0).

`A_s` is the source cell's `area` (§3.2) for irregular grids, `|a·e − b·d|` for regular grids (§3), and, for the cells of a `zones` crosswalk used in reverse, `pixels × |a·e − b·d|`. With that last rule, a reverse `sum` gives each pixel an equal share of its cell's total, and a reverse `mean`, `min`, `max` or `mode` gives each pixel its cell's value. For the zones in the forward direction every pair has the same area, so `mean` is the plain mean of the cell's pixels.

These are the same rules as the overview methods of irregular grids (§1.6), with pairs in place of the parent map: a crosswalk in which every source cell has one target, and the whole of its area, is a parent map. Projection is a reader operation: the format stores pairs, not projected values. A projected result is ordinary data on the target grid, and can be written to a Gulfo file like any other.

---

## 4. Arrays

### 4.1 Chunk grid

`chunks` gives the chunk shape for every dimension. Chunk `(c0, c1, …)` covers indexes `[ci·chunks[i], min((ci+1)·chunks[i], shape[i]))` on the spatial axes, and `[ci·chunks[i], (ci+1)·chunks[i])` on the entry axis and the named axes (§2.3). Overview level `k` uses the same chunk shape over that level's spatial shape.

**Guidance:** for an ensemble read both as maps and as time series, choose chunks that hold a long run of time steps (all of a short categorical axis) and a moderate spatial block. For example, `(1, 366, 256)` for daily data on 2,000 polygons, `(1, 5, 6, 8192)` for five asset types × six decades on 100,000 polygons, or `(1, 13, 256, 256)` for annual rasters. Aim for 0.5–8 MB per uncompressed chunk.

**Chunk depth.** Deeper chunks (more entries or time steps per chunk) compress somewhat better and need fewer records per time-series read. They cost more in other ways:

- *Shared entry chunks.* Compaction rewrites everything from the first chunk that changed (§4.3), so when runs share an entry chunk, compacting after each run rewrites the earlier runs too. In a synthetic benchmark (README), four daily runs in one entry chunk saved about 1% of the final size, but the fourth compaction rewrote the whole file instead of a quarter of it. Make the entry chunk no larger than the set of runs that finish together.
- *Long time chunks.* Writes that fill part of a chunk are stored as slices until compaction (§4.2), so the time chunk can be much longer than a typical delivery. Until then, reading the chunk costs one more record per slice, and the file is larger, because slices use a fast pipeline. Compaction decodes and re-encodes each chunk with slices, so its cost grows with the chunk size.

Compact a file (with merging) before publishing it.

### 4.2 Appending

A file grows in three ways:

- **New entries** are appended along the entry axis.
- **New positions for existing entries** (the common case: a run's later years arrive later) are written into the declared axes as a region write. The array's coverage (§2.4) is updated for the positions written.
- **Extending an axis** itself (rare; time periods are normally fixed per plan) writes a new axis-values BLOB and, in stream order, a new `SCHM` for the same array id (§7). New values of a sorted axis MUST be greater than the last; new values of an unsorted axis MUST be unique. Existing chunks stay valid because axis chunks are always full size.

In every case the writer:

1. writes the new data at the end of the file, chunk by chunk:
   - where it covers a whole chunk, as a `CHNK` record. The chunk's pending slices and any earlier `CHNK` become unreferenced. A write covers a chunk if it reaches the current entry count or axis length along any dimension where the chunk extends past it: those positions can only hold the fill value, so the writer pads the block with fill to the full chunk size (§2.3). Writing all of an array's data at once therefore leaves nothing to compact;
   - where it covers part of a chunk, as a `SLCE` record holding just that part (§2.3), without reading the chunk. Writers SHOULD use a fast pipeline for slices; the reference writer uses the first of the array's pipelines that applies;
2. recomputes overviews for the positions written: as overview slices where they cover part of an overview chunk, as `CHNK` records where they cover all of it;
3. writes new index pages for the entry chunks it changed, new page directories, catalog, coverage and (if changed) axis BLOBs, then a new `FOOT` record and trailer;
4. updates the header's footer pointer last.

So a run written one time step per session costs about one time step of writing per session. Slices are kept even once they cover their chunk: merging during the run would write each chunk twice and leave the slices as dead space. Compaction merges them (§4.3), so each chunk is fully encoded once, normally when the run is complete. Writers MAY encode chunks and slices in parallel.

Unreferenced records (replaced chunks and slices, old metadata) are dead space, reclaimed by compaction (§4.3), normally once a run is complete.

### 4.3 Compaction

A record is **live** if the current manifest references it (BLOBs, including those referenced from keys the writer doesn't recognize (§2.6), index pages through the page directories, chunks through the chunk index, slices through the slice index) or if it is a stream-order `GRID`, `SCHM` or `CATL` record. Everything else (superseded chunks and slices, old footers, old index pages, directories, catalog and coverage BLOBs) is dead.

Compaction normally also **merges** every chunk that has pending slices: its `CHNK` (if any) and its slices are decoded, combined and written as one `CHNK`, and both count as dead. A compaction in the middle of a run SHOULD merge only **full** chunks: those whose slices together cover the chunk's whole extent (§2.3: spatial edge chunks trimmed to the grid, entry and named-axis chunks at their full size). With writes that append along an axis, a full chunk gets no more slices, so each chunk is still merged once, while chunks still filling keep their slices. The reference writer does this for automatic compaction (`merge="full"`). Two ways to compact:

- **Copy.** Write every live record to a new file, with the index pages placed as §2.4 says, then atomically rename it over the original. Readers that have the old file open keep reading it. The cost is the whole file.
- **Tail rewrite (in place).** Find the first offset `cut` such that the dead bytes before it are within a slack (the reference writer allows 1% of the live bytes), then move `cut` back over any dead records right before it, since reclaiming them rewrites nothing more. Records before `cut` keep their offsets and are not touched. Live records from `cut` onward are rewritten contiguously starting at `cut`, followed by the index pages that changed or were in the tail, a new open block (§2.4), and a new `FOOT` and trailer; references to moved records are remapped. The cost is the tail, not the file.

Since appends only add records at the end, dead space accumulates after the point where the oldest still-changing data was written. Compacting after each run completes leaves earlier runs packed, so the next compaction's tail starts near the beginning of the latest run's data. When an entry chunk is shared by several runs, the tail starts at the first such chunk rewritten.

A tail rewrite modifies bytes that readers may be using, so readers that opened the file before it began MUST NOT be using it (§6.2). For crash safety, the writer first writes the new tail to a **journal** next to the file (`<file>.gulfo-journal`): a 48-byte header (`"GULFJRNL"`, `u64 cut`, `u64` tail length, `u32` CRC-32 of the tail, `u64` footer offset, `u64` footer length, `u32` footer CRC), zero padding up to the first offset ≥ 48 that is congruent to `cut` modulo 4096, then the tail bytes. The padding gives the tail the same alignment within a 4096-byte block in both files, so on filesystems with shared extents (btrfs, XFS) the copy back can be done by reference (`copy_file_range`) instead of by rewriting the bytes. It flushes the journal to stable storage, truncates the file to `cut`, copies the tail into it at `cut`, flushes, updates the header's footer pointer, flushes, and deletes the journal.

A journal whose CRC checks is **complete**: it describes the file after the compaction, whether or not the copy back has finished. One that doesn't check is incomplete, and the file was never modified. Since a complete journal also exists while a compaction is running normally, finding one doesn't mean the writer crashed, so only a writer acts on it:

- A writer holds the write lock (§6.2), so a journal it finds belongs to a compaction that was interrupted. Before using the file, it replays a complete journal (truncate, copy, flush, update the header, flush, delete) and deletes an incomplete one.
- A reader MUST NOT modify the file or the journal. It ignores an incomplete journal. With a complete one, it reads the file as the journal describes it: bytes before `cut` from the file, and the byte at offset `o ≥ cut` from the journal at `d + (o − cut)`, where `d` is where the journal's tail starts; it locates the footer by the journal's footer pointer, not the header. It opens the journal once and keeps it open, so it can go on reading after the writer deletes it (on systems where an open file outlives its deletion). A reader MAY instead report that the file is being compacted and not open it.

Rewritten tails keep stream order: a moved `GRID` follows its BLOBs, each array that had a `SCHM` in the tail gets one `SCHM` with its current definition (after its axis BLOBs) in place of the first, `CATL` records keep their order, and chunks follow level by level and, within a level, entry chunk by entry chunk: chunks in chunk-index order, then merged chunks. The remaining slices come after the chunks of every level, in the same order. Since they are what is still changing, the next compaction's tail can then start after the chunks.

**Chunk order.** Readers find chunks through the index, so within the stream rules (§7) the order of chunk records is free. The order above is **entry-major**, which keeps each entry's chunks together and suits reading a map of one entry. A copy compaction MAY write the chunks **spatial-major** instead: within each level, for each spatial chunk in C order, the chunks of every entry chunk and named-axis chunk, in C order, with merged chunks in their places and the remaining slices after the chunks of every level as above. The chunks that a time series at one place reads across all entries are then adjacent, and a reader merges them into a few requests (§6.1), at the cost of spreading a map of one entry across the level. It suits files that are published and read as ensembles. Chunks written afterwards are appended entry by entry as usual, and a tail rewrite writes its tail entry-major, so a file that still gets changes in early entries loses the benefit there.

Writers MAY compact automatically at the end of a session, merging full chunks only: when the session fills a chunk (its slices now cover it), or when the file is larger than a threshold times its live size. Slices count as live, so with appends the size threshold rarely triggers.

> **Reference writer.** It supports both as options (`merge_full`, `compact_threshold`) but does neither by default.

### 4.4 Fill and mask

When an array has a fill value, writers MUST store it at masked-out cells, which helps compression, and readers return it there whatever is stored. An array without a fill value (`null`, §2.4) stores and returns the values written at masked-out cells, and zero where none were written. A chunk that is entirely fill MAY be omitted. Its index entry is then `(0, 0)`. Other constant chunks are stored; chunk statistics (§4.6) let readers skip fetching them.

### 4.5 Catalog storage

The catalog BLOB is a table (§2.5) whose row order is entry order. Each commit writes the whole catalog again; catalogs are small. Streaming readers get the rows of each append from `CATL` records instead (§7).

### 4.6 Chunk index

The chunk and slice indexes of a level are split into **pages**, one per entry chunk, so that a commit rewrites only the pages of the entry chunks it wrote and a reader loads only the pages of the entries it reads.

The **page directory** of a level is a table BLOB (§2.5) with one row per entry chunk, in order:

| Columns | Meaning |
|---|---|
| `chunks_offset`, `chunks_length` | the chunk index page BLOB, or `(0, 0)` if the entry chunk has no chunks |
| `slices_offset`, `slices_length` | the slice index page BLOB, or `(0, 0)` if it has no pending slices |
| `n_i` for each named axis | the number of chunks along the axis when the chunk index page was written |

A directory MAY have fewer rows than there are entry chunks; missing rows have no pages.

A **chunk index page** is a table BLOB (§2.5) with one row of `offset` and `length` per chunk of the entry chunk, in C order over the shape `(n_1, …, n_k, *spatial chunk counts)`. `offset` and `length` describe the whole `CHNK` record, and `(0, 0)` marks a missing chunk. Named axes can grow (§4.2), so a page written before an axis grew has fewer chunks along it; the chunks past its end are missing. Spatial chunk counts are fixed by the grid.

A **slice index page** is a table BLOB (§2.5) with one row per slice: its chunk coordinates `chunk_i` (including the entry chunk), box start `start_i` and box shape `shape_i` (as in the `SLCE` record), and the record's `offset` and `length`. Rows for the same chunk are in write order. Readers apply a chunk's slices in that order on top of its `CHNK` (§2.3); a reader that only needs part of a chunk MAY skip slices whose box doesn't overlap it. The reference writer sorts the rows by chunk.

A commit that writes only slices into an entry chunk rewrites only its slice index page, and the chunk index page keeps its ref and its `n_j`. The directory is rewritten at every commit and read at every open; it has one small row per entry chunk, so it grows with the number of entry chunks. A file works best with up to some ten thousand entry chunks per level. For more, split the entries into the members of a collection (§8.1), which also lets runs be written concurrently and compacted on their own.

**Chunk statistics.** A chunk index page MAY have the columns `min` and `max` (the array's dtype, with nulls) and `valid` (`int64`), and a slice index page the same three. They describe the values of the `CHNK` record, or of the slice's box: the number of valid values (§1.6), and the smallest and largest of them, or null when there are none. Floats are ordered with -0 before +0. A page has all three columns or none, with values in every row that refers to a record. Writers SHOULD write them. The value of a chunk with pending slices lies between the smallest `min` and the largest `max` of its record and its slices. With them, a reader:

- skips chunks that can't match a query on values, such as "cells deeper than 1 m in any run";
- doesn't fetch a **constant** chunk: one without pending slices whose `valid` equals its element count (§2.3: clipped at the spatial edges, full along the entry and named axes) and whose `min` and `max` are equal. Every value of it is that value, bit for bit. Such chunks (all dry, all one class) are common, and their records compress to a few bytes, so the gain is the request;
- gets the range of an entry or a level from its pages, such as for a colour ramp, without reading data.

**Shared chunks.** Chunks of an array with identical values (the same decoded shape and the same bytes), such as a baseline repeated in several scenarios, MAY have index entries that point at the same `CHNK` record. The key in the record is then that of one of them: readers place a record by the index, never by its key. Records are shared only within one level of an array, and only by a copy compaction (§4.3), which then sets `"shared_chunks": true` in the array definition. A stream reader (§7) places records by their keys and can't read such an array: it MUST report that rather than read the other chunks as fill. Since the `SCHM` precedes the chunks, it learns this before it meets them. Compaction moves a shared record once and remaps every reference to it, and a write into one of the chunks gives that chunk a record of its own.

> **Rationale.** For the synthetic 3072×4096 raster of `benchmarks/raster_figures.py`, with chunks `(1, 15, 512, 512)`, 45 years and 5 levels, one entry has 186 chunks over its levels, 3.2 KB of chunk index pages. A run written one year per session has 2,790 slices before compaction (1,980 at level 0), 13.9 KB of slice index pages. With 300 such runs in one file, a session that writes one year of one run commits about 0.03 MB of index (0.2 MB with a single index BLOB per level, 4 MB with uncompacted slices), and a read of one run loads one page per level. Splitting runs into separate files (§8.1) is still useful for concurrent writers and for compacting a run on its own.

---

## 5. Codecs

All codecs are **lossless**. An array declares a list of **pipelines**. Each chunk records which pipeline encoded it (§2.3). A writer MAY try every pipeline and keep the smallest result (`"smallest"`), rank them by an estimate of their size and encode only the most promising (`"ranked"`), or take the first that applies (`"first"`); the array's `codec_selection` (§2.4) records the mode. Slices use the first pipeline that applies (§4.2), so writers SHOULD list first the pipeline expected to win most chunks. An array MAY declare a single pipeline, which makes compaction faster at some cost in size.

> **Reference writer.** By default it ranks: it estimates each pipeline's size with zstd at level 1 (pipelines without zstd are encoded as they are), encodes in full only those within 10% of the best estimate, and uses the fallback pipeline only when no other applies. On the synthetic raster of `benchmarks/raster_figures.py` this took 0.45× the time of trying every pipeline and was within 0.05% of its size. When compaction merges a chunk whose predecessor along the delta axis is already stored and isn't being merged, it reuses that chunk's pipeline without ranking, unless the result is more than 25% larger per value. On the same raster every chunk chose the same pipeline as the time block before it. For integer arrays with a time axis, it lists `delta` + `pcodec` first.

A pipeline is a list of steps in three phases:

1. zero or more **array → array** filters;
2. exactly one **array → bytes** serializer;
3. zero or more **bytes → bytes** compressors.

Decoding runs the steps in reverse.

| Step | Phase | Input | Parameters | Notes |
|---|---|---|---|---|
| `decimal` | a→a | float32, float64 | `exponent` e, an integer from 0 to 22; `mask` (`true`, or `false` when absent) | float → int64 as `round(v·10^e)`, with 10^e exact in float64 and ties rounded to even. **Conditional**: the encoder MUST refuse the chunk unless every value is finite, rounds to an integer of magnitude below 2^53, and round-trips bit-exactly through it (this refuses -0.0). With `"mask": true`, NaN and -0.0 are allowed too (see below). The decoder converts the int64 to float64 (exactly), divides by 10^e in float64, then casts to the array dtype, rounding to nearest, ties to even. |
| `delta` | a→a | integers | `axis` | difference with the previous element along a chunk axis (first element kept), wrapping modulo 2^bits in the input dtype as two's-complement arithmetic does; the decoder takes the wrapping running sum |
| `xor` | a→a | float32, float64 | `axis` | float → unsigned integer of the same width: XOR of the float bit pattern with the previous element's along the axis (first element kept). The serializer receives the unsigned integers. |
| `bytes` | a→b | any | | raw little-endian C-order bytes; `bool` values are one byte each, 0 or 1, and decoders MUST reject other bytes |
| `pcodec` | a→b | 16-, 32- and 64-bit integers and floats | `level` | the values in C order as one [pcodec](https://github.com/pcodec/pcodec) standalone stream, in the format of pcodec 1.x, whose number type MUST match the input. Decoders MUST reject a stream whose format version they don't support. |
| `zstd` | b→b | bytes | `level` | one Zstandard frame (§2) |
| `shuffle` | b→b | bytes | `element_size` (2, 4 or 8) | Byte shuffle: with n = ⌊len / s⌋ elements of s bytes, output byte k·n + i is byte k of element i. Trailing bytes that don't make a whole element are copied unchanged, so the output has the input's length. Writers normally use the size of the serialized elements, but any size decodes. |

A step's input is the output of the step before it: the array's dtype for the first step, int64 after `decimal`, an unsigned integer after `xor`. `axis` is a dimension of that array (0 for a table part). A pipeline whose steps don't accept their input is invalid, and writers MUST NOT declare one. Parameters such as `level` matter only to the encoder.

**Core and extension steps.** Every step but `pcodec` is defined completely here and is simple to implement in any language: these are the **core** steps. `pcodec` is an **extension** step: its stream format is defined by its own specification and has one implementation (in Rust, with bindings for Python and other languages). A full reader supports every step. A **core reader**, such as one written in a language without pcodec, supports only the core steps and treats `pcodec` as an unsupported step (§2.6), so it still reads the chunks and table parts encoded without it. A writer MAY restrict itself to core steps, in pipelines and tables alike, to write files that core readers can read whole. Nothing in a file records such a choice, and a later writer that appends to the file MAY use `pcodec`. The topology `arcs` BLOB (§3.5) requires `pcodec`, so such files on irregular grids use the `polygons` encoding or an external grid. A step added later whose format is defined elsewhere is an extension step too, and this specification will pin it to a versioned specification of that format.

> **Rationale: no Blosc.** There is no Blosc step. Blosc frames carry their own block size, thread and codec settings, which every reader would have to implement or link. On synthetic chunks (`benchmarks/raster_figures.py`), `shuffle` followed by `zstd` came within 0.3% of Blosc's byte shuffle with zstd at the same level. Bit shuffle was dropped as well: it beat byte shuffle on integer data after `delta` and lost on a float field, but the smallest default pipeline was 19-59% smaller than the better of the two Blosc variants on every data set.

A conditional step that refuses a chunk makes the writer try another pipeline. The array's **fallback** pipeline, given by `fallback` (§2.4) or else the last pipeline, MUST NOT contain conditional steps, so every chunk can be encoded.

**Adding pipelines.** An array has at most 256 pipelines, since chunks store the index as a `u8`. A writer MAY append pipelines to an array at any time, for example to add a better codec or a `decimal` step with another exponent for data that arrives later. Pipelines already listed MUST keep their positions and steps once any chunk or slice of the array exists, so the index stored in every chunk keeps its meaning, and they are never removed. A writer that appends pipelines after the fallback and wants to keep it sets `fallback` to its index. As when an axis is extended (§4.2), the writer writes a new `SCHM` (§7) before the first chunk or slice that uses an appended pipeline. Chunks encoded with an appended pipeline that uses a step older software doesn't support are unreadable to it, but the array's other chunks stay readable (§2.6).

A step with a name or parameter that a reader doesn't recognize is unsupported, and the chunks that use it can't be decoded (§2.6).

**Side data.** A filter step can carry side data alongside its array. The encoded chunk then starts with one `[u32 length][bytes]` block per such step, in pipeline order. The serializer and compressor output follows. Only `decimal` with `"mask": true` has side data in 0.1:

- The side data is a zstd frame holding the positions of NaN and -0.0 as a bit array: one bit per value of the encoded array (a chunk, a slice's box or a table part) in C order, 1 at NaN and -0.0, most significant bit first, as one stream padded with zeros to a whole byte. It has length 0 when the chunk has neither.
- At a masked position the encoder stores 0 for NaN and 1 for -0.0, before the remaining steps run. The decoder restores NaN or -0.0 from that value, and MUST reject any other value under the mask.
- The encoder MUST refuse a chunk with a NaN whose bit pattern isn't the canonical quiet NaN (`0x7FC00000` for float32, `0x7FF8000000000000` for float64), because the decoder restores exactly that pattern. Such chunks fall through to another pipeline, so they are still stored losslessly.
- Infinities are refused as before.

> **Rationale.** Full-size axis chunks pad the last time chunk with NaN, which used to force that chunk off `decimal`. On a synthetic daily dataset (4 runs × 1,096 days × 2,000 cells; `benchmarks/daily_figures.py`) the mask takes level 0 from 8.2 MB to 6.1 MB and the file from 11.1 MB to 8.2 MB. -0.0 matters as much: rounding gives it for every value in (-0.005, 0) at 2 decimals, so series that cross zero have some in nearly every chunk. With the same dataset centred on 5 °C instead (1,745 -0.0 values), level 0 is 6.1 MB with -0.0 under the mask and 12.1 MB without `decimal`, which is where those chunks went before.

---

## 6. Write protocol and integrity

- Records are only ever appended, never modified in place, except for the header's footer pointer (20 bytes) and an in-place tail rewrite with a journal (§4.3).
- To commit, the writer writes the FOOT record, whose manifest has the next `generation` (§2.4), and the trailer, flushes them to stable storage, then rewrites the header's footer pointer (offset, length and CRC, 20 bytes in one write) and flushes it. The commit is durable once that flush completes.
- A file whose trailer is missing or doesn't match the header is still valid up to the header's footer. Writers resuming such a file MUST truncate it to the end of that footer's trailer first. For a file with a zero footer pointer, that footer is the one readers locate (§2.1).
- Readers MUST check the CRC-32 of every record they read whole, and MUST report a mismatch as an error instead of returning the record's data. A partial table read (§2.5) is the only exception.
- Readers MUST reject a file whose major version they don't support or whose header and manifest major versions differ (§2.6). If the header's footer pointer lies past the end of the file, doesn't locate a `FOOT` record, or locates one whose payload CRC isn't the header's, the header write may have been torn by a crash: readers MUST NOT use that footer, and SHOULD locate the footer from the trailer instead, as for a zero pointer (§2.1). A reader that finds no committed footer either way rejects the file. Readers MUST ignore the reserved header bytes, and MUST reject a file with a required flag bit set that they don't support (§2.6).

The `conformance/` directory holds files that exercise this specification, with the values a reader must decode from them and the files it must reject.

### 6.1 Remote reading

Readers over HTTP range requests (or object-store GETs) SHOULD:

- **Read the tail first.** Fetch the last N bytes of the file (a suffix range such as `bytes=-1048576`) instead of the 64-byte header. If the file ends with a trailer whose footer ends exactly at the trailer, a reader MAY use that footer. This sees one more state than the header when a writer died between writing the trailer and updating the header. That state is complete: its records were flushed before the trailer. With the placement rule (§2.4), the same request usually also holds the open block and recently written index pages. If the trailer's open offset lies before the start of what it fetched, a second request fetches the rest of the open block. Older pages are fetched when a read needs them.
- **Batch chunk reads.** Merge ranges separated by small gaps into one request, and issue independent requests in parallel. Cap the size of a merged request, so that a large read is spread over parallel requests. A read across many entries SHOULD first fetch the index pages it needs as merged ranges; after a copy compaction those of a level are contiguous (§2.4), and with spatial-major order (§4.3) so are the chunks of one place across all entries.
- **Cache chunk ranges.** A chunk usually covers several positions of the named axes (several years, say), so successive reads along them hit the same ranges.
- **Pin the version they opened.** A file can be replaced while a remote reader uses it, by a copy compaction (§4.3) or a new upload, and ranges from two versions of a file don't fit together. A reader SHOULD remember the strong `ETag` of its first response and send it as `If-Match` with every later range request of the session, or, when the server gives only a weak `ETag` or none, send its `Last-Modified` time as `If-Unmodified-Since`. A `412 Precondition Failed` means the file changed: the reader discards what it cached from the file and opens it again, and can then compare `uuid` and `generation` (§2.4) with the version it had. (`If-Range` is not a substitute: a server answers a failed `If-Range` with the whole file.)
- **Not read files while they are compacted in place.** The journal that makes an in-place tail rewrite safe for readers (§4.3) is only available to local readers. Publish remote files after compacting them, or use a copy compaction to a new name.

### 6.2 Concurrency

A file has at most one writer at a time; readers need no coordination with appends.

- **One writer.** Software that modifies a file (appending, compacting, resuming after a crash, replaying a journal) MUST hold the file's **write lock** from before it reads the header until it has finished. On local filesystems the write lock is an exclusive lock on the file itself: `flock(LOCK_EX)` on POSIX systems, or on Windows an exclusive `LockFileEx` lock on the single byte at offset 2^63 − 1. Windows enforces byte-range locks against reads and writes through other handles, so the lock covers that byte, which lies past the end of any file, rather than the whole file. A writer that can't take it MUST NOT modify the file. A copy compaction renames a new file over the locked one, so a writer that waited for the lock MUST check, once it has it, that the path still names the file it locked (the same device and inode), and otherwise lock the path again. Where the filesystem has no reliable locks (some network filesystems, object stores), the application MUST ensure a single writer by other means.
- **Readers and appends.** Appends never change bytes that a committed footer refers to (§4.2, §6), so a reader that has read a footer can keep reading through it while a writer appends. It goes on seeing that state, which stays complete and consistent, until it reads the header (or the trailer) again and finds a later commit. Readers take no lock.
- **Readers and compaction.** A copy compaction (§4.3) writes a new file and renames it over the old one, so a reader that has the old file open keeps reading the old state, and a reader that opens the path afterwards reads the new one. An in-place tail rewrite changes bytes after `cut`, which a reader that opened the file before it began may still read. Readers that open the file while it runs read through the journal (§4.3) and are safe. Gulfo defines no reader lock, so an application that compacts in place MUST ensure that no reader opened before the compaction is still using the file, or use a copy compaction. A reader that rereads the header and finds another `generation` (§2.4) SHOULD discard what it cached from the file.

### 6.3 Security considerations

Gulfo files, collection indexes and libraries are often fetched from places the reader doesn't control. Readers MUST treat their contents as untrusted, and a malformed or hostile file MUST produce an error, not a crash, an unbounded allocation or access outside the file.

- **Decoded sizes.** Every encoded object has a size that follows from its context: a chunk from its shape and dtype (§2.3), a slice from its box, a table part from the group's row count and the parts before it (§2.5), `decimal` side data from the element count (§5), a table header from its length field. Decoders MUST stop and fail as soon as the output of a zstd frame, a pcodec stream or any other step would exceed that size, and MUST reject output shorter than it, so a small payload can't expand without bound (a decompression bomb). Readers MUST NOT allocate memory from a count in a file (a row count, `n_vertices`, a list length) before checking it against the bytes that can hold it or against a limit. The manifest and table headers have no size known in advance: readers SHOULD cap their decoded size and the nesting depth of their JSON.
- **Bounds.** Readers MUST reject, at least when they use the object concerned:
  - references that lie outside the file or in its header, and records that don't fit in the file;
  - a `CHNK` or `SLCE` whose array id, level or dimension count doesn't match the array, whose chunk coordinates lie outside the array's chunk grid, whose box lies outside the chunk, or whose pipeline index has no pipeline;
  - index pages whose row count doesn't match their shape (§4.6), directories with more rows than entry chunks, and slice index rows whose chunk lies outside their entry chunk;
  - table parts whose list offsets decrease or point past the values, and negative lengths;
  - arc references (§3.5) outside the `arcs` BLOB, `parent` values outside the next level, and cell indexes in subsets, crosswalk pairs and zones rasters outside their grids (§3.7, §3.8).
- **Paths.** Collection `path`s (§8.2) and library `href`s (§8.3) are relative references. Readers MUST resolve them against the location of the file that holds them, and MUST reject one that is absolute, has a scheme or a host, or resolves outside the directory or URL prefix of that file (through `..` segments, percent-encoded or not), unless the application has explicitly allowed it. A local reader applies the check to the resolved path, after symbolic links. Otherwise a hostile library could make a server read any of its files, or send requests to other hosts.
- **Resource limits.** Catalogs, coverage, page directories and selections can be large, and a read can touch many chunks. Readers SHOULD let applications cap the bytes fetched and decoded for one request, and services that read files for clients (a tile server, an API) SHOULD set such caps.
- **Integrity is not authenticity.** CRCs detect accidental corruption only, and a grid's fingerprint (§3.6) is a claim: anyone can write a file with any fingerprint and any `uuid`. Applications that need to know a file is genuine use the transport (HTTPS from a trusted host) or a signature or digest of the whole file published separately. A reader that doesn't trust a grid's source MAY recompute the fingerprint.
- **Text.** Names, catalog strings and `attrs` (titles, legends, colours) come from the file. Applications MUST escape them before putting them into HTML, SQL, shell commands or file paths. PROJJSON objects (§3) are untrusted input to the CRS library that parses them.

## 7. Streaming

A **stream** is a Gulfo file read or written sequentially, without seeking. A writer that can't go back to update the header leaves the footer pointer zero and commits only through trailers: a server sending a file while it is still being written, for example, has sent the header before the first footer exists. Streams follow these ordering rules, which a file with a zero footer pointer MUST meet and other files SHOULD meet, so that they too can be read as streams:

- a `GRID` record (and the BLOBs it references) MUST come before any `SCHM`;
- the `SCHM` for an array MUST come before its `CHNK` and `SLCE` records; it contains the array definition (§2.4) plus a `name` key, without `shape`, `catalog`, `coverage`, `index` and `stats`. The shape follows from the axis values, the grid and, for the entry axis, the catalog rows (`CATL`);
- `CATL` records carry catalog rows and MAY come before or after the chunks of those entries.
- A later `SCHM` with the same array id replaces the earlier one. Axis values may change only by extending them (§4.2). `pipelines` and the overview's `decimals` may change freely only while no `CHNK` or `SLCE` of the array precedes the new `SCHM`. After that, pipelines may only be appended (§5), so every chunk's pipeline index refers to the same pipeline in the `SCHM` before it and in every later one. `fallback` may change at any time. Writers use this to choose them from the first data when catalog rows were appended before it: the reference writer picks the `decimal` exponent (§5) from a sample. `requires` (§2.6) may change, so that it lists what the records that follow need. Other keys MUST NOT change.
- A chunk key (array, level, coordinates) MAY appear more than once, for example after a merge or after overviews are recomputed, and `SLCE` records write parts of chunks. A reader applies `CHNK` and `SLCE` records in stream order: a `CHNK` replaces the whole chunk, a `SLCE` its box. Writers keep a chunk's live slices after its live `CHNK`, including through compaction (§4.3).
- A `FOOT` record followed by a trailer that points at it is a commit point. A stream reader MAY stop at the last commit point, or continue reading records that follow it, such as an append in progress.

The reference writer meets them in every file it writes. A stream is also a random-access file, whose footer is found as §2.1 describes. A random-access reader finds the last commit point of a cut-off stream by walking the record headers from offset 64: each gives the next record's offset, and a `FOOT` record is followed by its 32-byte trailer. The walk stops at the first record that doesn't fit in the file, or at a `FOOT` not followed by a matching trailer. Appending to a stream with random access, a writer truncates it after that commit point (§6) and MAY then update the header as usual.

## 8. Conventions for referencing data

These are not part of the binary format.

- **Identification.**
  - Gulfo files have the extension `.gulfo` (collection indexes `.gulfoc`, §8.2) and the media type `application/vnd.gulfo` (proposed; not yet registered with IANA). Libraries (§8.3) have the media type `application/vnd.gulfo.library+json`.
  - A file starts with the magic bytes of §2.1 and ends with the trailer magic `GULF_END`. A `file(1)` / libmagic entry:

    ```
    0	string	GULF\0\r\n\x1a	Gulfo data
    >8	uleshort	x	\b, version %u
    >10	uleshort	x	\b.%u
    ```

  - Servers SHOULD send Gulfo files with their media type, support range requests (`Accept-Ranges: bytes`) and send a strong `ETag` (§6.1), and SHOULD NOT apply a `Content-Encoding` such as gzip, which breaks range requests and gains little on compressed chunks.
- A **collection** is a set of Gulfo files on the same grid; §8.1 gives the rules.
- A **library** is a JSON file listing the Gulfo files under a directory or URL prefix; §8.3 gives its layout.

### 8.1 Collections

A collection is how a dataset too large for one file is partitioned, for example rasters of hundreds of millions of pixels across hundreds of runs. Readers MAY present it as one array per name, whose entries are the members' entries in member order and whose catalog is the union of the members' catalogs.

Members MUST have:

- the same grid fingerprint, and none on a cell subset (§1.5);
- for each array name present in several members: the same dtype, fill value, catalog schema (column names, order and types), and axes (names, dtypes, sortedness, in the same order).

Axis values MUST agree. For a **sorted** axis, every member's values MUST be a prefix of the longest member's: a member whose runs haven't reached their last year yet has a shorter axis, and positions past its end read as fill. A **categorical** axis MUST be identical in every member. Chunk shapes, pipelines and overview depth MAY differ; a collection offers the overview levels that every member has.

Choosing the partition (guidance, not normative):

- One file per run (or per group of runs written together) when each run is large. Runs can then be written concurrently, and compaction after a run finishes touches only that run's file.
- One file for the whole set when entries are small (for example daily series on a few thousand cells). Fewer files means fewer opens.

### 8.2 Collection index

A **collection index** is an optional Gulfo file (suggested extension `.gulfoc`) that lets a reader find entries without opening every member. It has a GRID record and a footer like any Gulfo file. Its manifest has no arrays (`"arrays": {}`). It has an extra `"collection"` key:

```jsonc
"grid": {"fingerprint": "gulfo1-sha256:..."},
"arrays": {},
"collection": {
  "members": [
    {"path": "elev_000.gulfo",                       // relative to the index file
     "uuid": "0193c4e2-7a51-7c3e-9f0a-5b8d2e61f4a7", "generation": 7,
     "footer": {"offset": 2484012345, "length": 1873, "crc": 305419896},
     "entries": {"elev": 1}}
  ],
  "arrays": {
    "elev": {
      "signature": {"dtype": "int32", "fill_value": -2147483648,
                    "catalog": [["run_id", "int64"], ["scenario_id", "int64"]],
                    "axes": [["calendar_year", "int16", true]]},
      "levels": 7, "overview": "mean",
      "axes": [{"name": "calendar_year", "sorted": true, "values": {"offset": 64, "length": 600},
                "attrs": {"long_name": "Year"}}],
      "catalog": {"offset": 680, "length": 2400},  // table (§2.5): the union catalog + __member, __entry
      "attrs": {"units": "m"}
    }
  }
}
```

- `signature` is what members must share (§8.1): the array's dtype, its `fill_value` as in the manifest (§2.4), the catalog's column names and table types (§2.5), and each axis as `[name, dtype, sorted]`. Two fill values match when they are the same value of the dtype (`NaN` matches `NaN`, and a decimal-string `int64` fill matches the number it spells), or both are `null`.
- `catalog` is the union catalog in collection entry order. It has two extra columns: `__member` (index into `members`) and `__entry` (the entry index within that member).
- `axes` holds the collection's axis values (the longest member's, for sorted axes), with the first member's axis `attrs` if it has any.
- `attrs` is the array's `attrs` (§2.7) in the last member that has the array, so a client can present it (§2.8) from the index alone.
- `levels` is the overview depth every member has, and `overview` the members' overview method when they all have the same one, else `null`.
- `footer` records each member's committed footer pointer and crc (from its header) when the index was written, and `uuid` and `generation` its manifest's (§2.4).
- `grid` references the members' grid by fingerprint (§3.7). A reader finds it as for any reference, or uses a member that embeds it.
- `collection` MAY have `requires` (§2.6).
- The index's manifest `attrs` (§2.7) describe the collection as a whole. A writer given none SHOULD write the attrs that all members share: the keys whose values are equal in every member's manifest `attrs`, applied recursively to values that are objects in every member. Keys left with an empty object are dropped. Readers needn't check that the attrs still match the members.

The members are authoritative and the index is a cache. A reader opening a member SHOULD compare the member's header footer pointer with the recorded one, which needs only the header, and MUST compare the `uuid` and `generation` of the member's manifest with the recorded ones once it has read it. If the `uuid` differs, the path now holds a different file, and the reader MUST NOT trust the index for that member. If the footer pointer or the `generation` differs, the member was appended to or compacted since the index was written. The index is still valid for that member if the member's entry counts are unchanged and each of its axes is still a prefix of the index's axis values. Otherwise the reader MUST NOT trust the index for that member and SHOULD report that the index needs rewriting.

A reader MUST NOT read a member through the recorded footer without checking the header. After an append, the old footer is still a valid FOOT record at its old offset, so a crc check passes. That footer describes an older snapshot, which misses the new data. After an in-place compaction (§4.3), the old offset may hold unrelated bytes.

### 8.3 Library

A **library** is a JSON file named `gulfo-library.json` at a directory or URL prefix. It lists the Gulfo files below the prefix, so a client can browse datasets and resolve grid references (§1.5) without a directory listing and without opening each file. Like a collection index it is a cache: the files are authoritative.

```jsonc
{
  "gulfo_library": 1,                        // layout version
  "title": "Model outputs", "description": "...",   // optional
  "updated": "2026-12-14T10:00:00Z",
  "facets": [                                // optional: how datasets are browsed (below)
    {"name": "variable", "long_name": "Variable", "labels": [{"value": "stage", "label": "Water level"}]},
    {"name": "period", "long_name": "Time step"}
  ],
  "grids": [
    {"href": "grids/cells.gulfo", "fingerprint": "gulfo1-sha256:...", "type": "regular",
     "proj:code": "EPSG:26915",                      // or "proj:projjson": {...}
     "proj:shape": [5824, 16640], "proj:transform": [a, b, c, d, e, f],  // irregular grids give "cells": n and "levels": L instead
     "bbox": [lon0, lat0, lon1, lat1], "proj:bbox": [x0, y0, x1, y1],
     "size": 123456, "footer": {"offset": 120000, "length": 900}, "updated": "2026-12-01T08:00:00Z",
     "uuid": "...", "generation": 1}
  ],
  "datasets": [
    {"href": "stage/annual.gulfo", "kind": "file",    // or "collection" (a collection index, §8.2), or "analysis"
     "id": "stage/annual",                           // attrs "id", or the href without its extension
     "title": "Stage", "description": "...",         // from the manifest attrs, if present
     "grid": "gulfo1-sha256:...", "attrs": {...},
     "subset_cells": 420,                           // only for a file on a cell subset (§1.5)
     "arrays": {
       "stage": {"dtype": "float32", "fill_value": "NaN", "dims": ["entry", "year", "y", "x"],
                 "entries": 5, "entries_with_data": 5, "levels": 6, "attrs": {"units": "m"},
                 "catalog": {"columns": [["run", "int64"], ["scenario", "string"]],
                             "values": {"scenario": ["high", "low"]},
                             "attrs": {"scenario": {"long_name": "Scenario"}}},
                 "axes": [{"name": "year", "dtype": "int64", "sorted": true, "count": 55,
                           "first": 2025, "last": 2079, "attrs": {"units": "a"},
                           "data": {"count": 52, "first": 2025, "last": 2079, "values": [...]}}]}
     },
     "size": 987654321, "footer": {"offset": 987650000, "length": 4100}, "updated": "...",
     "uuid": "...", "generation": 31}
  ],
  "crosswalks": [
    {"href": "xw/pixels_to_zones.gulfo", "kind": "zones", "source": "gulfo1-sha256:...", "target": "gulfo1-sha256:...",
     "size": 1234, "footer": {...}, "updated": "...", "uuid": "...", "generation": 1}
  ],
  "children": [
    {"href": "archive/gulfo-library.json", "title": "...", "grids": ["gulfo1-sha256:..."]}
  ]
}
```

- `href`s are relative to the library file and use `/`. Readers check them as §6.3 says.
- **Grids.** One record per grid fingerprint found below the prefix. A grid file (a grid and no arrays) is the preferred `href`; otherwise it is any file that embeds the grid. The CRS and box use the names of STAC and its [projection extension](https://github.com/stac-extensions/projection): `proj:code` holds a string `crs` and `proj:projjson` a PROJJSON one (§3), and `proj:bbox` is the grid's box in its CRS (a regular grid's transform corners, or an irregular grid's `bbox`). `bbox` is that box transformed to WGS 84 longitude and latitude, as STAC requires, or null if the CRS can't be transformed. These names contain `:`, an exception to the naming rule of §2.6.
- **Datasets.** One record per data file and per collection index. Members of a listed collection index appear in its `members` list instead of as datasets of their own. `subset_cells` gives the cell count of a file on a cell subset (§1.5). For each array:
  - `catalog.values` lists the distinct values of each catalog column that has at most 64 of them (a writer MAY choose another limit), and `catalog.attrs` the `attrs` of each catalog column that has any, keyed by column name;
  - each axis record has the axis's `attrs`, if it has any, and the array record has the array's `attrs`, so a client can present choices (§2.8) from the library alone;
  - for each axis, `first` and `last` are its first and last values;
  - `data` summarizes coverage (§2.4) across entries: the number of positions holding data in any entry, the first and last of them, and, when some positions hold no data and at most 64 do, their values. `entries_with_data` counts entries with any coverage. Collection records have no `data` and no `entries_with_data`, since they come from the index alone.
- **Dataset ids.** `id` names a dataset independently of where it is stored, so analyses (below) and clients can refer to it. It is the string `id` in the manifest `attrs`, if present, and otherwise the `href` without its extension (`.gulfo`, `.gulfoc`, or `.gulfo-analysis.yaml`). Ids are unique within a library: a writer MUST NOT write two records with the same `id`, and lists the later file under `skipped`. A client looking up an id searches the library's datasets, then its children in order, and takes the first match.
- **Analyses.** A record with `"kind": "analysis"` describes a derived dataset defined by an analysis file (`*.gulfo-analysis.yaml`) below the prefix: a pipeline of operations over other datasets, evaluated when read. The analysis format, and what each key of its record means, are specified in `ANALYSIS.md`. The record has `href` (the analysis file), `id`, `title` and `description`, and `grid` and `arrays` as for files, holding the schema inferred from the pipeline without evaluating it. It adds `pipeline` (the hash of the pipeline's canonical form), `inputs` (the `href`, `uuid` and `generation` of each input when the record was written), and optionally `params`, `for_each` and `materialized` (a file holding the evaluated result). An analysis applied to every matching dataset (`for_each`) has one record per match, each with its own `id`. Clients that don't support analyses skip these records (§2.6).
- **Facets.** A file, collection index or analysis MAY classify itself with `facets` in its `attrs`: an object from facet names to string, number or boolean values, such as `{"variable": "stage", "period": "annual"}`. The record's `attrs` carry them. The library's `facets` list declares the facets in the order a client asks for them, each with a `name` and optionally `long_name`, `description` and `labels` (as in `dimensions`, §2.8). A client browsing datasets asks for each facet in turn, offering the values of the datasets that match the choices made so far, then for the dataset itself if several still match. Datasets that lack a facet match only the choice "none". A writer keeps the `facets` list of the library it replaces unless given another, and appends, by name only, the facet names its datasets use that the list doesn't declare, in order of first use. A client merges the `facets` of child libraries into their parent's: names the parent declares keep the parent's declaration and position, and the child's other facets follow.
- **Crosswalks.** One record per crosswalk file (§3.8). `source` and `target` are fingerprints. Each file serves both directions.
- **Freshness.** `size`, `footer` (the committed footer pointer from the header, §2.1) and `updated` (modification time, UTC) let a client detect a stale record. If the header's footer pointer differs from the recorded one, the file was appended to or compacted since the library was written. `uuid` and `generation` are the file's (§2.4). A client that has read the file's manifest compares them too: a different `uuid` means the `href` now holds another file, and a different `generation` that the file has changed. They are also stable keys for caching what a client read from the file.
- **Children.** A subdirectory that holds its own `gulfo-library.json` is linked as a child instead of being listed, so a large tree is indexed level by level and each level can be rewritten on its own. A child record lists every grid fingerprint reachable through it, so a client resolving a grid knows which child to fetch.
- A writer MAY list files it couldn't read under `skipped` ({`href`, `error`}).
- `gulfo_library` changes only when older clients couldn't use the layout at all; clients MUST reject a value they don't support. Otherwise the library follows the rules of §2.6: it MAY have `requires`, and clients ignore keys they don't recognize.

A client resolves a grid reference through a library by looking up the fingerprint in `grids`, then in the children that list it. As always, it MUST check the fingerprint of the grid it finds (§1.5). Field names follow STAC where they overlap (`href`, `title`, `description`, `bbox`), so a STAC export is mechanical.

## 9. Planned changes and open questions for 0.2

### Done since the last draft

- Display metadata (§2.8): array `dimensions` (choice order, display names and value labels), `default`, `style`, `styles` and `display`, and catalog column `long_name`, for selection interfaces and default legends; library `facets` (§8.3) for browsing datasets, with catalog column and axis `attrs` in library records.
- Row groups in tables (§2.5) and a spatial index of group bounding boxes for irregular grids (§3.2), now kept as column statistics in the table header.
- `decimal` with a mask for NaN and -0.0 (`"mask": true`, §5).
- Collections and the collection index (§8.1, §8.2).
- Metadata placement for one-request opens, and remote reading (§2.4, §6.1).
- Tables in Gulfo's own encoding (§2.5) instead of Apache Parquet and Arrow IPC, for catalogs, axis values, `CATL` rows, grid cell tables and the collection index.
- Slices (`SLCE`, §2.3, §4.2, §4.6): writes that fill part of a chunk no longer rewrite it; compaction merges them into chunks.
- Paged chunk and slice indexes (§4.6): one page per entry chunk, located by a page directory per level, so a commit rewrites only the pages it changed and a read loads only the pages it needs.
- Grid references by fingerprint only (§1.5, §3.7), instead of an `href` and a fingerprint, so references survive moves; the reader finds the grid. Cell subsets: a file whose arrays cover some cells of an irregular grid.
- Exact coverage (§2.4) in place of the per-entry `extent` range: boxes of the positions that hold data, so gaps along an axis, and combinations across axes, are visible.
- Crosswalks between grids (§1.7, §3.8, §3.9): `overlay` and `zones` crosswalk files, `resample` from the grid definitions, and projection with the overview methods plus `count`.
- Grid fingerprints (§3.6) over decoded content (mask bits, parent indexes, table and arc digests) instead of the stored BLOB bytes, so they are the same whatever compressor, pipelines or row groups wrote the grid.
- Dataset ids and analysis records in libraries (§8.3), with the analysis format in `ANALYSIS.md`; collection index attrs default to those all members share (§8.2).
- Libraries (§8.3): a `gulfo-library.json` listing the datasets, grids and crosswalks under a prefix, with child libraries, used to browse datasets and to resolve grid references.
- Compatibility rules (§2.6): required header flags, `requires` lists for readers and writers, unknown keys carried over by writers, strict codec steps, and namespaced extension names, so that later versions can add features that older software either ignores safely or refuses.
- File identity and history in the manifest (§2.4): `uuid`, `generation`, `created_by`, `written_by` and optional timestamps. Collection indexes and libraries record `uuid` and `generation` to detect replaced or changed files.
- Auxiliary BLOBs (masks, parent maps, cell subsets, zone pixel counts, coverage, page directories and index pages) are tables (§2.5) with named columns, instead of zstd-compressed raw arrays with layouts implied by context.
- Unknown enumeration values (§2.6): a table of each extensible value set and what software does with a value it doesn't support.
- Pipelines can be appended to an array that already has chunks (§5), with an optional `fallback` index for writers.
- Version semantics (§2.6): the major version marks incompatible changes and is checked in both header and manifest; the minor version is informational once the format reaches 1.0.
- Implementation details pinned down: the CRC-32 variant and single Zstandard frames (§2), each codec step's input types, rounding, wrapping and format version (§5), bit-array padding, the meaning of `levels` (§1.1), tie-breaks and arithmetic of overviews (§1.6), name rules, NaN as never data, append-only catalogs, axis ordering (§1.2–§1.4), string fill values for 64-bit integers (§2.4), reference checks (§2.2) and torn header writes (§6).
- Core and extension codec steps (§5): `pcodec` is an extension, which core readers do without.
- Grid fingerprints (§3.6) identify content only: a versioned scheme (`gulfo1-sha256:`), a canonical geometry digest in place of arc and cell-table digests, so encoding, quantization origin, arcs, representative points and overview geometry don't enter it, and regular grids no longer record a number of overview levels. Attribute columns in cells tables (§3.2) are allowed and left out. A worked example and JCS edge cases are given.
- Concurrency (§6.2): one writer holding a write lock; readers never replay compaction journals but read through complete ones (§4.3); remote readers pin the version they opened with `If-Match` (§6.1); `FREE` records for padding and reserved space (§2.2).
- Data-model gaps: masked cells of arrays without a fill value (§4.4), catalogs with no columns (§1.3), unique cell ids and an optional id index for large grids (§1.1, §3.2), and size limits and the range of `order.bits` (§3.3).
- Metadata (§2.7, §3): well-known `attrs` keys for files, arrays, axes and table columns (from CF and STAC), including categorical legends and non-standard calendars; axis `attrs` and `bounds`; CRS as `AUTHORITY:CODE` or PROJJSON, with `crs_epoch`; planar edges; an irregular grid `bbox`; and library records that use STAC's `bbox` and projection fields.
- Spatial semantics (§3, §1.6): all areas are planar in CRS units, with the bias this gives on geographic CRSs and a recommendation to use projected ones; pixel area accounts for rotation; partial coverage in overviews documented, with companion `sum` arrays as the remedy. Geodesic areas and curvilinear grids are open questions.
- Performance and layout: the trailer records where the open block starts, so a remote open takes at most two requests (§2.1, §2.4); copy compaction writes all index pages together, and MAY order chunks spatial-major for ensemble time series (§4.3); guidance on entry chunks per file (§4.6); per-chunk and per-slice statistics, with which readers skip constant chunks and prune queries, and bounds per array (§4.6, §2.4); chunk records shared between index entries (§4.6); per-row-group column statistics in tables (§2.5), which replace the spatial index BLOB and the id index's group table (§3.2).
- Security considerations (§6.3): decoded-size limits against decompression bombs, bounds a reader MUST check, safe resolution of collection paths and library hrefs, resource limits, and the limits of CRCs and fingerprints. Non-normative rationale and reference-writer notes are marked as such (introduction). Media types for files and libraries and a libmagic entry (§8).

### Open questions

- After 0.2: an optional tree index over the catalog (rows grouped by a column hierarchy, with child lists per node) for UIs that browse choices level by level. Not planned for 0.2; the library's distinct catalog values (§8.3) cover simple browsing.
- A per-level consolidated index ordered spatial-major (each spatial chunk's entries across every entry chunk adjacent), for ensemble reads over many entries, if contiguous pages (§2.4) and spatial-major chunks (§4.3) prove not enough; and a two-level page directory, if collections (§8.1) prove awkward for files with many entries.
- zstd dictionaries for small objects (slices, small chunks, catalogs, index pages): a dictionary BLOB per array, named by a `zstd` step parameter. This would relax the one-frame, no-dictionary rule of §2. Measure first.
- Richer statistics: per-entry summaries in the manifest, means and histograms, and bloom filters for string key columns of large tables.
- A second level of spatial index (a packed Hilbert R-tree, as in FlatGeobuf) for grids too large for the group boxes in one table header.
- A "union" axis whose values only some entries have (filled elsewhere), if dense axes prove too strict.
- Topology for meshes with non-polygonal elements (UGRID edges and nodes as data locations).
- Further grid types, which the enumeration rule of §2.6 lets a later version add (an unknown grid `type` blocks the file):
  - `curvilinear`: structured cells, as many ocean and hydrodynamic models write, with spatial dims `y` and `x` like a regular grid, and two `(y + 1, x + 1)` arrays of corner coordinates in place of the transform. Overviews would group 2×2 blocks as on regular grids, and would be weighted by stored cell areas as on irregular ones, which needs a per-level `area` array. Such grids can be stored as `irregular` today, losing the `(y, x)` structure: 2-D chunks, neighbour lookup by index, and 2×2 overviews.
  - Discrete global grids (H3, HEALPix, S2), whose cells need no stored geometry.
- Geodesic areas, as a `requires` feature (§2.6): `area` and crosswalk areas in m² on the CRS's ellipsoid, per-row pixel areas for regular longitude–latitude grids, and overview `mean` weighted by them. It would need a rule for edges (§3) and a way for writers to agree on the results: computing the weights with `sin` gives last-bit differences between math libraries, so it would store per-row areas in a table rather than compute them.
- Built-in coverage weighting of overview means (a stored valid fraction per overview cell), if companion `sum` arrays (§1.6) prove awkward.
- Further dtypes (`float16`, complex) and table column types (`decimal128`, `struct`).
- Registering `decimal` and `xor` as Zarr v3 codecs so the chunk encoding is interoperable.
