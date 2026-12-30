//! Gulfo Explorer as the server serves it (SERVER.md §7).
#![cfg(feature = "explorer")]

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use axum::response::Response;
use gulfo_server::explorer::{Explorer, included};
use gulfo_server::{Config, Server, router};
use tower::ServiceExt;

#[path = "../../gulfo/tests/common/mod.rs"]
mod common;

fn app(name: &str, edit: impl FnOnce(&mut Config, &PathBuf)) -> gulfo::Result<Router> {
    let d = common::scratch(&format!("explorer-{name}"));
    common::write_regular(&d.join("reg.gulfo"), false);
    let mut cfg = Config::new(d.to_str().unwrap());
    edit(&mut cfg, &d);
    Ok(router(Arc::new(Server::new(cfg)?)))
}

async fn get(app: &Router, path: &str, headers: &[(header::HeaderName, &str)]) -> Response {
    let mut r = Request::get(path);
    for (k, v) in headers {
        r = r.header(k, *v);
    }
    app.clone().oneshot(r.body(Body::empty()).unwrap()).await.unwrap()
}

async fn body(r: Response) -> Vec<u8> {
    axum::body::to_bytes(r.into_body(), 1 << 24).await.unwrap().to_vec()
}

fn head(r: &Response, h: header::HeaderName) -> &str {
    r.headers().get(h).map_or("", |v| v.to_str().unwrap())
}

const PAGE: (header::HeaderName, &str) = (header::ACCEPT, "text/html,application/xhtml+xml,*/*;q=0.8");

#[tokio::test]
async fn own() {
    let a = app("own", |_, _| {}).unwrap();
    let r = get(&a, "/explorer", &[]).await;
    assert_eq!((r.status(), head(&r, header::LOCATION)), (StatusCode::PERMANENT_REDIRECT, "explorer/"));
    // programs don't get a web page
    assert_eq!(get(&a, "/", &[]).await.status(), StatusCode::NOT_FOUND);
    if !included() {
        assert_eq!(get(&a, "/", &[PAGE]).await.status(), StatusCode::NOT_FOUND);
        let t = body(get(&a, "/explorer/", &[]).await).await;
        assert!(String::from_utf8(t).unwrap().contains("npm run build"));
        return;
    }
    let r = get(&a, "/", &[PAGE]).await;
    assert_eq!((r.status(), head(&r, header::LOCATION)), (StatusCode::SEE_OTHER, "explorer/"));
    let r = get(&a, "/explorer/", &[]).await;
    assert!(head(&r, header::CONTENT_TYPE).starts_with("text/html"));
    assert_eq!((head(&r, header::CONTENT_ENCODING), head(&r, header::CACHE_CONTROL)), ("", "no-cache"));
    assert!(r.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    let tag = head(&r, header::ETAG).to_owned();
    let html = String::from_utf8(body(r).await).unwrap();
    assert_eq!(get(&a, "/explorer/", &[(header::IF_NONE_MATCH, &tag)]).await.status(), StatusCode::NOT_MODIFIED);
    assert!(html.contains("src=\"./main.js\""));
    // the page opens this server's library
    let main = String::from_utf8(body(get(&a, "/explorer/main.js", &[]).await).await).unwrap();
    assert!(main.contains("source: '../'") && main.contains("/samples.json"), "{main}");
    let code = String::from_utf8(body(get(&a, "/explorer/gulfo-explorer.js", &[]).await).await).unwrap();
    let at = code.find("assets/").unwrap();
    let asset = code[at..].split(['"', '\'', '`']).next().unwrap();
    let r = get(&a, &format!("/explorer/{asset}"), &[(header::ACCEPT_ENCODING, "gzip, br")]).await;
    assert_eq!((head(&r, header::CONTENT_ENCODING), head(&r, header::VARY)), ("gzip", "accept-encoding"));
    assert!(head(&r, header::CACHE_CONTROL).contains("immutable"));
    assert_eq!(body(r).await[..2], [0x1f, 0x8b]);
    assert_eq!(get(&a, "/explorer/nothing.js", &[]).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn without_samples() {
    if !included() {
        return;
    }
    let a = app("no-samples", |c, _| c.samples = false).unwrap();
    let r = get(&a, "/explorer/main.js", &[]).await;
    assert!(head(&r, header::CONTENT_TYPE).starts_with("text/javascript"));
    assert!(r.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    let main = String::from_utf8(body(r).await).unwrap();
    assert!(main.contains("source: '../'") && !main.contains("samples"), "{main}");
    assert_eq!(get(&a, "/explorer/", &[]).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn off() {
    let a = app("off", |c, d| {
        c.explorer = Explorer::Off;
        std::fs::create_dir(d.join("explorer")).unwrap();
        std::fs::write(d.join("explorer/notes.txt"), "mine").unwrap();
    })
    .unwrap();
    assert_eq!(get(&a, "/", &[PAGE]).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(get(&a, "/explorer/main.js", &[]).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(body(get(&a, "/explorer/notes.txt", &[]).await).await, b"mine");
}

#[tokio::test]
async fn other() {
    let mut at = PathBuf::new();
    let a = app("dir", |c, d| {
        at = d.join("site");
        std::fs::create_dir(&at).unwrap();
        std::fs::write(at.join("index.html"), "<p>mine</p>").unwrap();
        c.explorer = Explorer::Dir(at.clone());
    })
    .unwrap();
    let r = get(&a, "/explorer/", &[]).await;
    assert_eq!(head(&r, header::CACHE_CONTROL), "no-cache");
    assert_eq!(body(r).await, b"<p>mine</p>");
    assert_eq!(get(&a, "/", &[PAGE]).await.status(), StatusCode::SEE_OTHER);
    // a change shows without a restart
    std::fs::write(at.join("index.html"), "<p>changed</p>").unwrap();
    assert_eq!(body(get(&a, "/explorer/", &[]).await).await, b"<p>changed</p>");
    assert_eq!(get(&a, "/explorer/nothing.js", &[]).await.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn over_the_built_in_one() {
    let a = app("over", |c, d| {
        let at = d.join("site");
        std::fs::create_dir(&at).unwrap();
        std::fs::write(at.join("main.js"), "// mine").unwrap();
        c.explorer = Explorer::Dir(at);
    });
    if !included() {
        assert!(a.err().unwrap().to_string().contains("built without"));
        return;
    }
    let a = a.unwrap();
    assert_eq!(body(get(&a, "/explorer/main.js", &[]).await).await, b"// mine");
    let r = get(&a, "/explorer/", &[]).await;
    assert!(r.headers().contains_key(header::CONTENT_SECURITY_POLICY));
    assert!(String::from_utf8(body(r).await).unwrap().contains("./main.js"));
    let code = String::from_utf8(body(get(&a, "/explorer/gulfo-explorer.js", &[]).await).await).unwrap();
    let asset = code[code.find("assets/").unwrap()..].split(['"', '\'', '`']).next().unwrap();
    let r = get(&a, &format!("/explorer/{asset}"), &[]).await;
    assert!(head(&r, header::CACHE_CONTROL).contains("immutable"));
    assert_eq!(get(&a, "/explorer/nothing.js", &[]).await.status(), StatusCode::NOT_FOUND);
}

#[test]
fn mistakes() {
    let e = app("empty", |c, d| c.explorer = Explorer::Dir(d.clone())).err().unwrap();
    assert!(e.to_string().contains("no main.js or index.html"), "{e}");
}
