//! A Gulfo server (SERVER.md): it serves a directory or URL prefix of Gulfo files,
//! collections, analyses and libraries, reads them for its clients, evaluates analyses next
//! to the data, and sends just the values a client selects.
//!
//! The files are served as they are too, so clients that read files directly (with range
//! requests) keep working; the library record it serves names the API, which Gulfo clients
//! use instead.

#[cfg(feature = "explorer")]
pub mod explorer;
#[cfg(feature = "ows")]
mod ows;
mod scratch;

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::{self, Paths};
use gulfo::analysis::remote::{encode_coverage, encode_info};
use gulfo::container::{TRAILER_MAGIC, TRAILER_SIZE};
use gulfo::data::NdArray;
use gulfo::file::write_grid_file;
use gulfo::library::LIBRARY_NAME;
use gulfo::protocol::{self, CONTENT_TYPE, Encoding, PROTOCOL, error_kind};
use gulfo::remote::Request as HttpRequest;
use gulfo::{Grid, GridSource, Grids, HttpOptions, Library, LibraryOptions, is_url};
use gulfo_browse::{Browser, Target};
use scratch::Scratch;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Semaphore;
use tower::ServiceExt;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

/// How a server runs.
#[derive(Clone, Debug)]
pub struct Config {
    /// The directory, or URL prefix (ending in `/`), it serves.
    pub root: String,
    /// Evaluate analysis documents clients send (library analyses are always available).
    pub custom_analyses: bool,
    /// Serve the root's files as they are, for clients that read them directly.
    pub files: bool,
    /// Origins allowed to call it from a web page (CORS); `*` for any. None: no CORS headers.
    pub cors_origins: Vec<String>,
    /// The most elements one read may select.
    pub max_elements: usize,
    /// The most values one download may hold (SERVER.md §8.7).
    pub max_download: usize,
    /// The largest request body, in bytes.
    pub max_body: usize,
    /// How long one request may work.
    pub timeout: Duration,
    /// Requests worked on at once; more wait.
    pub concurrency: usize,
    /// Analyses kept by handle.
    pub analysis_cache: usize,
    /// How a root at a URL is read.
    pub http: HttpOptions,
    /// How often to look for changed files (zero: never; SIGHUP still works on Unix).
    pub watch: Duration,
    /// How long clients and caches may reuse GET answers without asking (None: they ask,
    /// and get 304 Not Modified while the files are unchanged).
    pub max_age: Option<u64>,
    /// Bytes of images, grid geometry and so on kept to draw maps with (SERVER.md §8).
    pub map_cache: u64,
    /// The values a download reads at a time, about; one of more isn't read through the cache
    /// of decoded chunks.
    pub download_block: usize,
    /// Bytes of downloads made as files (GeoTIFF, Parquet, Gulfo) kept on disk, and how long
    /// after they were last asked for (SERVER.md §8.7).
    pub download_cache: u64,
    pub download_keep: Duration,
    /// Where the server's directory for temporary files goes; None for the system's place for
    /// them.
    pub temp_dir: Option<PathBuf>,
    /// The URL clients reach the server at, for the documents that hold URLs; None to take
    /// it from each request.
    pub public_url: Option<String>,
    /// The web page that shows the data (SERVER.md §7).
    #[cfg(feature = "explorer")]
    pub explorer: explorer::Explorer,
    /// Whether the built-in Explorer offers the public sample datasets beside the library. The
    /// visitors' browsers get their list from GitHub Pages.
    #[cfg(feature = "explorer")]
    pub samples: bool,
}

impl Config {
    pub fn new(root: impl Into<String>) -> Config {
        Config {
            root: root.into(),
            custom_analyses: true,
            files: true,
            cors_origins: vec![],
            max_elements: 1 << 24,
            max_download: 1 << 27,
            max_body: 1 << 20,
            timeout: Duration::from_secs(60),
            concurrency: gulfo::default_workers().max(2),
            analysis_cache: 256,
            http: HttpOptions::default(),
            watch: Duration::ZERO,
            max_age: None,
            map_cache: 512 << 20,
            download_block: 1 << 21,
            download_cache: 10 << 30,
            download_keep: Duration::from_secs(3600),
            temp_dir: None,
            public_url: None,
            #[cfg(feature = "explorer")]
            explorer: Default::default(),
            #[cfg(feature = "explorer")]
            samples: true,
        }
    }
}

/// An error answer: its status, `kind` (SERVER.md §4.6) and message.
#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    kind: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, kind: &'static str, message: impl Into<String>) -> ApiError {
        ApiError { status, kind, message: message.into() }
    }

    fn bad(message: impl Into<String>) -> ApiError {
        ApiError::new(StatusCode::BAD_REQUEST, "value", message)
    }

    /// A read that selects too much.
    fn limit(n: usize, limit: usize) -> ApiError {
        let m = format!("the read selects {n} elements; the limit is {limit}: split it");
        ApiError::new(StatusCode::PAYLOAD_TOO_LARGE, "limit", m)
    }
}

impl From<gulfo::Error> for ApiError {
    fn from(e: gulfo::Error) -> ApiError {
        if let gulfo::Error::Io(e) = &e
            && matches!(e.kind(), std::io::ErrorKind::StorageFull | std::io::ErrorKind::QuotaExceeded)
        {
            return ApiError::new(StatusCode::INSUFFICIENT_STORAGE, "io", "the server's disk for temporary files is full");
        }
        let kind = error_kind(&e);
        let status = match kind {
            "value" | "analysis" => StatusCode::BAD_REQUEST,
            "not_found" => StatusCode::NOT_FOUND,
            "timeout" => StatusCode::SERVICE_UNAVAILABLE,
            _ => StatusCode::INTERNAL_SERVER_ERROR,
        };
        ApiError::new(status, kind, e.to_string())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.status, [(header::CONTENT_TYPE, "application/json")], json!({"error": self.message, "kind": self.kind}).to_string())
            .into_response()
    }
}

