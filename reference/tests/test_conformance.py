"""The reader against the conformance corpus (conformance/README.md): it must decode every file
case to the expected values, find no errors in any of them, and reject every error case."""

import importlib.util
import pathlib

ROOT = pathlib.Path(__file__).resolve().parents[2] / "conformance"
_spec = importlib.util.spec_from_file_location("gulfo_conformance", ROOT / "generate.py")
G = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(G)


def test_reader_passes_the_corpus():
    assert G.check(ROOT) == []
