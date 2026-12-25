//! Default symbology from array attrs (SPEC §2.7 `categories`, §2.8 `style`), resolved to
//! a description every client draws the same way. Colors become `[r, g, b, a]` (0-255).

use serde_json::{Value, json};

use crate::cascade::display;
use crate::units::Display;

/// Colors for categories without one: Tableau 10, then repeated.
const PALETTE: [&str; 10] = ["#4e79a7", "#f28e2b", "#e15759", "#76b7b2", "#59a14f", "#edc948", "#b07aa1", "#ff9da7", "#9c755f", "#bab0ac"];

/// `#rrggbb` or `#rrggbbaa` as `[r, g, b, a]`.
pub fn rgba(s: &str) -> Option<[u8; 4]> {
    let h = s.strip_prefix('#')?;
    if !(h.len() == 6 || h.len() == 8) || !h.is_ascii() {
        return None;
    }
    let b = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([b(0)?, b(2)?, b(4)?, if h.len() == 8 { b(6)? } else { 255 }])
}

fn color(v: Option<&Value>) -> Result<[u8; 4], String> {
    let s = v.and_then(Value::as_str).ok_or("a color is missing")?;
    rgba(s).ok_or_else(|| format!("{s:?} is not a #rrggbb or #rrggbbaa color"))
}

fn number(v: &Value) -> Result<f64, String> {
    v.as_f64().ok_or_else(|| format!("{v} is not a number"))
}

fn increasing(v: &[f64]) -> bool {
    v.windows(2).all(|w| w[0] < w[1])
}

/// A legend title from `long_name` (or `name`) and the units values are shown in.
pub fn title(attrs: &Value, name: &str) -> String {
    let n = attrs.get("long_name").and_then(Value::as_str).unwrap_or(name);
    match Display::of(attrs).units {
        Some(u) if u != "1" => format!("{n} ({u})"),
        _ => n.to_string(),
    }
}

/// The symbology for an array with `attrs`:
///
/// - `{"kind": "categories", "classes": [{"value", "label", "color"}]}`;
/// - `{"kind": "ramp", "stops": [[value, color]], "clip", "opacity"}`;
/// - `{"kind": "classes", "breaks", "colors", "labels", "opacity"}`;
/// - `{"kind": "stretch", "min"?, "max"?, "percentiles"?, "colors"?, "center"?, "opacity"?}`:
///   the client stretches `colors` (its own without them) evenly over `min`..`max`, taking
///   missing bounds from the data (at `percentiles` `[low, high]` of its values, else its
///   extremes), and widens the range to be symmetric about `center` if given.
///   This is also the default without a legend, with `valid_min` and `valid_max` as bounds.
///
/// Values are as they're stored, and labels made from them in the units they're shown in.
/// An invalid `style` gives `stretch` with a `warning`.
pub fn resolve(attrs: &Value) -> Value {
    match resolve_checked(attrs) {
        Ok(v) => v,
        Err(e) => {
            let mut s = stretch(attrs);
            s["warning"] = format!("style ignored: {e}").into();
            s
        }
    }
}

fn stretch(attrs: &Value) -> Value {
    let mut s = json!({"kind": "stretch"});
    for (k, a) in [("min", "valid_min"), ("max", "valid_max")] {
        if let Some(v) = attrs.get(a).filter(|v| v.is_number()) {
            s[k] = v.clone();
        }
    }
    s
}

fn resolve_checked(attrs: &Value) -> Result<Value, String> {
    if let Some(cats) = attrs.get("categories").and_then(Value::as_array) {
        return categories(cats, &[]);
    }
    match attrs.get("style").filter(|s| !s.is_null()) {
        Some(st) => resolve_style(attrs, st),
        None => Ok(stretch(attrs)),
    }
}

/// The styles an array with `attrs` offers besides its own (SPEC §2.8 `styles`): their names
/// and titles. Those that aren't valid are left out, as is one named `default`.
pub fn offered(attrs: &Value) -> Vec<(String, String)> {
    let styles = attrs.get("styles").and_then(Value::as_object);
    let ok = |(n, s): (&String, &Value)| {
        let plain = !n.is_empty() && n.trim() == n && !n.starts_with('{');
        let usable = plain && !n.eq_ignore_ascii_case("default") && resolve_style(attrs, s).is_ok();
        usable.then(|| (n.clone(), s.get("title").and_then(Value::as_str).unwrap_or(n).to_string()))
    };
    styles.into_iter().flatten().filter_map(ok).collect()
}

