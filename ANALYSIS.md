# Gulfo analyses

**Draft, `gulfo_analysis: 1`.** This document specifies analysis files: pipelines that derive new arrays from Gulfo datasets. It is a companion to the format specification (`SPEC.md`), whose sections it cites as "SPEC §n". The key words MUST, SHOULD and MAY are used as in RFC 2119. Notes marked *Rationale* and *Implementation* are not normative.

An analysis is a recipe, not data. It names its inputs (datasets in a library, SPEC §8.3, or files), and lists steps that select, combine, reduce and project them. Its result is a **derived dataset**: a set of named arrays with the same shape as stored ones, `(entry, <axes>, <spatial dims>)` (SPEC §1.2), with a catalog, axes, a grid and overviews. A reader can browse, query and read a derived dataset as it would a stored file, evaluating only the chunks a read needs. A writer can also **materialize** it into an ordinary Gulfo file.

Contents:

1. [Documents](#1-documents)
2. [Inputs](#2-inputs)
3. [Steps](#3-steps)
4. [Operations](#4-operations)
5. [Alignment](#5-alignment)
6. [Expressions](#6-expressions)
7. [Outputs](#7-outputs)
8. [Parameters and templates](#8-parameters-and-templates)
9. [Evaluation](#9-evaluation)
10. [Overviews](#10-overviews)
11. [Libraries and materialization](#11-libraries-and-materialization)
12. [Errors](#12-errors)
13. [Examples](#13-examples)

---

## 1. Documents

An analysis file is a YAML or JSON document with the extension `.gulfo-analysis.yaml` (or `.gulfo-analysis.json`). A minimal one:

```yaml
gulfo_analysis: 1
title: Probability of land
description: Share of ensemble members that classify each cell as land.

inputs:
  cover: {dataset: landcover/annual}

steps:
  - calculate: |
      case when cover in (1, 2) then 1.0     -- land
           when cover = 3       then 0.0     -- water
      end                                    -- other classes are missing
  - reduce: {over: [member], aggregate: mean}
  - cast: float32

outputs:
  probability: {attrs: {units: "1"}}
```

### 1.1 Encoding

- Documents are UTF-8. A reader MUST accept JSON (RFC 8259) and SHOULD accept YAML 1.2.
- YAML is read with the **core schema** of YAML 1.2: `yes`, `no`, `on` and `off` are strings, and `012` is the integer 12. A reader MUST reject anchors, aliases, tags other than the core schema's, and documents holding more than one YAML document.
- Values are checked against the types this document gives them. A number where a string is expected, or a string where a number is expected, is an error, never a conversion. Errors SHOULD give the line and column.
- A reader MAY limit the size of a document (at least 1 MiB) and its nesting depth (at least 64), as SPEC §6.3 limits other inputs.
- Unknown keys are errors, except inside `attrs` objects, which belong to the user. Ignoring a key could change the result, so the rule of SPEC §2.6 for unknown keys doesn't apply here.

> *Rationale.* YAML is for people: comments, block strings for long expressions, and readable diffs. JSON is for programs, which can write it without a YAML library. The strict reading rules remove YAML's usual surprises (implicit booleans and octals) and its denial-of-service risks (alias expansion).

### 1.2 Top-level keys

| Key | Type | Meaning |
|---|---|---|
| `gulfo_analysis` | integer, required | The version of this document's rules: `1`. A reader MUST reject a version it doesn't support. |
| `title`, `description` | string | As for files (SPEC §2.7). |
| `label` | string | A dimension tool's longer name for the row it replaces, e.g. `Difference: A − B` (§8.4). |
| `attrs` | object | Free metadata. Well-known keys are those of file `attrs` (SPEC §2.7). |
| `listed` | bool, default `true` | Whether a library lists the analysis for browsing. Unlisted analyses can still be opened by id. |
| `params` | object | Parameter declarations (§8). |
| `for_each` | object | Instantiation over library datasets (§8.3). |
| `id` | string template | The id of each `for_each` instance (§8.3). |
| `inputs` | object, required | Named inputs (§2). |
| `steps` | list | Operations, in order (§3). May be empty. |
| `outputs` | object, required | Named output arrays (§7). |

### 1.3 Canonical form and hash

The **canonical form** of an analysis is the JSON object that results from:

1. parsing the document;
2. expanding every shorthand to its full form (each section gives both);
3. removing `title`, `description`, `label`, `attrs` and `listed` at the top level, and `title` and `description` of parameters, which don't affect the result;
4. serializing with the JSON Canonicalization Scheme (RFC 8785).

The **pipeline hash** is `"sha256:"` followed by the lowercase hex SHA-256 of the canonical form's bytes. Two documents with the same hash compute the same result from the same inputs and parameters. The hash identifies the pipeline in library records and caches (§11).

Expressions are hashed as strings after removing comments and collapsing runs of whitespace outside string literals to one space, so reformatting an expression doesn't change the hash.

---

## 2. Inputs

`inputs` maps operand names to arrays:

```yaml
inputs:
  stage: {dataset: stage/annual}                         # by library id; the dataset's only array
  cover: {dataset: landcover/annual, array: class}       # one array of a dataset with several
  mask:  {href: ../static/mask.gulfo, array: wet}        # by path, relative to the analysis file
  prob:  {dataset: land_probability/annual}              # another analysis
  peak:  {dataset: stage/daily, select: {statistic: max}}
  data:  $data                                           # a dataset parameter (§8)
```

- `dataset` is a library id (SPEC §8.3). `href` is a path or URL relative to the analysis file, checked as SPEC §6.3 says for library hrefs. Exactly one of them is given. A dataset can be a file, a collection (whose catalog is the union catalog, SPEC §8.1) or another analysis.
- `array` names one array of the dataset. It MAY be left out when the dataset has exactly one array.
- `select` applies a `select` (§4.1) to the input before anything else sees it. It is shorthand for a first `select` step named after the input.
- A string `$name` is shorthand for `{dataset: $name}`, where `name` is a dataset parameter (§8).
- Input names follow the name rules of SPEC §1.2 and MUST match `[A-Za-z_][A-Za-z0-9_]*`, so expressions can refer to them. They MUST NOT be a keyword of the expression language (§6.1), `value`, `catalog`, `axis` or `cell`.
- Analyses MAY use other analyses as inputs. A cycle is an error.

*Full form:* `{dataset: <id>, array: <name>, select: {...}}` or `{href: <path>, array: <name>, select: {...}}`, with `array` filled in and `select` omitted when empty.

Each input is one array: a grid, a dtype and fill value, a catalog (possibly with no columns), and zero or more axes. These are known when the analysis is built, from the manifests and tables a reader loads when it opens a file (SPEC §2.4), or from the inferred schema of an input analysis. **Building an analysis reads no chunks.**

---

## 3. Steps

`steps` is a list. Each step is an object with exactly one operation key (§4), and optionally `as`:

```yaml
steps:
  - project: {of: salinity, to: grid(cover), method: mean}
    as: sal                       # name this result so later expressions can use it
  - calculate: "where(cover = 2 and sal > 5.0, axis.year)"
  - reduce: {axis: year, aggregate: min}
```

- Each step produces one array. The **current value** is the result of the previous step. Before the first step, it is the only input, and is undefined if there are several.
- Operations other than `calculate` and `mask` act on one operand: `of: <name>` if given, else the current value. Using the current value while it is undefined is an error.
- `as: <name>` gives the step's result a name, which later steps and outputs can use like an input name. Names MUST NOT repeat an input name or an earlier `as`.
- The current value can be used in expressions as `value`.

So steps form a chain, and `as` and `of` make any acyclic graph of operations. *Rationale:* a linear list reads top to bottom, as most analyses are written, without a separate graph syntax.

---

## 4. Operations

Each operation is defined by its effect on the **schema** (grid, dtype, fill, catalog, axes), which is computed when the analysis is built, and its effect on values.

| Operation | Schema | Values |
|---|---|---|
| `select` | fewer entries, axis positions or cells; scalar selections drop a dimension | unchanged |
| `calculate` | aligned operands (§5); dtype from the expression | elementwise expression |
| `mask` | unchanged | missing where a condition isn't true |
| `cast` | new dtype and fill | converted |
| `reduce` | fewer entries, or an axis reduced or binned | aggregated |
| `project` | another grid | aggregated through a crosswalk (SPEC §3.9) |

Names reserved for later versions: `concat`, `assign`, `stack`, `unstack`, and the aggregates `count_by_value` and `quantile`. A reader that doesn't support an operation or aggregate MUST reject the analysis.

### 4.1 `select`

```yaml
- select:
    of: stage                     # optional
    scenario: [low, high]         # catalog column: a list keeps the column
    statistic: mean               # a scalar keeps matching entries and drops the column
    year: {min: 2030, max: 2050}  # axis range, inclusive; either bound may be left out
    where: "member < 10 and model != 'b'"   # predicate over catalog columns
    bbox: [x0, y0, x1, y1]        # cells intersecting this box, in the grid's CRS
```

- A key that names a **catalog column** keeps the entries whose value is in the list, equals the scalar, or lies in the range. A key that names an **axis** keeps those positions, in axis order. A key that names both is an error.
- A **scalar** keeps the matching entries or the one matching position, and drops the column or axis: the result no longer varies along it. A scalar on a column also drops the columns it determines that vary with it: those with one value for each of its values, and more than one value in all, such as a run number that follows from the scenario. They describe the value that was removed, and would otherwise keep `x[scenario = 'high'] - x[scenario = 'low']` from aligning (§5). A scalar that matches no entries is an error; on an axis, a scalar that matches no position is an error. Lists and ranges keep the dimension, and MAY match nothing (an empty result).
- `where` is an expression (§6) over the catalog columns, written as bare names, that is true for the entries to keep.
- `cells` (a list of cell indexes, or for regular grids `[[y0, y1], [x0, x1]]` half-open windows) and `bbox` select cells. Cells outside the selection read as missing; the grid is unchanged. *Rationale:* the shape stays the grid's, so results line up with other arrays on the same grid.
- Values compare as SPEC §1.4 says. A date or timestamp is written as an ISO 8601 string.

Selections are pushed down: a read of the result reads only the selected input entries, positions and cells (§9.2).

### 4.2 `calculate`

```yaml
- calculate: "stage - elev / 1000.0"              # one expression
- calculate:                                       # local names, then the expression
    let:
      depth: "stage - elev / 1000.0"
    expr: |
      case when depth > 1.0  then 2
           when depth > 0.46 then 7
           else 6
      end
```

The expression (§6) is evaluated cell by cell over its aligned operands (§5). `let` binds names to expressions, each of which can use the names bound before it. The result's dtype follows the type rules (§6.3); its fill value follows §7.2.

*Full form:* `{let: {...}, expr: "..."}`, with `let` omitted when empty.

### 4.3 `mask`

```yaml
- mask: "value > 0 and cover != 3"
```

The current value where the condition is true, and missing elsewhere (including where the condition is missing). The condition can use any operand; operands are aligned with the current value (§5). Shorthand for `calculate: "where(<condition>, value)"`, which is its full form.

### 4.4 `cast`

```yaml
- cast: float32
- cast: {dtype: int8, fill: -128, saturate: false}
```

- Converts to `dtype`. Missing values stay missing, written as the new `fill` (§7.2).
- Float to integer truncates toward zero. A value outside the range of the new dtype is an error, unless `saturate: true`, which clamps it to the range. Integer to float rounds to nearest, ties to even. `bool` converts to 0 and 1, and a number converts to `bool` as `x != 0`.
- A value that equals the new fill value is an error (§7.2).

*Full form:* `{of: ..., dtype: ..., fill: ..., saturate: false}`.

### 4.5 `reduce`

`reduce` aggregates over entries (catalog columns) or along an axis. One step does one of the two.

**Over entries:**

```yaml
- reduce:
    over: [member]                 # reduce this column; every other column is a group key
    aggregate: mean
    weight: {member: {0: 0.5, 1: 0.25, 2: 0.25}}
```

- `over: [columns]` reduces those columns. The other columns are the group keys.
- `by: [columns]` keeps those columns as group keys and reduces the rest. Columns whose value is the same in every entry of each group are kept as well, so `by: [scenario]` keeps a `scenario_label` column that varies with it.
- Exactly one of `over`, `by`, `axis` and `dimension` is given. `by: []` reduces every entry to one.
- The output catalog has one entry per group, in the order of each group's first entry.
- `weight` is a catalog column of a numeric type, or a map from one catalog column to a weight per value. A value missing from the map is an error when the analysis is built. Weights MUST be finite and non-negative.

**Along an axis:**

```yaml
- reduce: {axis: year, aggregate: max}            # the whole axis: it is dropped

- reduce:                                          # binned: a new axis replaces it
    axis: day
    to: {name: month, key: "month_start(day)"}
    aggregate: mean
    weight: "1.0"                                  # optional; see below
    min_count: 25                                  # optional
```

- Without `to`, the whole axis is reduced and dropped.
- `to: {name, key}` bins the axis. `key` is an expression over the axis's values, written as the axis name, giving each position's bin. The new axis holds the distinct keys. It is sorted if the keys are strictly increasing along the source axis after merging equal neighbours, and otherwise categorical, in order of first appearance. Positions whose key is missing belong to no bin.
- `to` can be a list of `{name, key}`. Each key becomes its own axis, in the order listed, and the result has every combination of their values. A combination that no source position has is missing and not covered. *Rationale:* axes are single columns (SPEC §1.4), so `(year, month)` is two axes rather than one axis of pairs.
- `weight` is an expression over the axis values, or `duration(<axis>)`, the length of each position's bounds (SPEC §1.4). Weights MUST be finite and non-negative.
- `min_count` makes a bin missing where it has fewer valid values.
- The new axis's bounds are the smallest start and largest end of its members' bounds, if the source axis has bounds. Its `attrs` are the source axis's.
- A position of the result is covered (SPEC §2.4) if any of its source positions is.

**Along a dimension:** `dimension: name` reduces a catalog column or an axis, whichever `name` is: it is `over: [name, …]` for a column, with the columns it determines (those §4.1 drops with a scalar selection on it, such as a `scenario_label`, which would otherwise keep each value its own group), and `axis: name` (without `to`) for an axis. It lets a template reduce a `dimension` parameter (§8.1) without knowing which kind it is (`dimension: $dimension`). `weight` follows the form it resolves to.

**Aggregates.** Missing values are skipped, as in SQL. A group or bin with no valid values is missing, except for `count`, which gives 0.

| Aggregate | Result | Result dtype |
|---|---|---|
| `sum` | `Σ w·x` | int64 for integer and bool inputs without weights, else float64 |
| `mean` | `Σ w·x / Σ w` over valid values | float64 |
| `min`, `max` | the smallest or largest value | the input's |
| `first`, `last` | the first or last valid value, in entry or axis order | the input's |
| `mode` | the value with the largest total weight; ties go to the smallest value | the input's |
| `count` | the number of valid values | int64 |
| `argmin`, `argmax` | the axis value at the smallest or largest value; ties go to the first. Axes only. | the axis's |
| `range` | `max − min` | int64 for integer and bool inputs, else float64 |
| `std` | the population standard deviation, `sqrt(Σ w·(x − mean)² / Σ w)` | float64 |

Weights default to 1. `min`, `max`, `first`, `last`, `count`, `argmin`, `argmax` and `range` ignore weights, and giving one is an error. An integer `range` that overflows int64 is an error.

Sums are computed in float64 (or exactly, for integer `sum` without weights, where overflow of int64 is an error), adding values in entry order, or axis order (§9.3). `std` is computed in one pass in the same order (Welford's method: for each valid value, `W += w`, `d = x − mean`, `mean += d·w/W`, `M2 += w·d·(x − mean)`; the result is `sqrt(max(M2, 0)/W)`), so it too is the same bits everywhere.

### 4.6 `project`

```yaml
- project: {of: salinity, to: grid(cover), method: mean}
- project: {to: zones/basins, method: sum}       # a dataset id: its grid
- project: {to: domain, method: sum}              # every cell to one
```

- `to` is `grid(<operand>)`, a dataset id (the grid of that dataset), a grid fingerprint, or `domain`.
- `domain` is a regular grid of one cell (1×1, north-up, in the source grid's CRS) covering the source grid's box. Projecting to it computes totals or means over the whole grid, and keeps the result in the one shape, with spatial dims `y` and `x` of length 1. The source must be a north-up regular grid, or an irregular grid whose cells have geometry.
- The crosswalk is found in the library (SPEC §8.3, `crosswalks`), or built from the grid definitions for `resample` (SPEC §3.8). `crosswalk: <id or href>` names one when there are several.
- `method` is one of `mean`, `sum`, `min`, `max`, `mode` and `count`, as SPEC §3.9 defines them. It is required.
- Catalog and axes are unchanged. `count` gives int64, `mean` float64, and `min`, `max` and `mode` the input's dtype. `sum` gives int64 for integer and bool inputs when every source cell lies whole in one target cell (zones forward, `domain`, a resample whose cells align), since its weights are then all 1; otherwise float64.

---

## 5. Alignment

The operands of one expression are **aligned** before it is evaluated: each output element reads one element from each operand. This is how values from several inputs are combined without a join step. Alignment uses only catalogs and axis tables, so it happens when the analysis is built.

- **Grid.** Gridded operands MUST be on the same grid: the same fingerprint and the same cell subset (SPEC §1.5). Otherwise the analysis needs a `project`. Operands without spatial dims, such as `axis.year`, broadcast.
- **Axes.** An axis present in several operands MUST have the same name and dtype. The result has the values present in every operand that has the axis, in the order of the first such operand. An axis present in one operand only is broadcast across the others.
- **Entries.** The **keys** are the catalog columns that every operand with a catalog shares. Columns not shared by every operand are carried into the result from the operand that has them.
  - The result has one entry for each combination of entries, one per operand, with equal keys: an inner join, in the order of the first operand's entries, then the others'.
  - Each key value MUST match at most one entry in all operands but one, so the join is one-to-one or one-to-many. A many-to-many join is an error.
  - With no keys, the result is the cross product of the entries. It is an error if more than one operand has more than one entry, unless `align: {cross: true}` allows it.
  - `align: {on: [columns]}` sets the keys explicitly. Then a column that is shared but isn't a key MUST have equal values in every pair of matched entries, or be listed in `align: {drop: [columns]}`, which removes it from the result.
- Operands that a scalar selection has reduced along a column or axis (`x[year = 2030]`, §6.4) no longer have that dimension, so they broadcast along it.

`align` is a key of `calculate` or `mask`, next to `expr`:

```yaml
- calculate:
    expr: "cover * weight"
    align: {on: [scenario], drop: [model_version]}
```

*Rationale.* Intersecting axes lets "this year against every year" and "the years two datasets share" work without asking the author to select them first. Rejecting many-to-many joins catches the usual mistake: combining two operands that both have several entries per key, which would multiply the result.

---

## 6. Expressions

Expressions are written in a small typed language with SQL-like syntax.

### 6.1 Syntax

```ebnf
expr      = or ;
or        = and { "or" and } ;
and       = not { "and" not } ;
not       = "not" not | compare ;
compare   = sum [ cmp_op sum
                | "is" [ "not" ] "null"
                | [ "not" ] "in" list
                | [ "not" ] "between" sum "and" sum ] ;
cmp_op    = "=" | "!=" | "<>" | "<" | "<=" | ">" | ">=" ;
sum       = product { ( "+" | "-" ) product } ;
product   = unary { ( "*" | "/" | "//" | "%" ) unary } ;
unary     = "-" unary | postfix ;
postfix   = primary [ "[" selector { "," selector } "]" ] ;
selector  = ( name | param ) ( "=" literal | "in" list | "between" literal "and" literal ) ;
list      = "(" literal { "," literal } ")" | param ;
primary   = literal | name | name "." name | call | case | param | "(" expr ")" ;
call      = name "(" [ expr { "," expr } ] ")" | "cast" "(" expr "as" name ")" ;
case      = "case" { "when" expr "then" expr } [ "else" expr ] "end" ;
literal   = number | string | "true" | "false" | "null" | param ;
param     = "$" name | "${" name { "." name } "}" ;
```

- Keywords (`and`, `or`, `not`, `in`, `between`, `is`, `null`, `true`, `false`, `case`, `when`, `then`, `else`, `end`, `as`, `cast`) are lowercase.
- `name` matches `[A-Za-z_][A-Za-z0-9_]*`. A catalog column or axis whose name doesn't is written in double quotes, as in SQL: `"run-id"`.
- Strings are in single quotes, with `''` for a quote. Numbers are decimal: `12`, `-3`, `0.5`, `1e-3`. A number with `.` or an exponent is a float.
- `--` starts a comment to the end of the line.
- `case` needs at least one `when`.
- A `values` parameter (§8.1) stands for its whole list after `in`, alone (`year in $years`) or as an item of a list (`(2020, $years)`). Anywhere else it is an error.

**Names** in an expression refer to:

- an input or step name: that operand;
- `value`: the current value;
- `axis.<name>`: the values of an axis of the aligned result, broadcast along it, so `where(x > 0, axis.year)` gives the year at each position;
- `catalog.<column>`: the values of a catalog column, broadcast along the entries;
- `cell`: the cell index (irregular grids), as int64;
- a name bound by `let`.

In `select.where`, in reduce `key` and `weight` expressions and in selectors, bare names refer to catalog columns or axis values instead.

### 6.2 Missing values

Every value is either valid or **missing**. An input value is missing where it equals the fill value, is NaN, or is at a masked pixel (SPEC §1.2, §4.4). Missing values behave like SQL `NULL`:

- An operator or function with a missing operand gives a missing result, except as listed here.
- `and` and `or` use three-valued logic: `false and null` is `false`, `true or null` is `true`.
- `x is null` is true where `x` is missing. `coalesce(a, b, …)` gives its first valid argument.
- A `when` or `where` whose condition is missing doesn't match. A `case` with no matching arm and no `else` gives a missing value.
- A float operation whose result is NaN, such as `0.0 / 0.0` or `sqrt(-1.0)`, gives a missing value. NaN is never data (SPEC §1.2). Infinities are values.
- Integer division or `%` by zero gives a missing value.

### 6.3 Types

Expression values have one of the types `bool`, `int64`, `float64`, `string`, `date32` or `timestamp` (the last three only from catalog and axis values and literals). Array operands of other dtypes are widened on reading: signed and unsigned integers to int64, float32 to float64. A uint64 value above the int64 range is an error.

- Arithmetic (`+ - * // %`) on `int64` gives `int64`, and on any `float64` operand gives `float64`. Overflow of int64 is an error.
- `/` always gives `float64`. `//` is floor division, and `%` has the sign of the divisor, as in Python.
- `bool` operands in arithmetic count as 0 and 1.
- Comparisons give `bool`, and compare values exactly as numbers: `int64` 2^53+1 is greater than `float64` 2^53.
- `case` arms, `coalesce` and `where` with both value arguments unify their types: `bool` < `int64` < `float64`. Mixing a string or date with a number is an error.
- Dates and timestamps compare with each other and with ISO 8601 literals. `date - date` gives days as `int64`.

The result of `calculate` has the expression's type: `bool`, `int64` or `float64`. A narrower dtype needs a `cast`.

*Rationale.* Computing in int64 and float64 and casting at the end avoids silent overflow in intermediate values, and makes results independent of the input dtypes.

### 6.4 Selectors

`x[col = v, axis in (a, b)]` is a `select` written inline: `=` is a scalar selection, which drops the dimension (§4.1), and `in` and `between` keep it. Selectors are how one operand is compared with another part of itself:

```yaml
- calculate: "stage[scenario = 'high'] - stage[scenario = 'low']"   # aligns on the other columns
- calculate: "cover[year = 2025] * 10 + cover"                       # the base year against every year
```

### 6.5 Functions

| Function | Result |
|---|---|
| `abs(x)`, `floor(x)`, `ceil(x)`, `sqrt(x)`, `exp(x)`, `ln(x)`, `log10(x)` | as usual; float results for float arguments |
| `round(x)`, `round(x, d)` | to nearest, ties to even, at `d` decimal places (default 0) |
| `pow(x, y)` | `x^y` in float64 |
| `min(a, b, …)`, `max(a, b, …)` | the smallest or largest argument; missing if any is |
| `clamp(x, lo, hi)` | `min(max(x, lo), hi)` |
| `coalesce(a, b, …)` | the first valid argument |
| `where(c, x)` | `x` where `c` is true, else missing |
| `where(c, x, y)` | `x` where `c` is true, else `y` (also where `c` is missing) |
| `cast(x as t)` | as `cast` (§4.4), within an expression |
| `year(t)`, `month(t)`, `day(t)`, `doy(t)` | calendar parts of a date or timestamp, as int64 |
| `month_start(t)`, `year_start(t)` | the first day of the month or year, as a date |
| `truncate(t, unit)` | the start of the `'week'`, `'month'`, `'quarter'` or `'year'`, as a date |
| `water_year(t, m)` | the year in which the water year starting in month `m` ends |

Calendar functions use the proleptic Gregorian calendar. An axis with a `calendar` other than `standard` (SPEC §2.7) is an error for them.

Floating-point functions SHOULD be correctly rounded. A reader whose math library isn't (for `exp`, `ln`, `log10`, `pow`) may differ from another in the last bit; `sqrt`, `round` and arithmetic MUST be exact as IEEE 754 defines them.

---

## 7. Outputs

```yaml
outputs:
  probability: {overview: nearest, attrs: {units: "1", long_name: Probability of land}}
  depth:       {from: depth, dtype: int16, fill: -32768, decimals: 2}
```

- Each key names an output array, following the name rules of SPEC §1.2.
- `from` is an input or step name. It MAY be left out for one output, which then takes the current value.
- `dtype`, `fill` and `saturate` apply a final `cast` (§4.4).
- `overview` is the output's overview method (SPEC §1.6). If left out, the reader infers one (§10).
- `decimals` is as for stored arrays (SPEC §2.4): `mean` and `sum` overview values are rounded to it.
- `attrs` are the array's attributes (SPEC §2.7). Without them, an output that is a passed-through input keeps the input's `attrs`. Other outputs, and outputs with `attrs`, inherit their inputs' display metadata (SPEC §2.8) for the catalog columns and axes they keep: the `dimensions` items and `default` values naming them, each name from the first input that has it, with inputs in the order their step reads them. `attrs` that give `dimensions` or `default` replace the inherited one. Nothing else of these is inherited: a computed array's values have a new meaning, so the inputs' `style`, `units`, `display` and `long_name` don't apply.
- An output also credits the sources of its inputs. Unless its `attrs`, the input it passes through or the analysis's own `attrs` (§1.2) have an `attribution` (SPEC §2.7), it gets that of the inputs it is computed from, each the array's or else its file's: the distinct ones, with inputs in the order their step reads them.
- `chunks` MAY give a chunk shape for evaluation and materialization (§9.1).

### 7.1 Catalog and axes

The output's catalog and axes are those of its step. Their `attrs` carry over from the inputs: a column or axis that comes from one input keeps that input's `attrs`.

### 7.2 Fill values

Integer and bool results need a fill value for missing elements. In order:

1. the `fill` given in `cast` or `outputs`;
2. the fill value of the first operand of the step with the same dtype;
3. for integers, the dtype's minimum value; for floats, NaN; for `bool`, there is none, and a missing `bool` value is an error.

A valid result equal to the fill value is an error, since it would read back as missing.

---

## 8. Parameters and templates

### 8.1 Declarations

```yaml
params:
  a: {type: value, of: stage.scenario}
  b: {type: value, of: stage.scenario}
  threshold: {type: float, default: 0.5, min: 0.0, max: 1.0}
inputs:
  stage: {dataset: stage/annual}
steps:
  - calculate: "where(stage[scenario = $a] - stage[scenario = $b] > $threshold, 1)"
```

| Type | Value | Extra keys |
|---|---|---|
| `int`, `float`, `string`, `bool` | a literal | `default`, `min`, `max`, `choices` (a list) |
| `value` | one value of a catalog column or axis | `of: <input>.<column or axis>`; the input and the column may be parameters (`of: data.dimension`); `after: <parameter>` |
| `values` | a non-empty list of distinct values of a catalog column or axis | as `value`, without `after`; `min`, `max` and `choices` apply to each value |
| `dimension` | the name of a catalog column or axis | `of: <input>` (an input or a dataset parameter) |
| `array` | the name of an array of a dataset | `of: <input>` (an input or a dataset parameter); `categorical: true` or `false` to require an array with or without `categories` (SPEC §2.7) |
| `dataset` | a library dataset id | `match` (§8.3) |

- Parameters are used as `$name` in expressions and selector values, and as `${name}` inside strings (§8.2). A `dimension` parameter can appear where a column or axis name can: as a selector name, a `select` key, and in `over`, `by`, `axis` and `dimension` (§4.5). A `values` parameter can appear after `in` (§6.1) and as a `select` value, where it is a list (`{$dimension: $years}`).
- `after: b` on a `value` parameter requires its value to come after that of `b`, another `value` parameter with the same `of`: greater, for numbers, and later in character order, for strings (so ISO 8601 dates and timestamps compare in time). It keeps a "change since" tool from being set backwards. A `dataset` parameter can appear only as an input, and an `array` parameter only as an input's `array` (`{dataset: $data, array: $array}`).
- Every parameter MAY have a `title` and a `description`, a label and an explanation for clients that ask for values (`title: Later year`). Like the top-level ones, they are left out of the canonical form (§1.3).
- Values are checked against the declaration and, for `value`, `dimension` and `array`, against the resolved input's catalog, axes and arrays.
- A parameter changes which data is read, never the structure of the pipeline: the steps and their order are fixed, so the schema can be inferred for any valid values.

An analysis with parameters that have no default is a **template**: opening it needs values for them (`open(id, params={…})`).

### 8.2 String templates

String values of `id`, `title`, `description`, `attrs`, input `dataset` and `href` MAY contain `${path}`, which is replaced by:

- `${name}`: the value of parameter `name`;
- `${name.id}` for a dataset parameter: its id;
- `${name.attrs.a.b}`: the value at key `a`, then key `b`, of the dataset's `attrs` (the library record's, SPEC §8.3).

`$name` alone, for a dataset parameter, is its id.

A path that doesn't exist is an error. A non-string value is written as JSON. `$$` stands for `$`.

In expressions, `${name.attrs.a}` is a literal: the number, string or bool found there. So is a `select` value that is one `${path}` and nothing else. This lets a dataset's own metadata, such as the year a scenario starts, configure the analysis.

### 8.3 `for_each`

`for_each` turns a template into one derived dataset per matching library dataset:

```yaml
for_each:
  data: {match: {attrs: {dataset: {variable: cover}}}}
id: "cover_change/${data.attrs.dataset.time_unit}/${data.attrs.dataset.grid}"

inputs:
  cover: $data
steps:
  - calculate: "cover[year = ${data.attrs.dataset.base_year}] * 10 + cover"
```

- Each key of `for_each` names a `dataset` parameter. It MAY be declared in `params`; if not, it is declared as `{type: dataset}`.
- `match` is an object. A library dataset matches when `match` is a **subset** of its record: every key of `match` is in the record, with an equal value, or, for objects, a value that `match`'s object is a subset of. Only the record's `id`, `kind` and `attrs` are compared.
- A library writer (§11) matches the files and collections it lists, and every dataset of its child libraries. Analyses in the same library aren't matched, so the instances don't depend on the order in which analyses are built.
- It writes one record per match, with `id` expanded from the template. Ids MUST be unique (SPEC §8.3); two matches that give the same id are an error.
- With several `for_each` keys, the instances are the combinations of their matches.
- An instance whose template needs more parameters is still a template, and is listed with its remaining declarations.

*Rationale.* Keeping the matching data in `attrs` lets a new dataset gain every analysis that applies to it, without editing the analyses. A collection (SPEC §8.2) is matched by its own `attrs`, so a dataset split into one file per run is matched once, not once per file.

### 8.4 Dimension tools

A template whose parameters without defaults are

- one `dataset` parameter,
- one `dimension` parameter of it,
- at most one `array` parameter of it,
- any number of `value` and `values` parameters of that dimension (`of: data.dimension`), and
- any number of literals (`int`, `float`, `string`, `bool`)

is a **dimension tool**: an analysis along one dimension of whichever dataset is chosen, such as a difference between two years, a change from a baseline scenario, or a spread across scenarios. A browsing client MAY offer it on each dimension of each dataset that its `dataset` parameter's `match` accepts, filling in the dataset, the dimension and the array chosen, asking for the `value` and `values` parameters among that dimension's values (with defaults that satisfy `after`) and for the literals, and showing the result in place of the dataset. The template's `title` names the tool, e.g. in a menu of tools; its `label`, if any, is a longer name for the dimension's row while the tool is applied, such as `Difference: A − B`, naming the parameters asked for below it. Clients leave other templates out of browsing, since they can't be opened without values.

A spread across the chosen dimension (§13) asks for no values at all.

---

## 9. Evaluation

### 9.1 Blocks

A reader evaluates an analysis one **block** at a time: a range of output entries, ranges of output axis positions, and one spatial chunk. For each operation it determines the input region the block needs, reads only those chunks, and computes the block. Blocks are independent. A reader SHOULD bound its memory by the block size rather than by the size of the inputs; for `reduce` over entries, it folds the input entries of each group into accumulators one chunk at a time.

The output chunk shape is `chunks` (§7) if given, else that of the input with the largest number of elements, adjusted to the output's dimensions.

### 9.2 Reads and catalog queries

A derived array's catalog, axes and grid are known without evaluating it (§2). So a reader can:

- answer catalog queries on the output catalog, with any predicate it supports for stored catalogs;
- map each selected output entry to the input entries it is computed from (its **provenance**: one entry per operand after alignment, every entry of the group after `reduce`), and read only those;
- map selected axis positions to input positions (a bin to its source positions);
- map selected cells to input cells: unchanged through elementwise operations, and through `project` to the source cells paired with them in the crosswalk.

A query on a catalog column or axis that the analysis removed is an error that names the step that removed it.

### 9.3 Determinism

Results MUST NOT depend on the block size, the number of threads, the chunk shapes of the inputs, or whether the result was materialized. Sums and means add their terms in a fixed order: group members in entry order, axis bins in axis order, crosswalk pairs in the crosswalk's order. With correctly rounded functions (§6.5), every conforming reader then computes the same bits.

---

## 10. Overviews

A derived array is read at overview level `k` (SPEC §1.6) in one of two ways:

- **Exact:** the level-k values that materializing level 0 and building overviews with the output's method would store.
- **Fast:** the analysis evaluated on the inputs' level-k values.

For many analyses the two are equal, and a reader can tell from the analysis alone. The **overview inference** assigns each step the set of methods `M` for which evaluating the step on its inputs' level-k values gives exactly the method-`M` level-k overview of its level-0 result. It starts from each input's stored method, and applies these rules:

| Step | `nearest` kept | `min`, `max` kept | `mode` kept | `mean`, `sum` kept |
|---|---|---|---|---|
| `calculate`, `mask`, `cast`, with every gridded operand on one grid | if every gridded operand has `nearest` | for one gridded operand, under a function that is non-decreasing (keeps both) or non-increasing (swaps them), and maps missing to missing | for one gridded operand, under a recode that is one-to-one and keeps the order of values | no |
| `select` | yes | yes | yes | yes |
| `reduce` over entries or along an axis | yes, any aggregate | `max` of `max`, `min` of `min` | no | no |
| `project` from a grid's pixels to zones (many to one) | no | no | no | no |
| `project` from zones to pixels, where each pixel has one source cell | yes | yes | yes | no |

`nearest` is kept by any per-cell function because every level-k `nearest` value is the value of one fixed level-0 cell (SPEC §1.6), whatever the values are. Inputs on different grids, inputs without overviews, and inputs whose levels differ give the empty set from that point.

The table gives the most a reader may infer. A reader MAY infer a subset (an empty set is always correct): a smaller set only costs speed, never correctness. Gulfo's reader keeps `min`, `max` and `mode` through a `cast` only when it widens the dtype and keeps the fill value, and keeps only `nearest` through `calculate` and `mask`. For `project` it infers `nearest` only from a `zones` crosswalk used in reverse (SPEC §3.8), whatever the source's overviews, and nothing for other projections or for expressions that use `cell` (§6.1).

If the output's `overview` method is in its inferred set, fast reads are exact. If no method was declared, a reader uses the inferred method, preferring `nearest`, then `mode`, `min`, `max`; if none was inferred, the stored method of the first input, else `nearest`.

`mean` and `sum` levels are rounded to the output's `decimals` (§7); without `decimals` they are not rounded.

**Levels.** An output has the overview levels at which its inputs can all be evaluated: the levels its inputs have in common. A `project` from zones to pixels through a `zones` crosswalk can be evaluated at every level of its grid's default depth: a level-k pixel takes the value of the cell that holds the level-0 pixel its `nearest` overview samples, read from the zones array's `nearest` overview if it has one, else from level 0. An output with none (after another `project`, or with no inputs that have overviews) has the default depth of its grid, and is evaluated only at level 0.

**Masks.** An exact level-k value is missing where the level-k mask (SPEC §1.6) is false, as for stored arrays. For `nearest`, it is also missing where the level-0 cell it takes its value from is masked, since that cell's value is missing at level 0.

*Rationale for `mean` and `sum`.* Linear analyses such as `a·x + b` commute with means mathematically but not in floating point: `mean(a·x + b)` and `a·mean(x) + b` round differently, and differ wherever operands are missing in different cells. A reader MAY report such outputs as **exact up to rounding** where the operands' validity matches, but MUST NOT call them exact.

**Read modes.** A reader offers:

- `prefer: speed`: fast reads, marked approximate unless the inference proves them exact. Above the levels the inputs can be evaluated at, levels are built up from the deepest one;
- `prefer: exact` (the default): fast reads where the inference proves them exact; otherwise the materialized result (§11.2) if it is fresh; otherwise evaluation at the highest level `j < k` from which exact values can be computed (usually 0), followed by building levels `j+1..k` with the output's method, one block at a time. A reader MAY refuse a read whose cost exceeds a limit, and SHOULD then suggest materializing.

---

## 11. Libraries and materialization

### 11.1 Library records

A library writer (SPEC §8.3) finds analysis files below its prefix, as it finds Gulfo files, and writes a record for each analysis and each `for_each` instance:

```jsonc
{"href": "analyses/land_probability.gulfo-analysis.yaml", "kind": "analysis",
 "id": "land_probability/annual",
 "title": "Probability of land", "description": "...",
 "pipeline": "sha256:9f2c…",                                    // §1.3
 "inputs": [{"name": "cover", "href": "landcover/annual.gulfoc", "id": "landcover/annual",
             "uuid": "0193c4e2-…", "generation": 12}],
 "for_each": {"data": "landcover/annual"},                       // instances only: the matched ids
 "params": {},                                                   // declarations of free parameters
 "listed": true,
 "grid": "gulfo1-sha256:…",
 "arrays": {"probability": {"dtype": "float32", "fill_value": "NaN", "dims": ["entry", "year", "y", "x"],
                            "entries": 4, "levels": 6, "inferred": true,
                            "overview": {"method": "nearest", "exact_from_inputs": true},
                            "catalog": {...}, "axes": [...]}},
 "materialized": {"href": ".gulfo-cache/9f2c….gulfo", "uuid": "…", "generation": 1},
 "size": 812, "updated": "2026-12-21T10:00:00Z"}
```

- `arrays` has the same summaries as file records, from the inferred schema. `"inferred": true` marks counts that may overstate: `entries_with_data` and axis `data` are computed from the inputs' coverage (a union for aggregates, an intersection for alignment), not from values.
- `overview` gives the method and whether fast reads are exact (§10).
- `materialized` is present when the library writer found a fresh materialized result (§11.2) in the cache: its `href` relative to the library and its file's `uuid` and `generation`.
- `inputs` records each input's identity when the record was written: its `name`, its `id` if it was named by one, its `href` relative to the library, and the `uuid` and `generation` of a file or collection index, or the `pipeline` of an analysis. `size` and `updated` are the analysis file's.
- A template (an analysis or instance that still has parameters without defaults) has no `pipeline`, `grid`, `arrays` or `inputs`; `params` lists its declarations.
- A record is **stale** when the analysis file's `size` or `updated` has changed, an input's `uuid` or `generation` has, or an input analysis's record is stale or has another `pipeline`.
- `id` is the expanded `id` template for instances, else the `attrs` `id`, else the href without its extension.
- Unlisted analyses (`listed: false`) have records with `"listed": false`; clients SHOULD leave them out of browsing.

### 11.2 Materialization

Materializing evaluates the whole analysis and writes it to a Gulfo file, with overviews built by the normal writer, so they are exact. Every output must be on one grid. The file's manifest `attrs` are the analysis's `attrs` plus its identity under `analysis`:

```jsonc
"analysis": {"pipeline": "sha256:9f2c…", "params": {"threshold": 0.5},
             "inputs": [{"name": "cover", "identity": {"uuid": "0193c4e2-…", "generation": 12}}]}
```

An input's `identity` is the `uuid` and `generation` of its file or collection index, a list of those for a collection without an index, or the identity of an input analysis. A library record lists the file under `materialized`.

A materialized result is **fresh** while the pipeline hash, the parameter values, and every input's `uuid` and `generation` are unchanged, recursively for inputs that are analyses. Readers use it only when fresh. Materializing is explicit; readers never do it as a side effect of a read.

Caches go in `.gulfo-cache/` beside the library file. A result is named `<hash>.gulfo`, with `<hash>` the hex digits of the pipeline hash, or `<hash>-<p>.gulfo` when parameters were given, with `<p>` the first 16 hex digits of the SHA-256 of the canonical parameter values. Library writers skip `.gulfo-cache/` when finding files.

---

## 12. Errors

A reader MUST reject an analysis, when it is built, that:

- breaks a rule of §1 (encoding, unknown keys, version);
- names an input that doesn't resolve, or forms a cycle;
- uses an undefined name, or an undefined current value;
- combines operands on different grids without `project`;
- has an ambiguous or many-to-many alignment, or an unallowed cross product (§5);
- has an expression that doesn't type-check (§6.3);
- selects or reduces a column or axis that the operand doesn't have, or uses a weight that is missing, negative or not finite;
- uses an operation, aggregate or function it doesn't support.

When it runs, a reader MUST report:

- integer overflow, values out of range in a `cast` without `saturate`, and valid values equal to the fill value;
- inputs that changed since the analysis was built (their `uuid` or `generation`), unless it rebuilds the analysis.

Errors SHOULD name the step (by index and `as` name) and, for expressions, the position in the expression.

---

## 13. Examples

**A per-scenario difference against a base year.** For each dataset whose attrs say it holds land cover, the change of class since the year recorded in the dataset's attrs:

```yaml
gulfo_analysis: 1
title: Land cover change
for_each:
  data: {match: {attrs: {dataset: {variable: cover}}}}
id: "cover_change/${data.attrs.dataset.grid}"
inputs:
  cover: $data
steps:
  - calculate: "cover[year = ${data.attrs.dataset.base_year}] * 10 + cover"
  - cast: int16
outputs:
  change: {overview: nearest}
```

Its catalog is the input's; its `year` axis is the input's; reading one year reads that year and the base year of the selected entries. Every step keeps `nearest`, so overviews are exact from the inputs'.

**Monthly means of daily data, then the ensemble mean:**

```yaml
gulfo_analysis: 1
title: Monthly mean stage
inputs:
  stage: {dataset: stage/daily, select: {statistic: mean}}
steps:
  - reduce:
      axis: day
      to: {name: month, key: "month_start(day)"}
      aggregate: mean
      min_count: 20
  - reduce: {over: [member], aggregate: mean}
  - cast: float32
outputs:
  stage: {overview: mean, decimals: 2, attrs: {units: m}}
```

**Zonal totals:**

```yaml
gulfo_analysis: 1
title: Flooded area by basin
inputs:
  depth: {dataset: depth/annual}
  basins: {dataset: zones/basins}
steps:
  - calculate: "where(depth > 0.3, 1.0, 0.0)"
  - project: {to: grid(basins), method: sum}
outputs:
  flooded_cells: {}
```

**A two-value comparison chosen by the caller** (a dimension tool, §8.4):

```yaml
gulfo_analysis: 1
title: Difference
label: "Difference: A − B"
params:
  data:      {type: dataset}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data}
  a:         {type: value, of: data.dimension}
  b:         {type: value, of: data.dimension}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - calculate: "x[$dimension = $a] - x[$dimension = $b]"
outputs:
  difference:
    attrs: {long_name: Difference, style: {type: stretch, colors: ["#2166ac", "#f7f7f7", "#b2182b"], center: 0}}
```

**A spread along any dimension** (a dimension tool with no values to ask for; `dimension` reduces a column or an axis alike, §4.5):

```yaml
gulfo_analysis: 1
title: Spread
params:
  data:      {type: dataset}
  dimension: {type: dimension, of: data}
  array:     {type: array, of: data, categorical: false}
inputs:
  x: {dataset: $data, array: $array}
steps:
  - reduce: {dimension: $dimension, aggregate: std}
outputs:
  spread:
    attrs: {long_name: Standard deviation, style: {type: stretch, colors: ["#ffffcc", "#41b6c4", "#253494"], min: 0, percentiles: [0, 98]}}
```
