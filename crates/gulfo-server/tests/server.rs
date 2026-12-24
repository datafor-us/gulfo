//! A server over synthetic data, read through the Rust client: every read must give the
//! same bits as reading the files directly.

#[path = "../../gulfo/tests/common/mod.rs"]
mod common;

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::{Dataset, Paths, Resolver};
use gulfo::analysis::remote::{RemoteDataset, Source};
use gulfo::data::NdArray;
use gulfo::protocol::{self, Client};
use gulfo::{Grids, HttpOptions, Library, LibraryOptions, Request};
use gulfo_browse::Browser;
use gulfo_browse::browser::Kind;
use gulfo_server::{Config, Server, serve};
use serde_json::{Map, Value, json};

const DOUBLE: &str = "gulfo_analysis: 1
title: Doubled
params:
  k: {type: float, default: 2.0}
inputs:
  v: {dataset: reg, array: v}
steps:
  - calculate: v * $k
outputs:
  doubled: {overview: mean}
";

const DIFF: &str = "gulfo_analysis: 1
title: Difference
params:
  a: {type: value, of: v.year}
  b: {type: value, of: v.year}
inputs:
  v: {dataset: reg, array: v}
steps:
  - calculate: \"v[year = $a] - v[year = $b]\"
outputs:
  difference: {}
";

/// The test data: a regular file, an irregular one referencing a grid file, a subset, and
/// library analyses, with a library.
fn data() -> &'static Path {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = common::scratch("server");
        common::write_regular(&d.join("reg.gulfo"), false);
        std::fs::copy(common::topo(), d.join("topo.grid.gulfo")).unwrap();
        common::write_irregular(&d.join("irr.gulfo"), "reference");
        common::write_irregular(&d.join("sub.gulfo"), "subset");
        std::fs::write(d.join("double.gulfo-analysis.yaml"), DOUBLE).unwrap();
        std::fs::write(d.join("diff.gulfo-analysis.yaml"), DIFF).unwrap();
        std::fs::create_dir_all(d.join("private")).unwrap();
        common::write_regular(&d.join("private/secret.gulfo"), false);
        gulfo::write_library(&d, &LibraryOptions { title: Some("Test".into()), ..LibraryOptions::default() }).unwrap();
        d
    })
}

/// Start a server on a free port: its URL.
fn start(root: &str, edit: impl FnOnce(&mut Config)) -> String {
    start_server(root, edit).0
}

/// Start a server on a free port: its URL, and the server.
fn start_server(root: &str, edit: impl FnOnce(&mut Config)) -> (String, Arc<Server>) {
    let mut cfg = Config::new(root);
    edit(&mut cfg);
    let server = Arc::new(Server::new(cfg).unwrap());
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let addr = l.local_addr().unwrap();
    let s = server.clone();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(l).unwrap();
            serve(s, l).await.unwrap();
        });
    });
    (format!("http://{addr}/"), server)
}

fn local_paths() -> Paths {
    let lib = Arc::new(Library::open(data()).unwrap());
    let grids = Arc::new(Grids::new(vec![lib.grid_source()]));
    Paths::new(data().to_path_buf(), grids, Some(lib))
}

fn remote_paths(url: &str) -> Paths {
    let lib = Arc::new(Library::open(url).unwrap());
    assert!(lib.server().unwrap().is_some(), "the library names the server");
    let grids = Arc::new(Grids::new(vec![]));
    Paths::new(PathBuf::new(), grids, Some(lib))
}

fn client(url: &str) -> Arc<Client> {
    Library::open(url).unwrap().server().unwrap().unwrap()
}

fn same(a: &NdArray, b: &NdArray, what: &str) {
    assert_eq!(a.shape, b.shape, "{what}: shape");
    assert_eq!(a.dtype(), b.dtype(), "{what}: dtype");
    assert!(a.data.bit_eq(&b.data), "{what}: values differ");
}

