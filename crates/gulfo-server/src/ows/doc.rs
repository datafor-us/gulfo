//! The documents services describe themselves with, which hold absolute URLs.

use axum::http::{HeaderMap, header};
use axum::response::{IntoResponse, Response};

/// Text for XML content or a quoted attribute. Characters XML can't hold are left out.
pub fn esc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\t' | '\n' | '\r' => out.push(c),
            c if c < ' ' || c == '\u{fffe}' || c == '\u{ffff}' => {}
            c => out.push(c),
        }
    }
    out
}

/// The server's URL as the client sees it, ending in `/`: the one it was given, or what
/// proxies and the request say.
pub fn base_url(public: Option<&str>, headers: &HeaderMap) -> String {
    if let Some(u) = public {
        return format!("{}/", u.trim_end_matches('/'));
    }
    // a chain of proxies lists the one nearest the client first
    let first = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()?.split(',').next()).map(str::trim).filter(|v| !v.is_empty());
    let scheme = first("x-forwarded-proto").filter(|s| *s == "https").unwrap_or("http");
    let host = first("x-forwarded-host").or_else(|| headers.get(header::HOST)?.to_str().ok()).unwrap_or("localhost");
    let prefix = first("x-forwarded-prefix").unwrap_or_default().trim_matches('/');
    if prefix.is_empty() { format!("{scheme}://{host}/") } else { format!("{scheme}://{host}/{prefix}/") }
}

pub fn answer(content_type: &'static str, body: impl IntoResponse) -> Response {
    ([(header::CONTENT_TYPE, content_type)], body).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls() {
        let mut h = HeaderMap::new();
        h.insert("host", "127.0.0.1:8080".parse().unwrap());
        assert_eq!(base_url(None, &h), "http://127.0.0.1:8080/");
        h.insert("x-forwarded-proto", "https".parse().unwrap());
        h.insert("x-forwarded-host", "maps.example.org, inner".parse().unwrap());
        h.insert("x-forwarded-prefix", "/gulfo/".parse().unwrap());
        assert_eq!(base_url(None, &h), "https://maps.example.org/gulfo/");
        assert_eq!(base_url(Some("https://a.example/x"), &h), "https://a.example/x/");
        assert_eq!(esc("a<b & \"c\"\u{1}"), "a&lt;b &amp; &quot;c&quot;");
    }
}