/// `cats`, with the labels of those in `known` that have the same value where they have none.
fn categories(cats: &[Value], known: &[Value]) -> Result<Value, String> {
    let mut classes = Vec::new();
    for (i, c) in cats.iter().enumerate() {
        let v = c.get("value").ok_or("a category has no value")?;
        let col = match c.get("color") {
            Some(x) => color(Some(x))?,
            None => rgba(PALETTE[i % PALETTE.len()]).unwrap(),
        };
        let label = |c: &Value| c.get("label").and_then(Value::as_str).map(String::from);
        let label = label(c).or_else(|| known.iter().find(|k| k.get("value") == Some(v)).and_then(label));
        classes.push(json!({"value": v, "label": label.unwrap_or_else(|| display(v)), "color": col}));
    }
    Ok(json!({"kind": "categories", "classes": classes}))
}

/// The symbology of an array with `attrs` in the style `st` (an object as `style` is) instead
/// of its own, as `resolve` describes it, or what's wrong with `st`.
pub fn resolve_style(attrs: &Value, st: &Value) -> Result<Value, String> {
    let opacity = st.get("opacity").map(number).transpose()?.unwrap_or(1.0);
    if !(0.0..=1.0).contains(&opacity) {
        return Err("opacity must be between 0 and 1".into());
    }
    match st.get("type").and_then(Value::as_str) {
        Some("categories") => {
            let list = |v: &Value| v.get("categories").and_then(Value::as_array).cloned();
            let mut out = categories(&list(st).ok_or("a style of categories needs categories")?, &list(attrs).unwrap_or_default())?;
            for c in out["classes"].as_array_mut().expect("a list") {
                let a = c["color"][3].as_f64().unwrap_or(255.0);
                c["color"][3] = json!((a * opacity).round() as u8);
            }
            Ok(out)
        }
        Some("ramp") => {
            let stops = st.get("stops").and_then(Value::as_array).ok_or("a ramp needs stops")?;
            let mut out = Vec::new();
            let mut vals = Vec::new();
            for s in stops {
                let pair = s.as_array().filter(|p| p.len() == 2).ok_or("a stop is a [value, color] pair")?;
                vals.push(number(&pair[0])?);
                out.push(json!([pair[0], color(pair.get(1))?]));
            }
            if out.len() < 2 || !increasing(&vals) {
                return Err("a ramp needs at least two stops in increasing order".into());
            }
            let clip = st.get("clip").and_then(Value::as_bool).unwrap_or(false);
            Ok(json!({"kind": "ramp", "stops": out, "clip": clip, "opacity": opacity}))
        }
        Some("classes") => {
            let breaks = st.get("breaks").and_then(Value::as_array).ok_or("classes need breaks")?;
            let b: Vec<f64> = breaks.iter().map(number).collect::<Result<_, _>>()?;
            let colors = st.get("colors").and_then(Value::as_array).ok_or("classes need colors")?;
            if b.len() < 2 || !increasing(&b) || colors.len() + 1 != b.len() {
                return Err("classes need n + 1 increasing breaks and n colors".into());
            }
            let colors: Vec<[u8; 4]> = colors.iter().map(|c| color(Some(c))).collect::<Result<_, _>>()?;
            let labels: Vec<Value> = match st.get("labels").and_then(Value::as_array) {
                Some(l) if l.len() == colors.len() => l.clone(),
                Some(_) => return Err("classes need one label per color".into()),
                None => {
                    let d = Display::of(attrs);
                    let as_stored = d.scale == 1.0 && d.decimals.is_none();
                    let text = |i: usize| if as_stored { display(&breaks[i]) } else { d.text(b[i], false) };
                    (0..colors.len()).map(|i| format!("{} – {}", text(i), text(i + 1)).into()).collect()
                }
            };
            Ok(json!({"kind": "classes", "breaks": breaks, "colors": colors, "labels": labels, "opacity": opacity}))
        }
        Some("stretch") => {
            let mut out = stretch(attrs);
            out["opacity"] = opacity.into();
            for k in ["min", "max", "center"] {
                if let Some(v) = st.get(k) {
                    number(v)?;
                    out[k] = v.clone();
                }
            }
            if let (Some(a), Some(b)) = (st.get("min").and_then(Value::as_f64), st.get("max").and_then(Value::as_f64))
                && a >= b
            {
                return Err("a stretch needs min < max".into());
            }
            if let Some(p) = st.get("percentiles") {
                let p: Vec<f64> = p
                    .as_array()
                    .filter(|p| p.len() == 2)
                    .ok_or("percentiles are [low, high]")?
                    .iter()
                    .map(number)
                    .collect::<Result<_, _>>()?;
                if !(0.0 <= p[0] && p[0] < p[1] && p[1] <= 100.0) {
                    return Err("percentiles need 0 <= low < high <= 100".into());
                }
                out["percentiles"] = json!(p);
            }
            if let Some(c) = st.get("colors") {
                let c = c.as_array().filter(|c| c.len() >= 2).ok_or("a stretch needs at least two colors")?;
                out["colors"] = c.iter().map(|x| color(Some(x))).collect::<Result<Vec<_>, _>>()?.into();
            }
            Ok(out)
        }
        t => Err(format!("unknown style type {}", t.map_or("(none)".into(), |t| format!("{t:?}")))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn styles() {
        let c = resolve(&json!({"categories": [{"value": 1, "label": "Water", "color": "#0000ff"}, {"value": 2}]}));
        assert_eq!(c["classes"][0]["color"], json!([0, 0, 255, 255]));
        assert_eq!(c["classes"][1]["label"], "2");
        let r = resolve(&json!({"style": {"type": "ramp", "stops": [[0, "#000000"], [10, "#ffffff80"]], "clip": true}}));
        assert_eq!(r["stops"][1], json!([10, [255, 255, 255, 128]]));
        assert_eq!(r["opacity"], 1.0);
        let k = resolve(&json!({"style": {"type": "classes", "breaks": [0, 1, 5], "colors": ["#111111", "#222222"]}}));
        assert_eq!(k["labels"], json!(["0 – 1", "1 – 5"]));
        let k = json!({"units": "mm", "display": {"units": "m", "scale": 0.001, "decimals": 1},
            "style": {"type": "classes", "breaks": [0, 1000, 5500], "colors": ["#111111", "#222222"]}});
        assert_eq!((&resolve(&k)["labels"], &resolve(&k)["breaks"]), (&json!(["0.0 – 1.0", "1.0 – 5.5"]), &json!([0, 1000, 5500])));
        assert_eq!(title(&k, "z"), "z (m)");
        let bad = resolve(&json!({"valid_min": 0, "style": {"type": "ramp", "stops": [[1, "#000000"], [0, "#ffffff"]]}}));
        assert_eq!(bad["kind"], "stretch");
        assert_eq!(bad["min"], 0);
        assert!(bad["warning"].as_str().unwrap().contains("increasing"));
        let s = resolve(&json!({"valid_min": -1, "style": {"type": "stretch", "colors": ["#0000ff", "#ffffff", "#ff0000"], "center": 0}}));
        assert_eq!((s["kind"].clone(), s["min"].clone(), s["center"].clone()), (json!("stretch"), json!(-1), json!(0)));
        assert_eq!(s["colors"][2], json!([255, 0, 0, 255]));
        assert!(resolve(&json!({"style": {"type": "stretch", "colors": ["#000000"]}}))["warning"].is_string());
        let p = resolve(&json!({"style": {"type": "stretch", "percentiles": [2, 98]}}));
        assert_eq!(p["percentiles"], json!([2.0, 98.0]));
        assert!(resolve(&json!({"style": {"type": "stretch", "percentiles": [98, 2]}}))["warning"].is_string());
        assert_eq!(title(&json!({"long_name": "Stage", "units": "m"}), "s"), "Stage (m)");
    }

    #[test]
    fn other_styles() {
        let a = json!({"categories": [{"value": 1, "label": "Water", "color": "#0000ff"}], "styles": {
            "plain": {"type": "categories", "categories": [{"value": 1, "color": "#111111"}, {"value": 2}], "opacity": 0.5},
            "steps": {"title": "In steps", "type": "classes", "breaks": [0, 1], "colors": ["#222222"]},
            "default": {"type": "stretch"},
            "broken": {"type": "ramp"}}});
        assert_eq!(offered(&a), [("plain".into(), "plain".into()), ("steps".into(), "In steps".to_string())]);
        let c = resolve_style(&a, &a["styles"]["plain"]).unwrap();
        assert_eq!(c["classes"][0], json!({"value": 1, "label": "Water", "color": [17, 17, 17, 128]}));
        assert_eq!(c["classes"][1]["label"], "2");
        assert_eq!(resolve(&a)["classes"][0]["color"], json!([0, 0, 255, 255]));
        assert!(offered(&json!({})).is_empty());
        for (st, says) in [
            (json!({"type": "stretch", "min": 5, "max": 5}), "min < max"),
            (json!({"type": "categories"}), "needs categories"),
            (json!({"type": "nope"}), "nope"),
            (json!([1]), "(none)"),
        ] {
            assert!(resolve_style(&a, &st).unwrap_err().contains(says), "{st}");
        }
    }
}
