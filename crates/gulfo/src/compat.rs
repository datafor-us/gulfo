//! Compatibility rules (SPEC §2.6) and name rules (SPEC §1.2).

use serde_json::Value;
use unicode_normalization::is_nfc;

use crate::error::{Result, value_err};

/// Features this implementation supports (SPEC §2.6). Version 0.1 defines none.
pub const FEATURES: &[&str] = &[];

/// Features in the `requires` of `obj` that this implementation doesn't support: those of
/// `read`, and with `write` also those of `write`.
pub fn unsupported(obj: &Value, write: bool) -> Vec<String> {
    let Some(req) = obj.get("requires") else { return Vec::new() };
    let lists: &[&str] = if write { &["read", "write"] } else { &["read"] };
    let mut out = Vec::new();
    for l in lists {
        for f in req.get(*l).and_then(Value::as_array).into_iter().flatten() {
            let name = f.as_str().map(String::from).unwrap_or_else(|| f.to_string());
            if !FEATURES.contains(&name.as_str()) {
                out.push(name);
            }
        }
    }
    out
}

/// Fail if `obj` needs a feature this implementation doesn't support.
pub fn check_requires(obj: &Value, write: bool, what: &str) -> Result<()> {
    let u = unsupported(obj, write);
    if u.is_empty() {
        return Ok(());
    }
    let verb = if write { "modifying" } else { "reading" };
    Err(crate::error::format_err(format!("{verb} {what} needs unsupported features: {}", u.join(", "))))
}

/// Axis names reserved for the entry and spatial dimensions.
pub const RESERVED_AXES: &[&str] = &["entry", "y", "x", "cell"];

/// Check a name against SPEC §1.2: non-empty, NFC, no control characters.
pub fn check_name(kind: &str, name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(value_err(format!("{kind} name must not be empty")));
    }
    if name.chars().any(|c| c.is_control()) {
        return Err(value_err(format!("{kind} name {name:?} has control characters")));
    }
    if !is_nfc(name) {
        return Err(value_err(format!("{kind} name {name:?} is not in Unicode Normalization Form C")));
    }
    Ok(())
}

/// Check an axis name: a valid name that isn't reserved.
pub fn check_axis_name(name: &str) -> Result<()> {
    check_name("axis", name)?;
    if RESERVED_AXES.contains(&name) {
        return Err(value_err(format!("axis name {name:?} is reserved")));
    }
    Ok(())
}

/// Check the column names of a catalog: valid, unique, no `__` prefix, and none equal to an
/// axis name.
pub fn check_catalog_names<'a>(names: impl IntoIterator<Item = &'a str>, axes: &[&str]) -> Result<()> {
    let mut seen = std::collections::HashSet::new();
    for n in names {
        check_name("catalog column", n)?;
        if n.starts_with("__") {
            return Err(value_err(format!("catalog column name {n:?} must not start with \"__\"")));
        }
        if axes.contains(&n) {
            return Err(value_err(format!("catalog column {n:?} has the name of an axis")));
        }
        if !seen.insert(n) {
            return Err(value_err(format!("catalog column {n:?} appears twice")));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(check_name("array", "sal").is_ok());
        assert!(check_name("array", "").is_err());
        assert!(check_name("array", "a\u{1}b").is_err());
        assert!(check_name("array", "a\u{85}b").is_err());
        assert!(check_name("array", "e\u{301}").is_err()); // decomposed é
        assert!(check_name("array", "\u{e9}").is_ok());
        assert!(check_axis_name("cell").is_err());
        assert!(check_catalog_names(["a", "__b"], &[]).is_err());
        assert!(check_catalog_names(["a", "t"], &["t"]).is_err());
        assert!(check_catalog_names(["a", "a"], &[]).is_err());
    }

    #[test]
    fn requires() {
        let v = serde_json::json!({"requires": {"read": ["x"], "write": ["y"]}});
        assert_eq!(unsupported(&v, false), vec!["x"]);
        assert_eq!(unsupported(&v, true), vec!["x", "y"]);
        assert!(unsupported(&serde_json::json!({}), true).is_empty());
    }
}
