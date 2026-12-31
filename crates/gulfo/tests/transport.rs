//! Reading URLs through a transport the host provides (here, files served from memory).

mod common;

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use common::*;
use gulfo::{File, HttpOptions, Request, Response, Transport};
use serde_json::json;

/// Serves files from memory, like a server that supports ranges, and logs the batches.
#[derive(Default)]
struct Memory {
    files: HashMap<String, Vec<u8>>,
    batches: Mutex<Vec<Vec<Request>>>,
    /// Answer a suffix range longer than the file with 416 (as npm's `serve` does), with
    /// `Content-Range: bytes */size` if `Some(true)`, without it if `Some(false)`.
    refuse_long_suffix: Option<bool>,
}

impl Transport for Memory {
    fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
        self.batches.lock().unwrap().push(requests.to_vec());
        requests
            .iter()
            .map(|r| {
                let Some(data) = self.files.get(&r.url) else {
                    return Ok(Response { status: 404, ..Response::default() });
                };
                let n = data.len() as u64;
                let Some(range) = &r.range else {
                    return Ok(Response { status: 200, content_range: None, body: data.clone() });
                };
                let spec = range.strip_prefix("bytes=").expect("a byte range");
                if let (Some(with_size), Some(k)) = (self.refuse_long_suffix, spec.strip_prefix('-'))
                    && k.parse::<u64>().unwrap() > n
                {
                    return Ok(Response { status: 416, content_range: with_size.then(|| format!("bytes */{n}")), body: vec![] });
                }
                let (a, b) = match spec.split_once('-').unwrap() {
                    ("", k) => (n.saturating_sub(k.parse().unwrap()), n - 1),
                    (a, b) => (a.parse().unwrap(), b.parse::<u64>().unwrap().min(n - 1)),
                };
                Ok(Response {
                    status: 206,
                    content_range: Some(format!("bytes {a}-{b}/{n}")),
                    body: data[a as usize..=b as usize].to_vec(),
                })
            })
            .collect()
    }
}

#[test]
fn reads_through_a_transport() {
    let dir = scratch("transport");
    let p = dir.join("r.gulfo");
    write_regular(&p, false);
    let url = "https://data.example/r.gulfo";
    let mem = Arc::new(Memory { files: HashMap::from([(url.to_string(), std::fs::read(&p).unwrap())]), ..Memory::default() });
    // a small tail and no merging, so reads take several requests
    let http = HttpOptions { transport: Some(mem.clone()), tail: 4096, gap: 0, ..HttpOptions::default() };
    let local = File::open(&p, &grids()).unwrap();
    let remote = File::open_with(url, &grids(), &http).unwrap();
    for a in &local.arrays {
        let b = remote.array(&a.name).unwrap();
        for lv in 0..=a.levels {
            assert_eq!(a.read(lv).unwrap().data.to_le_bytes(), b.read(lv).unwrap().data.to_le_bytes(), "{} {lv}", a.name);
        }
    }
    let batches = mem.batches.lock().unwrap();
    assert_eq!(batches[0], vec![Request::get(url, Some("bytes=-4096".into()))]);
    // chunk reads arrive as batches of several ranges
    assert!(batches.iter().any(|b| b.len() > 1));
    assert!(batches.iter().flatten().all(|r| r.url == url));
    drop(batches);

    // statuses are checked by Gulfo: a 404 is "not found"
    let e = File::open_with("https://data.example/missing.gulfo", &grids(), &http).err().unwrap();
    assert!(e.to_string().contains("HTTP 404"), "{e}");
}

#[test]
fn transport_errors_and_short_answers() {
    struct Failing(bool);
    impl Transport for Failing {
        fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
            if self.0 {
                vec![] // the wrong number of responses
            } else {
                requests.iter().map(|_| Err(std::io::Error::other("no route to host").into())).collect()
            }
        }
    }
    for (short, msg) in [(false, "no route to host"), (true, "0 responses to 1 requests")] {
        let http = HttpOptions { transport: Some(Arc::new(Failing(short))), ..HttpOptions::default() };
        let e = File::open_with("https://data.example/r.gulfo", &grids(), &http).err().unwrap();
        assert!(e.to_string().contains(msg), "{e}");
    }
    // a library's JSON is read through the transport too
    let lib = json!({"gulfo_library": 1, "datasets": []}).to_string().into_bytes();
    let url = "https://data.example/lib/gulfo-library.json";
    let mem = Arc::new(Memory { files: HashMap::from([(url.to_string(), lib)]), ..Memory::default() });
    let http = HttpOptions { transport: Some(mem.clone()), ..HttpOptions::default() };
    gulfo::Library::open_with(url, &http).unwrap();
    assert_eq!(mem.batches.lock().unwrap()[0], vec![Request::get(url, None)]);
}

