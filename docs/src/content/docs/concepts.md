---
title: Concepts
description: The parts of a Gulfo file, in plain words.
---

You can use Gulfo without knowing this. It helps when you choose block sizes, or wonder why something is fast or slow.

## The parts of a file

| Part | What it is | In the flood example |
|---|---|---|
| **Grid** | Where things are: pixels or polygons | 400 × 600 pixels of 30 m |
| **Array** | One thing that was measured or modeled | `depth` |
| **Catalog** | A table with a row for each run | the scenario's name |
| **Axis** | A list that all the runs share | the years |
| **Chunks** | The blocks that the values are stored in | 1 run × 10 years × 256 × 256 pixels |
| **Overviews** | Coarser copies, for zooming out | two of them |

**Catalog or axis?** Use an axis for what's the same in every run, such as years. Use the catalog for what tells the runs apart. A run can have several columns there: scenario, model and version, say.

## Why reads are small

At the end of the file is an index that says where each chunk is. A program reads that first, and then only the chunks it needs. Over the web, chunks that are close together come in one request.

## Choosing chunk sizes

Chunks are a balance:

- **More years in a chunk** makes histories quicker, and single maps slower.
- **A larger area in a chunk** makes whole maps quicker, and single places slower.

Good places to start:

- **Pixels:** 1 run, 10 to 20 years, 256 × 256 pixels.
- **Polygons, yearly values:** 1 run, all the years, 1,024 polygons or more.
- **Polygons, daily values:** 1 run, 366 days, 256 polygons.

## Why files are small

Gulfo has several ways to compress a chunk. It tries them and keeps the smallest result, for each chunk. Values that change little from year to year, or between neighbors, shrink the most. Nothing is rounded: you get back exactly what you stored.

Overviews are the exception to "exact". They are summaries, such as averages, and don't replace the full values.

## Going deeper

The [format specification](/gulfo/specification/format/) has every detail. It's enough to write a reader of your own, and we've [done that](/gulfo/specification/reference-reader/) to check it.
