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
    assert_eq!(batches[0], vec![Request { url: url.into(), range: Some("bytes=-4096".into()) }]);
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
    assert_eq!(mem.batches.lock().unwrap()[0], vec![Request { url: url.into(), range: None }]);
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
        assert_eq!(batches[1], vec![Request { url: url.into(), range: Some(retry) }]);
    }
}
