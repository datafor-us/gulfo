//! Locations that are paths or http(s) URLs, and reading files over HTTP range requests
//! (SPEC §6.1).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::container::{Ref, Source};
use crate::error::{Result, format_err};

/// Whether `p` is an `http://` or `https://` URL.
pub fn is_url(p: impl AsRef<Path>) -> bool {
    p.as_ref().to_str().is_some_and(|s| s.starts_with("http://") || s.starts_with("https://"))
}

static ALLOW_OUTSIDE: AtomicBool = AtomicBool::new(false);

/// Let collection paths and library hrefs be absolute, have a scheme or host, or lead
/// outside the directory or URL prefix of the file that holds them (SPEC §6.3). Off by
/// default: only an application that trusts its indexes and libraries should allow it.
pub fn allow_outside_paths(allow: bool) {
    ALLOW_OUTSIDE.store(allow, Ordering::Relaxed);
}

fn percent_decode(s: &str) -> Vec<u8> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%'
            && let (Some(h), Some(l)) = (b.get(i + 1).and_then(|&c| hex(c)), b.get(i + 2).and_then(|&c| hex(c)))
        {
            out.push((h * 16 + l) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    out
}

/// `href`, a relative reference held by the collection index or library at `base`, resolved
/// against it (SPEC §6.3). Unless `allow_outside_paths` is set, it is an error for `href` to
/// be absolute, to have a scheme or host, or to lead outside `base`'s directory or URL
/// prefix, by `..` segments (percent-encoded or not) or, for local files, symbolic links.
pub fn resolve(base: impl AsRef<Path>, href: &str) -> Result<PathBuf> {
    let base = base.as_ref();
    let out = join(base, href);
    if ALLOW_OUTSIDE.load(Ordering::Relaxed) {
        return Ok(out);
    }
    let bad = |why: &str| Err(format_err(format!("reference {href:?} {why} (SPEC §6.3)")));
    let path = &href[..href.find(['?', '#']).unwrap_or(href.len())];
    let decoded = percent_decode(path);
    if decoded.iter().any(|&c| c == b'\\' || c == 0) {
        return bad("has a backslash or NUL");
    }
    if decoded.first() == Some(&b'/') {
        return bad("is absolute or has a host");
    }
    if decoded.split(|&c| c == b'/').next().is_some_and(|s| s.contains(&b':')) {
        return bad("has a scheme");
    }
    let mut depth = 0usize;
    for seg in decoded.split(|&c| c == b'/') {
        match seg {
            b"" | b"." => {}
            b".." => match depth.checked_sub(1) {
                Some(d) => depth = d,
                None => return bad("leads outside its directory"),
            },
            _ => depth += 1,
        }
    }
    if !is_url(base) {
        // symbolic links may still lead out: compare the real paths
        let dir = std::path::absolute(base)?.parent().map(Path::to_path_buf).unwrap_or_default();
        if let (Ok(d), Ok(o)) = (dir.canonicalize(), out.canonicalize())
            && !o.starts_with(&d)
        {
            return bad("leads outside its directory through a symbolic link");
        }
    }
    Ok(out)
}

/// `href` resolved relative to the file `base` (a path or a URL), without the checks of
/// `resolve`.
pub fn join(base: impl AsRef<Path>, href: &str) -> PathBuf {
    let base = base.as_ref();
    if let (true, Some(b)) = (is_url(base), base.to_str()) {
        return PathBuf::from(join_url(b, href));
    }
    let base = std::path::absolute(base).unwrap_or_else(|_| base.to_path_buf());
    base.parent().map_or_else(|| PathBuf::from(href), |d| d.join(href))
}

/// RFC 3986 reference resolution, for the hrefs of collection indexes and libraries.
fn join_url(base: &str, href: &str) -> String {
    if href.split(['/', '?', '#']).next().is_some_and(|s| s.contains(':')) {
        return href.to_string(); // has a scheme
    }
    let base = &base[..base.find(['?', '#']).unwrap_or(base.len())];
    let scheme_end = base.find("://").map_or(0, |i| i + 3);
    let auth_end = base[scheme_end..].find('/').map_or(base.len(), |i| scheme_end + i);
    let (origin, path) = base.split_at(auth_end);
    if let Some(rest) = href.strip_prefix("//") {
        return format!("{}//{rest}", &base[..scheme_end.saturating_sub(2)]);
    }
    let (href_path, suffix) = href.split_at(href.find(['?', '#']).unwrap_or(href.len()));
    let merged = if href_path.is_empty() {
        path.to_string()
    } else if href_path.starts_with('/') {
        href_path.to_string()
    } else {
        format!("{}{href_path}", &path[..path.rfind('/').map_or(0, |i| i + 1)])
    };
    let mut out: Vec<&str> = Vec::new();
    let segs: Vec<&str> = merged.split('/').collect();
    for (i, s) in segs.iter().enumerate() {
        let last = i + 1 == segs.len();
        match *s {
            "." => {
                if last {
                    out.push("");
                }
            }
            ".." => {
                if out.len() > 1 {
                    out.pop();
                }
                if last {
                    out.push("");
                }
            }
            s => out.push(s),
        }
    }
    let mut p = out.join("/");
    if !p.starts_with('/') {
        p.insert(0, '/');
    }
    format!("{origin}{p}{suffix}")
}

/// A source for a path or URL; URLs are read with default `HttpOptions`.
pub fn open_source(p: impl AsRef<Path>) -> Result<Arc<dyn Source>> {
    open_source_with(p, &HttpOptions::default())
}

/// A source for a path or URL; URLs are read with `opts`.
pub fn open_source_with(p: impl AsRef<Path>, opts: &HttpOptions) -> Result<Arc<dyn Source>> {
    let p = p.as_ref();
    if is_url(p) { Ok(Arc::new(HttpSource::open(url_of(p)?, opts.clone())?)) } else { crate::container::open_local(p) }
}

/// The whole of a small file at a path or URL (a library's JSON).
pub fn read_all(p: impl AsRef<Path>) -> Result<Vec<u8>> {
    read_all_with(p, &HttpOptions::default())
}

/// `read_all`, reading URLs with `opts`.
pub fn read_all_with(p: impl AsRef<Path>, opts: &HttpOptions) -> Result<Vec<u8>> {
    let p = p.as_ref();
    if !is_url(p) {
        return Ok(std::fs::read(p)?);
    }
    http::get_all(url_of(p)?, opts)
}

fn url_of(p: &Path) -> Result<&str> {
    p.to_str().ok_or_else(|| crate::error::value_err("URL is not valid UTF-8"))
}

/// One request: a GET of a URL with, optionally, a `Range` header value such as
/// `bytes=0-99` or `bytes=-1048576` (the last 1 MiB); or, with a `body`, a POST of that
/// JSON body (`Content-Type: application/json`) to a Gulfo server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub url: String,
    pub range: Option<String>,
    pub body: Option<Vec<u8>>,
}

