"""The ``gulfo`` command: ``gulfo library DIR`` writes DIR/gulfo-library.json (SPEC §8.3);
``gulfo stale LIBRARY`` lists the files changed since."""

from __future__ import annotations

import argparse
import sys

from . import CollectionError, FormatError, GridNotFound, open_library, write_library


def _library(args) -> int:
    path = write_library(args.dir, title=args.title, description=args.description)
    lib = open_library(path)
    print(f"{path}: {len(lib.datasets)} datasets, {len(lib.grids)} grids, "
          f"{len(lib.crosswalks)} crosswalks, {len(lib.children)} children")
    for s in lib.data.get("skipped", []):
        print(f"  skipped {s['href']}: {s['error']}", file=sys.stderr)
    return 0


def _stale(args) -> int:
    stale = open_library(args.library).stale()
    for rec in stale:
        print(rec["href"])
    return 1 if stale else 0


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="gulfo")
    sub = p.add_subparsers(dest="command", required=True)
    lp = sub.add_parser("library", help="write DIR/gulfo-library.json listing the GULFo files under DIR")
    lp.add_argument("dir")
    lp.add_argument("--title")
    lp.add_argument("--description")
    lp.set_defaults(func=_library)
    sp = sub.add_parser("stale", help="list the files changed since a library was written (exit 1 if any)")
    sp.add_argument("library", help="a gulfo-library.json, or the directory or URL prefix holding one")
    sp.set_defaults(func=_stale)
    args = p.parse_args(argv)
    try:
        return args.func(args)
    except (OSError, ValueError, FormatError, CollectionError, GridNotFound) as e:
        print(f"gulfo: {e}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
