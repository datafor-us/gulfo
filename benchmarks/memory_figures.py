"""README "Memory" table: peak memory above baseline per phase, for a synthetic 2048x2048 int32
raster with 15 years, with or without ``max_memory``. Linux only (reads /proc).

    uv run --project crates/gulfo-py python benchmarks/memory_figures.py <max_memory MB or none> <workers> [gulfo|gulfo_reference]

Run once per row of the table. The table uses ``gulfo`` (the default). Each phase runs in a
fresh process, so memory that the allocator keeps from one phase doesn't hide the next one's.
"""

import ctypes
import importlib
import pathlib
import re
import subprocess
import sys
import tempfile
import time

import numpy as np

H = W = 2048
Y = 15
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


def data():
    rng = np.random.default_rng(0)
    base = np.cumsum(rng.integers(-3, 4, (H, W)), 1).astype(np.int32)
    return (base[None, None] + rng.integers(0, 3, (1, Y, H, W))).astype(np.int32)  # 240 MB caller array


def phase(name, d, mm, workers, gulfo):
    g = gulfo.RegularGrid("EPSG:32615", (10, 0, 0, 0, -10, 0), (H, W), levels=3)
    opts = {"workers": workers, "max_memory": mm}
    if name == "write":
        x = data()
        s = start()
        f = gulfo.create(d / "a.gulfo", g, **opts)
        f.create_array("v", "int32", axes={"year": np.arange(Y)}, chunks=(1, Y, 512, 512), overview="mean",
                       fill_value=-1).append({"run": [1]}, x)
        stop("write", s)
        s = start()
        f.close()
        stop("overviews", s)
    elif name == "read":
        out = np.ones((1, Y, H, W), np.int32)  # resident before measuring
        with gulfo.open(d / "a.gulfo", **opts) as f:
            s = start()
            f["v"].read(out=out)
            stop("read", s)
        assert np.array_equal(out, data())
    elif name == "slices":  # setup for compact: one-year slices of every chunk
        x = data()
        with gulfo.create(d / "b.gulfo", g, **opts) as f:
            f.create_array("v", "int32", axes={"year": np.arange(Y)}, chunks=(1, Y, 512, 512), fill_value=-1).append({"run": [1]})
        for y in range(Y):
            with gulfo.open(d / "b.gulfo", "a", **opts) as f:
                f["v"].write(x[:, y : y + 1], year=y)
    elif name == "compact":
        s = start()
        gulfo.compact(d / "b.gulfo", **opts)
        stop("compact", s)


mm_arg, workers, module = sys.argv[1], int(sys.argv[2]), sys.argv[3] if len(sys.argv) > 3 else "gulfo"
mm = None if mm_arg == "none" else int(mm_arg) << 20
if len(sys.argv) > 4:  # a phase, in its own process
    phase(sys.argv[4], pathlib.Path(sys.argv[5]), mm, workers, importlib.import_module(module))
else:
    print(f"{module} max_memory={mm_arg} MB workers={workers}", flush=True)
    d = tempfile.mkdtemp(dir="/tmp")
    for name in ["write", "read", "slices", "compact"]:
        subprocess.run([sys.executable, __file__, mm_arg, str(workers), module, name, d], check=True)
