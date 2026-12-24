"""The Browser panel items, and remote reads through QGIS's network access manager."""

import gc
import sys
import time
from pathlib import Path

import pytest
from gulfo_qgis import browser_items, connections, layers, network, source
from gulfo_qgis.connection_dialog import ConnectionDialog
from gulfo_qgis.drop import DropHandler
from qgis.core import Qgis, QgsApplication, QgsAuthMethodConfig, QgsBrowserModel, QgsErrorItem, QgsNetworkAccessManager, QgsSettings
from qgis.PyQt.QtCore import QCoreApplication
from qgis.PyQt.QtNetwork import QNetworkProxy
from qgis.PyQt.QtWidgets import QMenu

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "crates/gulfo-py/tests"))
import range_server

T = QNetworkProxy.ProxyType


@pytest.fixture
def no_saved():
    before = QgsSettings().value(connections.KEY, "[]")
    QgsSettings().setValue(connections.KEY, "[]")
    yield
    QgsSettings().setValue(connections.KEY, before)


def test_fetch(data):
    """The QGIS transport: statuses, headers and bodies as sent, errors per request, from any
    thread."""
    import socket
    import threading

    srv, base = range_server.serve(str(data))
    try:
        body = (data / "stage.gulfo").read_bytes()
        n = len(body)
        with socket.socket() as s:  # a port nothing listens on
            s.bind(("127.0.0.1", 0))
            closed = f"http://127.0.0.1:{s.getsockname()[1]}/x"
        reqs = [
            (base + "stage.gulfo", "bytes=0-99"),
            (base + "stage.gulfo", "bytes=-10"),
            (base + "stage.gulfo", None),
            (base + "missing.gulfo", "bytes=0-1"),
            (base + "stage.gulfo", f"bytes={n}-"),
            (closed, None),
        ]
        out = network.fetch(reqs)
        assert out[0] == (206, f"bytes 0-99/{n}", body[:100])
        assert out[1] == (206, f"bytes {n - 10}-{n - 1}/{n}", body[-10:])
        assert out[2] == (200, None, body)
        assert out[3][0] == 404
        assert out[4][:2] == (416, f"bytes */{n}")
        assert isinstance(out[5], OSError)
        assert network.fetch([]) == []
        got = []
        t = threading.Thread(target=lambda: got.append(network.fetch(reqs[:1])))
        t.start()
        t.join(10)
        assert got == [[out[0]]]
        # the threads stop (at exit) and start again
        network.fetch.close()
        assert network.fetch(reqs[:1]) == [out[0]]
    finally:
        srv.shutdown()
    # QGIS's network timeout applies (its timers need Qt-started threads in Qt 5)
    slow, base = range_server.serve(str(data), latency_ms=3000)
    before = QgsNetworkAccessManager.timeout()
    QgsNetworkAccessManager.setTimeout(300)
    try:
        t0 = time.perf_counter()
        (err,) = network.fetch([(base + "stage.gulfo", None)])
        assert isinstance(err, OSError) and time.perf_counter() - t0 < 2, err
    finally:
        QgsNetworkAccessManager.setTimeout(before)
        slow.shutdown()
    assert network.reader_options("/some/path") is None
    (opts,) = network.reader_options(base).values()
    assert opts.fetcher is network.fetch and opts.authcfg == ""
    assert network.reader_options(base, "abc1234")["fetch"].authcfg == "abc1234"
    assert "fetch" not in network.reader_options(base, "abc1234", "gulfo")


@pytest.fixture
def served(data):
    log = []
    srv, base = range_server.serve(str(data))
    psrv, purl = range_server.proxy(log)
    nam = QgsNetworkAccessManager.instance()
    port = int(purl.rsplit(":", 1)[1])
    yield base, log, lambda excludes=(): nam.setFallbackProxyAndExcludes(QNetworkProxy(T.HttpProxy, "127.0.0.1", port), list(excludes), [])
    nam.setFallbackProxyAndExcludes(QNetworkProxy(T.NoProxy), [], [])
    source.forget()
    srv.shutdown()
    psrv.shutdown()


def test_reads_through_qgis_proxy(served):
    base, log, use_proxy = served
    use_proxy()
    url = base + "lib/"
    layer = layers.create({"source": url})
    assert layer.isValid()
    assert [d["id"] for d in source.datasets({"source": url})]
    assert log and all(x.startswith("127.0.0.1:") for x in log)

    # an excluded URL connects directly
    n = len(log)
    use_proxy([base])
    assert layers.create({"source": url + "sub/"}).isValid()
    assert source.datasets({"source": url})
    assert len(log) == n


