//! Values to colors.

use serde_json::Value;

pub type Rgba = [u8; 4];

const CLEAR: Rgba = [0; 4];

/// The color ramps that can be asked for by name, each spread evenly over the range. The
/// first is the default. (Viridis, Magma and Cividis: matplotlib, CC0; RdBu: ColorBrewer.)
pub const RAMPS: [(&str, &[Rgba]); 6] = [
    ("viridis", &[hex(0x440154), hex(0x3b528b), hex(0x21918c), hex(0x5ec962), hex(0xfde725)]),
    ("magma", &[hex(0x000004), hex(0x51127c), hex(0xb73779), hex(0xfc8961), hex(0xfcfdbf)]),
    ("cividis", &[hex(0x00224e), hex(0x434e6c), hex(0x7d7c78), hex(0xbcae6c), hex(0xfee838)]),
    ("grey", &[hex(0x000000), hex(0xffffff)]),
    ("rdbu", &[hex(0xb2182b), hex(0xf4a582), hex(0xf7f7f7), hex(0x92c5de), hex(0x2166ac)]),
    ("rdbu_r", &[hex(0x2166ac), hex(0x92c5de), hex(0xf7f7f7), hex(0xf4a582), hex(0xb2182b)]),
];

const fn hex(c: u32) -> Rgba {
    [(c >> 16) as u8, (c >> 8) as u8, c as u8, 255]
}

/// The colors of a named ramp.
pub fn ramp(name: &str) -> Option<&'static [Rgba]> {
    RAMPS.iter().find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, c)| *c)
}

/// One entry of a legend.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub label: String,
    pub color: Rgba,
}

/// How a style draws values.
#[derive(Clone, Debug, PartialEq)]
pub enum Painter {
    /// Exact values.
    Categories { values: Vec<Value>, numbers: Vec<Option<f64>>, entries: Vec<Entry> },
    /// Colors interpolated between stops; outside them the nearest, or none with `clip`.
    Ramp { stops: Vec<(f64, Rgba)>, clip: bool },
    /// Class `i` holds `breaks[i] <= v < breaks[i + 1]`, and the last its upper break too.
    Classes { breaks: Vec<f64>, entries: Vec<Entry> },
}

/// The statistics a style needs of the data before it can draw it: its low and high
/// percentiles, 0 and 100 for the smallest and largest value. None when it needs none.
pub fn needs(style: &Value) -> Option<[f64; 2]> {
    if style["kind"] != "stretch" || (style["min"].is_number() && style["max"].is_number()) {
        return None;
    }
    let p = |i: usize| style["percentiles"][i].as_f64();
    Some(match (p(0), p(1)) {
        (Some(a), Some(b)) => [a, b],
        _ => [0.0, 100.0],
    })
}

/// The values at percentiles `p` (0 to 100) of `v`, interpolated linearly between them as
/// NumPy does; None without finite values.
pub fn percentiles(mut v: Vec<f64>, p: [f64; 2]) -> Option<[f64; 2]> {
    v.retain(|x| x.is_finite());
    if v.is_empty() {
        return None;
    }
    Some(p.map(|p| {
        let at = p.clamp(0.0, 100.0) / 100.0 * (v.len() - 1) as f64;
        let (lo, hi) = (at.floor() as usize, at.ceil() as usize);
        let a = *v.select_nth_unstable_by(lo, f64::total_cmp).1;
        let b = *v.select_nth_unstable_by(hi, f64::total_cmp).1;
        a + (b - a) * (at - lo as f64)
    }))
}

fn color(v: &Value) -> Rgba {
    std::array::from_fn(|i| v[i].as_u64().unwrap_or(0) as u8)
}

fn fade(c: Rgba, opacity: f64) -> Rgba {
    [c[0], c[1], c[2], (f64::from(c[3]) * opacity).round() as u8]
}

impl Painter {
    /// The painter for a style resolved by `gulfo_browse::style::resolve`. `stats` are the
    /// values at the percentiles it `needs`, if there are any.
    pub fn new(style: &Value, stats: Option<[f64; 2]>) -> Painter {
        let opacity = style["opacity"].as_f64().unwrap_or(1.0);
        let list = |k: &str| style[k].as_array().map(Vec::as_slice).unwrap_or_default();
        let text = |v: &Value| v.as_str().map_or_else(|| v.to_string(), String::from);
        match style["kind"].as_str() {
            Some("categories") => {
                let c = list("classes");
                Painter::Categories {
                    values: c.iter().map(|c| c["value"].clone()).collect(),
                    numbers: c.iter().map(|c| number(&c["value"])).collect(),
                    entries: c.iter().map(|c| Entry { label: text(&c["label"]), color: color(&c["color"]) }).collect(),
                }
            }
            Some("ramp") => Painter::Ramp {
                stops: list("stops").iter().map(|s| (s[0].as_f64().unwrap_or(0.0), fade(color(&s[1]), opacity))).collect(),
                clip: style["clip"] == true,
            },
            Some("classes") => Painter::Classes {
                breaks: list("breaks").iter().map(|b| b.as_f64().unwrap_or(0.0)).collect(),
                entries: list("colors")
                    .iter()
                    .zip(list("labels"))
                    .map(|(c, l)| Entry { label: text(l), color: fade(color(c), opacity) })
                    .collect(),
            },
            _ => {
                let [slo, shi] = stats.unwrap_or([0.0, 1.0]);
                let finite = |k: &str, d: f64| style[k].as_f64().filter(|v| v.is_finite()).unwrap_or(d);
                let (mut lo, mut hi) = (finite("min", slo), finite("max", shi));
                if let Some(c) = style["center"].as_f64() {
                    let r = (lo - c).abs().max((hi - c).abs());
                    let r = if r > 0.0 { r } else { 1.0 };
                    (lo, hi) = (c - r, c + r);
                }
                let own: Vec<Rgba> = list("colors").iter().map(color).collect();
                let colors = if own.len() >= 2 { &own[..] } else { RAMPS[0].1 };
                Painter::spread(colors, lo, hi, opacity)
            }
        }
    }

