//! Gulfo Explorer, the web page that shows the library's data, at `explorer/` (SERVER.md §7).

use std::path::PathBuf;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use gulfo::{Error, Result};
use tower_http::services::ServeDir;

use crate::{Config, Request, S, Server};

struct File {
    name: &'static str,
    gzip: bool,
    tag: &'static str,
    data: &'static [u8],
}

include!(concat!(env!("OUT_DIR"), "/explorer.rs"));

/// Which Explorer a server has.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Explorer {
    /// None: `explorer/` is a directory like any other.
    Off,
    /// The one built into the server.
    #[default]
    Own,
    /// The files of a directory, and the built-in Explorer's for those it doesn't have: a
    /// viewer may be no more than a `main.js`.
    Dir(PathBuf),
}

/// The built-in Explorer's main.js without the public samples.
const NO_SAMPLES: &str = "import { createExplorer } from './gulfo-explorer.js';\n\ncreateExplorer('#root', { source: '../' });\n";

/// Whether the server was built with an Explorer in it.
pub fn included() -> bool {
    !FILES.is_empty()
}

/// The page may run its own scripts only, but show and read data from anywhere: visitors open
/// other servers, and basemaps come from others.
const POLICY: &str = "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self' 'unsafe-inline'; \
    img-src * data: blob:; connect-src * data: blob:; font-src 'self' data:; worker-src 'self' blob:; object-src 'none'; base-uri 'none'";

/// Whether what `cfg` asks for is there.
pub(crate) fn check(cfg: &Config) -> Result<()> {
    let Explorer::Dir(d) = &cfg.explorer else { return Ok(()) };
    let has = |name: &str| d.join(name).is_file();
    let wrong = if !has("index.html") && !has("main.js") {
        "no main.js or index.html"
    } else if !has("index.html") && !included() {
        "no index.html, and this gulfo-server was built without Gulfo Explorer"
    } else {
        return Ok(());
    };
    Err(Error::Value(format!("{}: {wrong}", d.display())))
}

pub(crate) fn routes(cfg: &Config) -> Router<std::sync::Arc<Server>> {
    let app = Router::new()
        .route("/", get(home))
        // relative, as the server may be under a prefix that a proxy strips
        .route("/explorer", get(|| async { (StatusCode::PERMANENT_REDIRECT, [(header::LOCATION, "explorer/")]) }));
    let mut own = Router::new().route("/", get(|h: HeaderMap| own(Path(String::new()), h))).route("/{*path}", get(own));
    if !cfg.samples && included() {
        let h = [
            (header::CONTENT_TYPE, kind("main.js")),
            (header::CACHE_CONTROL, "no-cache"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, POLICY),
        ];
        own = own.route("/main.js", get(move || async move { (h, NO_SAMPLES) }));
    }
    match &cfg.explorer {
        Explorer::Off => Router::new(),
        Explorer::Own => app.nest_service("/explorer/", own),
        Explorer::Dir(d) => app.nest_service(
            "/explorer/",
            tower::ServiceBuilder::new().layer(middleware::from_fn(ask)).service(ServeDir::new(d).fallback(own)),
        ),
    }
}

/// `/`: browsers go to the Explorer.
async fn home(State(s): S, headers: HeaderMap) -> Response {
    let html = headers.get(header::ACCEPT).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains("text/html"));
    let there = included() || s.base.cfg.explorer != Explorer::Own;
    let mut r = if html && there {
        (StatusCode::SEE_OTHER, [(header::LOCATION, "explorer/")]).into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    };
    r.headers_mut().insert(header::VARY, HeaderValue::from_static("accept"));
    r
}

/// Files that say nothing else are asked for again each time, so that changes show with the next visit.
async fn ask(req: Request, next: Next) -> Response {
    let mut r = next.run(req).await;
    r.headers_mut().entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-cache"));
    r
}

async fn own(Path(path): Path<String>, headers: HeaderMap) -> Response {
    let name = if path.is_empty() { "index.html" } else { &path };
    let Some(f) = FILES.iter().find(|f| f.name == name) else {
        let why = if included() {
            "Not found."
        } else {
            "This gulfo-server was built without Gulfo Explorer. To include it, run `npm run build` in explorer/ and build the server again (SERVER.md §7)."
        };
        return (StatusCode::NOT_FOUND, why).into_response();
    };
    let has = |h: HeaderName, t: &str| headers.get(h).and_then(|v| v.to_str().ok()).is_some_and(|v| v.contains(t));
    // names of assets hold their hashes
    let keep = if name.starts_with("assets/") { "public, max-age=31536000, immutable" } else { "no-cache" };
    let mut r = if has(header::IF_NONE_MATCH, f.tag) {
        StatusCode::NOT_MODIFIED.into_response()
    } else {
        let mut r = Response::new(if f.gzip && !has(header::ACCEPT_ENCODING, "gzip") {
            let mut out = vec![];
            std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(f.data), &mut out).expect("it was packed whole");
            Body::from(out)
        } else {
            Body::from(f.data)
        });
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static(kind(name)));
        if f.gzip && has(header::ACCEPT_ENCODING, "gzip") {
            h.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
        }
        r
    };
    let h = r.headers_mut();
    if f.gzip {
        h.insert(header::VARY, HeaderValue::from_static("accept-encoding"));
    }
    h.insert(header::ETAG, HeaderValue::from_static(f.tag));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static(keep));
    h.insert(header::X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(POLICY));
    r
}

fn kind(name: &str) -> &'static str {
    match name.rsplit('.').next() {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("json") => "application/json",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}