impl Request {
    /// A GET of `url`, of the bytes `range` names if any.
    pub fn get(url: impl Into<String>, range: Option<String>) -> Request {
        Request { url: url.into(), range, body: None }
    }

    /// A POST of the JSON `body` to `url`.
    pub fn post(url: impl Into<String>, body: Vec<u8>) -> Request {
        Request { url: url.into(), range: None, body: Some(body) }
    }
}

/// A response: its HTTP status, `Content-Range` header and body. Redirects are followed, so
/// this is the final response.
#[derive(Clone, Debug, Default)]
pub struct Response {
    pub status: u16,
    pub content_range: Option<String>,
    pub body: Vec<u8>,
}

/// What sends HTTP requests: Gulfo's own client (with the `http` feature), or one the host
/// application provides, so its proxies, credentials, certificates and logging apply.
///
/// Gulfo hands over a batch of requests that are independent of each other (the merged
/// ranges of one read, say) and waits for all of them, so a transport can send them at once.
/// A transport returns one result per request, in order: a response, whatever its status,
/// or an error when there is none (no connection, a timeout). Gulfo checks statuses and
/// `Content-Range`, merges and caches ranges; a transport may retry dropped connections.
/// Calls can come from several threads at once.
///
/// A host that can't wait (a web page) gives an `std::io::ErrorKind::WouldBlock` error for what
/// it has yet to get, gets it, and calls Gulfo again. Gulfo goes on after such an error to ask
/// for whatever else it can tell that it needs, so that few calls are enough.
pub trait Transport: Send + Sync {
    fn fetch(&self, requests: &[Request]) -> Vec<Result<Response>>;
}

impl std::fmt::Debug for dyn Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Transport")
    }
}

