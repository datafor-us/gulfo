"""Load the ``gulfo`` package vendored into ``ext/`` (see ``build.py``), falling back to an
installed one."""

import sys
from pathlib import Path

EXT = Path(__file__).resolve().parent / "ext"


def ensure():
    """Make ``import gulfo.browse`` work and return the module."""
    if (EXT / "gulfo").is_dir() and str(EXT) not in sys.path:
        sys.path.insert(0, str(EXT))
    import gulfo.browse

    return gulfo.browse
