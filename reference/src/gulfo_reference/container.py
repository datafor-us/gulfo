"""Low-level container: header, typed records, footer, trailer (SPEC §2, §6)."""

from __future__ import annotations

import json
import math
import os
import struct
import zlib

import zstandard

MAGIC = b"GULF\x00\r\n\x1a"
TRAILER_MAGIC = b"GULF_END"
VERSION = (0, 1)
HEADER_SIZE = 64
RECORD_HEADER = struct.Struct("<4sQI")  # type, payload length, crc32
TRAILER = struct.Struct("<QQ8s")  # footer offset, footer length, magic
SCAN_BLOCK = 1 << 20  # bytes read at a time when scanning an unfinished stream

CHUNK_KEY = struct.Struct("<HBB")  # array id, level, ndim


class FormatError(Exception):
    pass


def ref(offset: int, length: int) -> dict:
    return {"offset": offset, "length": length}


# --- JSON with non-finite floats --------------------------------------------------------


def _jsonable(v):
    if isinstance(v, float) and not math.isfinite(v):
        return "NaN" if math.isnan(v) else ("Infinity" if v > 0 else "-Infinity")
    if isinstance(v, dict):
        return {k: _jsonable(x) for k, x in v.items()}
    if isinstance(v, (list, tuple)):
        return [_jsonable(x) for x in v]
    return v


def dumps(obj) -> bytes:
    return json.dumps(_jsonable(obj), sort_keys=True, separators=(",", ":")).encode()


# --- canonical JSON (RFC 8785, for fingerprints) --------------------------------------------

_JCS_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r",
                "\t": "\\t"}


def _jcs_number(v) -> str:
    """ECMAScript Number::toString of a double (RFC 8785 §3.2.2.3)."""
    if isinstance(v, int):
        if abs(v) > 2**53:
            raise ValueError(f"integer {v} is not exactly representable in canonical JSON")
        return str(v)
    if v == 0:
        return "0"  # also -0
    sign = "-" if v < 0 else ""
    # repr gives the shortest digits that round-trip, as ECMAScript does
    mant, _, exp = float.__repr__(abs(float(v))).partition("e")  # float(): numpy's repr differs
    whole, _, frac = mant.partition(".")
    digits = (whole + frac).lstrip("0")
    n = len(whole) + int(exp or 0) - (len(whole + frac) - len(digits))  # decimal point position
    digits = digits.rstrip("0")
    k = len(digits)
    if k <= n <= 21:
        out = digits + "0" * (n - k)
    elif 0 < n <= 21:
        out = digits[:n] + "." + digits[n:]
    elif -6 < n <= 0:
        out = "0." + "0" * -n + digits
    else:
        e = n - 1
        out = digits[0] + ("." + digits[1:] if k > 1 else "") + "e" + ("+" if e >= 0 else "-") + str(abs(e))
    return sign + out


def _jcs(v) -> str:
    if v is None:
        return "null"
    if v is True:
        return "true"
    if v is False:
        return "false"
    if isinstance(v, str):
        return '"' + "".join(_JCS_ESCAPES.get(c) or (f"\\u{ord(c):04x}" if c < " " else c) for c in v) + '"'
    if isinstance(v, (int, float)):
        return _jcs_number(v)
    if isinstance(v, (list, tuple)):
        return "[" + ",".join(_jcs(x) for x in v) + "]"
    if isinstance(v, dict):
        keys = sorted(v, key=lambda k: k.encode("utf-16-be"))  # by UTF-16 code units
        return "{" + ",".join(_jcs(k) + ":" + _jcs(v[k]) for k in keys) + "}"
    raise TypeError(f"{type(v).__name__} is not JSON")


def canonical_json(obj) -> bytes:
    """RFC 8785 (JCS) canonical JSON, after writing non-finite floats as strings (SPEC §3.6)."""
    return _jcs(_jsonable(obj)).encode("utf-8")


def parse_fill(v):
    if isinstance(v, str):
        return {"NaN": math.nan, "Infinity": math.inf, "-Infinity": -math.inf}[v]
    return v