/// How an `HttpSource` reads.
#[derive(Clone, Debug)]
pub struct HttpOptions {
    /// Bytes read from the end of the file on open, in one request.
    pub tail: u64,
    /// Ranges less than this many bytes apart are merged into one request.
    pub gap: u64,
    /// Requests Gulfo's own client sends in parallel for one read.
    pub workers: usize,
    /// Merged requests are at most this long (a single longer range stays whole).
    pub max_request: u64,
    /// Bytes of ranges kept for reading again (least recently used first out).
    pub cache: u64,
    /// Seconds before one of Gulfo's own client's requests fails.
    pub timeout: f64,
    /// The proxy of Gulfo's own client: None for the one the environment names (`ALL_PROXY`,
    /// `HTTPS_PROXY` or `HTTP_PROXY`, minus `NO_PROXY` hosts), an empty string for none, or
    /// a URL `scheme://[user:password@]host[:port]` with scheme `http`, `https`, `socks4`,
    /// `socks4a` or `socks5` (user and password percent-encoded).
    pub proxy: Option<String>,
    /// Sends the requests in place of Gulfo's own client, which `workers`, `timeout` and
    /// `proxy` then don't apply to.
    pub transport: Option<Arc<dyn Transport>>,
    /// Read a Gulfo server's files directly, with range requests, instead of asking the
    /// server for selections (SERVER.md §2).
    pub direct: bool,
}

impl Default for HttpOptions {
    fn default() -> HttpOptions {
        HttpOptions {
            tail: 1 << 20,
            gap: 1 << 16,
            workers: 8,
            max_request: 8 << 20,
            cache: 128 << 20,
            timeout: 30.0,
            proxy: None,
            transport: None,
            direct: false,
        }
    }
}

/// Merge `(offset, length)` ranges less than or `gap` bytes apart into ranges of at most
/// `max_len` bytes (a single longer range stays whole). Returns `(offset, length, indexes of
/// the ranges it covers)`.
pub fn coalesce(ranges: &[Ref], gap: u64, max_len: Option<u64>) -> Vec<(u64, u64, Vec<usize>)> {
    let mut order: Vec<usize> = (0..ranges.len()).collect();
    order.sort_by_key(|&i| ranges[i].offset);
    let mut out: Vec<(u64, u64, Vec<usize>)> = Vec::new();
    for i in order {
        let (o, n) = (ranges[i].offset, ranges[i].length);
        if let Some(last) = out.last_mut() {
            let merged = last.1.max(o + n - last.0);
            if o <= last.0 + last.1 + gap && max_len.is_none_or(|m| merged <= m) {
                last.1 = merged;
                last.2.push(i);
                continue;
            }
        }
        out.push((o, n, vec![i]));
    }
    out
}

pub use http::HttpSource;

/// The transport `opts` give, else Gulfo's own client (with the `http` feature).
pub fn transport_for(opts: &HttpOptions) -> Result<Arc<dyn Transport>> {
    http::transport(opts)
}

mod http {
    use std::collections::{BTreeMap, HashMap};
    use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
    use std::sync::{Arc, Mutex};

    use super::{HttpOptions, Request, Response, Transport, coalesce};
    use crate::container::IoStats;
    use crate::container::{Ref, Source, TRAILER_SIZE, Trailer};
    use crate::error::Result;

    /// The transport `opts` give, else Gulfo's own client.
    pub(super) fn transport(opts: &HttpOptions) -> Result<Arc<dyn Transport>> {
        match &opts.transport {
            Some(t) => Ok(t.clone()),
            None => own::client(opts),
        }
    }

    fn io_err(url: &str, msg: impl std::fmt::Display) -> crate::Error {
        std::io::Error::other(format!("{url}: {msg}")).into()
    }

    fn status_err(url: &str, status: u16) -> crate::Error {
        if status == 404 || status == 410 {
            std::io::Error::new(std::io::ErrorKind::NotFound, format!("{url}: HTTP {status}")).into()
        } else {
            io_err(url, format!("HTTP {status}"))
        }
    }

    /// The responses to `requests`, checking that the transport gave one result for each.
    fn send(t: &dyn Transport, requests: &[Request]) -> Vec<Result<Response>> {
        let mut out = t.fetch(requests);
        if out.len() != requests.len() {
            let msg = format!("the transport gave {} responses to {} requests", out.len(), requests.len());
            out = requests.iter().map(|r| Err(io_err(&r.url, &msg))).collect();
        }
        out
    }

