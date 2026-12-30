//! WMS 1.3.0 (OGC 06-042), which also takes the GetMap and GetFeatureInfo requests of 1.1.
//! Times are the TIME dimension, and other dimensions are sample dimensions (Annex C).

use std::fmt::Write;
use std::sync::Arc;

use axum::http::{HeaderValue, header};
use axum::response::{IntoResponse, Response};
use gulfo_browse::Attribution;
use gulfo_browse::cascade;
use gulfo_browse::ranges::step;
use gulfo_browse::selection;
use gulfo_browse::urls::{array_url, query_string};
use gulfo_render::{Crs, Frame};
use serde_json::{Map, Value, json};

use super::doc::{answer, esc};
use super::draw::{self, Look, MAX_SIDE, Style, style_names};
use super::legend;
use super::params::Params;
use super::view::{Dimension, View};
use crate::{ApiError, ApiResult, Snapshot};

const HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<WMS_Capabilities xmlns="http://www.opengis.net/wms" xmlns:xlink="http://www.w3.org/1999/xlink" xmlns:xsi="http://www.w3.org/2001/XMLSchema-instance" xsi:schemaLocation="http://www.opengis.net/wms http://schemas.opengis.net/wms/1.3.0/capabilities_1_3_0.xsd" version="1.3.0">
"#;
const INFO: [&str; 3] = ["text/plain", "text/html", "application/json"];
/// Regular times past this many are described by their first, last and step.
const MANY: usize = 100;

