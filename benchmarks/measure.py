"""Stored sizes for the figure scripts, read with the independent reader (``gulfo_reference``),
so the figures don't depend on the writer's internals."""

import gulfo_reference
from gulfo_reference.container import parse_chunk, read_record


def chunk_refs(a, level):
    """(coords, ref) of every stored chunk of an array level (a ``gulfo_reference`` Array)."""
    for e in range(len(a.directory(level))):
        for coords, (ref, _) in a.page(level, e)["chunks"].items():
            yield coords, ref


def chunk_bytes(path, name, levels, grids=None):
    """Bytes of the chunk records of array ``name`` at ``levels``."""
    with gulfo_reference.open(path, grids) as f:
        a = f[name]
        return sum(ref["length"] for lv in levels for _, ref in chunk_refs(a, lv))


def overview_levels(path, name, grids=None):
    with gulfo_reference.open(path, grids) as f:
        return range(1, f[name].levels + 1)


def chunk_pipeline(f, ref):
    """The pipeline index a CHNK record was encoded with."""
    return parse_chunk(read_record(f.src, ref, b"CHNK"))[3]