    pub(super) fn get_all(url: &str, opts: &HttpOptions) -> Result<Vec<u8>> {
        let t = transport(opts)?;
        let r = send(&*t, &[Request::get(url, None)]).pop().expect("one response")?;
        match r.status {
            200 => Ok(r.body),
            s => Err(status_err(url, s)),
        }
    }

    /// `(start, total)` of a Content-Range header `bytes a-b/total`.
    fn content_range(cr: &str) -> Option<(u64, Option<u64>)> {
        let (span, total) = cr.strip_prefix("bytes ")?.split_once('/')?;
        Some((span.split_once('-')?.0.trim().parse().ok()?, total.trim().parse().ok()))
    }

    /// The size in an unsatisfied range's Content-Range header, `bytes */size`.
    fn unsatisfied_size(cr: &str) -> Option<u64> {
        cr.trim().strip_prefix("bytes */")?.trim().parse().ok()
    }

    /// A file read over HTTP range requests (SPEC §6.1). Opening fetches the last `tail`
    /// bytes in one request: commits write the open block (the metadata an open needs) just
    /// before the footer, so that request usually holds it all; when it doesn't, the
    /// trailer's open-block offset gives the rest, fetched in a second request. `read_many`
    /// merges nearby ranges and sends them as one batch; ranges read are kept in an LRU cache.
    pub struct HttpSource {
        url: String,
        opts: HttpOptions,
        transport: Arc<dyn Transport>,
        size: u64,
        /// The tail read on open (the whole file if the server ignored Range).
        tail: (u64, Vec<u8>),
        lru: Mutex<Lru>,
        reads: AtomicU64,
        requests: AtomicU64,
        bytes_read: AtomicU64,
    }

    #[derive(Default)]
    struct Lru {
        map: HashMap<(u64, u64), (Vec<u8>, u64)>,
        order: BTreeMap<u64, (u64, u64)>,
        tick: u64,
        bytes: u64,
    }

    impl HttpSource {
        pub fn open(url: &str, opts: HttpOptions) -> Result<HttpSource> {
            let mut src = HttpSource {
                url: url.to_string(),
                transport: transport(&opts)?,
                size: 0,
                tail: (0, Vec::new()),
                lru: Mutex::new(Lru::default()),
                reads: AtomicU64::new(0),
                requests: AtomicU64::new(0),
                bytes_read: AtomicU64::new(0),
                opts,
            };
            let tail = src.opts.tail.max(1);
            let r = send(&*src.transport, &[Request::get(src.url.clone(), Some(format!("bytes=-{tail}")))]).pop().expect("one response");
            let (start, body, total) = match r {
                // some servers (npm's `serve`, say) refuse a suffix longer than the file instead
                // of sending the whole file: ask for it from the start, up to the size they give
                Ok(Response { status: 416, content_range: cr, .. }) if cr.as_deref().and_then(unsatisfied_size) != Some(0) => {
                    src.requests.fetch_add(1, Relaxed);
                    let n = cr.as_deref().and_then(unsatisfied_size).unwrap_or(tail);
                    src.fetch(format!("bytes=0-{}", n - 1))?
                }
                r => src.body(r)?,
            };
            src.size = total.ok_or_else(|| io_err(url, "server did not give the file's size"))?;
            // the trailer says where the open block starts (SPEC §2.4): if the tail read
            // missed some of it, fetch the rest in one more request
            let open = (start + body.len() as u64 == src.size && body.len() as u64 >= TRAILER_SIZE)
                .then(|| Trailer::unpack(&body[body.len() - TRAILER_SIZE as usize..], src.size))
                .flatten()
                .map(|t| t.open);
            let mut tail = (start, body);
            if let Some(open) = open.filter(|&o| o < start && start - o <= src.opts.cache) {
                let mut head = src.fetch_ranges(&[(open, start - open)]).pop().expect("one range")?;
                if head.len() as u64 == start - open {
                    head.extend_from_slice(&tail.1);
                    tail = (open, head);
                }
            }
            src.tail = tail;
            Ok(src)
        }

        pub fn url(&self) -> &str {
            &self.url
        }

        pub fn options(&self) -> &HttpOptions {
            &self.opts
        }