/// An error, with the code WMS has for it.
struct Fault(Option<&'static str>, ApiError);

type Outcome<T> = Result<T, Fault>;

impl From<ApiError> for Fault {
    fn from(e: ApiError) -> Fault {
        Fault(None, e)
    }
}

fn fault(code: &'static str, message: impl Into<String>) -> Fault {
    Fault(Some(code), ApiError::bad(message))
}

/// How a request wants errors.
#[derive(Clone, Copy, PartialEq)]
enum Exceptions {
    Xml,
    InImage,
    Blank,
}

impl Exceptions {
    fn of(p: &Params) -> Exceptions {
        match p.get("exceptions").map(str::to_ascii_lowercase) {
            Some(e) if e.ends_with("inimage") => Exceptions::InImage,
            Some(e) if e.ends_with("blank") => Exceptions::Blank,
            _ => Exceptions::Xml,
        }
    }
}

/// What a map request shows, and where.
struct Asked {
    views: Vec<(Arc<View>, Look)>,
    crs: Crs,
    frame: Frame,
}

impl Snapshot {
    /// A request to one array's endpoint or the library's.
    pub(super) fn wms(&self, at: Option<(&str, &str)>, p: &Params, base: &str) -> Response {
        let request = p.get("request").unwrap_or("GetCapabilities").to_ascii_lowercase();
        let r = match p.get("service").filter(|s| !s.eq_ignore_ascii_case("WMS")) {
            Some(s) => Err(ApiError::bad(format!("this is a WMS, not a {s}")).into()),
            None => match request.as_str() {
                "getcapabilities" | "capabilities" => self.wms_capabilities(at, p, base).map_err(Fault::from),
                "getmap" | "map" => self.wms_map(at, p),
                "getfeatureinfo" | "feature_info" => self.wms_info(at, p),
                "getlegendgraphic" => self.wms_legend(at, p),
                r => Err(fault(
                    "OperationNotSupported",
                    format!("no WMS request {r:?}: there are GetCapabilities, GetMap, GetFeatureInfo and GetLegendGraphic"),
                )),
            },
        };
        r.unwrap_or_else(|e| failure(&e, p, matches!(request.as_str(), "getmap" | "map")))
    }

    /// The layers named by the parameter `param`, each at the choices given.
    fn wms_views(&self, at: Option<(&str, &str)>, p: &Params, param: &str) -> Outcome<Vec<Arc<View>>> {
        let list = match (p.get(param), at) {
            (Some(l), _) => l,
            (None, Some((_, a))) => a,
            (None, None) => return Err(fault("LayerNotDefined", format!("the request needs {param}"))),
        };
        // an array's own endpoint has one layer, whatever its name holds
        let names: Vec<&str> = match at {
            Some((d, a)) if named(d, a, Some(list)).is_ok() => vec![list],
            _ => list.split(',').map(str::trim).collect(),
        };
        let one = |name: &str, p: &Params| match at {
            Some((d, a)) => named(d, a, Some(name)).and_then(|()| self.view(d, a, p)),
            None => self.layer(name, p),
        };
        // whichever of them are asked about
        let several = names.len() > 1 || p.get("layers").is_some_and(|l| at.is_none() && l.contains(','));
        names
            .into_iter()
            .map(|n| {
                let v = one(n, p).or_else(|e| {
                    if !several {
                        return Err(e);
                    }
                    // a dimension of another layer in the request isn't this one's error
                    let bare = one(n, &Params(vec![]))?;
                    let own = bare.dimension_names();
                    let mine = |k: &str| match k.get(..4) {
                        Some(x) if x.eq_ignore_ascii_case("dim_") => own.iter().any(|o| o.eq_ignore_ascii_case(&k[4..])),
                        _ => true,
                    };
                    one(n, &Params(p.0.iter().filter(|(k, _)| mine(k)).cloned().collect()))
                });
                v.map_err(|e| {
                    let bare = one(n, &Params(vec![])).is_ok();
                    Fault(Some(if bare { "InvalidDimensionValue" } else { "LayerNotDefined" }), e)
                })
            })
            .collect()
    }

    fn wms_asked(&self, at: Option<(&str, &str)>, p: &Params) -> Outcome<Asked> {
        let views = self.wms_views(at, p, "layers")?;
        // one written as JSON has commas of its own, so it's for a single layer
        let mut styles: Vec<&str> = match p.get("styles").or_else(|| p.get("style")) {
            Some(s) if s.starts_with('{') && views.len() == 1 => vec![s],
            Some(s) if s.starts_with('{') => return Err(fault("StyleNotDefined", "a style written as JSON is for a map of one layer")),
            s => s.map(|s| s.split(',').collect()).unwrap_or_default(),
        };
        if styles.len() > views.len() {
            return Err(fault("StyleNotDefined", format!("{} styles for {} layers", styles.len(), views.len())));
        }
        styles.resize(views.len(), "");
        let views = views
            .into_iter()
            .zip(styles)
            .map(|(v, s)| {
                let look = look(&v, s, p)?;
                Ok((v, look))
            })
            .collect::<Outcome<Vec<_>>>()?;
        let new = match p.get("version") {
            Some(v) => !(v.starts_with("1.0") || v.starts_with("1.1")),
            None => p.get("srs").is_none() || p.get("crs").is_some(),
        };
        let crs = p.get("crs").or_else(|| p.get("srs")).ok_or_else(|| fault("InvalidCRS", "the request needs crs"))?;
        let crs = Crs::parse(crs);
        for (v, _) in &views {
            draw::transform(&crs, &v.crs).map_err(|e| Fault(Some("InvalidCRS"), e))?;
        }
        let [a, b, c, d] = p.numbers::<4>("bbox")?.ok_or_else(|| ApiError::bad("the request needs bbox"))?;
        // since 1.3, coordinates are in the order the CRS defines
        let bbox = if new && crs.north_first() { [b, a, d, c] } else { [a, b, c, d] };
        if bbox[0] >= bbox[2] || bbox[1] >= bbox[3] {
            return Err(ApiError::bad("bbox must be the lower corner and then the upper one, with an area").into());
        }
        let side = |n: &str| -> ApiResult<usize> {
            let x = p.number(n)?.ok_or_else(|| ApiError::bad(format!("the request needs {n}")))?;
            if (1..=MAX_SIDE).contains(&x) { Ok(x) } else { Err(ApiError::bad(format!("{n} must be 1 to {MAX_SIDE}"))) }
        };
        let frame = Frame { bbox, width: side("width")?, height: side("height")? };
        Ok(Asked { views, crs, frame })
    }

    fn wms_map(&self, at: Option<(&str, &str)>, p: &Params) -> Outcome<Response> {
        png_only(p)?;
        let a = self.wms_asked(at, p)?;
        // steps through times and choices pass over gaps, unless the client asks to hear of them
        let missing = a.views.iter().map(|(v, _)| v.selection.missing.as_ref()).collect::<Option<Vec<_>>>();
        if let Some(m) = missing.filter(|_| p.get("exceptions").is_some() && Exceptions::of(p) == Exceptions::Xml) {
            return Err(fault("InvalidDimensionValue", m[0].clone()));
        }
        Ok(answer("image/png", self.map(&a.views, &a.crs, &a.frame)?))
    }

    fn wms_legend(&self, at: Option<(&str, &str)>, p: &Params) -> Outcome<Response> {
        png_only(p)?;
        let views = self.wms_views(at, p, if p.get("layer").is_some() { "layer" } else { "layers" })?;
        let look = look(&views[0], p.get("style").or_else(|| p.get("styles")).unwrap_or_default(), p)?;
        Ok(answer("image/png", self.legend(&views[0], &look)?))
    }

    fn wms_info(&self, at: Option<(&str, &str)>, p: &Params) -> Outcome<Response> {
        let asked = p.get("info_format").unwrap_or(INFO[0]).to_ascii_lowercase();
        let format = match asked.split(';').next().unwrap_or_default().trim() {
            "application/geo+json" | "application/geojson" => INFO[2],
            f => *INFO
                .iter()
                .find(|x| **x == f)
                .ok_or_else(|| fault("InvalidFormat", format!("no information in the format {asked:?}: there are {}", INFO.join(", "))))?,
        };
        let a = self.wms_asked(at, p)?;
        let pixel = |new: &str, old: &str, n: usize| -> Outcome<usize> {
            let t = p.get(new).or_else(|| p.get(old)).ok_or_else(|| fault("InvalidPoint", format!("the request needs {new}")))?;
            t.parse().ok().filter(|x| *x < n).ok_or_else(|| fault("InvalidPoint", format!("{new} must be 0 to {}, not {t:?}", n - 1)))
        };
        let (i, j) = (pixel("i", "x", a.frame.width)?, pixel("j", "y", a.frame.height)?);
        let [x, y] = a.frame.centre(i, j);
        let [w, h] = a.frame.pixel();
        let f = Frame { bbox: [x - w / 2.0, y - h / 2.0, x + w / 2.0, y + h / 2.0], width: 1, height: 1 };
        let series = p.flag("series");
        let views = if p.get("query_layers").is_some() {
            self.wms_views(at, p, "query_layers")?
        } else {
            a.views.iter().map(|(v, _)| v.clone()).collect()
        };
        let mut found = vec![];
        // the layer drawn on top comes first
        for v in views.iter().rev() {
            if let Some(q) = self.probe(v, &a.crs, &f, series && format == INFO[2])? {
                found.push((v, q));
            }
        }
        let body = match format {
            "application/json" => {
                let features: Vec<Value> = found
                    .iter()
                    .map(|(v, q)| json!({"type": "Feature", "id": v.name(), "geometry": null, "properties": properties(v, q)}))
                    .collect();
                json!({"type": "FeatureCollection", "features": features}).to_string()
            }
            "text/html" => {
                let mut s = String::from("<!DOCTYPE html>\n<html><head><meta charset=\"utf-8\"><title>Values</title></head><body>\n");
                for (v, q) in &found {
                    let _ = write!(s, "<table><caption>{}</caption>", esc(&v.title()));
                    for (k, t) in rows(v, q) {
                        let _ = write!(s, "<tr><th>{}</th><td>{}</td></tr>", esc(&k), esc(&t));
                    }
                    s.push_str("</table>\n");
                }
                s + "</body></html>\n"
            }
            _ => {
                let mut s = String::new();
                for (v, q) in &found {
                    let _ = writeln!(s, "{}", v.title());
                    for (k, t) in rows(v, q) {
                        let _ = writeln!(s, "  {k}: {t}");
                    }
                }
                if s.is_empty() { "nothing here\n".into() } else { s }
            }
        };
        let ty = match format {
            "text/plain" => "text/plain; charset=utf-8",
            "text/html" => "text/html; charset=utf-8",
            f => f,
        };
        Ok(answer(ty, body))
    }

    fn wms_capabilities(&self, at: Option<(&str, &str)>, p: &Params, base: &str) -> ApiResult<Response> {
        let (sets, look) = match at {
            Some((d, a)) => {
                let v = self.view(d, a, p)?;
                let look = Look::new(&v, p.get("style").or_else(|| p.get("styles")).unwrap_or_default(), p)?;
                (vec![vec![v]], look)
            }
            None => (self.layers()?, Look::plain(p)?),
        };
        let place = at.map(|_| format!("{}|{}", sets[0][0].key, sets[0][0].query()));
        let key = format!("wms|{}|{base}|{place:?}|{}", self.revision, look.key());
        let b = self.document(&key, || self.wms_document(&sets, at.is_some(), &look, base))?;
        Ok(answer("text/xml", b))
    }

    fn wms_document(&self, sets: &[Vec<Arc<View>>], one: bool, look: &Look, base: &str) -> ApiResult<String> {
        let mut layers = String::new();
        for views in sets {
            let group = views.len() > 1;
            let mut inner = String::new();
            for v in views {
                let title = if group { v.array_title() } else { v.title() };
                if let Err(e) = self.wms_layer(v, &title, look, base, &mut inner) {
                    if one {
                        return Err(e);
                    }
                    self.left_out(&v.name(), &e);
                }
            }
            if group && !inner.is_empty() {
                let _ = writeln!(layers, "<Layer><Title>{}</Title>\n{inner}</Layer>", esc(&views[0].dataset_title()));
            } else {
                layers.push_str(&inner);
            }
        }
        let title = if one { sets[0][0].title() } else { self.browser.title().to_string() };
        // what clients add to this URL comes after, and wins over, the choices in it
        let url = if one {
            let v = &sets[0][0];
            let mut q = v.given.clone();
            q.extend(look.given());
            let q = query_string(&q);
            format!("{}wms?{q}{}", array_url(base, &v.dataset, &v.array), if q.is_empty() { "" } else { "&" })
        } else {
            format!("{base}ows/wms?")
        };
        let (title, url) = (esc(&title), esc(&url));
        let mut x = String::from(HEAD);
        let _ = write!(
            x,
            "<Service><Name>WMS</Name><Title>{title}</Title><OnlineResource xlink:type=\"simple\" xlink:href=\"{url}\"/>\
             <MaxWidth>{MAX_SIDE}</MaxWidth><MaxHeight>{MAX_SIDE}</MaxHeight></Service>\n<Capability><Request>"
        );
        for (name, formats) in [("GetCapabilities", &["text/xml"][..]), ("GetMap", &["image/png"]), ("GetFeatureInfo", &INFO)] {
            let _ = write!(x, "<{name}>");
            formats.iter().for_each(|f| {
                let _ = write!(x, "<Format>{f}</Format>");
            });
            let _ = write!(
                x,
                "<DCPType><HTTP><Get><OnlineResource xlink:type=\"simple\" xlink:href=\"{url}\"/></Get></HTTP></DCPType></{name}>"
            );
        }
        let _ = write!(
            x,
            "</Request><Exception><Format>XML</Format><Format>INIMAGE</Format><Format>BLANK</Format></Exception>\n\
             <Layer><Title>{title}</Title><CRS>EPSG:3857</CRS><CRS>EPSG:4326</CRS><CRS>CRS:84</CRS>\n{layers}</Layer></Capability></WMS_Capabilities>\n"
        );
        Ok(x)
    }

    fn wms_layer(&self, v: &View, title: &str, look: &Look, base: &str, out: &mut String) -> ApiResult<()> {
        let name = v.name();
        if name.contains(',') {
            return Err(ApiError::bad("WMS can't name a layer with a comma"));
        }
        let Some(b) = v.bounds(&Crs::lon_lat())? else {
            return Err(ApiError::bad("it has no cells, or its CRS isn't known"));
        };
        let mut x = format!("<Layer queryable=\"1\"><Name>{}</Name><Title>{}</Title>", esc(&name), esc(title));
        if let Some(d) = v.description() {
            let _ = write!(x, "<Abstract>{}</Abstract>", esc(&d));
        }
        let mut every = vec![Crs::lon_lat(), Crs::parse("EPSG:4326"), Crs::web_mercator()];
        if v.crs.epsg().is_some() && !every.iter().any(|c| c.code == v.crs.code) {
            let _ = write!(x, "<CRS>{}</CRS>", esc(&v.crs.code));
            every.push(v.crs.clone());
        }
        let _ = write!(
            x,
            "<EX_GeographicBoundingBox><westBoundLongitude>{}</westBoundLongitude><eastBoundLongitude>{}</eastBoundLongitude>\
             <southBoundLatitude>{}</southBoundLatitude><northBoundLatitude>{}</northBoundLatitude></EX_GeographicBoundingBox>",
            b[0].max(-180.0),
            b[2].min(180.0),
            b[1].max(-90.0),
            b[3].min(90.0)
        );
        for c in &every {
            let Some([x0, y0, x1, y1]) = v.bounds(c)? else { continue };
            let [a, b, c1, d] = if c.north_first() { [y0, x0, y1, x1] } else { [x0, y0, x1, y1] };
            let _ = write!(x, "<BoundingBox CRS=\"{}\" minx=\"{a}\" miny=\"{b}\" maxx=\"{c1}\" maxy=\"{d}\"/>", esc(&c.code));
        }
        for d in v.dimensions()? {
            // these separate the values of the list
            if d.values.iter().any(|t| t.contains([',', '/'])) || (!d.time && d.name.eq_ignore_ascii_case("time")) {
                continue;
            }
            let units = if d.time { "ISO8601" } else { d.units.as_deref().unwrap_or("") };
            let _ = write!(
                x,
                "<Dimension name=\"{}\" units=\"{}\" default=\"{}\">{}</Dimension>",
                esc(if d.time { "time" } else { &d.name }),
                esc(units),
                esc(&d.default),
                esc(&extent(d))
            );
        }
        let credits = v.attribution();
        if !credits.is_empty() {
            let texts: Vec<&str> = credits.iter().map(|a| a.text.as_str()).collect();
            let _ = write!(x, "<Attribution><Title>{}</Title>", esc(&texts.join(", ")));
            // there's room for one link
            if let [Attribution { url: Some(u), .. }] = &credits[..] {
                let _ = write!(x, "<OnlineResource xlink:type=\"simple\" xlink:href=\"{}\"/>", esc(u));
            }
            x.push_str("</Attribution>");
        }
        // GetMap separates the names of styles by commas
        for (name, title) in style_names(v).into_iter().filter(|(n, _)| !n.contains(',')) {
            let _ = write!(x, "<Style><Name>{}</Name><Title>{}</Title>", esc(&name), esc(&title));
            let look = Look { style: Style::of(v, &name)?, ..look.clone() };
            let [w, h] = self.legend_size(v, &look);
            let _ = write!(
                x,
                "<LegendURL width=\"{w}\" height=\"{h}\"><Format>image/png</Format><OnlineResource xlink:type=\"simple\" xlink:href=\"{}\"/></LegendURL></Style>",
                esc(&v.legend_url(&look, base))
            );
        }
        x.push_str("</Layer>\n");
        out.push_str(&x);
        Ok(())
    }
}

/// Check that a request to an array's endpoint is for its layer.
fn named(dataset: &str, array: &str, layer: Option<&str>) -> ApiResult<()> {
    match layer {
        Some(l) if l != array && l != format!("{dataset}/{array}") => {
            Err(ApiError::bad(format!("no layer {l:?} here: there is {dataset}/{array}")))
        }
        _ => Ok(()),
    }
}

/// The style `name` of `v` as WMS asks for it: over white unless the request says otherwise.
fn look(v: &View, name: &str, p: &Params) -> Outcome<Look> {
    let style = Style::of(v, name).map_err(|e| Fault(Some("StyleNotDefined"), e))?;
    let mut l = Look { style, ..Look::plain(p)? };
    if p.get("transparent").is_none() {
        l.background.get_or_insert([255; 3]);
    }
    Ok(l)
}

fn png_only(p: &Params) -> Outcome<()> {
    match p.get("format") {
        Some(f) if !f.to_ascii_lowercase().starts_with("image/png") => {
            Err(fault("InvalidFormat", format!("no images in the format {f:?}: there are image/png")))
        }
        _ => Ok(()),
    }
}

/// An error as the request wants it.
fn failure(Fault(code, e): &Fault, p: &Params, image: bool) -> Response {
    let how = Exceptions::of(p);
    let mut r = if image && how != Exceptions::Xml {
        let side = |n: &str| p.number(n).ok().flatten().unwrap_or(256).clamp(1, MAX_SIDE);
        let (w, h) = (side("width"), side("height"));
        let opaque = !p.get("transparent").is_some_and(|t| t.eq_ignore_ascii_case("true"));
        let message = if how == Exceptions::InImage { e.message.as_str() } else { "" };
        match legend::message(message, w, h, opaque.then_some([255; 3])) {
            Ok(b) => answer("image/png", b),
            Err(e) => return e.into_response(),
        }
    } else {
        let code = code.map(|c| format!(" code=\"{c}\"")).unwrap_or_default();
        let body = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<ServiceExceptionReport version=\"1.3.0\" xmlns=\"http://www.opengis.net/ogc\">\
             <ServiceException{code}>{}</ServiceException></ServiceExceptionReport>\n",
            esc(&e.message)
        );
        let mut r = answer("text/xml", body);
        // clients show a report's message only when the request itself succeeds
        if e.status.is_server_error() {
            *r.status_mut() = e.status;
        }
        r
    };
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    r
}