# --- header -----------------------------------------------------------------------------


def pack_header(footer_offset=0, footer_length=0, footer_crc=0) -> bytes:
    h = MAGIC + struct.pack("<HHIQQI", *VERSION, 0, footer_offset, footer_length, footer_crc)
    return h.ljust(HEADER_SIZE, b"\x00")


def unpack_header(b: bytes) -> dict:
    if len(b) < HEADER_SIZE or b[:8] != MAGIC:
        raise FormatError("not a Gulfo file (bad magic)")
    major, minor, flags, fo, fl, fc = struct.unpack_from("<HHIQQI", b, 8)
    if major != VERSION[0]:
        raise FormatError(f"unsupported major version {major}")
    return {"version": (major, minor), "flags": flags, "footer_offset": fo, "footer_length": fl, "footer_crc": fc}


# --- records ----------------------------------------------------------------------------


def pack_record(rtype: bytes, payload: bytes) -> bytes:
    return RECORD_HEADER.pack(rtype, len(payload), zlib.crc32(payload)) + payload


def unpack_record(b: bytes, verify=True) -> tuple[bytes, bytes]:
    if len(b) < RECORD_HEADER.size:
        raise FormatError("truncated record")
    rtype, n, crc = RECORD_HEADER.unpack_from(b, 0)
    payload = b[RECORD_HEADER.size : RECORD_HEADER.size + n]
    if len(payload) != n:
        raise FormatError("truncated record")
    if verify and zlib.crc32(payload) != crc:
        raise FormatError(f"CRC mismatch in {rtype!r} record")
    return rtype, payload


def chunk_payload(array_id: int, level: int, coords, pipeline_index: int, data: bytes) -> bytes:
    return (
        CHUNK_KEY.pack(array_id, level, len(coords))
        + struct.pack(f"<{len(coords)}I", *coords)
        + bytes([pipeline_index])
        + data
    )


def parse_chunk_payload(p: bytes):
    aid, level, nd = CHUNK_KEY.unpack_from(p, 0)
    o = CHUNK_KEY.size
    coords = struct.unpack_from(f"<{nd}I", p, o)
    o += 4 * nd
    return aid, level, coords, p[o], p[o + 1 :]


def slice_payload(array_id: int, level: int, coords, box_start, box_shape, pipeline_index: int,
                  data: bytes) -> bytes:
    """SLCE: part of a chunk (a box in chunk-local coordinates), SPEC §2.3."""
    nd = len(coords)
    return (
        CHUNK_KEY.pack(array_id, level, nd)
        + struct.pack(f"<{3 * nd}I", *coords, *box_start, *box_shape)
        + bytes([pipeline_index])
        + data
    )


def parse_slice_payload(p: bytes):
    aid, level, nd = CHUNK_KEY.unpack_from(p, 0)
    o = CHUNK_KEY.size
    v = struct.unpack_from(f"<{3 * nd}I", p, o)
    o += 12 * nd
    return aid, level, v[:nd], v[nd : 2 * nd], v[2 * nd :], p[o], p[o + 1 :]


# --- file access ------------------------------------------------------------------------


def is_url(path) -> bool:
    return isinstance(path, str) and path.startswith(("http://", "https://"))


def join(base, href) -> str:
    """Resolve ``href`` relative to the file ``base`` (a path or a URL)."""
    if is_url(base):
        from urllib.parse import urljoin
        return urljoin(base, href)
    return os.path.join(os.path.dirname(os.path.abspath(base)), href)


def coalesce(ranges, gap: int, max_len: int | None = None):
    """Merge (offset, length) ranges whose gaps are at most ``gap`` bytes, into merged ranges
    of at most ``max_len`` bytes (a single larger range stays whole). Returns a list of
    (offset, length, [indexes of the input ranges it covers])."""
    order = sorted(range(len(ranges)), key=lambda i: ranges[i][0])
    out = []
    for i in order:
        o, n = ranges[i]
        if out and o <= out[-1][0] + out[-1][1] + gap and \
                (max_len is None or max(out[-1][1], o + n - out[-1][0]) <= max_len):
            lo = out[-1][0]
            out[-1] = (lo, max(out[-1][1], o + n - lo), out[-1][2] + [i])
        else:
            out.append((o, n, [i]))
    return out