        /// A response's (offset of the body, body, file size if given).
        fn body(&self, r: Result<Response>) -> Result<(u64, Vec<u8>, Option<u64>)> {
            let Response { status, content_range: cr, body } = r?;
            self.requests.fetch_add(1, Relaxed);
            self.bytes_read.fetch_add(body.len() as u64, Relaxed);
            match status {
                206 => {
                    let (start, total) =
                        cr.as_deref().and_then(content_range).ok_or_else(|| io_err(&self.url, format!("bad Content-Range {cr:?}")))?;
                    Ok((start, body, total))
                }
                200 => {
                    // the server ignored Range: this is the whole file
                    let n = body.len() as u64;
                    Ok((0, body, Some(n)))
                }
                // nothing to send: an empty file
                416 if cr.as_deref().is_some_and(|c| c.trim() == "bytes */0") => Ok((0, Vec::new(), Some(0))),
                s => Err(status_err(&self.url, s)),
            }
        }

        /// One request with a `Range` header.
        fn fetch(&self, range: String) -> Result<(u64, Vec<u8>, Option<u64>)> {
            let r = send(&*self.transport, &[Request::get(self.url.clone(), Some(range))]).pop().expect("one response");
            self.body(r)
        }

        /// `(offset, length)` ranges, in one batch of requests.
        fn fetch_ranges(&self, ranges: &[(u64, u64)]) -> Vec<Result<Vec<u8>>> {
            let reqs: Vec<Request> =
                ranges.iter().map(|&(o, n)| Request::get(self.url.clone(), Some(format!("bytes={o}-{}", o + n - 1)))).collect();
            send(&*self.transport, &reqs)
                .into_iter()
                .zip(ranges)
                .map(|(r, &(offset, length))| {
                    let (start, mut body, _) = self.body(r)?;
                    let lo = (offset.saturating_sub(start) as usize).min(body.len());
                    let hi = (lo + length as usize).min(body.len());
                    if lo == 0 && hi == body.len() {
                        return Ok(body);
                    }
                    body.truncate(hi);
                    Ok(body.split_off(lo))
                })
                .collect()
        }

        fn cached(&self, offset: u64, length: u64) -> Option<Vec<u8>> {
            let (start, data) = &self.tail;
            if *start <= offset && offset + length <= start + data.len() as u64 {
                let lo = (offset - start) as usize;
                return Some(data[lo..lo + length as usize].to_vec());
            }
            let mut lru = self.lru.lock().unwrap();
            let tick = lru.tick + 1;
            let (data, old) = {
                let e = lru.map.get_mut(&(offset, length))?;
                (e.0.clone(), std::mem::replace(&mut e.1, tick))
            };
            lru.tick = tick;
            lru.order.remove(&old);
            lru.order.insert(tick, (offset, length));
            Some(data)
        }

        fn remember(&self, offset: u64, data: &[u8]) {
            let n = data.len() as u64;
            if n > self.opts.cache {
                return;
            }
            let mut lru = self.lru.lock().unwrap();
            if lru.map.contains_key(&(offset, n)) {
                return;
            }
            lru.tick += 1;
            let tick = lru.tick;
            lru.map.insert((offset, n), (data.to_vec(), tick));
            lru.order.insert(tick, (offset, n));
            lru.bytes += n;
            while lru.bytes > self.opts.cache {
                let Some((_, k)) = lru.order.pop_first() else { break };
                if let Some((d, _)) = lru.map.remove(&k) {
                    lru.bytes -= d.len() as u64;
                }
            }
        }

        fn clamp(&self, offset: u64, length: u64) -> u64 {
            length.min(self.size.saturating_sub(offset))
        }
    }

    impl Source for HttpSource {
        fn size(&self) -> u64 {
            self.size
        }

        fn read_at(&self, offset: u64, length: u64) -> Result<Vec<u8>> {
            self.reads.fetch_add(1, Relaxed);
            let length = self.clamp(offset, length);
            if length == 0 {
                return Ok(Vec::new());
            }
            if let Some(b) = self.cached(offset, length) {
                return Ok(b);
            }
            let b = self.fetch_ranges(&[(offset, length)]).pop().expect("one range")?;
            self.remember(offset, &b);
            Ok(b)
        }

