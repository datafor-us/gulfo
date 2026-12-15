"""Raster figures: compaction modes and codec selection (README "Compaction", SPEC §5), chunk
index sizes (SPEC §4.6) and the Blosc comparison (SPEC §5), on a synthetic annual int32
raster (see synthetic.py) written one year per session.

    uv run --project reference python benchmarks/raster_figures.py [OUT_DIR] [--height 3072 --width 4096 --years 45]

The run is written once as slices. Each way of compacting it then works on a copy. For
"single pipeline" and "first" the copy is compacted with the array's pipelines or selection
mode overridden; slices are the same either way, since they use the first pipeline.
"""

import argparse
import os
import shutil
import sys
import time
from unittest import mock

import numcodecs
import numpy as np
import zstandard

import gulfo_reference
from gulfo_reference import codecs
from gulfo_reference import container as C
from gulfo_reference import file as F

sys.path.insert(0, os.path.dirname(__file__))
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
grid = gulfo_reference.RegularGrid(S.CRS, [10.0, 0, S.X0, 0, -10.0, S.Y0 + H * 10], (H, W), mask=mask)
del yy, xx
years = np.arange(2030, 2030 + YEARS)


def session_writes(path, after=None):
    """Write one year per session; ``after(year index)`` runs after each session. Returns the
    largest size the file reached."""
    with gulfo_reference.create(path, grid) as f:
        f.create_array("v", "int32", axes={"calendar_year": years}, chunks=CHUNKS, fill_value=FILL,
                       overview="mean").append({"run": [1]})
    peak = 0
    for y, data in S.annual_raster((H, W), YEARS):
        data[~mask] = FILL
        with gulfo_reference.open(path, "a") as f:
            f["v"].write(data[None, None], entry=0, calendar_year=y)
        peak = max(peak, os.path.getsize(path))
        if after:
            after(y)
            peak = max(peak, os.path.getsize(path))
    return peak


def compact(path, **override):
    """gulfo_reference.compact, with the array's pipelines or codec_selection replaced if asked."""
    real = F.open_file

    def opened(*a, **k):
        f = real(*a, **k)
        for arr in f.arrays.values():
            for key, v in override.items():
                setattr(arr, key, v)
        return f

    t0 = time.perf_counter()
    with mock.patch.object(F, "open_file", opened):
        gulfo_reference.compact(path)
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
    shutil.copyfile(raw, p)
    results[label] = (compact(p, **over), os.path.getsize(p))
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
            gulfo_reference.compact(p, merge="full")
            times.append(time.perf_counter() - t0)

    with mock.patch.object(F, "_hint", F._hint if hints else (lambda *a: None)):
        peak = session_writes(p, after)
        t0 = time.perf_counter()
        gulfo_reference.compact(p)
        final = time.perf_counter() - t0
    print(f"merge_full ({label}): mid-run compactions {', '.join(f'{t:.0f}' for t in times)} s, final {final:.0f} s; "
          f"peak {gb(peak)}, final {gb(os.path.getsize(p))}")
    return os.path.getsize(p)


print(f"without merge_full: final compaction {t_r:.0f} s, peak {gb(peak)}")
with_hints = merge_full_run("reuse")
without = merge_full_run("rank every chunk", hints=False)
print(f"  pipeline reuse: {with_hints / without - 1:+.3%} in size")

# --- how often a chunk's ranked pipeline equals the one of the time block before it
with gulfo_reference.open(f"{OUT}/raster_ranked.gulfo") as f:
    a = f["v"]
    same = total = 0
    counts = []
    for lv in range(a.levels + 1):
        pages = a._level(lv).all()
        n = sum(int((pg.c[..., 1] > 0).sum()) for pg in pages.values())
        counts.append(n)
        for pg in pages.values():
            c = pg.c

            def pipe(off, c=c):
                return f._reader.read_at(int(off) + C.RECORD_HEADER.size + C.CHUNK_KEY.size + 4 * c.ndim, 1)[0]

            for idx in zip(*np.nonzero(c[1:, ..., 1])):
                prev, cur = idx, (idx[0] + 1, *idx[1:])
                if c[prev][1]:
                    total += 1
                    same += pipe(c[cur][0]) == pipe(c[prev][0])
    print(f"ranked: {same / total:.1%} of {total:,} chunks chose the pipeline of the time block before them")

    # --- SPEC §4.6: index sizes for this raster, and for 300 such runs in one file
    d = [a._level(lv).directory() for lv in range(a.levels + 1)]
    chunk_pages = sum(int(x[:, 1].sum()) for x in d)
with gulfo_reference.open(raw) as f:
    a = f["v"]
    d = [a._level(lv).directory() for lv in range(a.levels + 1)]
    slice_pages = sum(int(x[:, 3].sum()) for x in d)
    n_slices = [sum(len(pg.rows) for pg in a._level(lv).all().values()) for lv in range(a.levels + 1)]
    levels = a.levels
print(f"index: {levels + 1} levels, {sum(counts):,} chunks per entry ({counts[0]:,} at level 0), "
      f"{chunk_pages / 1e3:.1f} KB of chunk index pages; {sum(n_slices):,} slices before compaction "
      f"({n_slices[0]:,} at level 0), {slice_pages / 1e3:.1f} KB of slice index pages")
RUNS = 300
run_bytes = os.path.getsize(f"{OUT}/raster_ranked.gulfo")
zc = zstandard.ZstdCompressor(level=3)
dirs = sum(len(zc.compress(np.c_[np.arange(RUNS) * run_bytes, np.full(RUNS, chunk_pages // (levels + 1)),
                                  np.arange(RUNS) * run_bytes + 1000, np.full(RUNS, 0)].astype("<i8").tobytes()))
           for _ in range(levels + 1))
with gulfo_reference.open(f"{OUT}/raster_ranked.gulfo") as f:
    idx = [np.concatenate([pg.c.reshape(-1, 2) for pg in f["v"]._level(lv).all().values()]) for lv in range(levels + 1)]
single = sum(len(zc.compress(np.concatenate([i + [r * run_bytes, 0] * (i[:, 1:] > 0) for r in range(RUNS)])
                             .astype("<u8").tobytes())) for i in idx)
print(f"{RUNS} runs in one file, one year of one run per session: commits {(chunk_pages + slice_pages + dirs) / 1e6:.2f} MB "
      f"of index ({single / 1e6:.1f} MB with one index BLOB per level, {RUNS * slice_pages / 1e6:.0f} MB of slice "
      f"index if no run were compacted)")

# --- SPEC §5: Blosc, on level-0-sized chunks of this raster, a class map and a float field.
# Blosc gets the whole chunk as one block, like GULFo's zstd step; ints are delta-coded first.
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
    own = sum(len(codecs.encode(c[None], pre + [{"name": "bytes"}, {"name": "shuffle", "element_size": ts},
                                                 {"name": "zstd", "level": 5}])) for c in cs)
    pipes = codecs.default_pipelines(cs[0].dtype, 1, cs[0][None])
    best = sum(len(codecs.encode_best(c[None], pipes, "smallest")[1]) for c in cs)
    byte, bit = blosc(cs, numcodecs.Blosc.SHUFFLE), blosc(cs, numcodecs.Blosc.BITSHUFFLE)
    print(f"{label}: shuffle+zstd {own / byte - 1:+.2%} vs Blosc byte shuffle+zstd; Blosc bit shuffle "
          f"{bit / byte - 1:+.2%} vs byte shuffle; smallest default pipeline {best / min(byte, bit) - 1:+.2%} vs the "
          f"better Blosc")