class Reader:
    """Random-access reads from a local file."""

    trust_trailer = False

    def __init__(self, path):
        self.path = os.fspath(path)
        self._f = open(self.path, "rb")  # noqa: SIM115 (held until close())
        self.size = os.fstat(self._f.fileno()).st_size
        self.reads = 0  # read calls, for benchmarking
        self.requests = 0  # I/O operations actually issued (after caching and coalescing)
        self.bytes_read = 0

    def _fetch(self, offset, length) -> bytes:
        self.requests += 1
        self.bytes_read += length
        return os.pread(self._f.fileno(), length, offset)

    def read_at(self, offset: int, length: int) -> bytes:
        self.reads += 1
        return self._fetch(offset, length)

    def read_many(self, ranges) -> list[bytes]:
        """Several ranges at once; remote readers coalesce and parallelise them."""
        return [self.read_at(o, n) for o, n in ranges]

    def record(self, r: dict, verify=True) -> bytes:
        _rtype, payload = unpack_record(self.read_at(r["offset"], r["length"]), verify)
        return payload

    def close(self):
        self._f.close()


class HTTPReader(Reader):
    """Random-access reads over HTTP range requests (SPEC §6.1).

    Opening fetches the last ``tail`` bytes in one request. Commits write the catalog, chunk
    index and coverage BLOBs just before the footer, so that request usually holds everything
    an open needs. ``read_many`` merges ranges less than ``gap`` bytes apart into requests of
    up to ``max_request`` bytes (so a large read is spread over connections) and issues them
    on ``workers`` connections. The ranges read are kept in an LRU cache of up to ``cache``
    bytes, so reading the same chunks again (the next time step of a chunk, say) is free."""

    trust_trailer = True

    def __init__(self, url, *, tail=1 << 20, gap=1 << 16, workers=8, max_request=8 << 20, cache=128 << 20,
                 timeout=30):
        import collections
        import threading
        from urllib.parse import urlsplit
        self.path = url
        self.gap, self.workers, self.timeout = gap, workers, timeout
        self.max_request, self.cache = max_request, cache
        self._lru: collections.OrderedDict = collections.OrderedDict()
        self._lru_bytes = 0
        u = urlsplit(url)
        self._scheme, self._host, self._target = u.scheme, u.netloc, (u.path or "/") + (f"?{u.query}" if u.query else "")
        self._local = threading.local()
        self._lock = threading.Lock()
        self._cache: list[tuple[int, bytes]] = []
        self.reads = self.requests = self.bytes_read = 0
        self.size = None
        start, data = self._get(f"bytes=-{tail}")
        self._cache.append((start, data))

    def _conn(self):
        import http.client
        c = getattr(self._local, "conn", None)
        if c is None:
            cls = http.client.HTTPSConnection if self._scheme == "https" else http.client.HTTPConnection
            c = self._local.conn = cls(self._host, timeout=self.timeout)
        return c

    def _get(self, rng: str) -> tuple[int, bytes]:
        import http.client
        for attempt in (0, 1):  # one retry on a dropped keep-alive connection
            c = self._conn()
            try:
                c.request("GET", self._target, headers={"Range": rng})
                resp = c.getresponse()
                body = resp.read()
                break
            except (http.client.HTTPException, ConnectionError, OSError):
                c.close()
                self._local.conn = None
                if attempt:
                    raise
        with self._lock:
            self.requests += 1
            self.bytes_read += len(body)
        if resp.status == 206:
            cr = resp.getheader("Content-Range", "")  # "bytes a-b/total"
            span, total = cr.split(" ", 1)[1].split("/")
            start = int(span.split("-")[0])
            if self.size is None and total != "*":
                self.size = int(total)
            return start, body
        if resp.status == 200:  # server ignored Range: we got the whole file
            self.size = len(body)
            return 0, body
        if resp.status == 416 and self.size is None:  # file shorter than the tail request
            return self._get("bytes=0-")
        raise OSError(f"HTTP {resp.status} for {self.path} range {rng}")

    def _cached(self, offset, length):
        for start, data in self._cache:
            if start <= offset and offset + length <= start + len(data):
                return data[offset - start : offset - start + length]
        with self._lock:
            hit = self._lru.get((offset, length))
            if hit is not None:
                self._lru.move_to_end((offset, length))
            return hit

    def _remember(self, offset, data):
        if len(data) > self.cache:
            return
        with self._lock:
            key = (offset, len(data))
            if key in self._lru:
                return
            self._lru[key] = data
            self._lru_bytes += len(data)
            while self._lru_bytes > self.cache:
                _, old = self._lru.popitem(last=False)
                self._lru_bytes -= len(old)

    def _fetch(self, offset, length) -> bytes:
        start, data = self._get(f"bytes={offset}-{offset + length - 1}")
        return data[offset - start : offset - start + length]

    def read_at(self, offset: int, length: int) -> bytes:
        self.reads += 1
        hit = self._cached(offset, length)
        if hit is None:
            hit = self._fetch(offset, length)
            self._remember(offset, hit)
        return hit

    def read_many(self, ranges) -> list[bytes]:
        self.reads += len(ranges)
        out = [self._cached(o, n) for o, n in ranges]
        todo = [i for i, b in enumerate(out) if b is None]
        groups = coalesce([ranges[i] for i in todo], self.gap, self.max_request)
        if len(groups) > 1 and self.workers > 1:
            from concurrent.futures import ThreadPoolExecutor
            with ThreadPoolExecutor(min(self.workers, len(groups))) as ex:
                blobs = list(ex.map(lambda g: self._fetch(g[0], g[1]), groups))
        else:
            blobs = [self._fetch(g[0], g[1]) for g in groups]
        for (o, _, members), blob in zip(groups, blobs):
            for j in members:
                ro, rn = ranges[todo[j]]
                out[todo[j]] = blob[ro - o : ro - o + rn]
                self._remember(ro, out[todo[j]])
        return out

    def close(self):
        c = getattr(self._local, "conn", None)
        if c is not None:
            c.close()
        self._cache.clear()
        self._lru.clear()
        self._lru_bytes = 0