def test_reads_with_gulfo_client_through_qgis_proxy(served):
    """Gulfo's own client gets QGIS's proxy for the URL, and its timeout."""
    base, log, use_proxy = served
    use_proxy()
    spec = {"source": base + "lib/", "client": "gulfo"}
    assert network.reader_options(spec["source"], client="gulfo")["proxy"].startswith("http://127.0.0.1:")
    assert layers.create(spec).isValid()
    assert log
    n = len(log)
    use_proxy([base])
    source.forget()
    assert network.reader_options(spec["source"], client="gulfo")["proxy"] == ""
    assert layers.create(spec).isValid()
    assert len(log) == n


def test_reads_with_auth_config(data):
    """A connection's QGIS authentication configuration applies to each request."""
    import base64

    seen = []

    class Handler(range_server.RangeHandler):
        def do_GET(self):
            seen.append(self.headers.get("Authorization"))
            if self.headers.get("Authorization") != "Basic " + base64.b64encode(b"ann:secret").decode():
                self.send_response(401)
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            super().do_GET()

    import functools
    import http.server
    import threading

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), functools.partial(Handler, directory=str(data)))
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    url = f"http://127.0.0.1:{srv.server_address[1]}/lib/"
    am = QgsApplication.authManager()
    try:
        if not am.masterPasswordIsSet():
            assert am.setMasterPassword("test-master", True)
        cfg = QgsAuthMethodConfig("Basic")
        cfg.setName("gulfo test")
        cfg.setConfig("username", "ann")
        cfg.setConfig("password", "secret")
        ok = am.storeAuthenticationConfig(cfg)
        assert ok[0] if isinstance(ok, tuple) else ok
        with pytest.raises(Exception, match="401"):
            source.datasets({"source": url})
        spec = {"source": url, "authcfg": cfg.id()}
        assert source.datasets(spec)
        assert layers.create({**spec, "selection": {"dataset": source.datasets(spec)[0]["id"]}}).isValid()
        assert seen[-1].startswith("Basic ")
    finally:
        source.forget()
        srv.shutdown()


def test_connections(no_saved):
    assert connections.saved() == []
    connections.save({"name": "a", "location": "/x"})
    connections.save({"name": "b", "location": "https://h/lib/", "authcfg": "abc1234", "client": "gulfo", "prefer": "speed"})
    assert connections.names() == ["a", "b"]
    assert connections.get("a") == {"name": "a", "location": "/x", "authcfg": "", "prefer": "exact", "client": "qgis", "direct": False}
    assert connections.spec_for(connections.get("a")) == {"source": "/x"}
    assert connections.spec_for(connections.get("b")) == {
        "source": "https://h/lib/",
        "authcfg": "abc1234",
        "prefer": "speed",
        "client": "gulfo",
    }
    connections.save({"name": "c", "location": "/y"}, replacing="a")  # renamed in place
    assert connections.names() == ["c", "b"]
    connections.save({"name": "b", "location": "/z"})  # replaced
    assert connections.names() == ["c", "b"] and connections.get("b")["location"] == "/z"
    connections.remove("c")
    assert connections.names() == ["b"]
    assert connections.display_name("https://h/data/lib/gulfo-library.json") == "lib"


