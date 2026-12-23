"""The ``gulfo`` command: ``gulfo library DIR`` writes DIR/gulfo-library.json (SPEC §8.3);
``gulfo stale LIBRARY`` lists the files changed since."""

from __future__ import annotations

import argparse
import json
import sys

from . import CollectionError, FormatError, GridNotFound, open_library, write_library


def _safe(s) -> str:
    """Text from a file, with control characters escaped so that it can't move the cursor,
    recolour the terminal or start a new line of output (SPEC §6.3)."""
    return "".join(c if c.isprintable() else c.encode("unicode_escape").decode("ascii") for c in str(s))


def _library(args) -> int:
    facets = None
    if args.facets:
        with open(args.facets, encoding="utf-8") as f:
            facets = json.load(f)
    path = write_library(args.dir, title=args.title, description=args.description, facets=facets)
    lib = open_library(path)
    print(f"{path}: {len(lib.datasets)} datasets, {len(lib.grids)} grids, "
          f"{len(lib.crosswalks)} crosswalks, {len(lib.children)} children")
    for s in lib.data.get("skipped", []):
        print(f"  skipped {_safe(s['href'])}: {_safe(s['error'])}", file=sys.stderr)
    return 0


def _stale(args) -> int:
    stale = open_library(args.library).stale()
    for rec in stale:
        print(_safe(rec["href"]))
    return 1 if stale else 0


def main(argv=None) -> int:
    p = argparse.ArgumentParser(prog="gulfo")
    sub = p.add_subparsers(dest="command", required=True)
    lp = sub.add_parser("library", help="write DIR/gulfo-library.json listing the Gulfo files under DIR")
    lp.add_argument("dir")
    lp.add_argument("--title")
    lp.add_argument("--description")
    lp.add_argument("--facets", help="JSON file with the list of facet declarations (default: keep the existing ones)")
    lp.set_defaults(func=_library)
    sp = sub.add_parser("stale", help="list the files changed since a library was written (exit 1 if any)")
    sp.add_argument("library", help="a gulfo-library.json, or the directory or URL prefix holding one")
    sp.set_defaults(func=_stale)
    args = p.parse_args(argv)
    try:
        return args.func(args)
    except (OSError, ValueError, FormatError, CollectionError, GridNotFound) as e:
        print(f"gulfo: {_safe(e)}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