def open_reader(path, **kw) -> Reader:
    return HTTPReader(path, **kw) if is_url(path) else Reader(path)


def _footer_from_trailer(reader) -> tuple[int, int] | None:
    if reader.size < HEADER_SIZE + TRAILER.size:
        return None
    fo, fl, magic = TRAILER.unpack(reader.read_at(reader.size - TRAILER.size, TRAILER.size))
    if magic != TRAILER_MAGIC or fo + fl + TRAILER.size != reader.size:
        return None
    return fo, fl


def _last_commit(reader) -> tuple[int, int] | None:
    """Walk the records of an unfinished stream (zero footer pointer, no trailer at EOF) and
    return its last commit point: a FOOT record followed by a trailer that points at it
    (SPEC §7). Only record headers are read; payloads are skipped."""
    pos, found = HEADER_SIZE, None
    buf, base = b"", HEADER_SIZE

    def get(off, n):
        nonlocal buf, base
        if not (base <= off and off + n <= base + len(buf)):
            base = off
            buf = reader.read_at(off, min(max(n, SCAN_BLOCK), reader.size - off))
        return buf[off - base : off - base + n]

    while pos + RECORD_HEADER.size <= reader.size:
        rtype, n, _ = RECORD_HEADER.unpack(get(pos, RECORD_HEADER.size))
        end = pos + RECORD_HEADER.size + n
        if end > reader.size:
            break
        if rtype == b"FOOT":
            if end + TRAILER.size > reader.size:
                break
            fo, fl, magic = TRAILER.unpack(get(end, TRAILER.size))
            if magic != TRAILER_MAGIC or (fo, fl) != (pos, end - pos):
                break
            found = (pos, end - pos)
            end += TRAILER.size
        pos = end
    return found


