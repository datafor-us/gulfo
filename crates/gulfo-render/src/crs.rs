//! Coordinate reference systems, from a table of EPSG definitions.
//!
//! Coordinates are always x (easting or longitude) then y (northing or latitude), and
//! geographic ones are in degrees, whatever the CRS's own axis order; `Crs::north_first`
//! says when a standard that follows the authority's order must swap them.
//!
//! Datum shifts are the three- and seven-parameter ones of the definitions, without grids:
//! NAD83 and WGS 84 count as the same, where they differ by up to about a metre.

use proj4rs::Proj;
use serde_json::Value;

/// A CRS that images and grids can be in.
#[derive(Clone)]
pub struct Crs {
    /// `EPSG:n`, `CRS:84`, or the text it was given as when it's not in the table.
    pub code: String,
    def: Option<Def>,
}

#[derive(Clone)]
struct Def {
    proj: Proj,
    text: &'static str,
    epsg: u16,
    geographic: bool,
    north_first: bool,
}

const MERCATOR: u16 = 3857;

impl Crs {
    /// A CRS by its code (`EPSG:n`, `CRS:84`, `OGC:CRS84`), OGC URN or URL, or as PROJJSON
    /// text. One the table lacks is still a CRS, but only transforms to itself.
    pub fn parse(s: &str) -> Crs {
        let s = s.trim();
        let (epsg, lon_first) = epsg_code(s);
        let Some(def) = epsg.and_then(crs_definitions::from_code) else { return Crs { code: s.to_string(), def: None } };
        let Ok(proj) = Proj::from_proj_string(def.proj4) else { return Crs { code: s.to_string(), def: None } };
        let geographic = proj.is_latlong();
        let north_first = !lon_first && (geographic || north_axis_first(def.code));
        let code = match (lon_first, def.code) {
            (true, 4326) => "CRS:84".to_string(),
            (true, 4269) => "CRS:83".to_string(),
            (true, 4267) => "CRS:27".to_string(),
            (_, n) => format!("EPSG:{n}"),
        };
        Crs { code, def: Some(Def { proj, text: def.proj4, epsg: def.code, geographic, north_first }) }
    }

    pub fn web_mercator() -> Crs {
        Crs::parse("EPSG:3857")
    }

    /// Longitude and latitude on WGS 84, in that order.
    pub fn lon_lat() -> Crs {
        Crs::parse("CRS:84")
    }

    /// Whether it's in the table, so other CRSs transform to and from it.
    pub fn known(&self) -> bool {
        self.def.is_some()
    }

    /// Its definition as a PROJ string, for other software (proj4js in web maps).
    pub fn proj4(&self) -> Option<&'static str> {
        self.def.as_ref().map(|d| d.text)
    }

    /// The EPSG code that CRS text (as `parse` takes) names, whether or not it's in the table.
    pub fn epsg_named(s: &str) -> Option<u16> {
        epsg_code(s.trim()).0
    }

    pub fn epsg(&self) -> Option<u16> {
        self.def.as_ref().map(|d| d.epsg)
    }

    pub fn is_geographic(&self) -> bool {
        self.def.as_ref().is_some_and(|d| d.geographic)
    }

    /// Whether the authority puts northing or latitude first, as WMS 1.3 then does.
    pub fn north_first(&self) -> bool {
        self.def.as_ref().is_some_and(|d| d.north_first)
    }

    /// Metres per unit: of a degree on the equator for a geographic CRS, as OGC scale
    /// denominators count.
    pub fn metres_per_unit(&self) -> f64 {
        match &self.def {
            Some(d) if d.geographic => std::f64::consts::PI * 6_378_137.0 / 180.0,
            Some(d) => d.proj.to_meter(),
            None => 1.0,
        }
    }
}

/// The EPSG code a CRS string names, and whether it's an OGC `CRS:` one, which puts
/// longitude first.
fn epsg_code(s: &str) -> (Option<u16>, bool) {
    if s.starts_with('{') {
        let v: Value = serde_json::from_str(s).unwrap_or(Value::Null);
        let id = &v["id"];
        let n = match &id["code"] {
            Value::Number(n) => n.as_u64().and_then(|n| u16::try_from(n).ok()),
            Value::String(c) => c.parse().ok(),
            _ => None,
        };
        return (n.filter(|_| id["authority"] == "EPSG"), false);
    }
    let u = s.to_ascii_uppercase();
    match u.as_str() {
        "CRS:84" | "OGC:CRS84" => return (Some(4326), true),
        "CRS:83" | "OGC:CRS83" => return (Some(4269), true),
        "CRS:27" | "OGC:CRS27" => return (Some(4267), true),
        // other names of Web Mercator
        "EPSG:900913" | "EPSG:102100" | "EPSG:102113" | "EPSG:3785" | "ESRI:102100" => return (Some(MERCATOR), false),
        _ => {}
    }
    if let Some(n) = u.strip_prefix("URN:OGC:DEF:CRS:OGC:").and_then(|r| r.rsplit(':').next()) {
        return epsg_code(&format!("OGC:{n}"));
    }
    if let Some(r) = u.strip_prefix("URN:OGC:DEF:CRS:EPSG:") {
        return (r.rsplit(':').next().and_then(|c| c.parse().ok()), false);
    }
    if let Some((_, r)) = u.split_once("/DEF/CRS/") {
        let code = r.rsplit('/').next().unwrap_or_default();
        return epsg_code(&format!("{}:{code}", if r.starts_with("OGC") { "OGC" } else { "EPSG" }));
    }
    (u.strip_prefix("EPSG:").and_then(|c| c.parse().ok()), false)
}