#[test]
fn servers_refusing_long_suffix_ranges() {
    let dir = scratch("transport_suffix");
    let p = dir.join("r.gulfo");
    write_regular(&p, false);
    let url = "https://data.example/r.gulfo";
    let bytes = std::fs::read(&p).unwrap();
    let n = bytes.len();
    let local = File::open(&p, &grids()).unwrap();
    for with_size in [true, false] {
        let mem = Arc::new(Memory {
            files: HashMap::from([(url.to_string(), bytes.clone())]),
            refuse_long_suffix: Some(with_size),
            ..Memory::default()
        });
        // the default tail (1 MiB) is longer than the file
        let http = HttpOptions { transport: Some(mem.clone()), ..HttpOptions::default() };
        let remote = File::open_with(url, &grids(), &http).unwrap();
        for a in &local.arrays {
            let b = remote.array(&a.name).unwrap();
            assert_eq!(a.read(0).unwrap().data.to_le_bytes(), b.read(0).unwrap().data.to_le_bytes());
        }
        let batches = mem.batches.lock().unwrap();
        let retry = if with_size { format!("bytes=0-{}", n - 1) } else { format!("bytes=0-{}", http.tail - 1) };
        assert_eq!(batches[1], vec![Request::get(url, Some(retry))]);
    }
}

#[cfg(feature = "analysis")]
mod pending {
    use super::*;
    use gulfo::Grids;
    use gulfo::analysis::{doc, plan};
    use gulfo::array::ArraySpec;
    use gulfo::data::{DType, Data, NdArray};
    use gulfo::file::NewGrid;
    use gulfo::grid::RegularGrid;
    use serde_json::Map;

    /// Has no response to a request until it's called again, as in a web page.
    struct Later {
        mem: Memory,
        have: Mutex<HashMap<(String, Option<String>), Response>>,
        missing: Mutex<Vec<Request>>,
    }

    impl Transport for Later {
        fn fetch(&self, requests: &[Request]) -> Vec<gulfo::Result<Response>> {
            let have = self.have.lock().unwrap();
            requests
                .iter()
                .map(|r| {
                    have.get(&(r.url.clone(), r.range.clone())).cloned().ok_or_else(|| {
                        self.missing.lock().unwrap().push(r.clone());
                        std::io::Error::from(std::io::ErrorKind::WouldBlock).into()
                    })
                })
                .collect()
        }
    }

    impl Later {
        /// `f`, called until it has what it asks for, and how often that took.
        fn run<T>(&self, f: impl Fn() -> gulfo::Result<T>) -> (T, usize) {
            for n in 1.. {
                let out = f();
                let missing = std::mem::take(&mut *self.missing.lock().unwrap());
                if missing.is_empty() {
                    return (out.unwrap(), n);
                }
                assert!(out.is_err(), "a result without {missing:?}");
                for (r, a) in missing.iter().zip(self.mem.fetch(&missing)) {
                    self.have.lock().unwrap().insert((r.url.clone(), r.range.clone()), a.unwrap());
                }
            }
            unreachable!()
        }
    }

    /// Reads go on past what is pending, so that a few calls find all that they need.
    #[test]
    fn pending_responses() {
        const S: usize = 64;
        let dir = scratch("transport_pending");
        let g = RegularGrid::new("EPSG:32615", [0.0, 10.0, 0.0, S as f64 * 10.0, 0.0, -10.0], (S, S), None, None).unwrap();
        let mut f = File::create(dir.join("p.gulfo"), NewGrid::Regular(g), json!({}), false).unwrap();
        for (name, k) in [("u", 7919), ("v", 104_729), ("w", 1_299_709)] {
            // 2 entries x 4 years of 16 chunks each
            f.create_array(
                name,
                ArraySpec::new(DType::Int32, &[1, 1, 16, 16]).axis("year", ints("year", &[2030, 2040, 2050, 2060]), Some(true)),
            )
            .unwrap();
            let v: Vec<i32> = (0..2 * 4 * S as i32 * S as i32).map(|i| i.wrapping_mul(k) % 100_003).collect();
            let cat = table(vec![strings("scenario", &["a", "b"])]);
            f.array_mut(name).unwrap().append(&cat, Some(&NdArray::new(vec![2, 4, S, S], Data::Int32(v)).unwrap())).unwrap();
        }
        f.close().unwrap();
        let doc = "gulfo_analysis: 1
inputs:
  u: {href: p.gulfo, array: u}
  v: {href: p.gulfo, array: v}
  w: {href: p.gulfo, array: w}
steps:
  - calculate: u - v[year = 2030] + w[scenario = 'a']
  - reduce: {axis: year, aggregate: max}
outputs:
  out: {}";
        let build = |base: &str, http: HttpOptions| {
            let paths = plan::Paths::new(base.into(), Arc::new(Grids::none()), None).with_http(http);
            plan::build(doc::parse(doc, false)?, &paths, &Map::new())
        };
        let want = build(dir.to_str().unwrap(), HttpOptions::default()).unwrap().read("out", 0).unwrap();

        let url = "https://data.example/p.gulfo";
        let later = Arc::new(Later {
            mem: Memory { files: HashMap::from([(url.to_string(), std::fs::read(dir.join("p.gulfo")).unwrap())]), ..Memory::default() },
            have: Mutex::default(),
            missing: Mutex::default(),
        });
        // no merging, and no more of the file than its index
        let http = HttpOptions { transport: Some(later.clone()), tail: 4096, gap: 0, ..HttpOptions::default() };
        let (a, _) = later.run(|| build("https://data.example", http.clone()));
        let before = later.have.lock().unwrap().len();
        let (got, runs) = later.run(|| a.read("out", 0));
        assert_eq!((got.shape, got.data.to_le_bytes()), (want.shape, want.data.to_le_bytes()));
        let asked = later.have.lock().unwrap().len() - before;
        assert!(asked > 100 && runs <= 4, "{asked} requests in {runs} runs");
    }
}