type ApiResult<T> = Result<T, ApiError>;

/// Analyses kept by handle, least recently used first out.
struct Handles {
    cap: usize,
    order: VecDeque<String>,
    map: HashMap<String, Arc<Target>>,
}

impl Handles {
    fn get(&mut self, h: &str) -> Option<Arc<Target>> {
        let t = self.map.get(h)?.clone();
        self.order.retain(|x| x != h);
        self.order.push_back(h.to_string());
        Some(t)
    }

    fn insert(&mut self, h: String, t: Arc<Target>) {
        if self.map.insert(h.clone(), t).is_none() {
            self.order.push_back(h);
        }
        while self.order.len() > self.cap.max(1) {
            if let Some(old) = self.order.pop_front() {
                self.map.remove(&old);
            }
        }
    }
}

/// What doesn't change while a server runs.
struct Base {
    cfg: Config,
    /// The local root, canonical; None for a URL root.
    dir: Option<PathBuf>,
    http: HttpOptions,
    /// Where grids that aren't files of their own are written, and downloads.
    scratch: Scratch,
    /// Permits to work: one for each request at work.
    jobs: Semaphore,
    #[cfg(feature = "ows")]
    maps: ows::Cache,
    #[cfg(feature = "ows")]
    files: ows::Store,
}

/// What a server knows of its files, rebuilt when they change (SERVER.md §6): requests use
/// the snapshot current when they start.
struct Snapshot {
    base: Arc<Base>,
    /// The revision of the files it was built from (SERVER.md §4.7).
    revision: String,
    lib: Arc<Library>,
    /// The library record as served: with the `server` object.
    lib_json: Bytes,
    browser: Browser,
    grids: Arc<Grids>,
    datasets: Mutex<HashMap<String, Arc<Target>>>,
    handles: Mutex<Handles>,
    grid_files: Mutex<HashMap<String, Arc<Grid>>>,
    grid_locations: Mutex<HashMap<String, GridFile>>,
    #[cfg(feature = "ows")]
    views: ows::Views,
    /// The STAC catalog, once it's asked for.
    #[cfg(feature = "ows")]
    stac: std::sync::OnceLock<Arc<ows::stac::Index>>,
}

/// A server's state, shared by its handlers.
pub struct Server {
    base: Arc<Base>,
    snap: RwLock<Arc<Snapshot>>,
    /// The signature of the files the current snapshot was built from, and of the last
    /// ones a rebuild failed on (not tried again until they change).
    signatures: Mutex<(String, Option<String>)>,
}

/// Where a grid file is: a local file, or upstream.
#[derive(Clone)]
enum GridFile {
    Local(PathBuf),
    Upstream(String),
}

impl Drop for Server {
    fn drop(&mut self) {
        self.base.scratch.remove();
    }
}

impl Server {
    /// A server over `cfg.root`: its library, or one built in memory for a directory without
    /// one.
    pub fn new(cfg: Config) -> gulfo::Result<Server> {
        #[cfg(feature = "explorer")]
        explorer::check(&cfg)?;
        // a server reads an upstream server's files, not its API
        let http = HttpOptions { direct: true, ..cfg.http.clone() };
        let dir = if is_url(&cfg.root) { None } else { Some(Path::new(&cfg.root).canonicalize()?) };
        let base = Arc::new(Base {
            #[cfg(feature = "ows")]
            maps: ows::Cache::new(cfg.map_cache),
            #[cfg(feature = "ows")]
            files: ows::Store::new(cfg.download_cache, cfg.download_keep),
            scratch: Scratch::new(cfg.temp_dir.as_deref()),
            jobs: Semaphore::new(cfg.concurrency.max(1)),
            cfg,
            dir,
            http,
        });
        let sig = base.signature()?;
        let snap = Snapshot::build(&base, &sig)?;
        Ok(Server { snap: RwLock::new(Arc::new(snap)), signatures: Mutex::new((sig, None)), base })
    }

    fn current(&self) -> Arc<Snapshot> {
        self.snap.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// The revision of the files it serves.
    pub fn revision(&self) -> String {
        self.current().revision.clone()
    }

    /// Rebuild what it knows of its files if they changed since it last looked; true if it
    /// did. A rebuild that fails keeps the files it served before and is not tried again
    /// until the files change once more.
    pub fn refresh(&self) -> gulfo::Result<bool> {
        self.rebuild(false)
    }

    /// Rebuild what it knows of its files now, whether or not they changed.
    pub fn reload(&self) -> gulfo::Result<()> {
        self.rebuild(true).map(|_| ())
    }

    fn rebuild(&self, force: bool) -> gulfo::Result<bool> {
        let sig = self.base.signature()?;
        {
            let s = self.signatures.lock().unwrap_or_else(|e| e.into_inner());
            if !force && (s.0 == sig || s.1.as_ref() == Some(&sig)) {
                return Ok(false);
            }
        }
        match Snapshot::build(&self.base, &sig) {
            Ok(snap) => {
                *self.snap.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(snap);
                *self.signatures.lock().unwrap_or_else(|e| e.into_inner()) = (sig, None);
                #[cfg(feature = "ows")]
                self.base.files.clear();
                Ok(true)
            }
            Err(e) => {
                self.signatures.lock().unwrap_or_else(|e| e.into_inner()).1 = Some(sig);
                Err(e)
            }
        }
    }
}

/// Run `f` off the async threads, at most `concurrency` at once, stopping at the time limit.
async fn job<T: Send + 'static>(snap: Arc<Snapshot>, f: impl FnOnce(&Arc<Snapshot>) -> ApiResult<T> + Send + 'static) -> ApiResult<T> {
    let base = snap.base.clone();
    let _permit = base.jobs.acquire().await.map_err(|_| ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "io", "shutting down"))?;
    let deadline = Instant::now() + base.cfg.timeout;
    let r = tokio::task::spawn_blocking(move || gulfo::pool::with_deadline(Some(deadline), || f(&snap)))
        .await
        .map_err(|e| ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "io", format!("the request failed: {e}")))?;
    r.map_err(|mut e| {
        e.message = base.scrub(&e.message);
        e
    })
}

