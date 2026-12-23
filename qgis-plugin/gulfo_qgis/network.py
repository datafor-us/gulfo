"""Remote reads, through QGIS's network stack or Gulfo's own HTTP client.

By default Gulfo's reader hands its HTTP requests to a ``Fetcher`` (its ``fetch`` reader
option), which makes them with ``QgsNetworkAccessManager.blockingGet``. They therefore
follow QGIS's network settings (Settings ▸ Options ▸ Network): the proxy and its excluded
URLs, the timeout, custom certificate authorities and SSL exceptions, and they show in the
network logger. A connection's QGIS authentication configuration (``authcfg``) is applied
to each request.

With a connection's ``client`` set to ``"gulfo"``, Gulfo reads with its own client: faster,
with the proxy QGIS chooses for the URL and QGIS's timeout, but without QGIS's
authentication configurations and SSL settings.

A batch's requests run concurrently on a pool of threads (each with its own network access
manager, and a long-lived connection to each server). The main thread keeps processing events (not user input) while it waits, as QGIS
handles SSL errors and authentication requests there.
"""

from __future__ import annotations

import atexit
import concurrent.futures
import queue
import threading
from urllib.parse import quote

from qgis.core import QgsNetworkAccessManager
from qgis.PyQt.QtCore import QCoreApplication, QEventLoop, QThread, QUrl
from qgis.PyQt.QtNetwork import QNetworkProxy, QNetworkProxyFactory, QNetworkProxyQuery, QNetworkReply, QNetworkRequest

_A = QNetworkRequest.Attribute
_T = QNetworkProxy.ProxyType
_SCHEMES = {_T.HttpProxy: "http", _T.HttpCachingProxy: "http", _T.Socks5Proxy: "socks5"}
WORKERS = 8


def is_url(location) -> bool:
    return isinstance(location, str) and location.startswith(("http://", "https://"))


def _main_thread() -> bool:
    app = QCoreApplication.instance()
    return app is not None and QThread.currentThread() == app.thread()


class Fetcher:
    """Gulfo's ``fetch`` reader option on QGIS's network access manager."""

    def __init__(self, workers: int = WORKERS):
        self._main_nam = QgsNetworkAccessManager.instance()  # made on the main thread
        self._workers = workers
        self._lock = threading.Lock()
        self._queue: queue.SimpleQueue = queue.SimpleQueue()
        self._threads: list[_Worker] = []
        self._hooked = False

    def _sync_proxy(self):
        """Give this thread's network access manager the main one's proxy settings (a
        thread's copies them only when it is created)."""
        nam = QgsNetworkAccessManager.instance()
        m = self._main_nam
        now = (m.fallbackProxy(), m.excludeList(), m.noProxyList())
        if (nam.fallbackProxy(), nam.excludeList(), nam.noProxyList()) != now:
            nam.setFallbackProxyAndExcludes(*now)

    def _get(self, url: str, rng: str | None, authcfg: str = ""):
        self._sync_proxy()
        req = QNetworkRequest(QUrl(url))
        req.setAttribute(_A.CacheSaveControlAttribute, False)
        req.setRawHeader(b"Accept-Encoding", b"identity")  # ranges of the stored bytes
        if rng:
            req.setRawHeader(b"Range", rng.encode())
        r = QgsNetworkAccessManager.blockingGet(req, authcfg, True)
        status = r.attribute(_A.HttpStatusCodeAttribute)
        if status is None:
            if r.error() == QNetworkReply.NetworkError.NoError:
                return OSError(f"{url}: no HTTP status")
            return OSError(f"{url}: {r.errorString()}")
        cr = bytes(r.rawHeader(b"Content-Range")).decode("latin-1") or None
        return int(status), cr, bytes(r.content())

    def _get_safe(self, req):
        try:
            return self._get(*req)
        except Exception as e:  # noqa: BLE001 - handed to Gulfo as this request's error
            return e

    def bound(self, authcfg: str = "") -> _Bound:
        """This fetcher with a QGIS authentication configuration applied to each request."""
        return _Bound(self, authcfg or "")

    def __call__(self, requests, authcfg: str = ""):
        requests = [(u, r, authcfg) for u, r in requests]
        if not requests:
            return []
        futures = [concurrent.futures.Future() for _ in requests]
        with self._lock:
            if not self._threads:
                self._threads = [_Worker(self._queue, self._get_safe) for _ in range(self._workers)]
                for t in self._threads:
                    t.start()
                app = QCoreApplication.instance()
                if app is not None and not self._hooked:
                    app.aboutToQuit.connect(self.close)  # earlier than atexit in QGIS
                    self._hooked = True
            for f, r in zip(futures, requests):
                self._queue.put((f, r))
        if _main_thread():
            flags = QEventLoop.ProcessEventsFlag.ExcludeUserInputEvents
            while concurrent.futures.wait(futures, 0.002).not_done:
                QCoreApplication.processEvents(flags)
        out = []
        for f in futures:
            try:
                out.append(f.result())
            except concurrent.futures.CancelledError:
                out.append(OSError("the Gulfo network threads stopped"))
        return out

    def close(self):
        """Stop the threads, cancelling the requests not started (a later call starts more)."""
        with self._lock:
            threads, self._threads = self._threads, []
            for _ in threads:
                self._queue.put(None)
        for t in threads:
            t.wait()
        while True:  # requests queued after the stop signals
            try:
                item = self._queue.get_nowait()
            except queue.Empty:
                break
            if item is not None:
                item[0].cancel()