    /// `colors` spread evenly over `lo..=hi`.
    pub fn spread(colors: &[Rgba], lo: f64, hi: f64, opacity: f64) -> Painter {
        let hi = if hi > lo { hi } else { lo + 1.0 };
        let k = (colors.len() - 1) as f64;
        let stops = colors.iter().enumerate().map(|(i, &c)| (lo + (hi - lo) * i as f64 / k, fade(c, opacity))).collect();
        Painter::Ramp { stops, clip: false }
    }

    /// The color of a value that isn't missing; transparent outside the style.
    pub fn color(&self, v: f64) -> Rgba {
        match self {
            Painter::Categories { numbers, entries, .. } => numbers.iter().position(|n| *n == Some(v)).map_or(CLEAR, |i| entries[i].color),
            Painter::Ramp { stops, clip } => {
                let (Some(first), Some(last)) = (stops.first(), stops.last()) else { return CLEAR };
                if v.is_nan() || (*clip && !(first.0..=last.0).contains(&v)) {
                    return CLEAR;
                }
                let i = stops.partition_point(|s| s.0 <= v);
                if i == 0 {
                    return first.1;
                }
                if i == stops.len() {
                    return last.1;
                }
                let ((v0, c0), (v1, c1)) = (stops[i - 1], stops[i]);
                let t = (v - v0) / (v1 - v0);
                std::array::from_fn(|k| (f64::from(c0[k]) + (f64::from(c1[k]) - f64::from(c0[k])) * t).round() as u8)
            }
            Painter::Classes { breaks, entries } => {
                let n = entries.len();
                if breaks.last() == Some(&v) {
                    return entries.last().map_or(CLEAR, |e| e.color);
                }
                match breaks.partition_point(|b| *b <= v) {
                    0 => CLEAR,
                    i if i > n => CLEAR,
                    i => entries[i - 1].color,
                }
            }
        }
    }

    /// The legend label of a value, for categories and classes.
    pub fn label(&self, v: f64) -> Option<&str> {
        match self {
            Painter::Categories { numbers, entries, .. } => numbers.iter().position(|n| *n == Some(v)).map(|i| entries[i].label.as_str()),
            _ => None,
        }
    }
}

fn number(v: &Value) -> Option<f64> {
    v.as_f64().or_else(|| v.as_bool().map(|b| b as u8 as f64))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn colors() {
        let red = json!([255, 0, 0, 255]);
        let c = Painter::new(&json!({"kind": "categories", "classes": [{"value": 1, "label": "One", "color": red}]}), None);
        assert_eq!((c.color(1.0), c.color(2.0), c.label(1.0)), ([255, 0, 0, 255], CLEAR, Some("One")));
        let r = json!({"kind": "ramp", "stops": [[0, [0, 0, 0, 255]], [10, [200, 100, 50, 255]]], "clip": false, "opacity": 0.5});
        let p = Painter::new(&r, None);
        assert_eq!((p.color(-5.0), p.color(5.0), p.color(50.0)), ([0, 0, 0, 128], [100, 50, 25, 128], [200, 100, 50, 128]));
        assert_eq!(p.color(f64::NAN), CLEAR);
        let mut r = r;
        r["clip"] = json!(true);
        let p = Painter::new(&r, None);
        assert_eq!((p.color(-0.1), p.color(10.0), p.color(10.1)), (CLEAR, [200, 100, 50, 128], CLEAR));
        let k =
            json!({"kind": "classes", "breaks": [0, 1, 5], "colors": [[1, 1, 1, 255], [2, 2, 2, 255]], "labels": ["a", "b"], "opacity": 1});
        let p = Painter::new(&k, None);
        let one = |v| p.color(v)[0];
        assert_eq!([one(-1.0), one(0.0), one(0.99), one(1.0), one(5.0), one(5.1)], [0, 1, 1, 2, 2, 0]);
    }

    #[test]
    fn stretches() {
        let s = json!({"kind": "stretch"});
        assert_eq!(needs(&s), Some([0.0, 100.0]));
        assert_eq!(needs(&json!({"kind": "stretch", "percentiles": [2.0, 98.0], "min": 0})), Some([2.0, 98.0]));
        assert_eq!(needs(&json!({"kind": "stretch", "min": 0, "max": 1})), None);
        assert_eq!(percentiles((0..=100).map(f64::from).rev().collect(), [2.0, 98.0]), Some([2.0, 98.0]));
        assert_eq!(percentiles(vec![1.0, f64::NAN, 2.0], [0.0, 75.0]), Some([1.0, 1.75]));
        assert_eq!(percentiles(vec![f64::NAN], [0.0, 100.0]), None);
        let p = Painter::new(&s, Some([10.0, 20.0]));
        assert_eq!((p.color(10.0), p.color(15.0), p.color(20.0)), (hex(0x440154), hex(0x21918c), hex(0xfde725)));
        // symmetric about the centre; equal bounds are widened
        let Painter::Ramp { stops, .. } = Painter::new(&json!({"kind": "stretch", "center": 0, "min": -1, "max": 4}), None) else {
            panic!()
        };
        assert_eq!((stops[0].0, stops[4].0), (-4.0, 4.0));
        let Painter::Ramp { stops, .. } = Painter::new(&s, Some([3.0, 3.0])) else { panic!() };
        assert_eq!((stops[0].0, stops[4].0), (3.0, 4.0));
    }
}
