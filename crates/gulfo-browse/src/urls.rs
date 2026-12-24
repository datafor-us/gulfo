//! URLs of a Gulfo server's services (SERVER.md §8), from a selection in the shape
//! `Browser::state` gives. They're the same for every way of making a selection, so that
//! caches see one URL per map.
//!
//! It works on JSON values and does no I/O, so browser (WASM) clients can use it with
//! nothing but the library record.

use serde_json::{Map, Value, json};

use crate::selection::{parameter, reserved, text, typed};

/// The tiles services give, by the name in their URLs.
pub const WEB: &str = "WebMercatorQuad";

/// `s` as a path segment or a query value.
pub fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~,:".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A query string, without its `?`.
pub fn query_string(pairs: &[(String, String)]) -> String {
    pairs.iter().map(|(k, v)| format!("{}={}", encode(k), encode(v))).collect::<Vec<_>>().join("&")
}

/// `url` with a query, if there is any.
pub fn with_query(url: &str, pairs: &[(String, String)]) -> String {
    if pairs.is_empty() { url.to_string() } else { format!("{url}?{}", query_string(pairs)) }
}

/// The path of an array's services under the services' root. A `/` in a dataset's id stays
/// one.
pub fn array_path(dataset: &str, array: &str) -> String {
    let path: Vec<String> = dataset.split('/').map(encode).collect();
    format!("{}/{}/", path.join("/"), encode(array))
}

/// The URL of an array's map services, ending in `/`, on the server at `base`.
pub fn array_url(base: &str, dataset: &str, array: &str) -> String {
    format!("{base}ows/{}", array_path(dataset, array))
}

/// The template of the vector tiles of the cells of the grid with fingerprint `fp`, under the
/// services' root.
pub fn grid_tiles(root: &str, fp: &str) -> String {
    format!("{root}grids/{}/tiles/{WEB}/{{z}}/{{x}}/{{y}}.mvt", encode(fp))
}

/// The query parameters that make a selection's `dims`, by dimension and in its order.
pub fn dims_query(dims: &Map<String, Value>) -> Vec<(String, String)> {
    dims.iter().map(|(k, v)| (parameter(k), text(v))).collect()
}

/// The query parameters that give an analysis's parameters `values`, declared by `decls`
/// (a library record's `params`), in the order they're declared. None when one can't be
/// written in a URL.
pub fn params_query(decls: &Value, values: &Map<String, Value>) -> Option<Vec<(String, String)>> {
    let mut out = vec![];
    for (name, decl) in decls.as_object()? {
        let Some(v) = values.get(name) else { continue };
        // a string that reads as something else is quoted
        let one = |v: &Value| {
            let t = text(v);
            let plain = Value::Object(Map::from_iter([("type".to_string(), "value".into())]));
            if v.is_string() && typed(&plain, &t).ok()? != *v { Some(format!("\"{t}\"")) } else { Some(t) }
        };
        let t = match v {
            Value::Array(xs) => xs.iter().map(one).collect::<Option<Vec<_>>>()?.join(","),
            v if matches!(decl["type"].as_str(), Some("value")) => one(v)?,
            v => text(v),
        };
        let same = |a: &Value, b: &Value| a == b || (a.is_number() && a.as_f64() == b.as_f64());
        if !typed(decl, &t).is_ok_and(|x| same(&x, v)) {
            return None;
        }
        out.push((if reserved(name) { format!("param_{name}") } else { name.clone() }, t));
    }
    Some(out)
}

/// The URLs of an array's map at the choices `query`, for the library at URL `location`
/// whose record's `server` object is `server`: `wms`, `xyz` (a template), `tilejson`, `image`
/// and `legend`, and with the fingerprint of an irregular grid, `cells`: the template of vector
/// tiles of its cells, for any array on it. None when no Gulfo server draws maps of it.
pub fn map_urls(
    location: &str,
    server: &Value,
    dataset: &str,
    array: &str,
    query: &[(String, String)],
    cells: Option<&str>,
) -> Option<Value> {
    let http = location.starts_with("http://") || location.starts_with("https://");
    let root = server["maps"]["root"].as_str().filter(|_| http)?;
    let location = location.split(['?', '#']).next()?;
    let root = format!("{}{root}", &location[..location.rfind('/')? + 1]);
    let url = format!("{root}{}", array_path(dataset, array));
    let of = |service: &str| with_query(&format!("{url}{service}"), query);
    let mut urls = json!({
        "wms": of("wms"),
        "xyz": of(&format!("tiles/{WEB}/{{z}}/{{x}}/{{y}}.png")),
        "tilejson": of("tilejson.json"),
        "image": of("map.png"),
        "legend": of("legend.json"),
    });
    if let Some(fp) = cells {
        urls["cells"] = grid_tiles(&root, fp).into();
    }
    Some(urls)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::selection::parameters;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    #[test]
    fn urls() {
        let q = dims_query(&map(json!({"scenario": "a b&c", "year": 2030, "width": 1.5, "on": true, "none": null})));
        assert_eq!(query_string(&q), "scenario=a%20b%26c&year=2030&dim_width=1.5&on=true&none=null");
        let server = json!({"maps": {"root": "ows/"}});
        let u = map_urls("https://h/x/gulfo-library.json", &server, "a/b c", "v?", &q[1..2], Some("s:1")).unwrap();
        assert_eq!(u["cells"], "https://h/x/ows/grids/s:1/tiles/WebMercatorQuad/{z}/{x}/{y}.mvt");
        assert_eq!(u["wms"], "https://h/x/ows/a/b%20c/v%3F/wms?year=2030");
        assert_eq!(u["xyz"], "https://h/x/ows/a/b%20c/v%3F/tiles/WebMercatorQuad/{z}/{x}/{y}.png?year=2030");
        assert_eq!(map_urls("https://h/gulfo-library.json", &server, "a", "v", &[], None).unwrap()["image"], "https://h/ows/a/v/map.png");
        assert_eq!(map_urls("https://h/gulfo-library.json", &json!({}), "a", "v", &[], None), None);
        assert_eq!(map_urls("/data/gulfo-library.json", &server, "a", "v", &[], None), None);
        assert_eq!(encode("é/~,:"), "%C3%A9%2F~,:");
    }

    #[test]
    fn parameters_read_back() {
        let decls = json!({"data": {"type": "dataset"}, "a": {"type": "value"}, "ys": {"type": "values"}, "k": {"type": "float"},
                           "time": {"type": "value"}, "s": {"type": "string"}});
        for v in [
            json!({"data": "x/y", "a": 2030, "ys": [1, "x", "2"], "k": 1.0, "time": "2020", "s": "12"}),
            json!({"a": "true", "ys": ["a"], "k": 2}),
        ] {
            let q = params_query(&decls, &map(v.clone())).unwrap();
            let (back, _) = parameters(&decls, &q).unwrap();
            let num = |v: &Value| if v.is_number() { json!(v.as_f64()) } else { v.clone() };
            for (k, x) in v.as_object().unwrap() {
                assert_eq!(num(&back[k]), num(x), "{k} of {q:?}");
            }
        }
        assert_eq!(params_query(&decls, &map(json!({"ys": ["a,b"]}))), None);
    }
}