class _Bound:
    """A ``fetch`` reader option: a ``Fetcher`` with an authentication configuration."""

    def __init__(self, fetcher: Fetcher, authcfg: str):
        self.fetcher, self.authcfg = fetcher, authcfg

    def __call__(self, requests):
        return self.fetcher(requests, self.authcfg)


class _Worker(QThread):
    """A pool thread: a QThread, as QGIS's network timeouts need Qt timers (Qt 5 has them
    only in threads it started)."""

    def __init__(self, q: queue.SimpleQueue, get):
        super().__init__()
        self.setObjectName("Gulfo network")
        self.q, self.get = q, get

    def run(self):
        while (item := self.q.get()) is not None:
            f, req = item
            if f.set_running_or_notify_cancel():
                f.set_result(self.get(req))


fetch = Fetcher()  # the plugin imports this module on the main thread
atexit.register(fetch.close)


def proxy_url(p: QNetworkProxy) -> str:
    """``p`` as a proxy URL for Gulfo's client; "" for a direct connection."""
    scheme = _SCHEMES.get(p.type())
    if scheme is None or not p.hostName():
        return ""
    host = f"[{p.hostName()}]" if ":" in p.hostName() else p.hostName()
    auth = ""
    if p.user():
        auth = quote(p.user(), safe="") + (":" + quote(p.password(), safe="") if p.password() else "") + "@"
    port = f":{p.port()}" if p.port() > 0 else ""
    return f"{scheme}://{auth}{host}{port}"


def proxy_for(url: str) -> QNetworkProxy:
    """The proxy QGIS uses for ``url``: its proxy, unless the URL is excluded, or the system's."""
    if not _main_thread():
        fetch._sync_proxy()
    q = QNetworkProxyQuery(QUrl(url))
    nam = QgsNetworkAccessManager.instance()
    factory = nam.proxyFactory()
    found = factory.queryProxy(q) if factory is not None else [nam.proxy()]
    p = found[0] if found else QNetworkProxy(_T.NoProxy)
    if p.type() == _T.DefaultProxy:  # the application's proxy: the system's, when QGIS uses it
        found = QNetworkProxyFactory.proxyForQuery(q)
        p = found[0] if found else QNetworkProxy(_T.NoProxy)
    return p


def reader_options(location, authcfg: str = "", client: str = "qgis") -> dict | None:
    """``reader_options`` for ``location``: None for local paths. ``client`` ``"gulfo"``
    reads with Gulfo's own client (``authcfg`` doesn't apply)."""
    if not is_url(location):
        return None
    if client == "gulfo":
        opts = {"proxy": proxy_url(proxy_for(location))}
        timeout = QgsNetworkAccessManager.timeout()
        if timeout > 0:
            opts["timeout"] = timeout / 1000
        return opts
    return {"fetch": fetch.bound(authcfg)}
