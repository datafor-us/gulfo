"""Coverage: which axis positions of each entry hold data (SPEC §2.4).

An entry's coverage is a set of positions along its axes, kept as a list of boxes (one
half-open ``[lo, hi)`` range per axis) in a canonical form, so the same set always gives
the same boxes, whatever order the writes came in:

- with no axes, a covered entry has one box with no ranges, ``()``;
- otherwise, consecutive positions along the first axis whose coverage along the remaining
  axes is identical (and not empty) form one range, and the remaining axes are split the
  same way within it.

With one axis the boxes are the runs of covered positions, sorted. The stored form groups
consecutive entries with identical boxes, which is the same rule applied to the entry axis.
"""

import itertools

import numpy as np

Box = tuple  # ((lo, hi), ...) per axis


def boxes_of(mask: np.ndarray, offset=None) -> list[Box]:
    """Canonical boxes of the true positions of ``mask`` (one dim per axis), shifted by ``offset``."""
    mask = np.asarray(mask, bool)
    if mask.ndim == 0:
        return [()] if mask else []
    off = offset if offset is not None else (0,) * mask.ndim
    if mask.ndim == 1:  # runs, vectorized
        d = np.diff(np.concatenate([[False], mask, [False]]).astype(np.int8))
        return [((off[0] + int(a), off[0] + int(b)),) for a, b in zip(np.flatnonzero(d == 1), np.flatnonzero(d == -1))]
    out = []
    n = mask.shape[0]
    i = 0
    while i < n:
        sub = mask[i]
        if not sub.any():
            i += 1
            continue
        j = i + 1
        while j < n and np.array_equal(mask[j], sub):
            j += 1
        rng = (off[0] + i, off[0] + j)
        out.extend((rng, *b) for b in boxes_of(sub, off[1:]))
        i = j
    return out


def _compressed(boxes_lists, k):
    """Per-axis sorted boundaries of every box in ``boxes_lists``."""
    edges = [set() for _ in range(k)]
    for boxes in boxes_lists:
        for b in boxes:
            for j, (lo, hi) in enumerate(b):
                edges[j].update((lo, hi))
    return [np.array(sorted(e), np.int64) for e in edges]


def _paint(m, boxes, edges, value):
    for b in boxes:
        m[tuple(slice(np.searchsorted(e, lo), np.searchsorted(e, hi)) for e, (lo, hi) in zip(edges, b))] = value


def update(old: list[Box], region: Box | None, new: list[Box], k: int) -> list[Box]:
    """Coverage after a write: ``old`` minus ``region`` (if given; a write that replaced
    the region's values entirely) plus ``new``, in canonical form."""
    if k == 0:
        return [()] if new or (old and region is None) else []
    if not old:
        return list(new)  # boxes of one write's presence are already canonical
    if region is None and not new:
        return list(old)
    edges = _compressed([old, new, [region] if region is not None else []], k)
    m = np.zeros([len(e) - 1 for e in edges], bool)
    _paint(m, old, edges, True)
    if region is not None:
        _paint(m, [region], edges, False)
    _paint(m, new, edges, True)
    return [tuple((int(e[lo]), int(e[hi])) for e, (lo, hi) in zip(edges, b)) for b in boxes_of(m)]


def hull(boxes: list[Box], k: int):
    """``[lo, hi)`` per axis over all boxes, or None if there are none."""
    if not boxes:
        return None
    return [(min(b[j][0] for b in boxes), max(b[j][1] for b in boxes)) for j in range(k)]


def encode(cov: list[list[Box]], k: int) -> np.ndarray:
    """Rows ``(entry_start, entry_stop, lo_0, hi_0, ...)``: consecutive entries with the same
    boxes share rows; entries without data have none."""
    rows = []
    e = 0
    n = len(cov)
    while e < n:
        boxes = cov[e]
        f = e + 1
        while f < n and cov[f] == boxes:
            f += 1
        rows.extend([e, f, *itertools.chain.from_iterable(b)] for b in boxes)
        e = f
    return np.array(rows, np.int64).reshape(-1, 2 + 2 * k)


def decode(rows: np.ndarray, n_entries: int, axis_lens) -> list[list[Box]]:
    """Inverse of ``encode``; ValueError if a row is out of range or empty."""
    k = len(axis_lens)
    rows = rows.reshape(-1, 2 + 2 * k)
    lo, hi = rows[:, 0::2], rows[:, 1::2]
    if len(rows) and ((lo < 0).any() or (lo >= hi).any() or (rows[:, 1] > n_entries).any()
                      or any((rows[:, 3 + 2 * j] > m).any() for j, m in enumerate(axis_lens))):
        raise ValueError("coverage row out of range")
    cov: list[list[Box]] = [[] for _ in range(n_entries)]
    groups: dict[tuple, list] = {}
    for r in rows:
        groups.setdefault((int(r[0]), int(r[1])), []).append(
            tuple((int(r[2 + 2 * j]), int(r[3 + 2 * j])) for j in range(k)))
    for (e0, e1), boxes in groups.items():
        for e in range(e0, e1):
            cov[e] = boxes  # shared: lists are replaced, never mutated
    return cov