impl Base {
    /// What the served files are, to notice when they change: for a directory, the path,
    /// length and modification time of each file under it (dotfiles aside); for a URL root,
    /// its library records, the analysis documents they name, and the trailers and footer
    /// record headers of the Gulfo files they name (which commits change).
    fn signature(&self) -> gulfo::Result<String> {
        let mut h = Sha256::new();
        match &self.dir {
            Some(d) => walk_signature(d, d, 0, &mut h)?,
            None => self.upstream_signature(&mut h)?,
        }
        Ok(format!("{:x}", h.finalize()))
    }

    fn upstream_signature(&self, h: &mut Sha256) -> gulfo::Result<()> {
        let transport = gulfo::remote::transport_for(&self.http)?;
        let get = |reqs: Vec<HttpRequest>| -> gulfo::Result<Vec<(u16, Vec<u8>)>> {
            transport
                .fetch(&reqs)
                .into_iter()
                .zip(&reqs)
                .map(|(r, q)| r.map(|r| (r.status, r.body)).map_err(|e| std::io::Error::other(format!("{}: {e}", q.url)).into()))
                .collect()
        };
        let root = if self.cfg.root.ends_with('/') { self.cfg.root.clone() } else { format!("{}/", self.cfg.root) };
        let mut records = vec![format!("{root}{LIBRARY_NAME}")];
        let mut seen = std::collections::HashSet::new();
        let mut files = std::collections::BTreeSet::new();
        while !records.is_empty() {
            let batch: Vec<String> = std::mem::take(&mut records).into_iter().filter(|u| seen.insert(u.clone())).collect();
            for (url, (status, body)) in batch.iter().zip(get(batch.iter().map(|u| HttpRequest::get(u.clone(), None)).collect())?) {
                h.update(format!("{url}\0{status}\0{}\0", body.len()));
                h.update(&body);
                let Ok(rec) = serde_json::from_slice::<Value>(&body) else { continue };
                let href = |v: &Value| v.as_str().map(|s| gulfo::remote::join(url, s).to_string_lossy().into_owned());
                let list = |k: &str| rec.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
                for d in list("datasets").iter().chain(&list("grids")).chain(&list("crosswalks")) {
                    files.extend(d.get("href").and_then(href));
                    files.extend(d.get("members").and_then(Value::as_array).into_iter().flatten().filter_map(href));
                }
                records.extend(list("children").iter().filter_map(|c| c.get("href").and_then(href)));
            }
        }
        let files: Vec<String> = files.into_iter().collect();
        let tail = format!("bytes=-{TRAILER_SIZE}");
        let whole = |f: &str| {
            let path = &f[..f.find(['?', '#']).unwrap_or(f.len())];
            !path.ends_with(".gulfo") && !path.ends_with(".gulfoc")
        };
        let reqs = files.iter().map(|f| HttpRequest::get(f.clone(), (!whole(f)).then(|| tail.clone()))).collect();
        // a trailer says where the footer is, not what it holds: a file replaced by one laid
        // out the same has the same trailer, so the footer record's header (with the CRC of
        // the footer, which holds the file's identity) is read too
        let mut footers = Vec::new();
        for (f, (status, body)) in files.iter().zip(get(reqs)?) {
            h.update(format!("{f}\0{status}\0{}\0", body.len()));
            h.update(&body);
            if !whole(f) && body.len() as u64 == TRAILER_SIZE && body.ends_with(TRAILER_MAGIC) {
                let at = u64::from_le_bytes(body[..8].try_into().expect("8 bytes"));
                footers.push(HttpRequest::get(f.clone(), Some(format!("bytes={at}-{}", at + 15))));
            }
        }
        for (status, body) in get(footers)? {
            h.update(format!("{status}\0{}\0", body.len()));
            h.update(&body);
        }
        Ok(())
    }

    /// `m` without the root's location, which clients needn't see.
    fn scrub(&self, m: &str) -> String {
        let mut m = m.to_string();
        if let Some(d) = &self.dir {
            m = m.replace(&format!("{}/", d.display()), "").replace(&d.display().to_string(), ".");
        }
        if !is_url(&self.cfg.root) {
            m = m.replace(&self.cfg.root, ".");
        }
        m
    }
}

/// Add the files under `dir` to `h`: path relative to `root`, length and modification time.
fn walk_signature(root: &Path, dir: &Path, depth: usize, h: &mut Sha256) -> gulfo::Result<()> {
    if depth > 32 {
        return Ok(());
    }
    let mut entries: Vec<_> = std::fs::read_dir(dir)?.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        if e.file_name().to_string_lossy().starts_with('.') {
            continue;
        }
        let path = e.path();
        // a file that went between listing and looking: the next look sees the change
        let Ok(meta) = std::fs::metadata(&path) else { continue };
        if meta.is_dir() {
            walk_signature(root, &path, depth + 1, h)?;
        } else {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let mtime = meta.modified().ok().and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map_or(0, |d| d.as_nanos());
            h.update(format!("{}\0{}\0{mtime}\0", rel.display(), meta.len()));
        }
    }
    Ok(())
}

