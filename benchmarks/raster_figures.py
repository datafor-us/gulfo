"""Raster figures: compaction modes and codec selection (README "Compaction", SPEC §5), chunk
index sizes (SPEC §4.6) and the Blosc comparison (SPEC §5), on a synthetic annual int32
raster (see synthetic.py) written one year per session.

    uv run --project crates/gulfo-py python benchmarks/raster_figures.py [OUT_DIR] [--height 3072 --width 4096 --years 45]

Each way of compacting works on its own file, written the same way. "single pipeline" and
"first" declare their pipelines or selection mode on the array; slices are the same in every
file, since they use the first pipeline, and for int32 with a time axis the default list starts
with the single pipeline. Stored sizes and pipeline choices are read with the independent reader.
"""

import argparse
import json
import os
import shutil
import sys
import time

import numcodecs
import numpy as np
import zstandard

import gulfo
import gulfo_reference
from gulfo import _gulfo

sys.path.insert(0, os.path.dirname(__file__))
import measure as M
import synthetic as S

ap = argparse.ArgumentParser()
ap.add_argument("out", nargs="?", default="/tmp/gulfo-bench")
ap.add_argument("--height", type=int, default=3072)
ap.add_argument("--width", type=int, default=4096)
ap.add_argument("--years", type=int, default=45)
args = ap.parse_args()
OUT, H, W, YEARS = args.out, args.height, args.width, args.years
os.makedirs(OUT, exist_ok=True)
CHUNKS = (1, 15, 512, 512)
FILL = -(2**31)
DELTA_PCODEC = [{"name": "delta", "axis": 1}, {"name": "pcodec", "level": 8}]


def gb(n):
    return f"{n / 1e9:.2f} GB"


yy, xx = np.mgrid[0:H, 0:W]
mask = np.sin(xx / 900) + np.cos(yy / 700) + 0.4 * np.sin((xx + yy) / 230) > -0.6
grid = gulfo.RegularGrid(S.CRS, [10.0, 0, S.X0, 0, -10.0, S.Y0 + H * 10], (H, W), mask=mask)
del yy, xx
years = np.arange(2030, 2030 + YEARS)


def session_writes(path, after=None, **array):
    """Write one year per session; ``after(year index)`` runs after each session. ``array``
    goes to ``create_array`` (pipelines, codec_selection). Returns the largest size the file
    reached."""
    with gulfo.create(path, grid) as f:
        f.create_array("v", "int32", axes={"calendar_year": years}, chunks=CHUNKS, fill_value=FILL,
                       overview="mean", **array).append({"run": [1]})
    peak = 0
    for y, data in S.annual_raster((H, W), YEARS):
        data[~mask] = FILL
        with gulfo.open(path, "a") as f:
            f["v"].write(data[None, None], entry=0, calendar_year=y)
        peak = max(peak, os.path.getsize(path))
        if after:
            after(y)
            peak = max(peak, os.path.getsize(path))
    return peak


def compact(path):
    t0 = time.perf_counter()
    gulfo.compact(path)
    return time.perf_counter() - t0


raw = f"{OUT}/raster_slices.gulfo"
t0 = time.perf_counter()
peak = session_writes(raw)
print(f"{H}x{W} int32, {YEARS} years, chunks {CHUNKS}, {mask.mean():.0%} unmasked: written one year per session "
      f"in {time.perf_counter() - t0:.0f} s; {gb(os.path.getsize(raw))} before compaction")

results = {}
for label, over in (("ranked", {}), ("smallest", {"codec_selection": "smallest"}), ("first", {"codec_selection": "first"}),
                    ("single pipeline", {"pipelines": [DELTA_PCODEC]})):
    p = f"{OUT}/raster_{label.replace(' ', '_')}.gulfo"
    if over:
        session_writes(p, **over)
    else:
        shutil.copyfile(raw, p)
    results[label] = (compact(p), os.path.getsize(p))
    print(f"compaction, {label}: {results[label][0]:.0f} s, {gb(results[label][1])}")
t_r, s_r = results["ranked"]
for label in ("smallest", "first", "single pipeline"):
    t, s = results[label]
    print(f"  {label} vs ranked: {t / t_r:.2f}x the time, {s / s_r - 1:+.3%} in size")


def merge_full_run(label, hints=True):
    p = f"{OUT}/raster_mf_{label}.gulfo"
    times = []

    def after(y):
        if (y + 1) % CHUNKS[1] == 0 and y + 1 < YEARS:  # a time block is complete
            t0 = time.perf_counter()
            gulfo.compact(p, merge="full")
            times.append(time.perf_counter() - t0)

    _gulfo._set_pipeline_hints(hints)
    try:
        peak = session_writes(p, after)
        t0 = time.perf_counter()
        gulfo.compact(p)
        final = time.perf_counter() - t0
    finally:
        _gulfo._set_pipeline_hints(True)
    print(f"merge_full ({label}): mid-run compactions {', '.join(f'{t:.0f}' for t in times)} s, final {final:.0f} s; "
          f"peak {gb(peak)}, final {gb(os.path.getsize(p))}")
    return os.path.getsize(p)


print(f"without merge_full: final compaction {t_r:.0f} s, peak {gb(peak)}")
with_hints = merge_full_run("reuse")
without = merge_full_run("rank every chunk", hints=False)
print(f"  pipeline reuse: {with_hints / without - 1:+.3%} in size")