/// Selections of an array of `shape`: everything, every other position, reversed, single.
fn selections(shape: &[usize]) -> Vec<Vec<Vec<usize>>> {
    let all: Vec<Vec<usize>> = shape.iter().map(|&n| (0..n).collect()).collect();
    let strided: Vec<Vec<usize>> = shape.iter().map(|&n| (0..n).step_by(2).collect()).collect();
    let reversed: Vec<Vec<usize>> = shape.iter().map(|&n| (0..n).rev().take(7).collect()).collect();
    let single: Vec<Vec<usize>> = shape.iter().map(|&n| vec![n / 2]).collect();
    vec![all, strided, reversed, single]
}

fn compare(local: &dyn Dataset, remote: &dyn Dataset, what: &str) {
    assert_eq!(local.array_names(), remote.array_names(), "{what}");
    assert_eq!(local.attrs(), remote.attrs(), "{what}: attrs");
    assert_eq!(local.identity(), remote.identity(), "{what}: identity");
    for name in local.array_names() {
        let (l, r) = (local.schema(&name).unwrap(), remote.schema(&name).unwrap());
        let what = format!("{what}/{name}");
        assert_eq!((l.dtype, l.levels, &l.chunks, &l.attrs, &l.overview), (r.dtype, r.levels, &r.chunks, &r.attrs, &r.overview), "{what}");
        assert_eq!(l.fill.map(|f| f.to_json()), r.fill.map(|f| f.to_json()), "{what}: fill");
        assert_eq!(l.grid.fingerprint(), r.grid.fingerprint(), "{what}: grid");
        assert_eq!(l.grid.kind(), r.grid.kind(), "{what}: grid kind");
        assert_eq!(gulfo::table::encode(&l.catalog, None).unwrap(), gulfo::table::encode(&r.catalog, None).unwrap(), "{what}: catalog");
        assert_eq!(l.axes.len(), r.axes.len());
        for (a, b) in l.axes.iter().zip(&r.axes) {
            assert_eq!((&a.name, a.sorted, &a.dtype, &a.attrs), (&b.name, b.sorted, &b.dtype, &b.attrs), "{what}: axis");
            assert!(a.values.values == b.values.values, "{what}: axis values");
        }
        for level in 0..=l.levels {
            assert_eq!(l.shape(level), r.shape(level));
            for (i, idx) in selections(&l.shape(level)).iter().enumerate() {
                let a = local.read(&name, idx, level).unwrap();
                let b = remote.read(&name, idx, level).unwrap();
                same(&a, &b, &format!("{what} level {level} selection {i}"));
            }
        }
    }
}

#[test]
fn remote_reads_match_local_reads() {
    let url = start(data().to_str().unwrap(), |_| {});
    let (local, remote) = (local_paths(), remote_paths(&url));
    for id in ["reg", "irr", "sub", "double"] {
        compare(&*local.dataset(id).unwrap(), &*remote.dataset(id).unwrap(), id);
    }
    // a template, with parameters
    let params: Map<String, Value> = json!({"a": 2040, "b": 2020}).as_object().unwrap().clone();
    let l = local.analysis_by_id("diff", &params).unwrap();
    let r = RemoteDataset::open(client(&url), Source::Analysis(json!({"id": "diff", "params": params})), &remote.grids).unwrap();
    compare(&l, &r, "diff");
    // analyses: both preferences, at every level
    let l = local.analysis_by_id("double", &Map::new()).unwrap();
    let r = RemoteDataset::open(client(&url), Source::Analysis(json!({"id": "double"})), &remote.grids).unwrap();
    let s = l.schema("doubled").unwrap();
    for level in 0..=s.levels {
        for prefer in [Prefer::Speed, Prefer::Exact] {
            let idx = &selections(&s.shape(level))[1];
            let a = l.read_with("doubled", idx, level, prefer).unwrap();
            let b = r.read_with("doubled", idx, level, Some(prefer)).unwrap();
            same(&a, &b, &format!("double level {level} {prefer:?}"));
            assert_eq!(l.is_exact("doubled", level, prefer).unwrap(), r.is_exact("doubled", level, prefer).unwrap());
        }
    }
}