impl Snapshot {
    /// What `base`'s files are now: its library, or one built in memory for a directory
    /// without one. `signature` is what they were just before.
    fn build(base: &Arc<Base>, signature: &str) -> gulfo::Result<Snapshot> {
        let (cfg, http) = (&base.cfg, &base.http);
        let (lib, grids) = match &base.dir {
            None => {
                let root = if cfg.root.ends_with('/') { cfg.root.clone() } else { format!("{}/", cfg.root) };
                let lib = Arc::new(Library::open_with(&root, http)?);
                let grids = Arc::new(Grids::new(vec![lib.grid_source()]).with_http(http.clone()));
                (lib, grids)
            }
            Some(dir) => {
                let file = dir.join(LIBRARY_NAME);
                let lib = if file.exists() {
                    Library::open_with(&file, http)?
                } else {
                    Library::from_value(file, gulfo::build_library(dir, &LibraryOptions::default())?)
                };
                let mut sources = vec![GridSource::Dir(dir.clone())];
                if lib.location.exists() {
                    sources.insert(0, lib.grid_source());
                }
                (Arc::new(lib), Arc::new(Grids::new(sources).with_http(http.clone())))
            }
        };
        let revision = signature[..16].to_string();
        let mut data = lib.data.clone();
        data["server"] = json!({
            "gulfo_server": PROTOCOL,
            "api": "api/v1/",
            "revision": revision,
            "custom_analyses": cfg.custom_analyses,
            "files": cfg.files,
            "limits": {"max_elements": cfg.max_elements, "max_body": cfg.max_body, "timeout": cfg.timeout.as_secs_f64()},
        });
        #[cfg(feature = "ows")]
        {
            data["server"]["maps"] = json!({"root": "ows/", "wms": "ows/wms"});
            data["server"]["features"] = "ogc/".into();
            data["server"]["zarr"] = "zarr/".into();
            data["server"]["stac"] = "stac/".into();
        }
        let browser = Browser::from_library(lib.clone(), grids.clone(), http.clone())?;
        Ok(Snapshot {
            base: base.clone(),
            revision,
            lib_json: Bytes::from(serde_json::to_vec(&data)?),
            handles: Mutex::new(Handles { cap: cfg.analysis_cache, order: VecDeque::new(), map: HashMap::new() }),
            lib,
            browser,
            grids,
            datasets: Mutex::new(HashMap::new()),
            grid_files: Mutex::new(HashMap::new()),
            grid_locations: Mutex::new(HashMap::new()),
            #[cfg(feature = "ows")]
            views: Mutex::default(),
            #[cfg(feature = "ows")]
            stac: std::sync::OnceLock::new(),
        })
    }

    fn timed(&self) -> ApiResult<()> {
        gulfo::pool::check_deadline().map_err(ApiError::from)
    }