# --- how often a chunk's ranked pipeline equals the one of the time block before it
def pages(a, lv):
    """Each entry chunk's chunk index page as an array of (offset, length), empty positions
    included, in the page's row order."""
    n = a.n_chunks(lv)
    for e, row in enumerate(a.directory(lv)):
        shape = [int(x) for x in row[4:]] + n[1 + a.k:]
        c = np.zeros((*shape, 2), np.int64)
        for coords, (ref, _) in a.page(lv, e)["chunks"].items():
            c[coords[1:]] = ref["offset"], ref["length"]
        yield c


with gulfo_reference.open(f"{OUT}/raster_ranked.gulfo") as f:
    a = f["v"]
    same = total = 0
    counts = []
    for lv in range(a.levels + 1):
        refs = dict(M.chunk_refs(a, lv))
        counts.append(len(refs))
        for coords, ref in refs.items():
            prev = (coords[0], coords[1] - 1, *coords[2:])
            if prev in refs:
                total += 1
                same += M.chunk_pipeline(f, ref) == M.chunk_pipeline(f, refs[prev])
    print(f"ranked: {same / total:.1%} of {total:,} chunks chose the pipeline of the time block before them")

    # --- SPEC §4.6: index sizes for this raster, and for 300 such runs in one file
    chunk_pages = sum(int(a.directory(lv)[:, 1].sum()) for lv in range(a.levels + 1))
    levels = a.levels
    idx = [np.concatenate([c.reshape(-1, 2) for c in pages(a, lv)]) for lv in range(levels + 1)]
with gulfo_reference.open(raw) as f:
    a = f["v"]
    slice_pages = sum(int(a.directory(lv)[:, 3].sum()) for lv in range(a.levels + 1))
    n_slices = [sum(len(a.page(lv, e)["slices"]) for e in range(len(a.directory(lv)))) for lv in range(a.levels + 1)]
print(f"index: {levels + 1} levels, {sum(counts):,} chunks per entry ({counts[0]:,} at level 0), "
      f"{chunk_pages / 1e3:.1f} KB of chunk index pages; {sum(n_slices):,} slices before compaction "
      f"({n_slices[0]:,} at level 0), {slice_pages / 1e3:.1f} KB of slice index pages")
RUNS = 300
run_bytes = os.path.getsize(f"{OUT}/raster_ranked.gulfo")
zc = zstandard.ZstdCompressor(level=3)
dirs = sum(len(zc.compress(np.c_[np.arange(RUNS) * run_bytes, np.full(RUNS, chunk_pages // (levels + 1)),
                                  np.arange(RUNS) * run_bytes + 1000, np.full(RUNS, 0)].astype("<i8").tobytes()))
           for _ in range(levels + 1))
single = sum(len(zc.compress(np.concatenate([i + [r * run_bytes, 0] * (i[:, 1:] > 0) for r in range(RUNS)])
                             .astype("<u8").tobytes())) for i in idx)
print(f"{RUNS} runs in one file, one year of one run per session: commits {(chunk_pages + slice_pages + dirs) / 1e6:.2f} MB "
      f"of index ({single / 1e6:.1f} MB with one index BLOB per level, {RUNS * slice_pages / 1e6:.0f} MB of slice "
      f"index if no run were compacted)")

# --- SPEC §5: Blosc, on level-0-sized chunks of this raster, a class map and a float field.
# Blosc gets the whole chunk as one block, like Gulfo's zstd step; ints are delta-coded first.
# Blosc maps clevel c to zstd level 2c - 1, so clevel 3 matches the zstd level 5 used here.
blocks = np.stack([d for _, d in S.annual_raster((H, W), CHUNKS[1])])
chunks = [blocks[:, y:y + 512, x:x + 512].copy() for y in range(0, H, 1024) for x in range(0, W, 1024)]
data = {"int32 raster": chunks, "int16 class map": [(c // 150 % 7).astype(np.int16) for c in chunks],
        "float32 field": [(c * np.float32(0.0137) + np.sin(c / np.float32(31))).astype(np.float32) for c in chunks]}


def blosc(cs, shuffle):
    out = 0
    for c in cs:
        if c.dtype.kind in "iu":
            c = np.diff(c, axis=0, prepend=np.zeros_like(c[:1]))
        out += len(numcodecs.Blosc("zstd", 3, shuffle, blocksize=c.nbytes).encode(np.ascontiguousarray(c)))
    return out


for label, cs in data.items():
    ts = cs[0].dtype.itemsize
    pre = [{"name": "delta", "axis": 1}] if cs[0].dtype.kind in "iu" else []
    own = sum(len(_gulfo._encode(c[None], json.dumps(pre + [{"name": "bytes"}, {"name": "shuffle", "element_size": ts},
                                                             {"name": "zstd", "level": 5}]))) for c in cs)
    pipes = _gulfo._default_pipelines(cs[0][None], 1)
    best = sum(len(_gulfo._encode_best(c[None], pipes, "smallest")[1]) for c in cs)
    byte, bit = blosc(cs, numcodecs.Blosc.SHUFFLE), blosc(cs, numcodecs.Blosc.BITSHUFFLE)
    print(f"{label}: shuffle+zstd {own / byte - 1:+.2%} vs Blosc byte shuffle+zstd; Blosc bit shuffle "
          f"{bit / byte - 1:+.2%} vs byte shuffle; smallest default pipeline {best / min(byte, bit) - 1:+.2%} vs the "
          f"better Blosc")
