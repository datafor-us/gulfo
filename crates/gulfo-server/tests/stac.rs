//! The STAC API (SERVER.md §8.9).
#![cfg(feature = "ows")]

mod library;

use library::{error, get, post, raw, server, text};
use serde_json::{Value, json};

fn doc(path: &str) -> Value {
    serde_json::from_str(&text(path)).unwrap_or_else(|e| panic!("{path}: {e}"))
}

fn href(d: &Value, rel: &str) -> String {
    let l = d["links"].as_array().unwrap().iter().find(|l| l["rel"] == rel).unwrap_or_else(|| panic!("{rel}: {d}"));
    l["href"].as_str().unwrap().replace(server(), "")
}

fn ids(d: &Value) -> Vec<String> {
    let of = |i: &Value| format!("{}/{}", i["collection"].as_str().unwrap(), i["id"].as_str().unwrap());
    d["features"].as_array().unwrap().iter().map(of).collect()
}

#[test]
fn a_catalog_of_collections() {
    assert_eq!(doc("gulfo-library.json")["server"]["stac"], "stac/");
    let root = doc("stac/");
    assert_eq!(root, doc("stac"));
    assert_eq!((&root["type"], &root["title"], &root["stac_version"]), (&json!("Catalog"), &json!("Test & maps"), &json!("1.1.0")));
    assert_eq!(doc(&href(&root, "conformance"))["conformsTo"], root["conformsTo"]);
    let api = doc(&href(&root, "service-desc"));
    assert!(api["paths"]["/search"]["post"].is_object());
    let list = doc(&href(&root, "data"));
    let list = list["collections"].as_array().unwrap();
    let children = root["links"].as_array().unwrap().iter().filter(|l| l["rel"] == "child").count();
    assert_eq!(list.len(), children);
    let c = list.iter().find(|c| c["id"] == "zones").unwrap();
    assert_eq!(*c, doc(&href(c, "self")));
    assert_eq!((&c["type"], &c["title"], &c["license"]), (&json!("Collection"), &json!("Zones"), &json!("other")));
    assert_eq!(c["extent"]["temporal"]["interval"], json!([["2020-01-01T00:00:00Z", "2040-01-01T00:00:00Z"]]));
    let c = doc("stac/collections/reg");
    assert_eq!(c["summaries"]["gulfo:scenario"], json!(["a", "b", "c"]));
    assert_eq!(c["assets"]["gulfo"]["href"], format!("{}reg.gulfo", server()));
    // an id with folders, however it's written
    let c = doc("stac/collections/deep:er:cover");
    assert_eq!(c, doc("stac/collections/deep/er/cover"));
    assert_eq!(c, doc("stac/collections/deep%2Fer%2Fcover"));
    assert_eq!(error("stac/collections/none").0, 404);
    assert_eq!(error("stac/nothing").0, 404);
}

#[test]
fn items_lead_to_the_data() {
    let list = doc("stac/collections/reg/items");
    assert_eq!(ids(&list), ["reg/n_1", "reg/n_2", "reg/n_3", "reg/v_a_1", "reg/v_b_2", "reg/v_c_3"]);
    let i = &list["features"][4];
    assert_eq!(*i, doc(&href(i, "self")));
    let p = &i["properties"];
    assert_eq!((&p["datetime"], &p["start_datetime"]), (&Value::Null, &json!("2020-01-01T00:00:00Z")));
    assert_eq!((&p["proj:code"], &p["proj:shape"]), (&json!("EPSG:32615"), &json!([300, 200])));
    assert_eq!((&p["gulfo:scenario"], &p["gulfo:n"], &p["gulfo:array"]), (&json!("b"), &json!(2), &json!("v")));
    assert!(i["bbox"][0].as_f64().unwrap() < -97.4 && i["geometry"]["type"] == "Polygon");
    let of = |i: &Value, k: &str| i["assets"][k]["href"].as_str().unwrap_or_else(|| panic!("{k}: {i}")).replace(server(), "");
    // each leads to what it says, with the item's scenario
    assert_eq!(of(i, "geotiff"), "ows/reg/v/data.tif?scenario=b&n=2");
    for k in ["thumbnail", "legend", "geotiff"] {
        let (head, _) = raw(&of(i, k), "");
        let kind = i["assets"][k]["type"].as_str().unwrap();
        assert!(head.starts_with("http/1.1 200") && head.contains(&format!("content-type: {kind}")), "{k}: {head}");
    }
    assert_eq!(get(&format!("{}/zarr.json", of(i, "zarr"))).0, 200);
    assert_eq!(get(&href(i, "tilejson")).0, 200);
    assert!(href(i, "xyz").ends_with("/{z}/{x}/{y}.png?scenario=b&n=2"));
    let w = i["links"].as_array().unwrap().iter().find(|l| l["rel"] == "wms").unwrap();
    assert_eq!((&w["wms:layers"], &w["wms:dimensions"]), (&json!(["reg/v"]), &json!({"scenario": "b", "n": "2"})));
    // cells have a table with every time
    let i = &doc("stac/collections/zones/items/w");
    assert!(i["assets"]["geotiff"].is_null());
    assert_eq!(i["assets"]["csv"]["unit"], "m");
    let csv = text(&of(i, "csv"));
    assert!(csv.contains("2020") && csv.contains("2040"), "{csv}");
    assert_eq!(error("stac/collections/reg/items/w").0, 404);
}