/// What a point of a map shows.
pub struct Probe {
    /// None where the data is missing.
    pub value: Option<f64>,
    /// The id of an irregular grid's cell.
    pub cell: Option<i64>,
    /// Along the time axis: its values, and the data's.
    pub series: Option<(String, Vec<Value>, Vec<Option<f64>>)>,
}

/// The choices a view shows, with their labels: name, stored value and label.
fn chosen(v: &View) -> Vec<(String, Value, String)> {
    let label = |name: &str, x: &Value| cascade::label(&v.schema.attrs, name, x).unwrap_or_else(|| selection::text(x));
    v.selection.dims.selection.iter().map(|(k, x)| (k.clone(), x.clone(), label(k, x))).collect()
}

/// Features' properties: the choices by name, and what's there.
fn properties(v: &View, q: &Probe) -> Value {
    let mut m = Map::new();
    let num = |x: Option<f64>| x.map_or(Value::Null, |x| serde_json::from_str(&v.number(x)).unwrap_or(Value::Null));
    m.insert("dataset".into(), v.dataset.clone().into());
    m.insert("array".into(), v.array.clone().into());
    m.insert("value".into(), num(q.value));
    if let Some(l) = q.value.and_then(|x| v.label(x)) {
        m.insert("label".into(), l.into());
    }
    if let Some(u) = v.units() {
        m.insert("units".into(), u.into());
    }
    if let Some(c) = q.cell {
        m.insert("cell".into(), c.into());
    }
    if let Some((name, at, values)) = &q.series {
        m.insert("series".into(), json!({"dimension": name, "at": at, "values": values.iter().map(|x| num(*x)).collect::<Vec<_>>()}));
    }
    for (k, x, _) in chosen(v) {
        let k = if m.contains_key(&k) { format!("dim_{k}") } else { k };
        m.insert(k, x);
    }
    m.into()
}

/// The same as lines for people.
fn rows(v: &View, q: &Probe) -> Vec<(String, String)> {
    let mut r: Vec<(String, String)> = chosen(v)
        .into_iter()
        .map(|(k, x, l)| {
            let t = selection::text(&x);
            (k, if l == t { t } else { format!("{l} ({t})") })
        })
        .collect();
    if let Some(c) = q.cell {
        r.push(("cell".into(), c.to_string()));
    }
    let value = match q.value {
        None => "no data".into(),
        Some(x) => match (v.label(x), v.units()) {
            (Some(l), _) => format!("{l} ({})", v.number(x)),
            (None, Some(u)) => format!("{} {u}", v.number(x)),
            _ => v.number(x),
        },
    };
    r.push((v.array.clone(), value));
    r
}

/// A dimension's values as WMS lists them: many regular times are `start/end/step`.
fn extent(d: &Dimension) -> String {
    if d.time
        && d.values.len() > MANY
        && let Some(step) = step(&d.values)
    {
        return format!("{}/{}/{step}", d.values[0], d.values[d.values.len() - 1]);
    }
    d.values.join(",")
}