    /// The dataset a request names: `id` (a library dataset), `path` (relative to the root)
    /// or `analysis` (a handle from `POST analyses`).
    fn target(&self, p: &Map<String, Value>) -> ApiResult<Arc<Target>> {
        if let Some(h) = str_param(p, "analysis")? {
            return self
                .handles
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(h)
                .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "handle", format!("no analysis {h:?}: post it again")));
        }
        let (key, open): (String, Box<dyn FnOnce() -> ApiResult<Target>>) = if let Some(id) = str_param(p, "id")? {
            let id = id.to_string();
            (format!("id:{id}"), Box::new(move || self.open_id(&id)))
        } else if let Some(path) = str_param(p, "path")? {
            if !self.base.cfg.files {
                return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden", "datasets are named by library id here"));
            }
            let path = path.to_string();
            (format!("path:{path}"), Box::new(move || self.open_path(&path)))
        } else {
            return Err(ApiError::bad("name a dataset with id, path or analysis"));
        };
        if let Some(t) = self.datasets.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
            return Ok(t.clone());
        }
        let t = Arc::new(open()?);
        Ok(self.datasets.lock().unwrap_or_else(|e| e.into_inner()).entry(key).or_insert(t).clone())
    }

    fn open_id(&self, id: &str) -> ApiResult<Target> {
        let (loc, rec) = self
            .lib
            .dataset_by_id(id)?
            .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "not_found", format!("no dataset {id:?} in the library")))?;
        Ok(gulfo_browse::browser::open_target(&loc, id, Some(&self.lib), &rec, &self.grids, &self.base.http)?)
    }

    fn open_path(&self, path: &str) -> ApiResult<Target> {
        let loc = gulfo::remote::resolve(&self.lib.location, path)?;
        let id = path.rsplit('/').next().unwrap_or(path);
        Ok(gulfo_browse::browser::open_target(&loc, id, None, &json!({}), &self.grids, &self.base.http)?)
    }

    /// The paths custom analysis documents resolve against: inside the root.
    fn confined_paths(&self) -> Paths {
        let root = match &self.base.dir {
            Some(d) => d.clone(),
            None => PathBuf::from(self.base.cfg.root.trim_end_matches('/')),
        };
        Paths::new(root.clone(), self.grids.clone(), Some(self.lib.clone())).with_http(self.base.http.clone()).with_root(root)
    }

    fn dataset_info(&self, t: &Target) -> ApiResult<Vec<u8>> {
        let mut grids = Vec::new();
        let exact = |a: &str, l: usize, p: Prefer| t.is_exact(a, l, p);
        let b = encode_info(t.as_dataset(), t.kind_name(), Some(&t.title), &exact, &mut grids)?;
        let mut known = self.grid_files.lock().unwrap_or_else(|e| e.into_inner());
        for g in grids {
            if let Some(fp) = g.fingerprint() {
                known.entry(fp.to_string()).or_insert(g.clone());
            }
        }
        Ok(b)
    }

    fn read(&self, p: &Map<String, Value>) -> ApiResult<Vec<u8>> {
        let t = self.target(p)?;
        let array = str_param(p, "array")?.ok_or_else(|| ApiError::bad("read needs array"))?;
        let level = usize_param(p, "level")?.unwrap_or(0);
        let prefer = str_param(p, "prefer")?.map(Prefer::parse).transpose()?;
        let enc = str_param(p, "enc")?.map(Encoding::parse).transpose()?.unwrap_or_default();
        let sc = t.schema(array)?;
        if level > sc.levels {
            return Err(ApiError::bad(format!("level {level} is beyond the {} overview levels of {array:?}", sc.levels)));
        }
        let text = str_param(p, "idx")?.ok_or_else(|| ApiError::bad("read needs idx"))?;
        let limit = self.base.cfg.max_elements;
        let idx = protocol::parse_positions(text, &sc.shape(level), limit)?;
        let n = idx.iter().try_fold(1usize, |a, p| a.checked_mul(p.len())).unwrap_or(usize::MAX);
        if n > limit {
            return Err(ApiError::limit(n, limit));
        }
        // a base the client holds, of the same shape: the answer may be the difference from it,
        // unless the client read it from other files than these (`rev`)
        let stale = str_param(p, "rev")?.is_some_and(|r| r != self.revision);
        let base = match str_param(p, "base")?.filter(|_| !stale) {
            Some(text) => {
                let b = protocol::parse_positions(text, &sc.shape(level), limit)?;
                if b.iter().map(Vec::len).ne(idx.iter().map(Vec::len)) {
                    return Err(ApiError::bad("base selects a different shape from idx"));
                }
                Some(b)
            }
            None => None,
        };
        let get = |idx: &[Vec<usize>]| -> ApiResult<NdArray> {
            self.timed()?;
            let a = match prefer {
                Some(pr) => t.read(array, idx, level, pr)?,
                None => t.as_dataset().read(array, idx, level)?,
            };
            self.timed()?;
            Ok(a)
        };
        let a = get(&idx)?;
        let mut h = Map::new();
        h.insert("exact".into(), t.is_exact(array, level, prefer.unwrap_or_default())?.into());
        h.insert("revision".into(), self.revision.clone().into());
        let plain = protocol::array_frame(&a, enc, h.clone())?;
        if let Some(b) = base {
            let b = get(&b)?;
            if let Some(d) = protocol::delta(&b.data, &a.data) {
                h.insert("delta".into(), true.into());
                let d = protocol::array_frame(&NdArray::new(a.shape.clone(), d)?, enc, h)?;
                // the difference only when it saves a good part of the answer
                if d.len() < plain.len() / 10 * 9 {
                    return Ok(d);
                }
            }
        }
        Ok(plain)
    }

    fn coverage(&self, p: &Map<String, Value>) -> ApiResult<Vec<u8>> {
        let t = self.target(p)?;
        let array = str_param(p, "array")?.ok_or_else(|| ApiError::bad("coverage needs array"))?;
        let c = t.coverage(array)?;
        Ok(encode_coverage(c.as_deref())?)
    }

    /// A selection's state `st` (`Browser::state`), with the URLs of this server's maps, whose
    /// URL is `base`.
    fn state(&self, mut st: Value, base: &str) -> Value {
        if cfg!(feature = "ows")
            && let Some(m) = self.browser.maps(&st, &format!("{base}{LIBRARY_NAME}"), &json!({"maps": {"root": "ows/"}}))
        {
            st["maps"] = m;
        }
        st
    }

    /// The grid with fingerprint `fp`: one of the library's grid files, or in one of its datasets.
    fn grid(&self, fp: &str) -> ApiResult<Arc<Grid>> {
        let known = self.grid_files.lock().unwrap_or_else(|e| e.into_inner()).get(fp).cloned();
        if let Some(g) = known {
            return Ok(g);
        }
        match self.grids.resolve(fp) {
            Err(gulfo::Error::GridNotFound(_)) => {}
            r => return Ok(r?),
        }
        let mut ids = vec![];
        self.lib.walk(&mut |l| {
            ids.extend(l.datasets().iter().filter(|d| d["grid"] == fp).filter_map(|d| d["id"].as_str().map(String::from)));
            Ok(())
        })?;
        for id in ids {
            // an analysis may need parameters
            let Ok(t) = self.target(json!({"id": id}).as_object().expect("an object")) else { continue };
            let g = t.as_dataset().grid();
            let g = if let Grid::Subset(s) = &*g { s.grid.clone() } else { g };
            if g.fingerprint() == Some(fp) {
                return Ok(self.grid_files.lock().unwrap_or_else(|e| e.into_inner()).entry(fp.to_string()).or_insert(g).clone());
            }
        }
        Err(ApiError::new(StatusCode::NOT_FOUND, "not_found", format!("no grid {fp}")))
    }

    /// The file holding the grid `fingerprint` names: the library's grid file, else one
    /// written for it. Clients read it with range requests, as they read grid files directly.
    fn grid_location(&self, p: &Map<String, Value>) -> ApiResult<GridFile> {
        let fp = str_param(p, "fingerprint")?.ok_or_else(|| ApiError::bad("grid needs fingerprint"))?;
        if let Some(g) = self.grid_locations.lock().unwrap_or_else(|e| e.into_inner()).get(fp) {
            // someone may have cleaned up the directory for temporary files
            if !matches!(g, GridFile::Local(p) if !p.exists()) {
                return Ok(g.clone());
            }
        }
        let loc = match self.lib.grid_href(fp)? {
            Some(h) if is_url(&h) => GridFile::Upstream(h.to_string_lossy().into_owned()),
            Some(h) => GridFile::Local(h),
            None => {
                let g = self.grid(fp)?;
                let dir = self.base.scratch.path().map_err(gulfo::Error::from)?;
                let name = format!("{:x}", Sha256::digest(fp.as_bytes()));
                let (tmp, path) = (dir.join(format!("{name}.tmp")), dir.join(format!("{name}.gulfo")));
                write_grid_file(&g, &tmp)?;
                std::fs::rename(&tmp, &path).map_err(gulfo::Error::from)?;
                GridFile::Local(path)
            }
        };
        self.grid_locations.lock().unwrap_or_else(|e| e.into_inner()).insert(fp.to_string(), loc.clone());
        Ok(loc)
    }

    /// Build an analysis: a library analysis `{"id", "params"}`, or (when allowed) a
    /// document `{"doc", "format", "params"}`; its handle names it in later requests.
    fn post_analysis(&self, body: &Value) -> ApiResult<Value> {
        let handle = format!("a-{:x}", Sha256::digest(gulfo::jcs::canonical(body)?.as_bytes()));
        let known = self.handles.lock().unwrap_or_else(|e| e.into_inner()).get(&handle);
        let t = match known {
            Some(t) => t,
            None => {
                let params = match body.get("params") {
                    None | Some(Value::Null) => Map::new(),
                    Some(Value::Object(m)) => m.clone(),
                    Some(_) => return Err(ApiError::bad("params must be an object")),
                };
                let (a, title) = if let Some(id) = body.get("id").and_then(Value::as_str) {
                    let paths = Paths::new(PathBuf::new(), self.grids.clone(), Some(self.lib.clone())).with_http(self.base.http.clone());
                    let a = paths.analysis_by_id(id, &params)?;
                    let title = a.title.clone().unwrap_or_else(|| id.to_string());
                    (a, title)
                } else if let Some(doc) = body.get("doc").and_then(Value::as_str) {
                    if !self.base.cfg.custom_analyses {
                        return Err(ApiError::new(StatusCode::FORBIDDEN, "forbidden", "this server evaluates library analyses only"));
                    }
                    let json_doc = match body.get("format").and_then(Value::as_str).unwrap_or("yaml") {
                        "yaml" => false,
                        "json" => true,
                        f => return Err(ApiError::bad(format!("format is yaml or json, not {f:?}"))),
                    };
                    let a = plan::build(gulfo::analysis::doc::parse(doc, json_doc)?, &self.confined_paths(), &params)?;
                    let title = a.title.clone().unwrap_or_else(|| "analysis".into());
                    (a, title)
                } else {
                    return Err(ApiError::bad("post {\"id\", \"params\"} or {\"doc\", \"format\", \"params\"}"));
                };
                let location = self.lib.location.clone();
                let t = Arc::new(Target { id: handle.clone(), title, location, kind: gulfo_browse::browser::Kind::Analysis(Arc::new(a)) });
                self.handles.lock().unwrap_or_else(|e| e.into_inner()).insert(handle.clone(), t.clone());
                t
            }
        };
        Ok(json!({"handle": handle, "outputs": t.array_names()}))
    }

    fn descriptor(&self) -> Value {
        let mut d = self.lib_json_value()["server"].clone();
        d["title"] = self.browser.title().into();
        d["version"] = env!("CARGO_PKG_VERSION").into();
        d
    }

    fn lib_json_value(&self) -> Value {
        serde_json::from_slice(&self.lib_json).unwrap_or(Value::Null)
    }
}