#[test]
fn large_reads_are_split() {
    let url = start(data().to_str().unwrap(), |c| c.max_elements = 1000);
    let (local, remote) = (local_paths(), remote_paths(&url));
    for id in ["reg", "irr"] {
        let (l, r) = (local.dataset(id).unwrap(), remote.dataset(id).unwrap());
        for name in l.array_names() {
            let idx: Vec<Vec<usize>> = l.schema(&name).unwrap().shape(0).iter().map(|&n| (0..n).collect()).collect();
            same(&l.read(&name, &idx, 0).unwrap(), &r.read(&name, &idx, 0).unwrap(), &format!("{id}/{name}"));
        }
    }
    // the server refuses a read over the limit
    let c = client(&url);
    let e = c.get(&format!("read?{}", protocol::query(&[("id", "reg"), ("array", "n"), ("idx", "*;*;*")]))).unwrap_err();
    assert!(e.to_string().contains("limit"), "{e}");
}

#[test]
fn long_selections_are_posted() {
    let url = start(data().to_str().unwrap(), |_| {});
    let (local, remote) = (local_paths(), remote_paths(&url));
    let (l, r) = (local.dataset("reg").unwrap(), remote.dataset("reg").unwrap());
    // scattered positions don't compress to runs, so the URL is long
    let idx = vec![vec![0, 2], vec![1, 3], (0..300).rev().chain((0..300).step_by(2)).collect(), (0..200).rev().collect()];
    assert!(protocol::format_positions(&idx).len() > protocol::MAX_URL);
    same(&l.read("v", &idx, 0).unwrap(), &r.read("v", &idx, 0).unwrap(), "posted read");
}

#[test]
fn browser_uses_the_server() {
    let url = start(data().to_str().unwrap(), |_| {});
    let local = Browser::open(data().join("gulfo-library.json"), HttpOptions::default()).unwrap();
    let remote = Browser::open(&url, HttpOptions::default()).unwrap();
    assert_eq!(local.datasets(), remote.datasets());
    for id in ["reg", "irr", "double"] {
        let t = remote.target(id).unwrap();
        assert!(matches!(t.kind, Kind::Remote(_)), "{id} is read through the server");
        let req = json!({"dataset": id});
        let (a, mut b) = (local.state(&req).unwrap(), remote.state(&req).unwrap());
        // only a server draws maps
        let maps = b.as_object_mut().unwrap().remove("maps");
        assert_eq!(maps.is_some(), cfg!(feature = "ows"));
        assert_eq!(a, b, "{id}: state");
        let read = &a["read"];
        let sc = t.schema(read["array"].as_str().unwrap()).unwrap();
        let spatial: Vec<Vec<usize>> = sc.grid.spatial_shape(0).iter().map(|&n| (0..n).step_by(3).collect()).collect();
        same(
            &local.read(read, spatial.clone(), 0, Prefer::Exact).unwrap(),
            &remote.read(read, spatial, 0, Prefer::Exact).unwrap(),
            &format!("{id}: browser read"),
        );
    }
    // with direct reads, the files are read as before
    let direct = Browser::open(&url, HttpOptions { direct: true, ..HttpOptions::default() }).unwrap();
    assert!(matches!(direct.target("reg").unwrap().kind, Kind::File(_)));
}

const CUSTOM: &str = "gulfo_analysis: 1
inputs:
  v: {dataset: reg, array: v}
steps:
  - calculate: v + 1
outputs:
  plus: {}
";

#[test]
fn custom_analyses_run_on_the_server_when_allowed() {
    let lib = data().join("gulfo-library.json");
    let local = Browser::from_analysis(CUSTOM, false, data().to_path_buf(), Some(&lib), "plus", HttpOptions::default()).unwrap();
    let read = json!({"dataset": "plus", "array": "plus", "entry": 1, "positions": [2]});
    let spatial = vec![(0..300).collect::<Vec<_>>(), (0..200).collect()];
    let want = local.read(&read, spatial.clone(), 0, Prefer::Exact).unwrap();
    for allowed in [true, false] {
        let url = start(data().to_str().unwrap(), |c| c.custom_analyses = allowed);
        let lib = PathBuf::from(format!("{url}gulfo-library.json"));
        let b = Browser::from_analysis(CUSTOM, false, PathBuf::new(), Some(&lib), "plus", HttpOptions::default()).unwrap();
        let t = b.target("plus").unwrap();
        assert_eq!(matches!(t.kind, Kind::Remote(_)), allowed, "pushed to the server: {allowed}");
        same(&want, &b.read(&read, spatial.clone(), 0, Prefer::Exact).unwrap(), "custom analysis");
        if !allowed {
            let e = client(&url).post("analyses", &json!({"doc": CUSTOM})).unwrap_err();
            assert!(e.to_string().contains("library analyses only"), "{e}");
        }
    }
}

