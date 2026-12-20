"""The container (SPEC §2.1–2.4, §4.3, §6, §7): header, records, footer, journal overlay.

Read-only. Every check here is one the specification makes a MUST for readers; a failure raises
``FormatError`` (or ``Unsupported`` for a feature this reader doesn't know).
"""

from __future__ import annotations

import io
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
TRAILER = struct.Struct("<QQQ8s")  # footer offset, footer length, open offset, magic
HEADER_FIELDS = struct.Struct("<HHIQQI")  # major, minor, required flags, footer offset/length/crc
CHUNK_KEY = struct.Struct("<HBB")  # array id, level, ndim
JOURNAL_MAGIC = b"GULFJRNL"
JOURNAL_HEADER = struct.Struct("<8sQQIQQI")  # magic, cut, tail length, tail crc, footer offset/length/crc
JOURNAL_BLOCK = 4096
SUPPORTED_FLAGS = 0  # required flag bits this reader supports (§2.6): none are defined

# Resource limits (§6.3). Readers SHOULD cap the decoded size of JSON; these are generous.
MAX_JSON = 256 << 20
MAX_JSON_DEPTH = 64


class FormatError(Exception):
    """The file breaks the specification, or is damaged."""


class Unsupported(FormatError):
    """The file needs a feature, enumeration value or codec step this reader doesn't support."""


# --- JSON ---------------------------------------------------------------------------------------


def _depth(v, d=0):
    if d > MAX_JSON_DEPTH:
        raise FormatError("JSON nested too deeply")
    if isinstance(v, dict):
        for x in v.values():
            _depth(x, d + 1)
    elif isinstance(v, list):
        for x in v:
            _depth(x, d + 1)


def loads(b: bytes):
    try:
        v = json.loads(bytes(b).decode("utf-8"), parse_constant=_no_constant)
    except (UnicodeDecodeError, json.JSONDecodeError) as e:
        raise FormatError(f"invalid JSON: {e}") from None
    _depth(v)
    return v


def _no_constant(name):
    raise FormatError(f"{name} is not JSON")


def unzstd(b: bytes, size: int | None = None, limit: int = MAX_JSON) -> bytes:
    """Decode exactly one zstd frame (§2), with no dictionary and nothing after it. With ``size``
    the output must have exactly that length; otherwise it may not exceed ``limit``."""
    b = bytes(b)
    try:
        params = zstandard.get_frame_parameters(b)
    except zstandard.ZstdError as e:
        raise FormatError(f"not a zstd frame: {e}") from None
    if params.dict_id:
        raise FormatError("zstd frame uses a dictionary")
    cap = limit if size is None else size
    if params.content_size not in (zstandard.CONTENTSIZE_UNKNOWN, zstandard.CONTENTSIZE_ERROR) and params.content_size > cap:
        raise FormatError(f"zstd frame decodes to {params.content_size} bytes, more than {cap}")
    try:  # bounded first, so a frame without a content size can't expand without limit
        with zstandard.ZstdDecompressor().stream_reader(b, read_across_frames=False) as r:
            if len(r.read(cap + 1)) > cap:
                raise FormatError(f"zstd frame decodes to more than {cap} bytes")
    except zstandard.ZstdError as e:
        raise FormatError(f"bad zstd frame: {e}") from None
    d = zstandard.ZstdDecompressor().decompressobj()
    try:
        out = d.decompress(b)  # stops at the end of the first frame
    except zstandard.ZstdError as e:
        raise FormatError(f"bad zstd frame: {e}") from None
    if not d.eof:
        raise FormatError("truncated zstd frame")
    if d.unused_data:
        raise FormatError("data after the zstd frame")
    if len(out) > cap or (size is not None and len(out) != size):
        raise FormatError(f"zstd frame decodes to {len(out)} bytes, expected {size if size is not None else f'at most {cap}'}")
    return out


def is_ref(v) -> bool:
    """A JSON object with exactly the keys offset and length, both integers (§2.2)."""
    return (isinstance(v, dict) and set(v) == {"offset", "length"}
            and all(isinstance(v[k], int) and not isinstance(v[k], bool) for k in v))