def test_connection_dialog(data, no_saved):
    from qgis.PyQt.QtWidgets import QDialogButtonBox

    d = ConnectionDialog()
    ok = d.buttons.button(QDialogButtonBox.StandardButton.Ok)
    assert d.windowTitle() == "New Gulfo Connection" and not ok.isEnabled()
    d.location_box.setEditText(str(data / "lib"))
    assert d.name.text() == "lib" and ok.isEnabled()
    assert not d.auth_box.isEnabled() and not d.client.isEnabled() and not d.direct.isEnabled()  # a local path
    d.location_box.setEditText("https://example.com/data/lib/")
    assert d.name.text() == "lib" and d.auth_box.isEnabled()
    d.client.setCurrentIndex(d.client.findData("gulfo"))
    assert not d.auth_box.isEnabled() and "authentication" in d.client_note.text()
    d.prefer.setCurrentIndex(d.prefer.findData("speed"))
    d.name.setText("mine")
    d._name_typed("mine")
    d.location_box.setEditText("https://example.com/other/")
    assert d.name.text() == "mine"  # typed names stay
    assert d.direct.isEnabled()
    d.direct.setChecked(True)
    assert d.connection() == {
        "name": "mine", "location": "https://example.com/other/", "authcfg": "", "prefer": "speed", "client": "gulfo", "direct": True,
    }
    connections.save(d.connection())
    d = ConnectionDialog(conn={"location": "/x"})
    d.name.setText("mine")
    d._name_typed("mine")
    assert not d.buttons.button(QDialogButtonBox.StandardButton.Ok).isEnabled()  # taken
    assert "exists" in d.problem.text()
    d = ConnectionDialog(conn=connections.get("mine"))
    assert d.windowTitle() == "Edit Gulfo Connection" and d.buttons.button(QDialogButtonBox.StandardButton.Ok).isEnabled()
    assert d.connection() == connections.get("mine")
    d = ConnectionDialog(named=False)
    assert d.windowTitle() == "Open Gulfo Data" and d.buttons.button(QDialogButtonBox.StandardButton.Ok).text() == "Open"
    d.location_box.setEditText(str(data / "stage.gulfo"))
    assert "name" not in d.connection() and d.buttons.button(QDialogButtonBox.StandardButton.Ok).isEnabled()


def test_items(data, no_saved):
    prov = browser_items.ItemProvider()
    assert prov.handlesDirectoryPath(str(data / "lib"))
    assert not prov.handlesDirectoryPath(str(data))
    assert prov.createDataItem(str(data / "lib" / "gulfo-library.json"), None) is None
    assert prov.createDataItem(str(data / "notes.txt"), None) is None

    f = prov.createDataItem(str(data / "stage.gulfo"), None)
    assert f.name() == "stage.gulfo" and f.gulfo_spec == {"source": str(data / "stage.gulfo")}
    assert f.capabilities2() & Qgis.BrowserItemCapability.ItemRepresentsFile
    assert not f.capabilities2() & Qgis.BrowserItemCapability.Fertile
    assert prov.createDataItem(str(data / "twice.gulfo-analysis.yaml"), None) is not None

    lib = prov.createDataItem(str(data / "lib"), None)
    assert lib.name() == "lib" and lib.capabilities2() & Qgis.BrowserItemCapability.Fertile
    kids = lib.createChildren()
    expected = source.datasets({"source": str(data / "lib")})
    assert [k.gulfo_spec["selection"]["dataset"] for k in kids] == [d["id"] for d in expected]
    (u,) = kids[0].mimeUris()
    assert (u.layerType, u.providerKey) == ("custom", "gulfo")
    assert source.decode(u.uri) == kids[0].gulfo_spec

    bad = browser_items.LocationItem(None, str(data / "missing"))
    bad.location = str(data / "missing" / "gulfo-library.json")
    (err,) = bad.createChildren()
    assert isinstance(err, QgsErrorItem)

    root = prov.createDataItem("", None)
    assert root.path() == browser_items.ROOT_PATH and root.createChildren() == []
    connections.save({"name": "Mine", "location": str(data / "lib"), "prefer": "speed"})
    (saved_item,) = root.createChildren()
    assert saved_item.name() == "Mine" and saved_item.location == str(data / "lib")
    assert saved_item.gulfo_spec == {"source": str(data / "lib"), "prefer": "speed"}
    assert saved_item.createChildren()[0].gulfo_spec["prefer"] == "speed"  # datasets read alike


def test_gui_provider(data, no_saved):
    opened, asked = [], []
    prov = browser_items.ItemProvider()
    root = prov.createDataItem("", None)

    def edit(conn):
        asked.append(conn)
        return {**(conn or {}), "name": (conn or {}).get("name") or "Lib", "location": str(data / "lib"), "prefer": "speed"}

    gui = browser_items.GuiProvider(opened.append, edit, prov)
    lib = prov.createDataItem(str(data / "lib"), None)
    kid = lib.createChildren()[0]
    assert gui.handleDoubleClick(kid, None)
    assert opened == [kid.gulfo_spec]

    menus = []

    def actions(item):
        m = QMenu()
        menus.append(m)
        gui.populateContextMenu(item, m, [item], None)
        return {a.text(): a for a in m.actions()}

    actions(root)["New Connection…"].trigger()
    assert asked == [None] and connections.names() == ["Lib"]
    (saved_item,) = root.createChildren()
    a = actions(saved_item)
    a["Add Layer"].trigger()
    assert opened[-1] == {"source": str(data / "lib"), "prefer": "speed"}
    a["Edit Connection…"].trigger()
    assert asked[-1] == connections.get("Lib")
    gui.confirm = lambda *_: False
    a["Remove Connection…"].trigger()
    assert connections.names() == ["Lib"]
    gui.confirm = lambda *_: True
    a["Remove Connection…"].trigger()
    assert connections.names() == []
    actions(lib)["New Gulfo Connection…"].trigger()
    assert asked[-1] == {"location": str(data / "lib")} and connections.names() == ["Lib"]


