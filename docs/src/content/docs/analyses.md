---
title: Calculate new maps
description: Describe a calculation in a short text file, and read its results like any other data.
---

Often the map you need isn't in the file, but can be worked out from it: the change between two years, or the share of scenarios in which a place floods.

You can write that as an **analysis**, a short recipe in a text file. Gulfo works out only the part you ask for, when you ask for it.

## An example

In what share of the scenarios is the water deeper than half a meter? Save this as `wet.gulfo-analysis.yaml`, beside the `flood.gulfo` from [your first file](/gulfo/first-file/):

```yaml
gulfo_analysis: 1
inputs:
  depth: {href: flood.gulfo, array: depth}
steps:
  - calculate: "depth > 0.5"
  - reduce: {over: [scenario], aggregate: mean}
outputs:
  chance: {overview: mean}
```

The first step gives yes or no for each pixel, year and scenario. The second takes the average over the scenarios, so 1 means all of them and 0 means none.

Read it as if it were a file:

```python
a = gulfo.open_analysis("wet.gulfo-analysis.yaml")
chance = a["chance"].read(year=2050)
```

## Keep the result

If you'll read a result often, save it as an ordinary Gulfo file:

```python
a.materialize("wet.gulfo")
```

## More

Analyses can also pick out years, combine several datasets and move values from pixels to polygons. The [full description](/gulfo/specification/analysis/) covers every step.