def iter_refs(v):
    if is_ref(v):
        yield v
    elif isinstance(v, dict):
        for x in v.values():
            yield from iter_refs(x)
    elif isinstance(v, list):
        for x in v:
            yield from iter_refs(x)


# --- canonical JSON (RFC 8785, for fingerprints, §3.6) ------------------------------------------

_JCS_ESCAPES = {'"': '\\"', "\\": "\\\\", "\b": "\\b", "\f": "\\f", "\n": "\\n", "\r": "\\r", "\t": "\\t"}


def _jcs_number(v) -> str:
    """ECMAScript Number::toString of a double (RFC 8785 §3.2.2.3)."""
    if isinstance(v, int):
        if abs(v) > 2**53:
            raise FormatError(f"integer {v} is not exactly representable in canonical JSON")
        return str(v)
    if v == 0:
        return "0"  # also -0
    sign = "-" if v < 0 else ""
    mant, _, exp = float.__repr__(abs(float(v))).partition("e")  # repr: shortest round-trip digits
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
    if isinstance(v, float) and not math.isfinite(v):
        return _jcs("NaN" if math.isnan(v) else ("Infinity" if v > 0 else "-Infinity"))
    if isinstance(v, (int, float)):
        return _jcs_number(v)
    if isinstance(v, (list, tuple)):
        return "[" + ",".join(_jcs(x) for x in v) + "]"
    if isinstance(v, dict):
        keys = sorted(v, key=lambda k: k.encode("utf-16-be"))  # by UTF-16 code units
        return "{" + ",".join(_jcs(k) + ":" + _jcs(v[k]) for k in keys) + "}"
    raise TypeError(f"{type(v).__name__} is not JSON")


def canonical_json(obj) -> bytes:
    """RFC 8785 (JCS) canonical JSON, with non-finite floats written as strings (§3.6)."""
    return _jcs(obj).encode("utf-8")


# --- byte sources -------------------------------------------------------------------------------


class Source:
    """Random access to a file's bytes. With a complete journal (§4.3), bytes from ``cut`` on come
    from the journal: the file as the interrupted compaction left it described."""

    def __init__(self, path):
        self.path = os.fspath(path)
        self.fh = open(self.path, "rb")  # noqa: SIM115 (closed by close())
        self.size = os.fstat(self.fh.fileno()).st_size
        self.journal = None  # (file handle, cut, data offset, tail length, footer offset, length, crc)
        jp = journal_path(self.path)
        try:
            jf = open(jp, "rb")  # noqa: SIM115 (kept open with the journal)
        except FileNotFoundError:
            return
        j = read_journal(jf)
        if j is None:  # incomplete: the compaction never touched the file; ignore it (§4.3)
            jf.close()
            return
        self.journal = (jf, *j)
        self.size = j[0] + j[2]

    def read_at(self, offset: int, length: int) -> bytes:
        if offset < 0 or length < 0 or offset + length > self.size:
            raise FormatError(f"read of {length} bytes at {offset} lies outside the file ({self.size} bytes)")
        if self.journal is None or offset + length <= self.journal[1]:
            return _pread(self.fh, offset, length)
        jf, cut, data = self.journal[:3]
        if offset >= cut:
            return _pread(jf, data + offset - cut, length)
        return _pread(self.fh, offset, cut - offset) + _pread(jf, data, offset + length - cut)

    def close(self):
        self.fh.close()
        if self.journal:
            self.journal[0].close()


class BytesSource(Source):
    def __init__(self, data: bytes):
        self.path, self.fh, self.journal = None, io.BytesIO(data), None
        self.size = len(data)

    def close(self):
        pass


def _pread(fh, offset, length) -> bytes:
    fh.seek(offset)
    b = fh.read(length)
    if len(b) != length:
        raise FormatError(f"short read at {offset}")
    return b


def journal_path(path) -> str:
    return os.fspath(path) + ".gulfo-journal"


def journal_data_offset(cut: int) -> int:
    """The first offset >= 48 that is congruent to ``cut`` modulo 4096 (§4.3)."""
    d = JOURNAL_HEADER.size
    return d + (cut - d) % JOURNAL_BLOCK