fn str_param<'a>(p: &'a Map<String, Value>, k: &str) -> ApiResult<Option<&'a str>> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(_) => Err(ApiError::bad(format!("{k} must be a string"))),
    }
}

fn usize_param(p: &Map<String, Value>, k: &str) -> ApiResult<Option<usize>> {
    match p.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => n.as_u64().map(|n| Some(n as usize)).ok_or_else(|| ApiError::bad(format!("{k} must be a whole number"))),
        Some(Value::String(s)) => s.parse().map(Some).map_err(|_| ApiError::bad(format!("{k} must be a whole number"))),
        Some(_) => Err(ApiError::bad(format!("{k} must be a whole number"))),
    }
}

fn query_map(q: HashMap<String, String>) -> Map<String, Value> {
    q.into_iter().map(|(k, v)| (k, Value::String(v))).collect()
}

fn body_map(b: &Bytes) -> ApiResult<Map<String, Value>> {
    match serde_json::from_slice(b) {
        Ok(Value::Object(m)) => Ok(m),
        _ => Err(ApiError::bad("the body must be a JSON object")),
    }
}

fn json_response(v: &Value) -> Response {
    ([(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

fn frame_response(b: Vec<u8>) -> Response {
    ([(header::CONTENT_TYPE, CONTENT_TYPE)], b).into_response()
}

/// The `Cache-Control` of what is named by a grid's fingerprint.
const FOREVER: &str = "public, max-age=31536000, immutable";

type S = State<Arc<Server>>;
type Q = Query<HashMap<String, String>>;

/// A GET answer that depends only on its URL and the files: a 304 if the client holds the
/// current one, else `f`'s answer, tagged with the revision.
async fn cached_get(
    s: Arc<Server>,
    headers: HeaderMap,
    f: impl FnOnce(&Arc<Snapshot>) -> ApiResult<Response> + Send + 'static,
) -> ApiResult<Response> {
    cached_get_as(s, headers, "", f).await
}

/// `cached_get` for an answer that depends on more than the files: `tag` stands for the rest.
async fn cached_get_as(
    s: Arc<Server>,
    headers: HeaderMap,
    tag: &str,
    f: impl FnOnce(&Arc<Snapshot>) -> ApiResult<Response> + Send + 'static,
) -> ApiResult<Response> {
    let snap = s.current();
    let etag = format!("W/\"{}{tag}\"", snap.revision);
    // a file the server made has a tag of its own, which says the same and which file it is
    let made = format!("\"{}{tag}.", snap.revision);
    let fresh = headers.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok()).is_some_and(|v| {
        v.split(',').any(|t| {
            let t = t.trim();
            t == etag || t == "*" || t.trim_start_matches("W/").starts_with(&made)
        })
    });
    let mut r = if fresh { StatusCode::NOT_MODIFIED.into_response() } else { job(snap, f).await? };
    // map services answer errors in documents of their own
    if r.headers().contains_key(header::CACHE_CONTROL) || r.status().is_client_error() || r.status().is_server_error() {
        return Ok(r);
    }
    let h = r.headers_mut();
    h.entry(header::ETAG).or_insert_with(|| HeaderValue::from_str(&etag).expect("hex"));
    let cc = match s.base.cfg.max_age {
        Some(n) => format!("public, max-age={n}"),
        None => "no-cache".to_string(),
    };
    h.insert(header::CACHE_CONTROL, HeaderValue::from_str(&cc).expect("ascii"));
    Ok(r)
}

async fn descriptor(State(s): S, headers: HeaderMap) -> ApiResult<Response> {
    cached_get(s, headers, |s| Ok(json_response(&s.descriptor()))).await
}

async fn library(State(s): S, headers: HeaderMap) -> ApiResult<Response> {
    cached_get(s, headers, |s| Ok(([(header::CONTENT_TYPE, "application/json")], s.lib_json.clone()).into_response())).await
}

async fn datasets(State(s): S, headers: HeaderMap) -> ApiResult<Response> {
    cached_get(s, headers, |s| Ok(json_response(&s.browser.datasets()))).await
}

/// The server's URL as a client sees it.
#[cfg(feature = "ows")]
fn base_url(s: &Server, headers: &HeaderMap) -> String {
    ows::base_url(s.base.cfg.public_url.as_deref(), headers)
}

/// Without map services, nothing needs it.
#[cfg(not(feature = "ows"))]
fn base_url(_: &Server, _: &HeaderMap) -> String {
    String::new()
}

async fn state_get(State(s): S, headers: HeaderMap, Query(q): Query<Vec<(String, String)>>) -> ApiResult<Response> {
    let base = base_url(&s, &headers);
    let tag = concat!("-b", env!("CARGO_PKG_VERSION"));
    cached_get_as(s, headers, tag, move |s| Ok(json_response(&s.state(s.browser.state_query(&q)?, &base)))).await
}

async fn state_post(State(s): S, headers: HeaderMap, body: Bytes) -> ApiResult<Response> {
    let req: Value = serde_json::from_slice(&body).map_err(|_| ApiError::bad("the body must be JSON"))?;
    let base = base_url(&s, &headers);
    job(s.current(), move |s| Ok(json_response(&s.state(s.browser.state(&req)?, &base)))).await
}

async fn dataset_get(State(s): S, headers: HeaderMap, Query(q): Q) -> ApiResult<Response> {
    let p = query_map(q);
    cached_get(s, headers, move |s| Ok(frame_response(s.dataset_info(&*s.target(&p)?)?))).await
}

async fn dataset_post(State(s): S, body: Bytes) -> ApiResult<Response> {
    let p = body_map(&body)?;
    job(s.current(), move |s| Ok(frame_response(s.dataset_info(&*s.target(&p)?)?))).await
}

async fn read_get(State(s): S, headers: HeaderMap, Query(q): Q) -> ApiResult<Response> {
    let p = query_map(q);
    cached_get(s, headers, move |s| Ok(frame_response(s.read(&p)?))).await
}

async fn read_post(State(s): S, body: Bytes) -> ApiResult<Response> {
    let p = body_map(&body)?;
    job(s.current(), move |s| Ok(frame_response(s.read(&p)?))).await
}

async fn coverage_get(State(s): S, headers: HeaderMap, Query(q): Q) -> ApiResult<Response> {
    let p = query_map(q);
    cached_get(s, headers, move |s| Ok(frame_response(s.coverage(&p)?))).await
}

async fn coverage_post(State(s): S, body: Bytes) -> ApiResult<Response> {
    let p = body_map(&body)?;
    job(s.current(), move |s| Ok(frame_response(s.coverage(&p)?))).await
}

/// A grid file, by fingerprint: it never changes.
async fn grid(State(s): S, Query(q): Q, req: Request) -> ApiResult<Response> {
    let p = query_map(q);
    let mut r = match job(s.current(), move |s| s.grid_location(&p)).await? {
        GridFile::Upstream(url) => Redirect::temporary(&url).into_response(),
        GridFile::Local(path) => serve_ranges(ServeFile::new(path), req).await,
    };
    if r.status().is_success() {
        r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static(FOREVER));
    }
    Ok(r)
}

/// A static file, honouring suffix ranges longer than the file with the whole file (RFC
/// 9110 §14.1.2), as clients ask for a file's tail without knowing its length; tower-http
/// answers those 416.
async fn serve_ranges<S, B>(svc: S, req: Request) -> Response
where
    S: tower::Service<Request, Response = axum::http::Response<B>, Error = std::convert::Infallible> + Clone,
    B: axum::body::HttpBody<Data = Bytes> + Send + 'static,
    B::Error: Into<axum::BoxError>,
{
    let suffix = req.headers().get(header::RANGE).and_then(|v| v.to_str().ok()).is_some_and(|r| r.trim().starts_with("bytes=-"));
    let retry = suffix.then(|| {
        let mut r = Request::new(axum::body::Body::empty());
        *r.method_mut() = req.method().clone();
        *r.uri_mut() = req.uri().clone();
        *r.headers_mut() = req.headers().clone();
        r.headers_mut().insert(header::RANGE, HeaderValue::from_static("bytes=0-"));
        r
    });
    let Ok(resp) = svc.clone().oneshot(req).await;
    match retry {
        Some(r) if resp.status() == StatusCode::RANGE_NOT_SATISFIABLE => {
            let Ok(resp) = svc.oneshot(r).await;
            resp.into_response()
        }
        _ => resp.into_response(),
    }
}

async fn analyses(State(s): S, body: Bytes) -> ApiResult<Response> {
    let req: Value = serde_json::from_slice(&body).map_err(|_| ApiError::bad("the body must be JSON"))?;
    job(s.current(), move |s| Ok(json_response(&s.post_analysis(&req)?))).await
}

async fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "not_found", "no such endpoint")
}