#[test]
fn custom_analyses_stay_inside_the_root() {
    let root = data().join("private");
    let url = start(root.to_str().unwrap(), |_| {});
    let c = client(&url);
    let doc = |href: &str| format!("gulfo_analysis: 1\ninputs:\n  v: {{href: \"{href}\", array: v}}\noutputs:\n  v: {{}}\n");
    // inside: fine
    c.post("analyses", &json!({"doc": doc("secret.gulfo")})).unwrap();
    for bad in ["../reg.gulfo", &data().join("reg.gulfo").to_string_lossy(), "/etc/passwd"] {
        let e = c.post("analyses", &json!({"doc": doc(bad)})).unwrap_err();
        assert!(e.to_string().contains("outside the root"), "{bad}: {e}");
        if bad.starts_with("..") {
            assert!(!e.to_string().contains(&*data().to_string_lossy()), "the message hides the root: {e}");
        }
    }
    // paths through the API stay inside too
    let e = c.get("dataset?path=..%2Freg.gulfo").unwrap_err();
    assert!(e.to_string().contains("SPEC"), "{e}");
}

#[test]
fn dropped_analyses_are_posted_again() {
    let url = start(data().to_str().unwrap(), |c| c.analysis_cache = 1);
    let remote = remote_paths(&url);
    let p = |a: i64, b: i64| json!({"id": "diff", "params": {"a": a, "b": b}});
    let r1 = RemoteDataset::open(client(&url), Source::Analysis(p(2040, 2020)), &remote.grids).unwrap();
    let r2 = RemoteDataset::open(client(&url), Source::Analysis(p(2030, 2020)), &remote.grids).unwrap();
    let idx = vec![vec![0], vec![100], vec![50]];
    let local = local_paths();
    for (r, (a, b)) in [(&r1, (2040, 2020)), (&r2, (2030, 2020)), (&r1, (2040, 2020))] {
        let params = p(a, b)["params"].as_object().unwrap().clone();
        let l = local.analysis_by_id("diff", &params).unwrap();
        same(&l.read_positions("difference", &idx, 0).unwrap(), &r.read("difference", &idx, 0).unwrap(), "after eviction");
    }
}

#[test]
fn time_limits_and_errors() {
    let url = start(data().to_str().unwrap(), |c| c.timeout = std::time::Duration::from_nanos(1));
    let e = client(&url).get(&format!("read?{}", protocol::query(&[("id", "reg"), ("array", "n"), ("idx", "0;0;0")]))).unwrap_err();
    assert!(matches!(e, gulfo::Error::Timeout(_)), "{e}");

    let url = start(data().to_str().unwrap(), |_| {});
    let c = client(&url);
    let e = c.get("dataset?id=nope").unwrap_err();
    assert!(matches!(&e, gulfo::Error::Io(x) if x.kind() == std::io::ErrorKind::NotFound), "{e}");
    let e = c.get(&format!("read?{}", protocol::query(&[("id", "reg"), ("array", "n"), ("idx", "0;0;999")]))).unwrap_err();
    assert!(matches!(e, gulfo::Error::Value(_)), "{e}");
    let e = c.get("read?analysis=a-gone&array=x&idx=0").unwrap_err();
    assert!(e.to_string().contains("post it again"), "{e}");
}

/// A plain HTTP GET through Gulfo's own client: status, Content-Type-less body, and the
/// `Access-Control-Allow-Origin` echo is checked by its presence in a preflight-free GET.
fn get(url: &str) -> (u16, Vec<u8>) {
    let t = gulfo::transport_for(&HttpOptions::default()).unwrap();
    let r = t.fetch(&[Request::get(url, None)]).pop().unwrap().unwrap();
    (r.status, r.body)
}