def read_journal(jf):
    """(cut, data offset, tail length, footer offset, length, crc) of a complete journal, or None."""
    try:
        head = jf.read(JOURNAL_HEADER.size)
        if len(head) < JOURNAL_HEADER.size:
            return None
        magic, cut, n, crc, fo, fl, fc = JOURNAL_HEADER.unpack(head)
        if magic != JOURNAL_MAGIC:
            return None
        data = journal_data_offset(cut)
        jf.seek(data)
        h, left = 0, n
        while left:
            b = jf.read(min(left, 1 << 20))
            if not b:
                return None
            h = zlib.crc32(b, h)
            left -= len(b)
        if h != crc or jf.read(1):
            return None
        return cut, data, n, fo, fl, fc
    except OSError:
        return None


# --- header, records, footer --------------------------------------------------------------------


def parse_header(b: bytes) -> dict:
    if len(b) < HEADER_SIZE or b[:8] != MAGIC:
        raise FormatError("not a Gulfo file (bad magic)")
    major, minor, flags, fo, fl, fc = HEADER_FIELDS.unpack_from(b, 8)
    if major != VERSION[0]:
        raise Unsupported(f"unsupported major version {major}")
    if flags & ~SUPPORTED_FLAGS:
        raise Unsupported(f"unsupported required flags {flags & ~SUPPORTED_FLAGS:#x}")
    return {"version": (major, minor), "flags": flags, "footer": (fo, fl, fc)}


def read_record(src: Source, ref, rtype: bytes | None = None, verify=True) -> bytes:
    """The payload of the record at a reference, after checking its type, length and CRC (§2.2)."""
    if not is_ref(ref):
        raise FormatError(f"not a reference: {ref!r}")
    off, ln = ref["offset"], ref["length"]
    if off < HEADER_SIZE or ln < RECORD_HEADER.size or off + ln > src.size:
        raise FormatError(f"reference {off}+{ln} lies outside the file")
    b = src.read_at(off, ln)
    t, n, crc = RECORD_HEADER.unpack_from(b, 0)
    if rtype is not None and t != rtype:
        raise FormatError(f"reference at {off} points at a {t!r} record, expected {rtype!r}")
    if 16 + n != ln:
        raise FormatError(f"reference at {off} has length {ln}, the record {16 + n}")
    p = b[16:]
    if verify and zlib.crc32(p) != crc:
        raise FormatError(f"CRC mismatch in the {t!r} record at {off}")
    return p


def _footer_at(src, off, ln, crc=None) -> bytes | None:
    """The FOOT payload at (off, ln), or None if there isn't a valid one there."""
    if off < HEADER_SIZE or ln < 16 or off + ln > src.size:
        return None
    b = src.read_at(off, ln)
    t, n, c = RECORD_HEADER.unpack_from(b, 0)
    if t != b"FOOT" or 16 + n != ln or zlib.crc32(b[16:]) != c or (crc is not None and c != crc):
        return None
    return b[16:]


def _trailer_footer(src, end):
    """The footer pointed at by a trailer ending at ``end``, if its footer ends right at it."""
    if end < HEADER_SIZE + TRAILER.size or end > src.size:
        return None
    fo, fl, oo, magic = TRAILER.unpack(src.read_at(end - TRAILER.size, TRAILER.size))
    if magic != TRAILER_MAGIC or fo + fl != end - TRAILER.size or oo > fo:
        return None
    p = _footer_at(src, fo, fl)
    return None if p is None else (fo, fl, p)


def walk(src, end=None):
    """(offset, type, payload length) of each record from offset 64, stopping at the first that
    doesn't fit; a FOOT record's trailer is skipped (§7)."""
    end = src.size if end is None else end
    off = HEADER_SIZE
    while off + 16 <= end:
        t, n, _ = RECORD_HEADER.unpack(src.read_at(off, 16))
        if off + 16 + n > end:
            return
        yield off, t, n
        off += 16 + n
        if t == b"FOOT":
            if off + TRAILER.size > end:
                return
            _, _, _, magic = TRAILER.unpack(src.read_at(off, TRAILER.size))
            if magic != TRAILER_MAGIC:
                return
            off += TRAILER.size


