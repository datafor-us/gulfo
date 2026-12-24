//! Long lists of regular values, such as the days of decades, as a few ranges.

use serde_json::{Map, Value, json};

use crate::cascade::display;

/// Choices of more options than this may be given as ranges.
const MANY: usize = 100;

/// The place of a value on a line, if it's a whole number or a time.
#[derive(Clone, Copy, PartialEq)]
enum At {
    Number(i64),
    Time(i64),
}

impl At {
    fn of(v: &Value) -> Option<At> {
        match v {
            Value::Number(n) => n.as_i64().map(At::Number),
            Value::String(s) => seconds(s).map(At::Time),
            _ => None,
        }
    }

    /// The step up from `self` to a value of its kind above it.
    fn to(self, next: At) -> Option<i64> {
        match (self, next) {
            (At::Number(a), At::Number(b)) | (At::Time(a), At::Time(b)) => b.checked_sub(a).filter(|s| *s > 0),
            _ => None,
        }
    }
}

/// The available options of a choice of `Browser::state` as ranges in its place:
/// `ranges: [{first, last, step?, count}]` for `options`. A choice stays as it is if it has
/// few options, any with more than its value to show, or values that don't make a tenth as
/// many ranges.
pub fn compact(choice: &mut Value) {
    if let Some(r) = choice["options"].as_array().and_then(|o| ranges(o))
        && let Some(c) = choice.as_object_mut()
    {
        c.remove("options");
        c.insert("ranges".into(), r.into());
    }
}

fn ranges(options: &[Value]) -> Option<Vec<Value>> {
    let plain = |o: &Value| {
        o["label"].as_str().is_some_and(|l| l == display(&o["value"])) && o.get("description").is_none() && o.get("group").is_none()
    };
    if options.len() <= MANY || !options.iter().all(plain) {
        return None;
    }
    let open: Vec<&Value> = options.iter().filter(|o| o["available"] == true).map(|o| &o["value"]).collect();
    let at: Vec<At> = open.iter().map(|v| At::of(v)).collect::<Option<_>>()?;
    // they go up, so that a range holds nothing the others do
    let steps: Vec<i64> = at.windows(2).map(|w| w[0].to(w[1])).collect::<Option<_>>()?;
    let mut out = vec![];
    let mut i = 0;
    while i < open.len() {
        let step = steps.get(i).copied();
        let n = steps[i.min(steps.len())..].iter().take_while(|s| Some(**s) == step).count();
        let mut r =
            Map::from_iter([("first".into(), open[i].clone()), ("last".into(), open[i + n].clone()), ("count".into(), json!(n + 1))]);
        if let Some(s) = step {
            r.insert("step".into(), if let At::Time(_) = at[i] { period(s).into() } else { s.into() });
        }
        out.push(Value::Object(r));
        if out.len() * 10 > options.len() {
            return None;
        }
        i += n + 1;
    }
    Some(out)
}

/// The ISO 8601 period between each of `times` and the next, if it's always the same.
pub fn step(times: &[String]) -> Option<String> {
    let t: Vec<i64> = times.iter().map(|t| seconds(t)).collect::<Option<_>>()?;
    let s = t.get(1)? - t[0];
    (s > 0 && t.windows(2).all(|w| w[1] - w[0] == s)).then(|| period(s))
}

/// A number of seconds as an ISO 8601 period.
fn period(s: i64) -> String {
    match s {
        s if s % 86_400 == 0 => format!("P{}D", s / 86_400),
        s if s % 3600 == 0 => format!("PT{}H", s / 3600),
        s if s % 60 == 0 => format!("PT{}M", s / 60),
        s => format!("PT{s}S"),
    }
}

