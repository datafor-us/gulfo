//! `GET state`, for selections in URLs (SERVER.md §4.2).
#![cfg(feature = "ows")]

mod library;

use std::sync::OnceLock;

use gulfo::data::{DType, Data, NdArray};
use gulfo::table::{ColType, Column, Values};
use gulfo::{ArraySpec, File, LibraryOptions, NewGrid, RegularGrid};
use gulfo_server::Config;
use library::{common, error, get, post, raw, send, start, text};
use serde_json::{Value, json};

/// Two datasets with facets, of 300 days from 2023-06-01 and 100 from 2024-06-01.
fn server() -> &'static str {
    static URL: OnceLock<String> = OnceLock::new();
    URL.get_or_init(|| {
        let d = common::scratch("server-state");
        std::fs::create_dir_all(&d).unwrap();
        for (id, model) in [("one", 1), ("two", 2)] {
            let g = RegularGrid::new("EPSG:32615", [1.0, 0.0, 0.0, 0.0, -1.0, 2.0], (2, 2), None, None).unwrap();
            let attrs = json!({"title": id, "facets": {"model": model, "kind": "flow"}});
            let mut f = File::create(d.join(format!("{id}.gulfo")), NewGrid::Regular(g), attrs, false).unwrap();
            let days: Vec<i32> = (19_509..19_809).chain(19_875..19_975).collect();
            let days = Column::new("day", ColType::Date32, Values::Prim(Data::Int32(days)));
            f.create_array("q", ArraySpec::new(DType::UInt8, &[1, 400, 2, 2]).axis("day", days, None)).unwrap();
            let v = NdArray::new(vec![2, 400, 2, 2], Data::UInt8(vec![1; 3200])).unwrap();
            f.array_mut("q").unwrap().append(&common::table(vec![common::strings("run", &["a", "b"])]), Some(&v)).unwrap();
            f.close().unwrap();
        }
        let facets = Some(vec![json!({"name": "model"}), json!({"name": "kind"})]);
        gulfo::write_library(&d, &LibraryOptions { facets, ..LibraryOptions::default() }).unwrap();
        start(Config::new(d.to_str().unwrap()))
    })
}

fn state(query: &str) -> Value {
    let (status, body) = library::get_from(server(), &format!("api/v1/state?{query}"));
    assert_eq!(status, 200, "{query}");
    serde_json::from_slice(&body).unwrap()
}

#[test]
fn a_selection_in_the_url_gives_the_posted_state() {
    let same = |query: &str, body: Value| {
        let d: Value = serde_json::from_str(&text(&format!("api/v1/state?{query}"))).unwrap();
        assert_eq!((200, d), post("api/v1/state", &body), "{query}");
    };
    same("", json!({}));
    same("dataset=reg&array=v&scenario=b&year=2030", json!({"dataset": "reg", "array": "v", "dims": {"scenario": "b", "year": 2030}}));
    same("dataset=reg&array=v&dim_scenario=b&dim_nope=1&nope=2&year=1", json!({"dataset": "reg", "array": "v", "dims": {"scenario": "b"}}));
    same("dataset=deep/er/cover&dim_bbox=8", json!({"dataset": "deep/er/cover", "dims": {"bbox": 8}}));
    let tool = json!({"id": "change", "dimension": "year", "params": {"a": 2030, "b": 2020}});
    let in_url = gulfo_browse::urls::encode(&tool.to_string());
    let body = json!({"dataset": "reg", "array": "v", "dims": {"scenario": "b"}, "tool": tool});
    same(&format!("dataset=reg&array=v&scenario=b&tool={in_url}"), body);
    let (status, message) = error("api/v1/state?dataset=reg&tool=change");
    assert!(status == 400 && message.contains("tool isn't JSON"), "{message}");
}

#[test]
fn facets_and_times_are_matched_by_their_text() {
    let d = state("facet_model=2&facet_kind=nope&run=b&day=2024-06-03");
    assert_eq!(
        d["selection"],
        json!({"dataset": "two", "array": "q", "facets": {"model": 2, "kind": "flow"}, "dims": {"run": "b", "day": "2024-06-03"}})
    );
    assert_eq!(d["read"], json!({"dataset": "two", "array": "q", "entry": 1, "positions": [302]}));
    assert_eq!(state("day=2024")["selection"]["dims"]["day"], "2024-01-01");
}

#[test]
fn long_axes_are_ranges_when_asked() {
    let day = |d: &Value| d["choices"].as_array().unwrap().iter().find(|c| c["key"] == "day").unwrap().clone();
    let (full, d) = (state("day=2024-06-03"), state("day=2024-06-03&compact=true"));
    assert_eq!(day(&full)["options"].as_array().unwrap().len(), 400);
    let c = day(&d);
    assert!(c["options"].is_null() && c["value"] == "2024-06-03", "{c}");
    let ranges = json!([{"first": "2023-06-01", "last": "2024-03-26", "step": "P1D", "count": 300},
        {"first": "2024-06-01", "last": "2024-09-08", "step": "P1D", "count": 100}]);
    assert_eq!(c["ranges"], ranges);
    // nothing else changes
    let mut other = full.clone();
    let all = other["choices"].as_array_mut().unwrap();
    *all.iter_mut().find(|c| c["key"] == "day").unwrap() = c;
    assert_eq!(other, d);
}

#[test]
fn states_are_cached_and_compressed() {
    let (head, body) = raw("api/v1/state?dataset=reg", "");
    let etag = head.lines().find_map(|l| l.strip_prefix("etag: ")).unwrap().to_string();
    assert!(head.contains("cache-control: no-cache") && !head.contains("content-encoding"), "{head}");
    // the head is in lower case, but a tag isn't compared so
    let (head, rest) = raw("api/v1/state?dataset=reg", &format!("If-None-Match: {}\r\n", etag.replace("w/", "W/")));
    assert!(head.starts_with("http/1.1 304") && rest.is_empty() && !body.is_empty(), "{head}");
    let gzip = "Accept-Encoding: gzip\r\n";
    let whole = send(server(), "GET /api/v1/state", "", "").1;
    let (head, small) = send(server(), "GET /api/v1/state", gzip, "");
    assert!(head.contains("content-encoding: gzip") && head.contains("etag"), "{head}");
    assert!(small.len() * 4 < whole.len(), "{} of {}", small.len(), whole.len());
    assert!(raw("gulfo-library.json", gzip).0.contains("content-encoding: gzip"));
    // values are compressed already, and grids are read in pieces
    let (head, _) = raw("api/v1/dataset?id=irr", gzip);
    assert!(head.starts_with("http/1.1 200") && !head.contains("content-encoding"), "{head}");
    let (status, info) = get("gulfo-library.json");
    let lib: Value = serde_json::from_slice(&info).unwrap();
    let fp = lib["grids"][0]["fingerprint"].as_str().unwrap_or_else(|| panic!("{status} {}", lib["grids"]));
    let (head, _) = raw(&format!("api/v1/grid?fingerprint={fp}"), gzip);
    assert!(head.starts_with("http/1.1 200") && !head.contains("content-encoding"), "{head}");
}
