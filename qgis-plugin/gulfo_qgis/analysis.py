"""Writing analyses (ANALYSIS.md) in QGIS: an editor with Validate, Save and Apply.

Inputs name datasets of the current library (``dataset:``) or files relative to the base
directory (``href:``). Applying adds a layer for the analysis, or updates the analysis layer
the editor was opened on; its text is kept in the layer's source, so the project keeps it.
"""

from __future__ import annotations

import os
from pathlib import Path

from qgis.core import QgsProject
from qgis.PyQt.QtCore import pyqtSignal
from qgis.PyQt.QtGui import QFont, QFontDatabase
from qgis.PyQt.QtWidgets import (
    QDialog,
    QFileDialog,
    QHBoxLayout,
    QLabel,
    QPlainTextEdit,
    QPushButton,
    QVBoxLayout,
)

from . import layers, source

TEMPLATE = """gulfo_analysis: 1
title: {title}
inputs:
  x: {{{input}, array: {array}}}
steps:
  - calculate: x
outputs:
  result: {{}}
"""


def context(layer) -> dict:
    """Where an analysis written from ``layer`` resolves its inputs: ``base`` directory,
    ``library`` (or None), the analysis ``text`` when the layer is one, a starting
    ``template``, and the connection ``options`` (``source.options``) it reads with."""
    spec = layers.spec_of(layer) if layer is not None else {}
    if spec.get("analysis"):
        a = spec["analysis"]
        return {"base": a["base"], "library": a.get("library"), "text": a["text"], "template": a["text"], "options": source.options(spec)}
    home = QgsProject.instance().homePath() or os.getcwd()
    if not spec:
        return {
            "base": home,
            "library": None,
            "text": None,
            "template": TEMPLATE.format(title="New analysis", input="href: data.gulfo", array="value"),
            "options": {},
        }
    b = source.browser(spec)
    st = source.state(spec)
    sel = st["selection"]
    lib = b.library
    loc = spec.get("source") or ""
    if lib:
        base = str(Path(lib).parent) if lib.endswith(".json") else lib
        inp = f"dataset: {sel.get('dataset')}"
    elif "://" in loc:
        base, inp = loc.rsplit("/", 1)[0] + "/", f"href: {loc.rsplit('/', 1)[1]}"
    else:
        base, inp = str(Path(loc).parent), f"href: {Path(loc).name}"
    return {
        "base": base,
        "library": lib,
        "text": None,
        "template": TEMPLATE.format(title=f"{b.title} analysis", input=inp, array=sel.get("array")),
        "options": source.options(spec),
    }


def validate(text: str, ctx: dict) -> dict:
    """``{"ok": True, "outputs": [...]}`` or ``{"ok": False, "error": ...}``."""
    try:
        spec = spec_for(text, ctx)
        b = source.browse.Browser.from_analysis(text, ctx["base"], library=ctx["library"], reader_options=source.reader_options(spec))
        st = b.state()
    except Exception as e:  # noqa: BLE001 - shown to the user
        return {"ok": False, "error": str(e)}
    choices = [c for c in st["choices"] if c["stage"] == "array"]
    names = [o["value"] for c in choices for o in c["options"]]
    return {"ok": True, "outputs": [{"name": n} for n in names]}


def spec_for(text: str, ctx: dict) -> dict:
    return {"analysis": {"text": text, "base": ctx["base"], "library": ctx["library"]}, **ctx.get("options", {})}


class AnalysisDialog(QDialog):
    layer_ready = pyqtSignal(object)

    def __init__(self, parent=None, layer=None):
        super().__init__(parent)
        self.setWindowTitle("Gulfo Analysis")
        self.resize(640, 480)
        self.ctx = context(layer)
        self.target = layer if self.ctx["text"] is not None else None
        lay = QVBoxLayout(self)
        where = f"Inputs: library {self.ctx['library']}" if self.ctx["library"] else f"Paths relative to {self.ctx['base']}"
        lay.addWidget(QLabel(where))
        self.editor = QPlainTextEdit()
        font = QFontDatabase.systemFont(QFontDatabase.SystemFont.FixedFont)
        font.setStyleHint(QFont.StyleHint.Monospace)
        self.editor.setFont(font)
        self.editor.setPlainText(self.ctx["text"] or self.ctx["template"])
        lay.addWidget(self.editor, 1)
        self.status = QLabel()
        self.status.setWordWrap(True)
        lay.addWidget(self.status)
        row = QHBoxLayout()
        for text, slot in (
            ("Validate", self.on_validate),
            ("Save As…", self.on_save),
            ("Update Layer" if self.target is not None else "Add Layer", self.on_apply),
            ("Close", self.close),
        ):
            b = QPushButton(text)
            b.clicked.connect(slot)
            row.addWidget(b)
            if slot == self.on_apply:
                self.apply_button = b
        lay.addLayout(row)

    def text(self) -> str:
        return self.editor.toPlainText()

    def on_validate(self) -> bool:
        r = validate(self.text(), self.ctx)
        if r["ok"]:
            self.status.setText("Valid. Outputs: " + ", ".join(o["name"] for o in r["outputs"]))
        else:
            self.status.setText(f"<span style='color:#b00'>{_esc(r['error'])}</span>")
        return r["ok"]

    def on_save(self):
        path, _ = QFileDialog.getSaveFileName(self, "Save Analysis", self.ctx["base"], "Gulfo analyses (*.gulfo-analysis.yaml)")
        if path:
            if not path.endswith(".gulfo-analysis.yaml"):
                path += ".gulfo-analysis.yaml"
            Path(path).write_text(self.text(), encoding="utf-8")
            self.status.setText(f"Saved {path}")

    def on_apply(self):
        if not self.on_validate():
            return None
        spec = spec_for(self.text(), self.ctx)
        try:
            if self.target is not None:
                old = layers.spec_of(self.target)
                source.forget(old)
                layer = layers.apply(self.target, {**spec, "selection": old.get("selection")})
            else:
                layer = layers.create(spec)
                QgsProject.instance().addMapLayer(layer)
        except Exception as e:  # noqa: BLE001 - shown to the user
            self.status.setText(f"<span style='color:#b00'>{_esc(e)}</span>")
            return None
        self.target = layer
        self.apply_button.setText("Update Layer")
        self.status.setText(f"Showing {layer.name()}")
        self.layer_ready.emit(layer)
        return layer


def _esc(s) -> str:
    return str(s).replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")