#[test]
fn files_and_library() {
    let url = start(data().to_str().unwrap(), |_| {});
    let (status, body) = get(&format!("{url}reg.gulfo"));
    assert_eq!(status, 200);
    assert_eq!(body, std::fs::read(data().join("reg.gulfo")).unwrap(), "files are served as they are");
    // a tail longer than the file is the whole file (RFC 9110 §14.1.2), not 416
    let t = gulfo::transport_for(&HttpOptions::default()).unwrap();
    let n = body.len();
    for (range, want) in [(format!("bytes=-{}", n + 1000), 0..n), ("bytes=-10".into(), n - 10..n), ("bytes=0-3".into(), 0..4)] {
        let r = t.fetch(&[Request::get(format!("{url}reg.gulfo"), Some(range.clone()))]).pop().unwrap().unwrap();
        assert_eq!((r.status, &r.body[..]), (206, &body[want]), "{range}");
    }
    let (_, body) = get(&format!("{url}gulfo-library.json"));
    let lib: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(lib["server"]["gulfo_server"], 1);
    assert_eq!(lib["title"], "Test");
    let d: Value = serde_json::from_slice(&get(&format!("{url}api/v1/")).1).unwrap();
    assert_eq!(d["title"], "Test");

    let url = start(data().to_str().unwrap(), |c| c.files = false);
    assert_eq!(get(&format!("{url}reg.gulfo")).0, 404);
    assert_eq!(get(&format!("{url}gulfo-library.json")).0, 200);
    // reads still work through the API
    let remote = remote_paths(&url);
    remote.dataset("reg").unwrap().read("n", &[vec![0], vec![1], vec![2]], 0).unwrap();
}

#[test]
fn a_directory_without_a_library() {
    let url = start(data().join("private").to_str().unwrap(), |_| {});
    let remote = remote_paths(&url);
    let local = gulfo::File::open(data().join("private/secret.gulfo"), &Grids::none()).unwrap();
    compare(&local, &*remote.dataset("secret").unwrap(), "secret");
}

#[test]
fn an_upstream_root() {
    // the server reads another server's files
    let files = start(data().to_str().unwrap(), |_| {});
    let url = start(&files, |_| {});
    let (local, remote) = (local_paths(), remote_paths(&url));
    for id in ["reg", "irr", "sub"] {
        compare(&*local.dataset(id).unwrap(), &*remote.dataset(id).unwrap(), &format!("{id} upstream"));
    }
    // files redirect upstream
    let (status, body) = get(&format!("{url}reg.gulfo"));
    assert_eq!((status, body.len() as u64), (200, std::fs::metadata(data().join("reg.gulfo")).unwrap().len()));
}

#[test]
fn cross_origin_reads() {
    use std::io::{Read, Write};
    let headers = |url: &str, origin: &str| {
        let addr = url.trim_start_matches("http://").trim_end_matches('/');
        let mut s = std::net::TcpStream::connect(addr).unwrap();
        write!(s, "GET /api/v1/datasets HTTP/1.1\r\nHost: {addr}\r\nOrigin: {origin}\r\nConnection: close\r\n\r\n").unwrap();
        let mut r = String::new();
        s.read_to_string(&mut r).unwrap();
        r[..r.find("\r\n\r\n").unwrap()].to_ascii_lowercase()
    };
    let url = start(data().to_str().unwrap(), |c| c.cors_origins = vec!["https://app.example".into()]);
    assert!(headers(&url, "https://app.example").contains("access-control-allow-origin: https://app.example"));
    assert!(!headers(&url, "https://other.example").contains("access-control-allow-origin"));
    let url = start(data().to_str().unwrap(), |_| {});
    assert!(!headers(&url, "https://app.example").contains("access-control-allow-origin"));
}

/// Gulfo's own client, keeping the reads it sends.
struct Counting {
    inner: Arc<dyn gulfo::Transport>,
    reads: std::sync::Mutex<Vec<String>>,
    deltas: std::sync::atomic::AtomicUsize,
}