        fn read_many(&self, ranges: &[Ref]) -> Result<Vec<Vec<u8>>> {
            self.reads.fetch_add(ranges.len() as u64, Relaxed);
            let ranges: Vec<Ref> = ranges.iter().map(|r| Ref::new(r.offset, self.clamp(r.offset, r.length))).collect();
            let mut out: Vec<Option<Vec<u8>>> =
                ranges.iter().map(|r| if r.length == 0 { Some(Vec::new()) } else { self.cached(r.offset, r.length) }).collect();
            let todo: Vec<usize> = (0..ranges.len()).filter(|&i| out[i].is_none()).collect();
            let want: Vec<Ref> = todo.iter().map(|&i| ranges[i]).collect();
            let groups = coalesce(&want, self.opts.gap, Some(self.opts.max_request));
            let spans: Vec<(u64, u64)> = groups.iter().map(|g| (g.0, g.1)).collect();
            let blobs = if spans.is_empty() { Vec::new() } else { self.fetch_ranges(&spans) };
            for ((o, _, members), blob) in groups.iter().zip(blobs) {
                let blob = blob?;
                for &j in members {
                    let r = want[j];
                    let lo = ((r.offset - o) as usize).min(blob.len());
                    let hi = (lo + r.length as usize).min(blob.len());
                    let b = blob[lo..hi].to_vec();
                    self.remember(r.offset, &b);
                    out[todo[j]] = Some(b);
                }
            }
            Ok(out.into_iter().map(|b| b.expect("read")).collect())
        }

        fn remote(&self) -> bool {
            true
        }

        fn stats(&self) -> IoStats {
            IoStats { reads: self.reads.load(Relaxed), requests: self.requests.load(Relaxed), bytes_read: self.bytes_read.load(Relaxed) }
        }
    }

    /// Gulfo's own client, with ureq.
    #[cfg(feature = "http")]
    mod own {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        use std::sync::{Arc, Mutex};
        use std::time::Duration;

        use super::super::{HttpOptions, Request, Response, Transport};
        use super::io_err;
        use crate::error::{Result, value_err};

        struct Ureq {
            agent: ureq::Agent,
            workers: usize,
        }

        pub(super) fn client(opts: &HttpOptions) -> Result<Arc<dyn Transport>> {
            let mut cfg = ureq::Agent::config_builder()
                .timeout_global(Duration::try_from_secs_f64(opts.timeout).ok()) // none if not a valid duration
                .http_status_as_error(false)
                .user_agent("gulfo");
            if let Some(p) = &opts.proxy {
                // the URL may hold a password: leave it out of the error
                let proxy = (!p.is_empty()).then(|| ureq::Proxy::new(p)).transpose().map_err(|e| value_err(format!("proxy: {e}")))?;
                cfg = cfg.proxy(proxy);
            }
            Ok(Arc::new(Ureq { agent: ureq::Agent::new_with_config(cfg.build()), workers: opts.workers.max(1) }))
        }

        impl Ureq {
            /// One GET (or POST, with a body); a dropped connection is retried once.
            fn get(&self, r: &Request) -> Result<Response> {
                let mut attempt = 0;
                loop {
                    let res = match &r.body {
                        Some(b) => self.agent.post(&r.url).header("Content-Type", "application/json").send(&b[..]),
                        None => {
                            let mut req = self.agent.get(&r.url);
                            if let Some(range) = &r.range {
                                req = req.header("Range", range);
                            }
                            req.call()
                        }
                    };
                    let res = res.and_then(|mut resp| {
                        let cr = resp.headers().get("content-range").and_then(|v| v.to_str().ok()).map(str::to_string);
                        let body = resp.body_mut().with_config().limit(u64::MAX).read_to_vec()?;
                        Ok(Response { status: resp.status().as_u16(), content_range: cr, body })
                    });
                    match res {
                        Ok(r) => return Ok(r),
                        Err(e) if attempt == 0 && matches!(e, ureq::Error::Io(_) | ureq::Error::Protocol(_)) => attempt += 1,
                        Err(e) => return Err(io_err(&r.url, e)),
                    }
                }
            }
        }

        impl Transport for Ureq {
            /// The requests on up to `workers` threads.
            fn fetch(&self, requests: &[Request]) -> Vec<Result<Response>> {
                let threads = self.workers.min(requests.len());
                if threads <= 1 {
                    return requests.iter().map(|r| self.get(r)).collect();
                }
                let out: Vec<Mutex<Option<Result<Response>>>> = requests.iter().map(|_| Mutex::new(None)).collect();
                let next = AtomicUsize::new(0);
                let work = || {
                    loop {
                        let i = next.fetch_add(1, Relaxed);
                        if i >= requests.len() {
                            return;
                        }
                        *out[i].lock().unwrap() = Some(self.get(&requests[i]));
                    }
                };
                std::thread::scope(|s| {
                    for _ in 0..threads {
                        s.spawn(work);
                    }
                });
                out.into_iter().map(|m| m.into_inner().unwrap().expect("fetched")).collect()
            }
        }
    }