#[test]
fn searches() {
    let of = |q: &str| ids(&doc(&format!("stac/search?limit=100&{q}")));
    assert_eq!(of("collections=reg,zones").len(), 7);
    assert_eq!(of("collections=none").len(), 0);
    assert_eq!(of("ids=w_10,v_a_1"), ["irr/w_10", "reg/v_a_1", "sub/w_10"]);
    assert_eq!(of("bbox=-90,29,-88,30").len(), 2);
    assert_eq!(of("bbox=-90,29,0,-88,30,1").len(), 2);
    // across the antimeridian
    assert_eq!(of("bbox=170,20,-89,31").len(), 2);
    assert_eq!(of("bbox=170,20,-170,31").len(), 0);
    assert_eq!(of("collections=zones&datetime=2039-01-01T00:00:00Z/.."), ["zones/w"]);
    assert_eq!(of("collections=zones&datetime=2041-01-01T00:00:00Z/..").len(), 0);
    assert_eq!(of("collections=zones&datetime=2040-01-01T01:00:00%2B01:00"), ["zones/w"]);
    assert_eq!(of("query=%7B%22scenario%22:%7B%22eq%22:%22b%22%7D%7D&collections=reg"), ["reg/v_b_2"]);
    let inside = json!({"type": "Polygon", "coordinates": [[[-89.5, 29.4], [-89.4, 29.4], [-89.4, 29.5], [-89.5, 29.4]]]});
    let (status, d) = post("stac/search", &json!({"intersects": inside, "limit": 1}));
    assert_eq!((status, &d["numberMatched"], &d["numberReturned"]), (200, &json!(2), &json!(1)));
    for q in [
        "bbox=1,2,3",
        "bbox=0,5,1,4",
        "bbox=a,b,c,d",
        "limit=0",
        "limit=x",
        "datetime=2030",
        "datetime=../..",
        "query=1",
        "query=%7B%22a%22:%7B%22like%22:1%7D%7D",
        "intersects=%7B%7D",
        "bbox=0,0,1,1&intersects=%7B%22type%22:%22Point%22,%22coordinates%22:[0,0]%7D",
    ] {
        assert_eq!(error(&format!("stac/search?{q}")).0, 400, "{q}");
    }
    for b in [json!([1]), json!({"ids": "a"}), json!({"limit": -1}), json!({"query": {"a": {"in": 1}}})] {
        assert_eq!(post("stac/search", &b).0, 400, "{b}");
    }
}

#[test]
fn pages() {
    let all = ids(&doc("stac/search?limit=100"));
    assert!(all.len() > 10 && doc("stac/search")["numberReturned"] == 10);
    // by links
    let mut got = vec![];
    let mut url = "stac/search?limit=4&bbox=-180,-90,180,90".to_string();
    loop {
        let d = doc(&url);
        got.extend(ids(&d));
        assert_eq!(d["numberMatched"], all.len());
        if !d["links"].as_array().unwrap().iter().any(|l| l["rel"] == "next") {
            break;
        }
        url = href(&d, "next");
    }
    assert_eq!(got, all);
    // and by bodies to merge with the first
    let mut got = vec![];
    let mut body = json!({"limit": 5});
    loop {
        let (status, d) = post("stac/search", &body);
        assert_eq!(status, 200, "{d}");
        got.extend(ids(&d));
        let Some(next) = d["links"].as_array().unwrap().iter().find(|l| l["rel"] == "next") else { break };
        assert_eq!((&next["method"], &next["merge"]), (&json!("POST"), &json!(true)));
        body["offset"] = next["body"]["offset"].clone();
    }
    assert_eq!(got, all);
}

#[test]
fn a_large_array_gives_an_overview() {
    use gulfo_server::{Config, Server, serve};
    let config = Config { max_elements: 1000, max_download: 20_000, ..Config::new(library::data().to_str().unwrap()) };
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.set_nonblocking(true).unwrap();
    let base = format!("http://{}/", l.local_addr().unwrap());
    let server = std::sync::Arc::new(Server::new(config).unwrap());
    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move { serve(server, tokio::net::TcpListener::from_std(l).unwrap()).await.unwrap() });
    });
    let fetch = |url: String| {
        let t = gulfo::transport_for(&gulfo::HttpOptions::default()).unwrap();
        t.fetch(&[gulfo::Request::get(url, None)]).pop().unwrap().unwrap()
    };
    let i: Value = serde_json::from_slice(&fetch(format!("{base}stac/collections/reg/items/v_a_1")).body).unwrap();
    // the item describes the array, and the asset its overview
    let a = &i["assets"]["geotiff"];
    assert_eq!((&i["properties"]["proj:shape"], &a["proj:shape"]), (&json!([300, 200]), &json!([150, 100])));
    assert_eq!(a["proj:transform"], json!([20.0, 0.0, 0.0, 0.0, -20.0, 3000.0]));
    let url = a["href"].as_str().unwrap();
    assert!(url.ends_with("&overview=1"), "{url}");
    assert_eq!(fetch(url.into()).status, 200);
    let r = fetch(url.replace("&overview=1", ""));
    assert_eq!(r.status, 413, "{}", String::from_utf8_lossy(&r.body));
}
