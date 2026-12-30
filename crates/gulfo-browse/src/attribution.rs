//! Whom to credit for data where it's shown (SPEC §2.7 `attribution`).

use serde_json::{Value, json};

/// A credit: plain text, and the `http` or `https` URL to link it to.
#[derive(Clone, Debug, PartialEq)]
pub struct Attribution {
    pub text: String,
    pub url: Option<String>,
}

impl Attribution {
    fn parse(v: &Value) -> Option<Attribution> {
        let text = v.as_str().or_else(|| v.get("text")?.as_str())?.trim();
        let web = |u: &&str| {
            let u = u.to_ascii_lowercase();
            u.starts_with("https://") || u.starts_with("http://")
        };
        let url = v.get("url").and_then(Value::as_str).map(str::trim).filter(web);
        (!text.is_empty()).then(|| Attribution { text: text.into(), url: url.map(String::from) })
    }

    pub fn to_json(&self) -> Value {
        match &self.url {
            Some(u) => json!({"text": self.text, "url": u}),
            None => json!({"text": self.text}),
        }
    }
}

/// The credits of an array with attributes `array`, in a file with attributes `file`: the
/// array's own, or else the file's. What isn't in the form of the specification is left out.
pub fn of(array: &Value, file: &Value) -> Vec<Attribution> {
    let Some(v) = [array, file].into_iter().find_map(|a| a.get("attribution").filter(|v| !v.is_null())) else { return vec![] };
    let mut all: Vec<Attribution> = vec![];
    for a in v.as_array().map_or(std::slice::from_ref(v), Vec::as_slice).iter().filter_map(Attribution::parse) {
        if !all.contains(&a) {
            all.push(a);
        }
    }
    all
}

#[cfg(test)]
mod tests {
    use super::*;

    fn json_of(array: Value, file: Value) -> Value {
        of(&array, &file).iter().map(Attribution::to_json).collect()
    }

    #[test]
    fn forms() {
        assert_eq!(json_of(json!({}), json!({})), json!([]));
        assert_eq!(json_of(json!({}), json!({"attribution": " A survey "})), json!([{"text": "A survey"}]));
        let (a, b) = (json!({"text": "A", "url": "https://a.example/"}), json!({"text": "B"}));
        assert_eq!(json_of(json!({"attribution": [a, "B", b, a]}), json!({"attribution": "C"})), json!([a, b]));
        // only web pages are linked to, and what isn't a credit is no credit
        let odd = json!([{"text": "A", "url": "javascript:alert(1)"}, {"url": "https://a.example/"}, "", 3, null]);
        assert_eq!(json_of(json!({"attribution": odd}), json!({})), json!([{"text": "A"}]));
    }
}