/// Projected CRSs that the EPSG registry gives a northing-easting order (from GDAL's
/// `EPSGTreatsAsNorthingEasting`), as ranges of the codes in the table of definitions, which
/// leaves axes out.
#[rustfmt::skip]
const NORTH_FIRST: [(u16, u16); 95] = [
    (2036, 2036), (2044, 2045), (2081, 2083), (2085, 2086), (2091, 2093), (2096, 2098), (2105, 2132), (2166, 2180),
    (2193, 2193), (2199, 2200), (2206, 2212), (2319, 2549), (2551, 2735), (2738, 2758), (2935, 2941), (2953, 2953),
    (3006, 3030), (3034, 3035), (3038, 3051), (3058, 3059), (3068, 3068), (3114, 3118), (3120, 3120), (3126, 3140),
    (3146, 3147), (3150, 3152), (3300, 3301), (3328, 3335), (3346, 3346), (3350, 3352), (3366, 3366), (3386, 3390),
    (3396, 3399), (3407, 3407), (3414, 3414), (3416, 3416), (3764, 3764), (3788, 3793), (3795, 3796), (3833, 3854),
    (3873, 3885), (3901, 3903), (4026, 4026), (4037, 4038), (4417, 4417), (4434, 4434), (4491, 4554), (4568, 4589),
    (4652, 4656), (4766, 4800), (4812, 4812), (4822, 4822), (4839, 4880), (5048, 5048), (5105, 5130), (5167, 5188),
    (5253, 5259), (5269, 5275), (5343, 5349), (5367, 5367), (5479, 5482), (5518, 5520), (5562, 5588), (5632, 5639),
    (5651, 5653), (5845, 5857), (5945, 5970), (6145, 6170), (6362, 6362), (6372, 6387), (6669, 6687), (6707, 6709),
    (6870, 6870), (6875, 6876), (6927, 6927), (6962, 6962), (7799, 7801), (7825, 7831), (8433, 8441), (20004, 20092),
    (21413, 21483), (21891, 21899), (22171, 22197), (25884, 25884), (27205, 27232), (27391, 27398), (28402, 28492), (29701, 29702),
    (30161, 30179), (30800, 30800), (31251, 31297), (31462, 31469), (31700, 31700), (32661, 32661), (32761, 32761),
];

fn north_axis_first(epsg: u16) -> bool {
    let i = NORTH_FIRST.partition_point(|r| r.1 < epsg);
    NORTH_FIRST.get(i).is_some_and(|r| r.0 <= epsg)
}

/// A transform of points from one CRS to another.
#[derive(Clone)]
pub struct Transform {
    /// None: the CRSs are the same.
    pair: Option<Box<(Def, Def)>>,
}

impl Transform {
    /// From `src` to `dst`; None when either isn't in the table (and they differ).
    pub fn new(src: &Crs, dst: &Crs) -> Option<Transform> {
        if src.code == dst.code {
            return Some(Transform { pair: None });
        }
        let (Some(a), Some(b)) = (&src.def, &dst.def) else { return None };
        if a.text == b.text {
            return Some(Transform { pair: None });
        }
        Some(Transform { pair: Some(Box::new((a.clone(), b.clone()))) })
    }

    pub fn is_identity(&self) -> bool {
        self.pair.is_none()
    }

    /// Whether coordinates of the source, or of the target, are degrees.
    pub fn degrees(&self) -> (bool, bool) {
        self.pair.as_ref().map_or((false, false), |p| (p.0.geographic, p.1.geographic))
    }

    /// The point's coordinates in the target CRS; None where they aren't defined.
    pub fn point(&self, x: f64, y: f64) -> Option<[f64; 2]> {
        let Some(p) = &self.pair else { return Some([x, y]) };
        let (src, dst) = &**p;
        let mut q = if src.geographic {
            if y.abs() > 90.0 + 1e-9 {
                return None;
            }
            (x.to_radians(), y.to_radians(), 0.0)
        } else {
            (x, y, 0.0)
        };
        proj4rs::transform::transform(&src.proj, &dst.proj, &mut q).ok()?;
        let r = if dst.geographic { [q.0.to_degrees(), q.1.to_degrees()] } else { [q.0, q.1] };
        r.iter().all(|v| v.is_finite()).then_some(r)
    }

