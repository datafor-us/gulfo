---
title: Add runs and years
description: Add to a Gulfo file as new results arrive.
---

You don't need all the data at the start. Open the file with `"a"` to add to it.

## Add a run

```python
with gulfo.open("flood.gulfo", "a") as f:
    f["depth"].append({"scenario": ["extreme"]}, new_depth)   # 1 run, 30 years, 400 × 600
```

What's already in the file stays where it is. If your program stops partway, the file is still good: it opens as it was before.

## Add years to a run

If a model writes one year at a time, add the run first, and then its years as they come:

```python
with gulfo.create("flood.gulfo", grid) as f:
    f.create_array("depth", "float32", axes={"year": years}, chunks=(1, 10, 256, 256), overview="mean")
    f["depth"].append({"scenario": ["low"]})             # the run, with no values yet

for i, year in enumerate(years):
    depth = run_model(year)                              # your own code: 400 × 600 values
    with gulfo.open("flood.gulfo", "a") as f:
        f["depth"].write(depth[None, None], entry=0, year=i)
```

When writing, `entry` and `year` are positions counted from 0, not names: the first run, and the year at place `i` in the list. `depth[None, None]` turns the map into 1 run × 1 year × 400 × 600.

## Tidy up when you're done

Writing in small pieces leaves the file larger and slower to read than it could be. Compact it once a run is complete, and before you share it:

```python
gulfo.compact("flood.gulfo")
```

This works in place, so nobody should have the file open. To leave the original alone, give a second name: `gulfo.compact("flood.gulfo", "flood-final.gulfo")`.

## Many files as one

If several computers each write their own file, you can read the files as one:

```python
c = gulfo.open_collection(["run1.gulfo", "run2.gulfo"])
c["depth"].read(year=2050)   # from every file
```

The files must have the same grid and the same kind of values.
