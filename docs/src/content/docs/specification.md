---
title: Specification
description: The documents that define Gulfo files and analyses, for people who write software that uses them.
sidebar:
  label: Overview
---

You don't need these pages to use Gulfo. They're for writing software that reads or writes its files, and for knowing exactly what a file holds.

- [**File format**](/gulfo/specification/format/): what's in a `.gulfo` file, byte by byte, and how libraries describe many files.
- [**Analyses**](/gulfo/specification/analysis/): what a `.gulfo-analysis.yaml` file can say, and what each operation computes.

The format is a draft, and may still change. The [release notes](/gulfo/release-notes/) say what changed in each version.

## Writing a reader

Each document has enough detail to write a reader without looking at Gulfo's own code. Two things help you check yours:

- [Test files](/gulfo/specification/conformance/) that a reader must read, or refuse, with the values to expect.
- A [reference reader](/gulfo/specification/reference-reader/), short and written in Python from the specification alone.