    /// The bounding box of `b` (`[xmin, ymin, xmax, ymax]`) in the target CRS, following its
    /// edges and a few lines inside; None when no part of it transforms.
    pub fn bbox(&self, b: [f64; 4]) -> Option<[f64; 4]> {
        if self.is_identity() {
            return Some(b);
        }
        const N: usize = 32;
        let mut out: Option<[f64; 4]> = None;
        for i in 0..=N {
            for j in 0..=N {
                if i % 8 != 0 && j % 8 != 0 {
                    continue;
                }
                let at = |lo: f64, hi: f64, k: usize| if k == N { hi } else { lo + (hi - lo) * k as f64 / N as f64 };
                if let Some([x, y]) = self.point(at(b[0], b[2], i), at(b[1], b[3], j)) {
                    let o = out.get_or_insert([x, y, x, y]);
                    *o = [o[0].min(x), o[1].min(y), o[2].max(x), o[3].max(y)];
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        for s in [
            "EPSG:4326",
            "epsg:4326",
            "urn:ogc:def:crs:EPSG::4326",
            "urn:ogc:def:crs:EPSG:6.18:4326",
            "http://www.opengis.net/def/crs/EPSG/0/4326",
            r#"{"type": "GeographicCRS", "id": {"authority": "EPSG", "code": 4326}}"#,
        ] {
            let c = Crs::parse(s);
            assert_eq!((c.code.as_str(), c.is_geographic(), c.north_first()), ("EPSG:4326", true, true), "{s}");
        }
        for s in ["CRS:84", "OGC:CRS84", "urn:ogc:def:crs:OGC:1.3:CRS84", "http://www.opengis.net/def/crs/OGC/1.3/CRS84"] {
            let c = Crs::parse(s);
            assert_eq!((c.code.as_str(), c.is_geographic(), c.north_first()), ("CRS:84", true, false), "{s}");
        }
        assert!(!Crs::parse("EPSG:32615").north_first());
        assert!(Crs::parse("EPSG:3035").north_first());
        assert_eq!(Crs::parse("EPSG:900913").code, "EPSG:3857");
        let odd = Crs::parse("LOCAL:1");
        assert!(!odd.known());
        assert!(Transform::new(&odd, &odd).unwrap().is_identity());
        assert!(Transform::new(&odd, &Crs::lon_lat()).is_none());
        assert!(Transform::new(&Crs::lon_lat(), &Crs::parse("EPSG:4326")).unwrap().is_identity());
        assert!((Crs::parse("EPSG:2263").metres_per_unit() - 0.3048006096).abs() < 1e-9);
    }

    /// Against PROJ 9 (`cs2cs`), where no datum shift is involved.
    #[test]
    fn matches_proj() {
        let near = |a: Option<[f64; 2]>, b: [f64; 2], tol: f64| {
            let a = a.unwrap();
            assert!((a[0] - b[0]).abs() < tol && (a[1] - b[1]).abs() < tol, "{a:?} {b:?}");
        };
        let (ll, merc, utm) = (Crs::lon_lat(), Crs::web_mercator(), Crs::parse("EPSG:32615"));
        let t = Transform::new(&ll, &merc).unwrap();
        near(t.point(-90.0, 30.0), [-10018754.171395, 3503549.843504], 1e-3);
        near(t.point(180.0, 0.0), [20037508.342789, 0.0], 1e-3);
        near(Transform::new(&merc, &ll).unwrap().point(-10018754.171395, 3503549.843504), [-90.0, 30.0], 1e-9);
        let t = Transform::new(&utm, &ll).unwrap();
        near(t.point(500000.0, 0.0), [-93.0, 0.0], 1e-9);
        let back = Transform::new(&ll, &utm).unwrap();
        let p = t.point(712345.6, 3312345.6).unwrap();
        near(back.point(p[0], p[1]), [712345.6, 3312345.6], 1e-3);
        assert!(Transform::new(&ll, &merc).unwrap().point(0.0, 95.0).is_none());
    }

    #[test]
    fn boxes() {
        let t = Transform::new(&Crs::parse("EPSG:32615"), &Crs::lon_lat()).unwrap();
        let b = t.bbox([400000.0, 3300000.0, 600000.0, 3400000.0]).unwrap();
        // the parallel bulges between the corners: the middle of the top edge is further north
        let corner = t.point(400000.0, 3400000.0).unwrap();
        assert!(b[3] > corner[1] + 1e-3, "{b:?} {corner:?}");
    }
}