/// Static files of a URL root: a redirect to the upstream file.
async fn upstream(State(s): S, uri: Uri) -> Response {
    let root = s.base.cfg.root.trim_end_matches('/');
    let pq = uri.path_and_query().map_or("/", |x| x.as_str());
    Redirect::temporary(&format!("{root}{pq}")).into_response()
}

/// With `files` off, only library records are served as files.
async fn libraries_only(req: Request, next: Next) -> Response {
    if req.uri().path().ends_with(LIBRARY_NAME) { next.run(req).await } else { StatusCode::NOT_FOUND.into_response() }
}

/// The server's routes: the library record, the API under `api/v1/`, and the files.
pub fn router(server: Arc<Server>) -> Router {
    let api = Router::new()
        .route("/", get(descriptor))
        .route("/datasets", get(datasets))
        .route("/state", get(state_get).post(state_post))
        .route("/dataset", get(dataset_get).post(dataset_post))
        .route("/read", get(read_get).post(read_post))
        .route("/coverage", get(coverage_get).post(coverage_post))
        .route("/grid", get(grid))
        .route("/analyses", axum::routing::post(analyses))
        .fallback(not_found)
        .layer(DefaultBodyLimit::max(server.base.cfg.max_body));
    let mut app = Router::new().route(&format!("/{LIBRARY_NAME}"), get(library)).route("/api/v1/", get(descriptor)).nest("/api/v1", api);
    #[cfg(feature = "ows")]
    {
        // not images, but descriptions of thousands of dates shrink tenfold
        // (files of data are compressed inside, and are read in pieces)
        // (at the fastest level: rows of a table take longer to compress than to write)
        use tower_http::CompressionLevel;
        use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
        let zip = tower_http::compression::CompressionLayer::new().quality(CompressionLevel::Precise(1)).compress_when(
            DefaultPredicate::new()
                .and(NotForContentType::const_new(ows::PARQUET))
                .and(NotForContentType::const_new(ows::GULFO))
                .and(NotForContentType::const_new(ows::zarr::OCTETS))
                .and(NotForContentType::const_new(CONTENT_TYPE)),
        );
        // the library record and the states of long axes
        app = app.layer(zip.clone());
        app = app.route("/ows/{*rest}", get(ows::handle).layer(zip.clone()));
        app = app.route("/zarr/{*rest}", get(ows::zarr::handle).layer(zip.clone()));
        app = app.route("/ogc", get(ows::ogc::handle).layer(zip.clone())).route("/ogc/", get(ows::ogc::handle).layer(zip.clone()));
        app = app.route("/ogc/{*rest}", get(ows::ogc::handle).layer(zip.clone()));
        let stac = Router::new()
            .route("/stac", get(ows::stac::handle))
            .route("/stac/", get(ows::stac::handle))
            .route("/stac/search", get(ows::stac::handle).post(ows::stac::post))
            .route("/stac/{*rest}", get(ows::stac::handle));
        app = app.merge(stac.layer(DefaultBodyLimit::max(server.base.cfg.max_body)).layer(zip));
    }
    // compressed when it was built
    #[cfg(feature = "explorer")]
    {
        app = app.merge(explorer::routes(&server.base.cfg));
    }
    app = match &server.base.dir {
        Some(d) => {
            let dir = ServeDir::new(d).append_index_html_on_directories(false);
            let files = Router::new().fallback(move |req: Request| serve_ranges(dir.clone(), req));
            let files = if server.base.cfg.files { files } else { files.layer(middleware::from_fn(libraries_only)) };
            app.merge(files)
        }
        None => {
            let files = Router::new().fallback(upstream);
            let files = if server.base.cfg.files { files } else { files.layer(middleware::from_fn(libraries_only)) };
            app.merge(files)
        }
    };
    if !server.base.cfg.cors_origins.is_empty() {
        let origins = &server.base.cfg.cors_origins;
        let allow = if origins.iter().any(|o| o == "*") {
            AllowOrigin::any()
        } else {
            AllowOrigin::list(origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()))
        };
        app = app.layer(
            CorsLayer::new()
                .allow_origin(allow)
                .allow_methods([Method::GET, Method::HEAD, Method::POST, Method::OPTIONS])
                .allow_headers([header::CONTENT_TYPE, header::RANGE, header::IF_RANGE, header::IF_NONE_MATCH])
                .expose_headers([
                    header::CONTENT_RANGE,
                    header::CONTENT_LENGTH,
                    header::ACCEPT_RANGES,
                    header::ETAG,
                    // where OGC API maps say what they show
                    header::HeaderName::from_static("content-crs"),
                    header::HeaderName::from_static("content-bbox"),
                    header::HeaderName::from_static("content-datetime"),
                ])
                .max_age(Duration::from_secs(3600)),
        );
    }
    app.with_state(server)
}