def find_footer(reader) -> tuple[int, int]:
    """Locate the committed footer: the header's pointer; if it is zero (a file written as a
    stream), the trailer at EOF; if there is none (an unfinished stream), the last commit
    point found by walking the records (SPEC §2.1, §7)."""
    loc = _footer_from_trailer(reader) if reader.trust_trailer else None
    if loc is None:
        h = unpack_header(reader.read_at(0, HEADER_SIZE))
        loc = (h["footer_offset"], h["footer_length"])
        if loc[0] == 0:
            loc = _footer_from_trailer(reader) or _last_commit(reader)
            if loc is None:
                raise FormatError("file has no committed footer")
    if loc[0] + loc[1] > reader.size:
        raise FormatError("footer pointer lies past the end of the file")
    return loc


def read_manifest(reader: Reader) -> dict:
    fo, fl = find_footer(reader)
    rtype, payload = unpack_record(reader.read_at(fo, fl))
    if rtype != b"FOOT":
        raise FormatError("footer pointer does not point at a FOOT record")
    manifest = json.loads(zstandard.ZstdDecompressor().decompress(payload))
    return {"manifest": manifest, "footer": ref(fo, fl)}


class Writer:
    """Append-only record writer. Commits by writing FOOT + trailer, then the header pointer.

    With ``stream=True`` the header is never rewritten: its footer pointer stays zero and
    each commit is located through its trailer (SPEC §7). Every byte, once written, is
    final, so another process can send the file while it is being written."""

    stream = False

    def __init__(self, path, mode="w", stream=False):
        self.path = os.fspath(path)
        self.stream = stream
        if mode == "w":
            self._f = open(self.path, "w+b")  # noqa: SIM115 (held until close())
            self._f.write(pack_header())
            self.pos = HEADER_SIZE
        elif mode == "a":
            r = Reader(self.path)
            try:
                fo, fl = find_footer(r)
            finally:
                r.close()
            self._f = open(self.path, "r+b")  # noqa: SIM115 (held until close())
            # truncate anything after the committed footer's trailer (SPEC §6)
            self.pos = fo + fl + TRAILER.size
            self._f.truncate(self.pos)
        else:
            raise ValueError(mode)
        self._f.seek(self.pos)

    def _put(self, b: bytes):
        self._f.write(b)

    def write_record(self, rtype: bytes, payload: bytes) -> dict:
        return self.write_raw(pack_record(rtype, payload))

    def write_raw(self, rec: bytes) -> dict:
        """Write an already-packed record (copying between files)."""
        off = self.pos
        self._put(rec)
        self.pos += len(rec)
        return ref(off, len(rec))

    def read_at(self, offset, length) -> bytes:
        self._f.flush()
        return os.pread(self._f.fileno(), length, offset)

    def read_many(self, ranges) -> list[bytes]:
        self._f.flush()
        return [os.pread(self._f.fileno(), n, o) for o, n in ranges]

    def _write_footer(self, manifest: dict):
        payload = zstandard.ZstdCompressor(level=9).compress(dumps(manifest))
        foot = self.write_record(b"FOOT", payload)
        self._put(TRAILER.pack(foot["offset"], foot["length"], TRAILER_MAGIC))
        self.pos += TRAILER.size
        self._f.flush()
        os.fsync(self._f.fileno())
        return foot, payload

    def commit(self, manifest: dict):
        foot, payload = self._write_footer(manifest)
        if self.stream:
            return foot
        self._f.seek(16)
        self._f.write(struct.pack("<QQI", foot["offset"], foot["length"], zlib.crc32(payload)))
        self._f.flush()
        os.fsync(self._f.fileno())
        self._f.seek(self.pos)
        return foot

    def close(self):
        self._f.close()


# --- in-place tail rewrite with a journal (SPEC §4.3) ----------------------------------------

