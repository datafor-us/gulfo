"""The connection dialog: New/Edit Gulfo Connection, and Open Gulfo Data (the same form
without a name). It sets a location (with recent ones), the read mode, and for URLs the
HTTP client, whether to read a server's files directly, and the QGIS authentication
configuration."""

from __future__ import annotations

from qgis.core import QgsSettings
from qgis.gui import QgsAuthConfigSelect
from qgis.PyQt.QtWidgets import (
    QCheckBox,
    QComboBox,
    QDialog,
    QDialogButtonBox,
    QFileDialog,
    QFormLayout,
    QGroupBox,
    QHBoxLayout,
    QLabel,
    QLineEdit,
    QMenu,
    QToolButton,
    QVBoxLayout,
)

from . import connections, network

RECENT = "gulfo/recent_locations"
MAX_RECENT = 12
FILTER = "Gulfo data (*.gulfo *.gulfoc gulfo-library.json *.gulfo-analysis.yaml *.gulfo-analysis.json);;All files (*)"
LOCATION_HINT = "A library (folder, gulfo-library.json or URL ending in /), collection index, file or analysis"
CLIENT_NOTES = {
    "qgis": "Follows QGIS's network settings: proxy, timeout, SSL and authentication.",
    "gulfo": "Faster (about 1 ms less per request). Uses QGIS's proxy, but not its authentication or SSL settings.",
}
DIRECT_NOTE = (
    "When a Gulfo server serves the library, read its files with range requests instead of asking the server "
    "for the values. Slower on slow connections and for analyses, which then run in QGIS."
)


def recent() -> list[str]:
    v = QgsSettings().value(RECENT, [])
    return [v] if isinstance(v, str) else list(v or [])


def remember(location: str) -> None:
    items = [location] + [r for r in recent() if r != location]
    QgsSettings().setValue(RECENT, items[:MAX_RECENT])


