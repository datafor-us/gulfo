"""A static file server that honours single HTTP Range requests (http.server doesn't),
with optional added latency per request to imitate a remote object store, an HTTP proxy
for tests, and a runner for the gulfo-server binary.

    uv run --project crates/gulfo-py python crates/gulfo-py/tests/range_server.py DIR [--port 8765] [--latency-ms 20]
"""

import argparse
import contextlib
import functools
import http.server
import os
import re
import select
import shutil
import socket
import socketserver
import subprocess
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path


class RangeHandler(http.server.SimpleHTTPRequestHandler):
    protocol_version = "HTTP/1.1"  # keep-alive
    disable_nagle_algorithm = True  # paced writes must not wait for delayed ACKs
    latency = 0.0
    rate = 0.0  # bytes per second per request (0: unlimited)
    log = None  # list to append (path, range) to, for tests

    def log_message(self, *a):
        pass

    def do_GET(self):
        if self.latency:
            time.sleep(self.latency)
        path = self.translate_path(self.path)
        if not os.path.isfile(path):
            self.send_error(404)
            return
        size = os.path.getsize(path)
        rng = self.headers.get("Range")
        if self.log is not None:
            self.log.append((self.path, rng))
        start, end = 0, size - 1
        status = 200
        if rng:
            m = re.fullmatch(r"bytes=(\d*)-(\d*)", rng.strip())
            if not m or (not m[1] and not m[2]):
                self.send_error(416)
                return
            if m[1]:
                start = int(m[1])
                end = min(int(m[2]), size - 1) if m[2] else size - 1
            else:
                start = max(0, size - int(m[2]))
            if start >= size:
                self.send_response(416)
                self.send_header("Content-Range", f"bytes */{size}")
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            status = 206
        self.send_response(status)
        self.send_header("Content-Length", str(end - start + 1))
        self.send_header("Accept-Ranges", "bytes")
        if status == 206:
            self.send_header("Content-Range", f"bytes {start}-{end}/{size}")
        self.end_headers()
        with open(path, "rb") as fh:
            fh.seek(start)
            left = end - start + 1
            # pace the data, not the connection: each piece goes out when the rate allows it,
            # so the last byte leaves at size / rate and the connection is free for the
            # next request then (sleeping after a write instead would hold it longer, as
            # the client receives the bytes at once on a local connection)
            t0, sent = time.perf_counter(), 0
            while left:
                b = fh.read(min(left, 1 << 16))
                sent += len(b)
                if self.rate:
                    time.sleep(max(0.0, t0 + sent / self.rate - time.perf_counter()))
                self.wfile.write(b)
                left -= len(b)


def serve(directory, port=0, latency_ms=0.0, log=None, mb_per_s=0.0):
    """Start a threaded server in the background; returns (server, base_url). ``mb_per_s``
    limits each response's throughput, like one connection to an object store."""
    handler = type("H", (RangeHandler,), {"latency": latency_ms / 1e3, "log": log, "rate": mb_per_s * 1e6})
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", port), functools.partial(handler, directory=directory))
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}/"


class ProxyHandler(socketserver.StreamRequestHandler):
    """An HTTP proxy that tunnels (CONNECT host:port) and forwards GETs of http:// URLs, one
    per connection; other requests get 501."""

    log = None  # list to append the targets (host:port) to

    def handle(self):
        line = self.rfile.readline(65537).decode("latin-1").split()
        headers = []
        while (h := self.rfile.readline(65537)) not in (b"\r\n", b"\n", b""):
            headers.append(h)
        if len(line) == 3 and line[0] == "GET" and line[1].startswith("http://"):
            self.forward(line[1], headers)
            return
        if len(line) < 2 or line[0] != "CONNECT":
            self.wfile.write(b"HTTP/1.1 501 Not Implemented\r\nContent-Length: 0\r\n\r\n")
            return
        if self.log is not None:
            self.log.append(line[1])
        host, port = line[1].rsplit(":", 1)
        with socket.create_connection((host, int(port))) as up:
            self.wfile.write(b"HTTP/1.1 200 Connection established\r\n\r\n")
            self.wfile.flush()
            down = self.connection  # the client sends nothing more before the reply
            while True:
                ready, _, _ = select.select([down, up], [], [])
                for s in ready:
                    data = s.recv(1 << 16)
                    if not data:
                        return
                    (up if s is down else down).sendall(data)


    def forward(self, url, headers):
        target, _, path = url.removeprefix("http://").partition("/")
        if self.log is not None:
            self.log.append(target if ":" in target else target + ":80")
        host, _, port = target.partition(":")
        keep = [h for h in headers if not h.lower().startswith((b"connection:", b"proxy-", b"keep-alive:"))]
        with socket.create_connection((host, int(port or 80))) as up:
            up.sendall(f"GET /{path} HTTP/1.1\r\n".encode() + b"".join(keep) + b"Connection: close\r\n\r\n")
            while data := up.recv(1 << 16):
                self.wfile.write(data)


def proxy(log=None):
    """Start a tunnelling proxy in the background; returns (server, proxy_url)."""
    handler = type("P", (ProxyHandler,), {"log": log})
    srv = socketserver.ThreadingTCPServer(("127.0.0.1", 0), handler)
    srv.daemon_threads = True
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    return srv, f"http://127.0.0.1:{srv.server_address[1]}"


def gulfo_server_binary() -> str | None:
    """The gulfo-server to test with: ``$GULFO_SERVER``, the newest build in the
    workspace's ``target/``, or one on ``PATH``."""
    if p := os.environ.get("GULFO_SERVER"):
        return p
    target = Path(__file__).resolve().parents[3] / "target"
    name = "gulfo-server.exe" if os.name == "nt" else "gulfo-server"
    builds = [p for p in (target / "release" / name, target / "debug" / name) if p.exists()]
    if builds:
        return str(max(builds, key=lambda p: p.stat().st_mtime))
    return shutil.which("gulfo-server")


@contextlib.contextmanager
def gulfo_server(root, exe=None, *args):
    """Run ``gulfo-server serve root`` on a free port while in the block; yields its URL."""
    exe = exe or gulfo_server_binary()
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    proc = subprocess.Popen([exe, "serve", os.fspath(root), "--addr", f"127.0.0.1:{port}", *args],
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    url = f"http://127.0.0.1:{port}/"
    try:
        for _ in range(400):
            try:
                urllib.request.urlopen(url, timeout=1).close()
                break
            except urllib.error.HTTPError:
                break  # it answers, though it has nothing at /
            except OSError:
                if proc.poll() is not None:
                    raise RuntimeError("gulfo-server exited") from None
                time.sleep(0.05)
        yield url
    finally:
        proc.terminate()
        proc.wait(10)


if __name__ == "__main__":
    ap = argparse.ArgumentParser()
    ap.add_argument("dir")
    ap.add_argument("--port", type=int, default=8765)
    ap.add_argument("--latency-ms", type=float, default=0)
    ap.add_argument("--mb-per-s", type=float, default=0, help="throughput per response")
    a = ap.parse_args()
    srv, url = serve(a.dir, a.port, a.latency_ms, mb_per_s=a.mb_per_s)
    print(f"serving {a.dir} at {url}")
    threading.Event().wait()