def _last_commit(src):
    found = None
    for off, t, n in walk(src):
        if t == b"FOOT" and _trailer_footer(src, off + 16 + n + TRAILER.size):
            found = (off, 16 + n)
    return found


def find_footer(src: Source) -> tuple[int, int, bytes]:
    """(offset, length, payload) of the committed FOOT record (§2.1, §6, §7)."""
    header = parse_header(src.read_at(0, HEADER_SIZE))
    if src.journal is not None:  # the journal's footer pointer, not the header's (§4.3)
        fo, fl, fc = src.journal[4:]
        p = _footer_at(src, fo, fl, fc)
        if p is None:
            raise FormatError("the journal's footer pointer doesn't locate a valid FOOT record")
        return fo, fl, p
    fo, fl, fc = header["footer"]
    if fo:
        p = _footer_at(src, fo, fl, fc)
        if p is not None:
            return fo, fl, p
        # a torn header write (§6): fall back to the trailer, then a walk
    t = _trailer_footer(src, src.size)
    if t is not None:
        return t
    c = _last_commit(src)
    if c is not None:
        return c[0], c[1], _footer_at(src, *c)
    raise FormatError("no committed footer")


def check_requires(obj: dict, what: str, supported=frozenset()):
    """Raise Unsupported for an unknown feature in ``obj``'s ``requires`` read list (§2.6)."""
    r = obj.get("requires")
    if r is None:
        return
    if not isinstance(r, dict):
        raise FormatError(f"{what}: requires must be an object")
    bad = [f for f in r.get("read", []) if f not in supported]
    if bad:
        raise Unsupported(f"{what} requires unsupported features {bad}")


def read_manifest(src: Source) -> tuple[dict, int, int]:
    """(manifest, footer offset, footer length)."""
    fo, fl, payload = find_footer(src)
    m = loads(unzstd(payload))
    if not isinstance(m, dict) or m.get("format") != "gulfo":
        raise FormatError("the manifest's format isn't gulfo")
    v = m.get("version")
    if not (isinstance(v, list) and len(v) == 2 and all(isinstance(x, int) for x in v)):
        raise FormatError("bad manifest version")
    header = parse_header(src.read_at(0, HEADER_SIZE))
    if v[0] != header["version"][0]:
        raise FormatError(f"the header's major version {header['version'][0]} differs from the manifest's {v[0]}")
    check_requires(m, "the file")
    for r in iter_refs(m):
        if r["offset"] < HEADER_SIZE or r["length"] < 16 or r["offset"] + r["length"] > src.size:
            raise FormatError(f"reference {r} lies outside the file")
    return m, fo, fl


# --- chunk keys --------------------------------------------------------------------------------


def parse_chunk(p: bytes):
    """(array id, level, coords, pipeline index, encoded bytes) of a CHNK payload (§2.3)."""
    if len(p) < CHUNK_KEY.size:
        raise FormatError("truncated CHNK payload")
    aid, level, nd = CHUNK_KEY.unpack_from(p, 0)
    o = CHUNK_KEY.size
    if len(p) < o + 4 * nd + 1:
        raise FormatError("truncated CHNK payload")
    coords = struct.unpack_from(f"<{nd}I", p, o)
    o += 4 * nd
    return aid, level, coords, p[o], p[o + 1 :]


def parse_slice(p: bytes):
    """(array id, level, coords, box start, box shape, pipeline index, encoded bytes) of a SLCE."""
    if len(p) < CHUNK_KEY.size:
        raise FormatError("truncated SLCE payload")
    aid, level, nd = CHUNK_KEY.unpack_from(p, 0)
    o = CHUNK_KEY.size
    if len(p) < o + 12 * nd + 1:
        raise FormatError("truncated SLCE payload")
    v = struct.unpack_from(f"<{3 * nd}I", p, o)
    o += 12 * nd
    return aid, level, v[:nd], v[nd : 2 * nd], v[2 * nd :], p[o], p[o + 1 :]