JOURNAL_MAGIC = b"GULFJRNL"
JOURNAL_HEADER = struct.Struct("<8sQQIQQI")  # magic, cut, tail length, tail crc, footer offset/length/crc


def journal_path(path) -> str:
    return os.fspath(path) + ".gulfo-journal"


BLOCK = 4096


def journal_data_offset(cut: int) -> int:
    """Where the tail bytes start in a journal: the first offset past the header with the same
    remainder modulo 4096 as ``cut``, so filesystems that share extents (btrfs, XFS) can copy
    the tail into place by reference."""
    return JOURNAL_HEADER.size + (cut - JOURNAL_HEADER.size) % BLOCK


class TailWriter(Writer):
    """Writes records that will replace a file from offset ``cut`` onward. The bytes go to a
    sidecar journal first; ``replay_journal`` copies them into place."""

    def __init__(self, path, cut: int):
        self.path = os.fspath(path)
        self.cut = cut
        self._f = open(journal_path(path), "w+b")  # noqa: SIM115 (held until close())
        self._f.write(b"\x00" * journal_data_offset(cut))
        self.pos = cut  # absolute offsets in the target file
        self._crc = 0

    def _put(self, b: bytes):
        self._f.write(b)
        self._crc = zlib.crc32(b, self._crc)

    def commit(self, manifest: dict):
        foot, payload = self._write_footer(manifest)
        self._f.seek(0)
        self._f.write(JOURNAL_HEADER.pack(JOURNAL_MAGIC, self.cut, self.pos - self.cut, self._crc,
                                          foot["offset"], foot["length"], zlib.crc32(payload)))
        self._f.flush()
        os.fsync(self._f.fileno())
        self._f.close()
        return foot


def _copy_range(src, dst, n, src_off, dst_off):
    """Copy ``n`` bytes between open files: by reference where the filesystem can (offsets
    with the same block remainder), else in the kernel, else through a buffer."""
    head = min(n, (-dst_off) % BLOCK)
    if head:
        os.pwrite(dst.fileno(), os.pread(src.fileno(), head, src_off), dst_off)
    src_off, dst_off, n = src_off + head, dst_off + head, n - head
    if hasattr(os, "copy_file_range"):
        try:
            while n:
                k = os.copy_file_range(src.fileno(), dst.fileno(), n, src_off, dst_off)
                if k <= 0:
                    break
                src_off, dst_off, n = src_off + k, dst_off + k, n - k
        except OSError:
            pass  # not supported here: copy the rest through a buffer
    while n:
        b = os.pread(src.fileno(), min(n, 1 << 22), src_off)
        os.pwrite(dst.fileno(), b, dst_off)
        src_off, dst_off, n = src_off + len(b), dst_off + len(b), n - len(b)


def replay_journal(path, verify=True) -> bool:
    """Finish an interrupted in-place compaction. A journal is only trusted once complete
    (its CRC checks); an incomplete journal means the target file was never touched.
    ``verify=False`` skips the CRC pass, for the process that has just written the journal."""
    jp = journal_path(path)
    if not os.path.exists(jp):
        return False
    with open(jp, "rb") as j:
        h = j.read(JOURNAL_HEADER.size)
        ok = len(h) == JOURNAL_HEADER.size
        if ok:
            magic, cut, n, crc, fo, fl, fc = JOURNAL_HEADER.unpack(h)
            d = journal_data_offset(cut)
            ok = magic == JOURNAL_MAGIC and os.fstat(j.fileno()).st_size == d + n
        if ok and verify:
            j.seek(d)
            c = 0
            while chunk := j.read(1 << 22):
                c = zlib.crc32(chunk, c)
            ok = c == crc
        if ok:
            with open(path, "r+b") as f:
                f.truncate(cut)  # so the copy can share the journal's extents up to its end
                _copy_range(j, f, n, d, cut)
                os.fsync(f.fileno())
                f.seek(16)
                f.write(struct.pack("<QQI", fo, fl, fc))
                f.flush()
                os.fsync(f.fileno())
    os.remove(jp)
    return ok