class ConnectionDialog(QDialog):
    """``named``: a saved connection (New/Edit); otherwise the Open Gulfo Data dialog.
    ``conn``: the connection to edit, or the starting values."""

    def __init__(self, parent=None, conn: dict | None = None, named: bool = True):
        super().__init__(parent)
        conn = connections.normalized(conn or {})
        self.named = named
        self.original = conn.get("name") if named else None
        self._name_edited = bool(conn.get("name"))
        if named:
            self.setWindowTitle("Edit Gulfo Connection" if self.original else "New Gulfo Connection")
        else:
            self.setWindowTitle("Open Gulfo Data")
        self.setMinimumWidth(520)
        lay = QVBoxLayout(self)

        details = QGroupBox("Connection Details" if named else "Source")
        form = QFormLayout(details)
        self.name = QLineEdit(conn.get("name", ""))
        self.name.textEdited.connect(self._name_typed)
        if named:
            form.addRow("Name", self.name)
        self.location_box = QComboBox()
        self.location_box.setEditable(True)
        self.location_box.addItems(recent())
        self.location_box.setEditText(conn.get("location", ""))
        self.location_box.lineEdit().setPlaceholderText("Path or URL")
        self.location_box.setToolTip(LOCATION_HINT)
        self.location_box.editTextChanged.connect(self._update)
        browse = QToolButton()
        browse.setText("…")
        browse.setToolTip("Choose a file or folder")
        menu = QMenu(browse)
        menu.addAction("File…", self.pick_file)
        menu.addAction("Folder…", self.pick_folder)
        browse.setMenu(menu)
        browse.setPopupMode(QToolButton.ToolButtonPopupMode.InstantPopup)
        browse.setStyleSheet("QToolButton::menu-indicator { image: none; }")
        row = QHBoxLayout()
        row.setContentsMargins(0, 0, 0, 0)
        row.addWidget(self.location_box, 1)
        row.addWidget(browse)
        form.addRow("Location", row)
        hint = QLabel(f"<small>{LOCATION_HINT}</small>")
        hint.setWordWrap(True)
        form.addRow("", hint)
        self.prefer = QComboBox()
        self.prefer.addItem("Exact", "exact")
        self.prefer.addItem("Fast", "speed")
        self.prefer.setToolTip("Fast reads stored overviews of analysis inputs where exact ones would compute from full resolution")
        self.prefer.setCurrentIndex(max(0, self.prefer.findData(conn["prefer"])))
        form.addRow("Read mode", self.prefer)
        self.client = QComboBox()
        self.client.addItem("QGIS", "qgis")
        self.client.addItem("Gulfo", "gulfo")
        self.client.setToolTip("How URLs are read")
        self.client.setCurrentIndex(max(0, self.client.findData(conn["client"])))
        self.client.currentIndexChanged.connect(self._update)
        form.addRow("HTTP client", self.client)
        self.client_note = QLabel()
        self.client_note.setWordWrap(True)
        form.addRow("", self.client_note)
        self.direct = QCheckBox("Read files directly")
        self.direct.setChecked(bool(conn["direct"]))
        self.direct.setToolTip(DIRECT_NOTE)
        form.addRow("", self.direct)
        lay.addWidget(details)

        self.auth_box = QGroupBox("Authentication")
        auth_lay = QVBoxLayout(self.auth_box)
        self.auth = QgsAuthConfigSelect(self.auth_box)
        self.auth.setConfigId(conn["authcfg"])
        auth_lay.addWidget(self.auth)
        lay.addWidget(self.auth_box)

        self.problem = QLabel()
        self.problem.setWordWrap(True)
        self.problem.setStyleSheet("color: #b00")
        lay.addWidget(self.problem)
        lay.addStretch(1)
        self.buttons = QDialogButtonBox(QDialogButtonBox.StandardButton.Ok | QDialogButtonBox.StandardButton.Cancel)
        if not named:
            self.buttons.button(QDialogButtonBox.StandardButton.Ok).setText("Open")
        self.buttons.accepted.connect(self.accept)
        self.buttons.rejected.connect(self.reject)
        lay.addWidget(self.buttons)
        self._update()

    def location(self) -> str:
        return self.location_box.currentText().strip()

    def connection(self) -> dict:
        """The connection set in the dialog (without a name in the Open dialog)."""
        conn = {
            "location": self.location(),
            "authcfg": self.auth.configId() or "",
            "prefer": self.prefer.currentData(),
            "client": self.client.currentData(),
            "direct": self.direct.isChecked(),
        }
        if self.named:
            conn["name"] = self.name.text().strip()
        return conn

    def _name_typed(self, _text):
        self._name_edited = True
        self._update()

    def _update(self, *_):
        url = network.is_url(self.location())
        if self.named and not self._name_edited:
            self.name.setText(connections.display_name(self.location()) if self.location() else "")
        client = self.client.currentData()
        self.client.setEnabled(url)
        self.client_note.setText(f"<small>{CLIENT_NOTES[client]}</small>")
        self.client_note.setEnabled(url)
        self.direct.setEnabled(url)
        self.auth_box.setEnabled(url and client == "qgis")
        problem = self.problem_text()
        self.problem.setText(problem or "")
        self.problem.setVisible(bool(problem) and bool(self.location()))
        self.buttons.button(QDialogButtonBox.StandardButton.Ok).setEnabled(problem is None)

    def problem_text(self) -> str | None:
        if not self.location():
            return "Set a location."
        if self.named:
            name = self.name.text().strip()
            if not name:
                return "Name the connection."
            if name != self.original and name in connections.names():
                return f"A connection named {name!r} exists."
        return None

    def pick_file(self):
        path, _ = QFileDialog.getOpenFileName(self, "Gulfo Data", self.location(), FILTER)
        if path:
            self.location_box.setEditText(path)

    def pick_folder(self):
        path = QFileDialog.getExistingDirectory(self, "Gulfo Library", self.location())
        if path:
            self.location_box.setEditText(path)

    def accept(self):
        if self.problem_text() is None:
            remember(self.location())
            super().accept()