/// Serve on `listener` until the process is interrupted or terminated, looking for changed files every
/// `cfg.watch` and, on Unix, when sent SIGHUP.
pub async fn serve(server: Arc<Server>, listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let watch = server.base.cfg.watch;
    if !watch.is_zero() {
        let s = server.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(watch);
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            tick.tick().await;
            loop {
                tick.tick().await;
                refresh(&s, false).await;
            }
        });
    }
    #[cfg(unix)]
    {
        let s = server.clone();
        if let Ok(mut hup) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()) {
            tokio::spawn(async move {
                while hup.recv().await.is_some() {
                    refresh(&s, true).await;
                }
            });
        }
    }
    #[cfg(feature = "ows")]
    {
        let s = server.clone();
        tokio::spawn(async move {
            // files that may be gone are looked for a few times while one is kept
            let every = (s.base.cfg.download_keep / 4).clamp(Duration::from_secs(1), Duration::from_secs(60));
            loop {
                tokio::time::sleep(every).await;
                let s = s.clone();
                let _ = tokio::task::spawn_blocking(move || s.base.files.sweep()).await;
            }
        });
    }
    axum::serve(listener, router(server).into_make_service_with_connect_info::<SocketAddr>()).with_graceful_shutdown(stopped()).await
}

/// Waits until the process is interrupted, or on Unix, asked to terminate.
async fn stopped() {
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

/// Look for changed files (or reload regardless, if `force`), saying what happened.
async fn refresh(s: &Arc<Server>, force: bool) {
    let s2 = s.clone();
    let r = tokio::task::spawn_blocking(move || if force { s2.reload().map(|_| true) } else { s2.refresh() }).await;
    match r {
        Ok(Ok(true)) => eprintln!("gulfo-server: reloaded the files (revision {})", s.revision()),
        Ok(Ok(false)) => {}
        Ok(Err(e)) => eprintln!("gulfo-server: kept the files as they were: {}", s.base.scrub(&e.to_string())),
        Err(e) => eprintln!("gulfo-server: looking for changed files failed: {e}"),
    }
}
