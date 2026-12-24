"""Build the Gulfo QGIS plugin: vendor the ``gulfo`` Python package into ``gulfo_qgis/ext``
and optionally zip the plugin for installation ("Install from ZIP" in QGIS).

    python build.py                      # build the wheel for this platform with maturin, vendor it
    python build.py --wheel W.whl ...    # vendor existing wheels (one per platform)
    python build.py --zip                # also write dist/gulfo_qgis-<version>.zip

The wheel is abi3, so one build loads in every QGIS Python from 3.12 on. Wheels for several
platforms can be vendored together as long as their native modules have different names
(``_gulfo.abi3.so`` on Linux and macOS clash; build one zip per platform for those).
"""

from __future__ import annotations

import argparse
import shutil
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
PLUGIN = HERE / "gulfo_qgis"
EXT = PLUGIN / "ext"


def build_wheel(out: Path) -> Path:
    cmd = ["uvx", "maturin", "build", "--release", "-m", str(ROOT / "crates/gulfo-py/Cargo.toml"), "-o", str(out)]
    subprocess.run(cmd, check=True)
    wheels = sorted(out.glob("gulfo-*.whl"))
    if not wheels:
        sys.exit("maturin produced no wheel")
    return wheels[-1]


def vendor(wheels: list[Path]) -> None:
    if EXT.exists():
        shutil.rmtree(EXT)
    EXT.mkdir()
    seen: dict[str, Path] = {}
    for w in wheels:
        with zipfile.ZipFile(w) as z:
            for name in z.namelist():
                if not name.startswith("gulfo/") or name.endswith("/"):
                    continue
                if name in seen and z.read(name) != (EXT / name).read_bytes():
                    sys.exit(f"{name} differs between {seen[name].name} and {w.name}; build one zip per platform")
                seen[name] = w
                z.extract(name, EXT)
    (EXT / "WHEELS.txt").write_text("".join(f"{w.name}\n" for w in wheels))


def version() -> str:
    for line in (PLUGIN / "metadata.txt").read_text(encoding="utf-8").splitlines():
        if line.startswith("version="):
            return line.split("=", 1)[1].strip()
    sys.exit("metadata.txt has no version")


def make_zip() -> Path:
    out = HERE / "dist" / f"gulfo_qgis-{version()}.zip"
    out.parent.mkdir(exist_ok=True)
    with zipfile.ZipFile(out, "w", zipfile.ZIP_DEFLATED) as z:
        for p in sorted(PLUGIN.rglob("*")):
            if p.is_file() and "__pycache__" not in p.parts and p.suffix != ".pyc":
                z.write(p, p.relative_to(HERE))
    return out


def main() -> None:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--wheel", action="append", type=Path, help="vendor this wheel instead of building one")
    ap.add_argument("--zip", action="store_true", help="also write dist/gulfo_qgis-<version>.zip")
    args = ap.parse_args()
    if args.wheel:
        wheels = args.wheel
        vendor(wheels)
    else:
        with tempfile.TemporaryDirectory() as tmp:
            wheels = [build_wheel(Path(tmp))]
            vendor(wheels)
    print("vendored", ", ".join(w.name for w in wheels), "into", EXT.relative_to(ROOT))
    if args.zip:
        print("wrote", make_zip().relative_to(ROOT))


if __name__ == "__main__":
    main()
