//! The units an array's values are shown in (SPEC §2.8 `display`), which may differ from those
//! they're stored in.

use serde_json::{Value, json};

/// How values are shown: `scale` times what's stored, in `units`.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    /// The units, if there are any.
    pub units: Option<String>,
    pub scale: f64,
    /// The decimals of a value as text; None for those it has.
    pub decimals: Option<usize>,
}

impl Display {
    /// How values of an array with `attrs` are shown. A `display` that isn't valid is ignored,
    /// as is any for categories.
    pub fn of(attrs: &Value) -> Display {
        let text = |v: &Value| v.as_str().filter(|u| !u.is_empty()).map(String::from);
        let stored = Display { units: text(&attrs["units"]), scale: 1.0, decimals: None };
        let d = &attrs["display"];
        if !d.is_object() || attrs["categories"].is_array() {
            return stored;
        }
        let units = match &d["units"] {
            Value::Null => Some(stored.units.clone()),
            v => v.as_str().map(|_| text(v)),
        };
        let scale = match &d["scale"] {
            Value::Null => Some(1.0),
            v => v.as_f64().filter(|s| s.is_finite() && *s > 0.0),
        };
        let decimals = match &d["decimals"] {
            Value::Null => Some(None),
            v => v.as_u64().filter(|n| *n <= 12).map(|n| Some(n as usize)),
        };
        match (units, scale, decimals) {
            (Some(units), Some(scale), Some(decimals)) => Display { units, scale, decimals },
            _ => stored,
        }
    }

    /// 1/scale where that's a whole number: dividing by it gives 1.234 for 1234, not
    /// 1.2340000000000002.
    fn divisor(&self) -> Option<f64> {
        let n = (1.0 / self.scale).round();
        (n > 1.0 && (n * self.scale - 1.0).abs() < 1e-14).then_some(n)
    }

    /// A stored value in the units shown.
    pub fn shown(&self, x: f64) -> f64 {
        self.divisor().map_or_else(|| x * self.scale, |n| x / n)
    }

    /// What's stored for a value in the units shown.
    pub fn stored(&self, x: f64) -> f64 {
        self.divisor().map_or_else(|| x / self.scale, |n| x * n)
    }

    /// The text of a stored value, without units. `single` values are 32-bit floats, which
    /// have fewer digits.
    pub fn text(&self, x: f64, single: bool) -> String {
        let y = self.shown(x);
        match self.decimals {
            Some(n) if y.is_finite() => {
                let t = format!("{y:.n$}");
                // not "-0.00"
                if t.bytes().all(|b| matches!(b, b'-' | b'0' | b'.')) { t.trim_start_matches('-').to_string() } else { t }
            }
            _ if single => (y as f32).to_string(),
            _ => y.to_string(),
        }
    }

    pub fn to_json(&self) -> Value {
        let mut d = json!({"scale": self.scale});
        if let Some(u) = &self.units {
            d["units"] = u.clone().into();
        }
        if let Some(n) = self.decimals {
            d["decimals"] = n.into();
        }
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_are_shown_in_other_units() {
        let d = Display::of(&json!({"units": "mm", "display": {"units": "m", "scale": 0.001, "decimals": 2}}));
        assert_eq!(d, Display { units: Some("m".into()), scale: 0.001, decimals: Some(2) });
        assert_eq!((d.shown(1234.0), d.stored(1.234)), (1.234, 1234.0));
        assert_eq!((d.text(1234.0, false), d.text(-1.0, false), d.text(-5678.0, false)), ("1.23".into(), "0.00".into(), "-5.68".into()));
        assert_eq!(d.to_json(), json!({"units": "m", "scale": 0.001, "decimals": 2}));
        // without decimals, a value has the digits it needs
        let d = Display::of(&json!({"display": {"scale": 0.01}}));
        assert_eq!((d.text(7.0, false), d.text(f64::from(0.1f32), true), d.units), ("0.07".into(), "0.001".into(), None));
        // a rounder scale, and one that has no whole inverse
        let feet = Display::of(&json!({"units": "m", "display": {"units": "ft", "scale": 3.28084}}));
        assert_eq!(feet.shown(1.0), 3.28084);
        assert!((feet.stored(feet.shown(12.5)) - 12.5).abs() < 1e-12);
    }

    #[test]
    fn a_display_that_is_not_valid_is_ignored() {
        let stored = Display { units: Some("mm".into()), scale: 1.0, decimals: None };
        for d in
            [json!({"scale": 0}), json!({"scale": -1}), json!({"scale": "x"}), json!({"units": 3}), json!({"decimals": 1.5}), json!("m")]
        {
            assert_eq!(Display::of(&json!({"units": "mm", "display": d})), stored, "{d}");
        }
        assert_eq!(Display::of(&json!({"units": "mm", "categories": [], "display": {"units": "m", "scale": 0.001}})), stored);
        assert_eq!(stored.text(f64::from(0.1f32), true), "0.1");
    }
}