/// Seconds since 1970 of `YYYY-MM-DD` or `YYYY-MM-DDTHH:MM:SS`, with or without `Z`.
pub fn seconds(t: &str) -> Option<i64> {
    let t = t.strip_suffix('Z').unwrap_or(t);
    let (date, time) = t.split_once('T').unwrap_or((t, "00:00:00"));
    let of = |s: &str, sep: char, widths: [usize; 3]| -> Option<[i64; 3]> {
        let p: Vec<&str> = s.split(sep).collect();
        let ok = p.len() == 3 && p.iter().zip(widths).all(|(p, w)| p.len() == w && p.bytes().all(|b| b.is_ascii_digit()));
        ok.then(|| [0, 1, 2].map(|i| p[i].parse().expect("digits")))
    };
    let [y, m, d] = of(date, '-', [4, 2, 2])?;
    let [hour, min, sec] = of(time, ':', [2, 2, 2])?;
    if !(1..=12).contains(&m) {
        return None;
    }
    // days from the start of the 400-year cycle that begins in March
    let y = if m <= 2 { y - 1 } else { y };
    let (era, yoe) = (y.div_euclid(400), y.rem_euclid(400));
    let doy = (153 * ((m + 9) % 12) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some(days * 86_400 + hour * 3600 + min * 60 + sec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps() {
        assert_eq!(seconds("1970-01-01"), Some(0));
        assert_eq!(seconds("2000-03-01T01:00:00Z"), Some(951_872_400));
        assert_eq!((seconds("2030"), seconds("2030-01-01T00:00:00.5"), seconds("2030-13-01")), (None, None, None));
        let of = |t: &[&str]| step(&t.iter().map(|t| t.to_string()).collect::<Vec<_>>());
        assert_eq!(of(&["2024-02-28", "2024-02-29", "2024-03-01"]).as_deref(), Some("P1D"));
        assert_eq!(of(&["2023-12-31T18:00:00", "2024-01-01T00:00:00"]).as_deref(), Some("PT6H"));
        assert_eq!(of(&["2024-01-01", "2024-02-01", "2024-03-01"]), None);
    }

    fn choice(values: &[Value]) -> Value {
        let o: Vec<Value> = values.iter().map(|v| json!({"value": v, "label": display(v), "available": true})).collect();
        json!({"key": "k", "options": o, "value": values[0]})
    }

    #[test]
    fn regular_values_become_ranges() {
        let mut c = choice(&(0..150).map(|i| json!(i * 5)).collect::<Vec<_>>());
        // gaps are where there's no data
        for i in [0, 40, 41] {
            c["options"][i]["available"] = false.into();
        }
        compact(&mut c);
        let r = |first: i64, last: i64, count: usize| json!({"first": first, "last": last, "step": 5, "count": count});
        assert_eq!(c, json!({"key": "k", "value": 0, "ranges": [r(5, 195, 39), r(210, 745, 108)]}));
        // days, over a leap day, and one on its own
        let days = (1..=12).flat_map(|m| (1..=28).map(move |d| json!(format!("2024-{m:02}-{d:02}"))));
        let mut c = choice(&days.chain([json!("2025-06-01")]).collect::<Vec<_>>());
        compact(&mut c);
        let all = c["ranges"].as_array().unwrap();
        assert_eq!((all.len(), all.iter().map(|r| r["count"].as_u64().unwrap()).sum::<u64>()), (13, 337));
        assert_eq!(all[0], json!({"first": "2024-01-01", "last": "2024-01-28", "step": "P1D", "count": 28}));
        assert_eq!(all[12], json!({"first": "2025-06-01", "last": "2025-06-01", "count": 1}));
    }

    #[test]
    fn other_choices_keep_their_options() {
        let same = |mut c: Value| {
            let before = c.clone();
            compact(&mut c);
            assert_eq!(c, before);
        };
        let n = |f: &dyn Fn(i64) -> Value| choice(&(0..200).map(f).collect::<Vec<_>>());
        same(choice(&(0..100).map(Value::from).collect::<Vec<_>>()));
        same(n(&|i| json!(i * i)));
        same(n(&|i| json!(-i)));
        same(n(&|i| json!(i as f64 / 8.0)));
        same(n(&|i| json!(format!("run {i}"))));
        let mut c = n(&|i| json!(i));
        c["options"][7]["label"] = "Lucky".into();
        same(c);
    }
}
