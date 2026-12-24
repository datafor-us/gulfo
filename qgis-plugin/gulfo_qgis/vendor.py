"""Load the ``gulfo`` package vendored into ``ext/`` (see ``build.py``), falling back to an
installed one."""

import sys
from pathlib import Path

EXT = Path(__file__).resolve().parent / "ext"
# decoded chunks kept for later reads: panning back and stepping through a series reuse them
CHUNK_CACHE = 256 << 20


def ensure():
    """Make ``import gulfo.browse`` work and return the module."""
    if (EXT / "gulfo").is_dir() and str(EXT) not in sys.path:
        sys.path.insert(0, str(EXT))
    import gulfo
    import gulfo.browse

    if gulfo.chunk_cache_stats()["capacity"] == 0:
        gulfo.set_chunk_cache(CHUNK_CACHE)
    return gulfo.browse