def test_custom_uri_drop(data):
    opened = []
    h = DropHandler(None, opened.append)
    spec = {"source": str(data / "lib"), "selection": {"dataset": "x"}}
    h.handleCustomUriDrop(browser_items.mime_uri(spec, "x"))
    assert opened == [spec]


def test_browser_model(data, no_saved):
    """Items as the Browser panel makes them: libraries expand on worker threads. (Don't call
    ``item.children()`` here: under QGIS 3 that binding replaces Python items' wrappers.)"""
    connections.save({"name": "lib", "location": str(data / "lib")})
    prov = browser_items.ItemProvider()
    registry = QgsApplication.dataItemProviderRegistry()
    registry.addProvider(prov)
    model = QgsBrowserModel()
    fav = None
    try:
        model.initialize()

        def expand(ix):
            model.fetchMore(ix)
            t = time.monotonic()
            while model.dataItem(ix).state() != Qgis.BrowserItemState.Populated and time.monotonic() - t < 10:
                QCoreApplication.processEvents()
                gc.collect()
            QCoreApplication.processEvents()
            return {model.data(model.index(r, 0, ix)): model.index(r, 0, ix) for r in range(model.rowCount(ix))}

        top = {model.data(model.index(r, 0)): model.index(r, 0) for r in range(model.rowCount())}
        (saved_ix,) = expand(top["Gulfo"]).values()
        assert isinstance(model.dataItem(saved_ix), browser_items.LocationItem)
        names = expand(saved_ix)
        assert set(names) == {d.get("title") or d["id"] for d in source.datasets({"source": str(data / "lib")})}
        opened = []
        gui = browser_items.GuiProvider(opened.append, lambda _c: None, prov)
        for ix in names.values():
            assert gui.handleDoubleClick(model.dataItem(ix), None)
        assert len(opened) == len(names) and all("selection" in s for s in opened)

        model.addFavoriteDirectory(str(data))
        (fav,) = expand(top["Favorites"]).values()
        found = expand(fav)
        assert {"lib", "stage.gulfo", "cells.gulfo", "twice.gulfo-analysis.yaml"} <= set(found)
        assert set(expand(found["lib"])) == set(names)
    finally:
        if fav is not None:
            model.removeFavorite(fav)
        registry.removeProvider(prov)


@pytest.mark.parametrize("client", ["qgis", "gulfo"])
def test_reads_through_gulfo_server(data, client):
    """A library a Gulfo server serves reads through it with either HTTP client, with the
    same values as the files; ``direct`` reads the server's files instead."""
    if range_server.gulfo_server_binary() is None:
        pytest.skip("no gulfo-server binary (cargo build -p gulfo-server, or set GULFO_SERVER)")
    import numpy as np

    def values(spec):
        """The layer's values, NaN where it has no data."""
        layer = layers.create(spec)
        assert layer.isValid(), spec
        p = layer.dataProvider()
        blk = p.block(1, layer.extent(), p.xSize(), p.ySize())
        return np.array(
            [
                [np.nan if blk.isNoData(r, c) else blk.value(r, c) for c in range(blk.width())]
                for r in range(blk.height())
            ]
        )

    with range_server.gulfo_server(data / "lib") as url:
        try:
            local = values({"source": str(data / "lib"), "selection": {"dataset": "stage"}})
            local_twice = values({"source": str(data / "lib"), "selection": {"dataset": "twice"}})
            for direct in (False, True):
                spec = {"source": url, "client": client, "selection": {"dataset": "stage"}, **({"direct": True} if direct else {})}
                assert source.browser(spec).served is not direct
                np.testing.assert_array_equal(values(spec), local)
                np.testing.assert_array_equal(values({**spec, "selection": {"dataset": "twice"}}), local_twice)
            # the Browser panel says how a connection reads
            item = browser_items.LocationItem(None, url, "gulfo:/s", {"name": "s", "location": url, "client": client})
            item.createChildren()
            assert browser_items.SERVED in item.toolTip()
        finally:
            source.forget()
