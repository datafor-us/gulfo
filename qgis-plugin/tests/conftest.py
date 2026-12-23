"""Test setup: a headless QGIS application, the plugin's providers, and synthetic data.

The data is written by ``make_data.py`` with the gulfo-py development environment (it needs
shapely, which QGIS Pythons may lack) into ``$GULFO_QGIS_TEST_DATA`` or a temporary directory.
"""

import os
import shutil
import subprocess
import sys
from pathlib import Path

import pytest

os.environ.setdefault("QT_QPA_PLATFORM", "offscreen")
HERE = Path(__file__).resolve().parent
ROOT = HERE.parent.parent
sys.path.insert(0, str(HERE.parent))
sys.path.insert(0, str(HERE))

from qgis.testing import start_app

APP = start_app()

from gulfo_qgis import loader, plugin

plugin.register_providers()
loader.SYNC = True  # loads inline; test_loader runs them on tasks


@pytest.fixture(scope="session")
def data(tmp_path_factory):
    out = os.environ.get("GULFO_QGIS_TEST_DATA")
    out = Path(out) if out else tmp_path_factory.mktemp("data")
    if os.environ.get("GULFO_QGIS_TEST_DATA") and (out / "lib" / "gulfo-library.json").exists():
        return out
    uv = shutil.which("uv")
    if uv is None:
        pytest.skip("uv is needed to write the test data")
    subprocess.run([uv, "run", "--project", str(ROOT / "crates/gulfo-py"), "python", str(HERE / "make_data.py"), str(out)], check=True)
    return out