    #[cfg(not(feature = "http"))]
    mod own {
        use std::sync::Arc;

        use super::super::{HttpOptions, Transport};
        use crate::error::{Result, value_err};

        pub(super) fn client(_opts: &HttpOptions) -> Result<Arc<dyn Transport>> {
            Err(value_err("gulfo was built without the http feature: URLs need a transport in the reader options"))
        }
    }

    #[cfg(test)]
    mod tests {
        use super::content_range;

        #[test]
        fn parse_content_range() {
            assert_eq!(content_range("bytes 10-19/100"), Some((10, Some(100))));
            assert_eq!(content_range("bytes 10-19/*"), Some((10, None)));
            assert_eq!(content_range("items 1-2/3"), None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn references_stay_inside() {
        let b = "https://h.example/a/b/c.gulfoc";
        assert_eq!(resolve(b, "d/m0.gulfo").unwrap(), PathBuf::from("https://h.example/a/b/d/m0.gulfo"));
        assert!(resolve(b, "d/../m0.gulfo").is_ok());
        for h in [
            "../m.gulfo",
            "d/../../m.gulfo",
            "%2e%2E/m.gulfo",
            "d/%2e%2e/%2e%2e/m.gulfo",
            "/m.gulfo",
            "//o.example/m",
            "http://o.example/m",
            "file:///etc/passwd",
            "c:/m.gulfo",
            "d\\..\\..\\m",
            "%2fetc/passwd",
        ] {
            assert!(resolve(b, h).is_err(), "{h}");
            assert!(resolve("/srv/lib/gulfo-library.json", h).is_err(), "{h}");
        }
        let dir = std::env::temp_dir().join(format!("gulfo-resolve-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("secret.gulfo"), b"x").unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(dir.join("secret.gulfo"), dir.join("lib/link.gulfo")).unwrap();
            assert!(resolve(dir.join("lib/gulfo-library.json"), "link.gulfo").is_err());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn urls_join() {
        let b = "https://h.example/a/b/c.gulfoc?x=1";
        assert_eq!(join_url(b, "m0.gulfo"), "https://h.example/a/b/m0.gulfo");
        assert_eq!(join_url(b, "../g/grid.gulfo"), "https://h.example/a/g/grid.gulfo");
        assert_eq!(join_url(b, "./d/../e.gulfo"), "https://h.example/a/b/e.gulfo");
        assert_eq!(join_url(b, "/root.gulfo"), "https://h.example/root.gulfo");
        assert_eq!(join_url(b, "//other.example/x"), "https://other.example/x");
        assert_eq!(join_url(b, "http://o.example/y"), "http://o.example/y");
        assert_eq!(join_url("http://h.example", "z.gulfo"), "http://h.example/z.gulfo");
        assert_eq!(join_url(b, "../../../up.gulfo?v=2"), "https://h.example/up.gulfo?v=2");
        assert!(is_url(b) && !is_url("/tmp/x.gulfo"));
    }

    #[test]
    fn ranges_coalesce() {
        let r = |v: &[(u64, u64)]| v.iter().map(|&(o, n)| Ref::new(o, n)).collect::<Vec<_>>();
        let g = coalesce(&r(&[(100, 10), (0, 10), (12, 5), (500, 1)]), 2, None);
        let mut g: Vec<_> = g
            .into_iter()
            .map(|(o, n, mut m)| {
                (o, n, {
                    m.sort();
                    m
                })
            })
            .collect();
        g.sort();
        assert_eq!(g, vec![(0, 17, vec![1, 2]), (100, 10, vec![0]), (500, 1, vec![3])]);
        let g = coalesce(&r(&[(0, 10), (10, 10), (20, 10), (30, 50), (80, 5)]), 0, Some(20));
        let g: Vec<_> = g.into_iter().map(|(o, n, _)| (o, n)).collect();
        assert_eq!(g, vec![(0, 20), (20, 10), (30, 50), (80, 5)]);
    }
}
