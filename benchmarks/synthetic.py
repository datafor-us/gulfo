"""Synthetic data for the figures in SPEC.md and README.md.

Everything here is generated from a seed, so the figures can be reproduced exactly.

- ``coverage``: an irregular polygon coverage, like a model mesh: a Voronoi tessellation of
  clustered points (fine cells near the clusters, coarse ones elsewhere), clipped to a region
  with a wavy edge, with every edge densified and bent by a smooth displacement field so
  cells have curved, many-vertex boundaries. Coordinates are on a 0.01 m grid.
- ``digitize``: the same coverage with the defects real polygon layers tend to have: a few
  cells moved slightly out of line with their neighbours and a few tiny overlapping slivers.
- ``daily``: daily values per cell with a seasonal cycle, a slow random walk and noise.
- ``annual_raster``: an integer raster per year that changes a little from year to year.
"""

import numpy as np
import shapely

CRS = "EPSG:32615"
QUANTUM = 0.01
X0, Y0, W, H = 500_000.0, 3_200_000.0, 100_000.0, 60_000.0


def _displace(c, amp):
    """Smooth displacement field: a few octaves of sines. Each term's gradient is under 0.25,
    so the map is one-to-one and polygons that shared edges still share them."""
    x, y = (c[:, 0] - X0) / 1000, (c[:, 1] - Y0) / 1000
    dx = np.zeros(len(c))
    dy = np.zeros(len(c))
    for a, wavelength, phase in ((40, 2.0, 0.3), (10, 0.3, 1.1), (3, 0.08, 2.0)):
        k = 2 * np.pi / wavelength
        dx += a * amp * np.sin(k * y + phase) * np.cos(0.7 * k * x)
        dy += a * amp * np.sin(k * x + 2 * phase) * np.cos(0.6 * k * y)
    return c + np.c_[dx, dy]


def coverage(n=100_000, seed=1):
    """``n`` polygons forming a valid coverage, snapped to ``QUANTUM``. Returns (ids, geoms)."""
    rng = np.random.default_rng(seed)
    centres = rng.random((40, 2)) * [W, H] + [X0, Y0]
    k = n // 2
    near = centres[rng.integers(0, len(centres), k)] + rng.normal(0, 1, (k, 2)) * rng.choice([800, 3000], (k, 1))
    pts = np.r_[near, rng.random((n - k, 2)) * [W, H] + [X0, Y0]]
    t = np.linspace(0, W, 400)
    edge = Y0 + H - 4000 + 2500 * np.sin(t / 7000) + 800 * np.sin(t / 1300)
    region = shapely.Polygon(np.r_[[[X0, Y0]], np.c_[X0 + t, edge], [[X0 + W, Y0]]])
    pts = pts[shapely.contains_xy(region, pts[:, 0], pts[:, 1])]
    while len(pts) < n:  # top up clusters that fell outside the region
        extra = rng.random((n, 2)) * [W, H] + [X0, Y0]
        pts = np.r_[pts, extra[shapely.contains_xy(region, extra[:, 0], extra[:, 1])]]
    pts = np.unique(np.round(pts[:n], 1), axis=0)
    cells = shapely.get_parts(shapely.voronoi_polygons(shapely.multipoints(pts), extend_to=region))
    cells = shapely.intersection(cells, region)
    cells = cells[~shapely.is_empty(cells)]
    cells = shapely.segmentize(cells, 25.0)
    cells = shapely.transform(cells, lambda c: _displace(c, 1.0))
    cells = shapely.set_precision(cells, QUANTUM, mode="pointwise")
    cells = np.array([shapely.make_valid(g) if not g.is_valid else g for g in cells], dtype=object)
    from gulfo_reference.grid import clean_coverage  # the noise-free coverage can still have float-rounding defects

    cells = clean_coverage(cells, quantum=QUANTUM)
    keep = ~shapely.is_missing(cells)
    cells = cells[keep]
    ids = rng.permutation(len(cells)).astype(np.int64) + 1000
    return ids, cells


def digitize(ids, geoms, moved=0.005, slivers=100, seed=2):
    """Add defects: ``moved`` of the cells shifted by 0.05–0.5 m (so their edges no longer
    match their neighbours'), and ``slivers`` extra cells of under 1 m² overlapping others."""
    rng = np.random.default_rng(seed)
    geoms = geoms.copy()
    pick = rng.choice(len(geoms), int(len(geoms) * moved), replace=False)
    shift = rng.uniform(0.05, 0.5, (len(pick), 2)) * rng.choice([-1, 1], (len(pick), 2))
    for i, s in zip(pick, shift):
        geoms[i] = shapely.set_precision(shapely.transform(geoms[i], lambda c, s=s: c + s), QUANTUM, mode="pointwise")
    host = rng.choice(len(geoms), slivers, replace=False)
    at = shapely.get_coordinates(shapely.point_on_surface(geoms[host]))
    tri = [shapely.Polygon([(x, y), (x + rng.uniform(0.2, 1.4), y), (x, y + rng.uniform(0.2, 1.4))]) for x, y in at]
    tri = shapely.set_precision(np.array(tri, dtype=object), QUANTUM, mode="pointwise")
    new_ids = np.arange(slivers, dtype=np.int64) + ids.max() + 1
    return np.r_[ids, new_ids], np.r_[geoms, tri]


def daily(n_cells, years=3, runs=4, start=2030, seed=0, mean=15, negative_zero=False):
    """``runs`` arrays of shape (days, n_cells), float32 rounded to 0.01 around ``mean``, and the
    day axis. Rounding gives -0.0 for values in (-0.005, 0); they become +0.0 unless
    ``negative_zero``."""
    rng = np.random.default_rng(seed)
    days = np.arange(np.datetime64(f"{start}-01-01"), np.datetime64(f"{start + years}-01-01"))
    t = np.arange(len(days))
    base = mean + 10 * np.sin(2 * np.pi * (t - 100) / 365.25)
    zero = np.float32(-0.0 if negative_zero else 0.0)  # x + -0.0 keeps -0.0; x + 0.0 drops it
    data = [np.round(base[:, None] + rng.normal(0, 0.3, n_cells)[None]
                     + rng.normal(0, 1.5, (len(days), n_cells)).cumsum(0) * 0.05 + r * 0.2, 2).astype("float32") + zero
            for r in range(runs)]
    return days, data


def annual_raster(shape, years, seed=0):
    """Generator of (year index, int32 array of ``shape``): smooth terrain-like values in
    centimetres, plus per-year change in some areas and noise."""
    rng = np.random.default_rng(seed)
    h, w = shape
    yy, xx = np.mgrid[0:h, 0:w].astype(np.float32)
    base = np.zeros(shape, np.float32)
    for a, wl in ((300, 900), (120, 230), (40, 60), (10, 15)):
        ph = rng.random(4) * 6.3
        base += a * np.sin(xx / wl + ph[0]) * np.cos(yy / (wl * 0.8) + ph[1]) + a * np.sin((xx + yy) / (wl * 1.3) + ph[2])
    trend = np.where(np.sin(xx / 700) * np.cos(yy / 500) > 0.3, -2.0, 0.0).astype(np.float32)
    for y in range(years):
        yield y, (base + trend * y + rng.integers(-2, 3, shape)).astype(np.int32)
