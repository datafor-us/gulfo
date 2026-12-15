"""README "Memory" table: peak memory above baseline per phase, for a synthetic 2048x2048 int32
raster with 15 years, with or without ``max_memory``. Linux only (reads /proc).

    uv run --project reference python benchmarks/memory_figures.py <max_memory MB or none> <workers>

Run once per row of the table, each in a fresh process.
"""

import ctypes
import pathlib
import re
import sys
import tempfile
import time

import numpy as np

import gulfo_reference

libc = ctypes.CDLL("libc.so.6")


def status(key):
    return int(re.search(key + r":\s+(\d+)", open("/proc/self/status").read()).group(1)) * 1024


def start():
    libc.malloc_trim(0)
    with open("/proc/self/clear_refs", "w") as f:
        f.write("5")  # reset the peak (VmHWM)
    return status("VmRSS"), time.perf_counter()


def stop(name, s):
    print(f"  {name:9s} peak +{(status('VmHWM') - s[0]) / 2**20:6.0f} MB  {time.perf_counter() - s[1]:5.1f} s", flush=True)


mm = None if sys.argv[1] == "none" else int(sys.argv[1]) << 20
workers = int(sys.argv[2])
H = W = 2048
Y = 15
rng = np.random.default_rng(0)
base = np.cumsum(rng.integers(-3, 4, (H, W)), 1).astype(np.int32)
data = (base[None, None] + rng.integers(0, 3, (1, Y, H, W))).astype(np.int32)  # 240 MB caller array
out = np.zeros_like(data)
out[:] = 1  # resident before measuring
g = gulfo_reference.RegularGrid("EPSG:32615", (10, 0, 0, 0, -10, 0), (H, W), levels=3)
d = pathlib.Path(tempfile.mkdtemp(dir="/tmp"))
print(f"max_memory={sys.argv[1]} MB workers={workers}")

s = start()
f = gulfo_reference.create(d / "a.gulfo", g, workers=workers, max_memory=mm)
f.create_array("v", "int32", axes={"year": np.arange(Y)}, chunks=(1, Y, 512, 512), overview="mean",
               fill_value=-1).append({"run": [1]}, data)
stop("write", s)
s = start()
f.close()
stop("overviews", s)

s = start()
with gulfo_reference.open(d / "a.gulfo", workers=workers, max_memory=mm) as f:
    f["v"].read(out=out)
stop("read", s)
assert np.array_equal(out, data)

with gulfo_reference.create(d / "b.gulfo", g, workers=workers, max_memory=mm) as f:
    f.create_array("v", "int32", axes={"year": np.arange(Y)}, chunks=(1, Y, 512, 512), fill_value=-1).append({"run": [1]})
for y in range(Y):
    with gulfo_reference.open(d / "b.gulfo", "a", workers=workers, max_memory=mm) as f:
        f["v"].write(data[:, y : y + 1], year=y)
s = start()
gulfo_reference.compact(d / "b.gulfo", workers=workers, max_memory=mm)
stop("compact", s)