impl gulfo::Transport for Counting {
    fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<gulfo::Response>> {
        let mut r = self.reads.lock().unwrap();
        for q in requests.iter().filter(|q| q.url.contains("/read")) {
            r.push(q.body.as_ref().map(|b| String::from_utf8_lossy(b).into_owned()).unwrap_or_else(|| q.url.clone()));
        }
        drop(r);
        let out = self.inner.fetch(requests);
        for (q, a) in requests.iter().zip(&out) {
            if let (true, Ok(a)) = (q.url.contains("/read"), a)
                && protocol::read_array_frame(&a.body).is_ok_and(|(_, h)| h["delta"] == true)
            {
                self.deltas.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        }
        out
    }
}

#[test]
fn stepping_along_an_axis() {
    let url = start(data().to_str().unwrap(), |_| {});
    let counting = Arc::new(Counting {
        inner: gulfo::transport_for(&HttpOptions::default()).unwrap(),
        reads: Default::default(),
        deltas: Default::default(),
    });
    let http = HttpOptions { transport: Some(counting.clone()), ..HttpOptions::default() };
    let lib = Arc::new(Library::open_with(&url, &http).unwrap());
    let remote = Paths::new(PathBuf::new(), Arc::new(Grids::new(vec![])), Some(lib));
    let local = local_paths();
    let (l, r) = (local.dataset("reg").unwrap(), remote.dataset("reg").unwrap());
    // a window of each year in turn, and back: each after the first is sent with a base
    let at = |y: usize| vec![vec![0, 1, 2], vec![y], (40..240).collect(), (10..190).collect()];
    for y in [0, 1, 2, 3, 2, 1] {
        same(&l.read("v", &at(y), 0).unwrap(), &r.read("v", &at(y), 0).unwrap(), &format!("year {y}"));
    }
    let sent = counting.reads.lock().unwrap().clone();
    assert_eq!(sent.len(), 4, "years read again come from the cache: {sent:?}");
    assert!(!sent[0].contains("base") && sent[1..].iter().all(|s| s.contains("base")), "{sent:?}");
    // noise that changes in few cells from year to year: the server sends differences
    let d = common::scratch("server-steps");
    write_steps(&d.join("steps.gulfo"));
    gulfo::write_library(&d, &LibraryOptions::default()).unwrap();
    let steps = start(d.to_str().unwrap(), |_| {});
    let lib = Arc::new(Library::open_with(&steps, &http).unwrap());
    let r = Paths::new(PathBuf::new(), Arc::new(Grids::new(vec![])), Some(lib)).dataset("steps").unwrap();
    let l = gulfo::File::open(d.join("steps.gulfo"), &Grids::none()).unwrap();
    let at = |y: usize| vec![vec![0], vec![y], (0..100).collect(), (0..100).collect()];
    for y in 0..6 {
        same(&l.read("x", &at(y), 0).unwrap(), &r.read("x", &at(y), 0).unwrap(), &format!("steps year {y}"));
    }
    assert_eq!(counting.deltas.load(std::sync::atomic::Ordering::Relaxed), 5);
    // the server answers with a difference when it is smaller: here, from equal values
    let c = client(&url);
    let q = |base: &str| protocol::query(&[("id", "reg"), ("array", "v"), ("idx", "*;1;*;*"), ("base", base)]);
    let (_, h) = protocol::read_array_frame(&c.get(&format!("read?{}", q("*;1;*;*"))).unwrap()).unwrap();
    assert_eq!(h["delta"], true);
    let e = c.get(&format!("read?{}", q("*;1-2;*;*"))).unwrap_err();
    assert!(e.to_string().contains("shape"), "{e}");
}

/// One array of noise over six years, each changing a twentieth of the cells, as integers
/// and as floats.
fn write_steps(p: &Path) {
    use gulfo::data::{DType, Data};
    use gulfo::{ArraySpec, NewGrid, RegularGrid};
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 1000.0, 0.0, -10.0], (100, 100), None, None).unwrap();
    let mut f = gulfo::File::create(p, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array(
        "x",
        ArraySpec::new(DType::Float32, &[1, 6, 100, 100]).axis("year", common::ints("year", &(0..6).collect::<Vec<_>>()), None),
    )
    .unwrap();
    let mut s = 12345u64;
    let mut rnd = move || {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        s
    };
    let mut cur: Vec<f32> = (0..10000).map(|_| (rnd() % 100_000) as f32 / 7.0).collect();
    let mut out = Vec::new();
    for _ in 0..6 {
        out.extend_from_slice(&cur);
        for _ in 0..500 {
            let i = (rnd() % 10000) as usize;
            cur[i] += 1.0;
        }
    }
    let data = NdArray::new(vec![1, 6, 100, 100], Data::Float32(out)).unwrap();
    f.array_mut("x").unwrap().append(&common::table(vec![common::ints("id", &[1])]), Some(&data)).unwrap();
    f.close().unwrap();
}

