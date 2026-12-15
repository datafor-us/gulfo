"""The conformance corpus (conformance/): the reference implementation must pass it, and rebuilding it must reproduce the
committed files byte for byte, so changes to the format or the writer show up here."""

import filecmp
import importlib.util
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[2] / "conformance"
_spec = importlib.util.spec_from_file_location("gulfo_conformance", ROOT / "generate.py")
G = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(G)


def _tree(d: pathlib.Path) -> set:
    return {p.relative_to(d) for p in d.rglob("*") if p.is_file() and "__pycache__" not in p.parts
            and p.suffix != ".py" and p.name != "README.md"}


def test_gulfo_passes_the_corpus():
    assert G.check(ROOT) == []


def test_corpus_rebuilds_identically(tmp_path):
    G.build(tmp_path)
    have, want = _tree(tmp_path), _tree(ROOT)
    assert have == want, f"files added {sorted(have - want)} or removed {sorted(want - have)}"
    changed = sorted(str(p) for p in have if not filecmp.cmp(tmp_path / p, ROOT / p, shallow=False))
    assert not changed, ("the rebuilt corpus differs; if the format or writer change is intended, rebuild it "
                         f"with `uv run --project reference python conformance/generate.py`: {changed}")
