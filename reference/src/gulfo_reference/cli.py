"""``gulfo-reference``: check files against the specification, or describe them."""

from __future__ import annotations

import argparse
import json
import sys

from .check import check
from .container import FormatError
from .file import File


def main(argv=None):
    ap = argparse.ArgumentParser(prog="gulfo-reference", description=__doc__)
    sub = ap.add_subparsers(dest="cmd", required=True)
    c = sub.add_parser("check", help="read and validate files")
    c.add_argument("paths", nargs="+")
    c.add_argument("--grid", action="append", default=[], help="a grid file for external grid references")
    i = sub.add_parser("info", help="print a file's manifest")
    i.add_argument("path")
    i.add_argument("--grid", action="append", default=[])
    args = ap.parse_args(argv)
    if args.cmd == "info":
        try:
            with File(args.path, args.grid) as f:
                json.dump(f.manifest, sys.stdout, indent=1, ensure_ascii=False)
                print()
        except FormatError as e:
            print(f"{args.path}: {type(e).__name__}: {e}", file=sys.stderr)
            return 1
        return 0
    bad = 0
    for p in args.paths:
        r = check(p, args.grid)
        for w in r.warnings:
            print(f"{p}: warning: {w}")
        for e in r.errors:
            print(f"{p}: error: {e}")
        if r.ok:
            print(f"{p}: ok")
        bad |= not r.ok
    return int(bad)


if __name__ == "__main__":
    sys.exit(main())