/// A file whose one array `x` is `c` plus the same noise each year, written beside `p` and moved there, as a
/// tool replacing a file would.
fn write_const(p: &Path, c: f32) {
    use gulfo::data::{DType, Data};
    use gulfo::{ArraySpec, NewGrid, RegularGrid};
    let tmp = p.with_extension("tmp");
    let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, 100.0, 0.0, -10.0], (10, 10), None, None).unwrap();
    let mut f = gulfo::File::create(&tmp, NewGrid::Regular(g), json!({}), false).unwrap();
    f.create_array("x", ArraySpec::new(DType::Float32, &[1, 3, 10, 10]).axis("year", common::ints("year", &[0, 1, 2]), None)).unwrap();
    let mut s = 99u64;
    let noise: Vec<f32> = (0..100)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            (s % 1_000_000) as f32 / 1000.0
        })
        .collect();
    let data = NdArray::new(vec![1, 3, 10, 10], Data::Float32((0..300).map(|i| c + noise[i % 100]).collect())).unwrap();
    f.array_mut("x").unwrap().append(&common::table(vec![common::ints("id", &[1])]), Some(&data)).unwrap();
    f.close().unwrap();
    std::fs::rename(&tmp, p).unwrap();
}

/// A GET's status and headers (lowercase).
fn head(url: &str, path: &str, headers: &str) -> (u16, String) {
    use std::io::{Read, Write};
    let addr = url.trim_start_matches("http://").trim_end_matches('/');
    let mut s = std::net::TcpStream::connect(addr).unwrap();
    write!(s, "GET /{path} HTTP/1.1\r\nHost: {addr}\r\n{headers}Connection: close\r\n\r\n").unwrap();
    let mut r = Vec::new();
    s.read_to_end(&mut r).unwrap();
    let r = String::from_utf8_lossy(&r);
    let h = r[..r.find("\r\n\r\n").unwrap()].to_ascii_lowercase();
    (h[9..12].parse().unwrap(), h)
}

fn etag(h: &str) -> String {
    h.lines().find_map(|l| l.strip_prefix("etag: ")).unwrap().trim().to_string()
}

