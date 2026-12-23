"""Layer loads on a QGIS task, so QGIS stays responsive and its status bar shows progress.

Creating a layer is the slow part of showing Gulfo data: resolving the selection (library
and catalog reads), setting up the provider (an irregular grid's geometries) and styling it
(statistics of a sample of its values) can each read a lot over HTTP. ``load`` does that on
a task's thread, which QGIS's task manager shows in the status bar, and reads ahead what the
map will show, then hands the layer to the main thread: to add, or for an existing layer to
adopt (``layers.adopt``). The map keeps showing the old data until then, and draws the new
from cache.

``SYNC`` runs loads inline, for tests.
"""

from qgis.core import QgsApplication, QgsMapSettings, QgsTask

from . import layers

SYNC = False
_running = set()  # Python wrappers of running tasks, which must outlive them


class _Load(QgsTask):
    def __init__(self, description, spec, update_symbology, view, done):
        super().__init__(description, QgsTask.Flag.CanCancel)
        self.spec, self.update_symbology, self.view, self.done = spec, update_symbology, view, done
        self.layer = self.error = None

    def run(self):
        try:
            self.layer = layers.create(self.spec, self.update_symbology, self.view)
            self.layer.moveToThread(QgsApplication.instance().thread())
        except Exception as e:  # noqa: BLE001 - passed to done
            self.error = e
        return True

    def finished(self, _ok):
        _running.discard(self)
        if self.isCanceled() and self.error is None and self.layer is None:
            self.error = RuntimeError("the load was canceled")
        self.done(self.layer, self.error)


def load(description: str, spec: dict, done, update_symbology: bool = True, view=None) -> None:
    """Create a layer for ``spec`` (``layers.create``, for map settings ``view``) on a task,
    then call ``done(layer, error)`` on the main thread with the layer or the exception."""
    if view is not None:
        view = QgsMapSettings(view)  # a copy for the task's thread
    if SYNC:
        try:
            layer = layers.create(spec, update_symbology, view)
        except Exception as e:  # noqa: BLE001 - passed to done
            return done(None, e)
        return done(layer, None)
    task = _Load(description, spec, update_symbology, view, done)
    _running.add(task)
    QgsApplication.taskManager().addTask(task)