#[test]
fn files_that_change() {
    let d = common::scratch("server-fresh");
    write_const(&d.join("k.gulfo"), 1.0);
    gulfo::write_library(&d, &LibraryOptions::default()).unwrap();
    let (url, server) = start_server(d.to_str().unwrap(), |_| {});
    let rev0 = server.revision();
    assert!(!server.refresh().unwrap(), "nothing changed");
    let lib: Value = serde_json::from_slice(&get(&format!("{url}gulfo-library.json")).1).unwrap();
    assert_eq!(lib["server"]["revision"], rev0.as_str());

    // GET answers are tagged with the revision, and not sent again while it holds
    let (status, h) = head(&url, "api/v1/datasets", "");
    assert_eq!(status, 200);
    assert!(h.contains("cache-control: no-cache"), "{h}");
    let tag = etag(&h);
    assert_eq!(tag, format!("w/\"{rev0}\""));
    let tag = format!("W/\"{rev0}\"");
    assert_eq!(head(&url, "api/v1/datasets", &format!("If-None-Match: {tag}\r\n")).0, 304);
    assert_eq!(head(&url, "gulfo-library.json", &format!("If-None-Match: {tag}\r\n")).0, 304);

    let r = remote_paths(&url).dataset("k").unwrap();
    let at = |y: usize| vec![vec![0], vec![y], (0..10).collect(), (0..10).collect()];
    let base = gulfo::File::open(d.join("k.gulfo"), &Grids::none()).unwrap().read("x", &at(0), 0).unwrap();
    let all = |a: &NdArray, v: f64| (0..a.len()).all(|i| (a.data.get_f64(i) - (base.data.get_f64(i) - 1.0 + v)).abs() < 1e-3);
    assert!(all(&r.read("x", &at(0), 0).unwrap(), 1.0));
    let c = client(&url);
    let doc = "gulfo_analysis: 1\ninputs:\n  k: {dataset: k, array: x}\nsteps:\n  - calculate: k * 2\noutputs:\n  twice: {}\n";
    let handle = c.post_json("analyses", &json!({"doc": doc, "format": "yaml"})).unwrap()["handle"].as_str().unwrap().to_string();

    // the file is replaced
    write_const(&d.join("k.gulfo"), 2.0);
    assert!(server.refresh().unwrap());
    let rev1 = server.revision();
    assert_ne!(rev1, rev0);
    assert!(!server.refresh().unwrap());
    assert_eq!(head(&url, "api/v1/datasets", &format!("If-None-Match: {tag}\r\n")).0, 200);
    let e = c.get(&format!("read?analysis={handle}&array=twice&idx=0;0;0;0")).unwrap_err();
    assert!(e.to_string().contains("post it again"), "analyses are built again: {e}");

    // a read kept by the client is given again for a while; the next read it sends learns
    // of the new files (its base is from the old ones, so the server ignores it), and the
    // kept reads go
    assert!(all(&r.read("x", &at(0), 0).unwrap(), 1.0), "kept");
    assert!(all(&r.read("x", &at(1), 0).unwrap(), 2.0));
    assert!(all(&r.read("x", &at(0), 0).unwrap(), 2.0));

    // a base from other files than these is ignored
    let q = |rev: &str| protocol::query(&[("id", "k"), ("array", "x"), ("idx", "0;1;*;*"), ("base", "0;2;*;*"), ("rev", rev)]);
    let (_, h) = protocol::read_array_frame(&c.get(&format!("read?{}", q(&rev1))).unwrap()).unwrap();
    assert_eq!((&h["delta"], &h["revision"]), (&json!(true), &json!(rev1)));
    let (_, h) = protocol::read_array_frame(&c.get(&format!("read?{}", q(&rev0))).unwrap()).unwrap();
    assert_eq!(h.get("delta"), None);

    // files that can't be read: the server keeps what it had, and doesn't try them again
    // until they change once more
    let record = std::fs::read(d.join("gulfo-library.json")).unwrap();
    std::fs::write(d.join("gulfo-library.json"), b"{not json").unwrap();
    assert!(server.refresh().is_err());
    assert!(!server.refresh().unwrap());
    assert_eq!(server.revision(), rev1);
    assert!(all(&r.read("x", &at(2), 0).unwrap(), 2.0));
    std::fs::write(d.join("gulfo-library.json"), &record).unwrap();
    assert!(server.refresh().unwrap());

    // a server watching its files, and one reading another server's
    let (watching, w) = start_server(d.to_str().unwrap(), |c| c.watch = std::time::Duration::from_millis(50));
    let (_, upstream) = start_server(&url, |_| {});
    let (wrev, urev) = (w.revision(), upstream.revision());
    write_const(&d.join("k.gulfo"), 3.0);
    let t = std::time::Instant::now();
    while w.revision() == wrev {
        assert!(t.elapsed().as_secs() < 10, "the watcher noticed");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let r = remote_paths(&watching).dataset("k").unwrap();
    assert!(all(&r.read("x", &at(0), 0).unwrap(), 3.0));
    assert!(upstream.refresh().unwrap());
    assert_ne!(upstream.revision(), urev);
    assert!(!upstream.refresh().unwrap());
}
