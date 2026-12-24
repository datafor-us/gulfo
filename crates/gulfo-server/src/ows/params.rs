//! Query parameters of map requests.

use axum::extract::Query;
use axum::http::Uri;
use gulfo_browse::selection;
use percent_encoding::percent_decode_str;

use crate::{ApiError, ApiResult};

/// The decoded segments of the part of a URL's path after `prefix`: a segment may hold an
/// encoded `/`.
pub fn segments(uri: &Uri, prefix: &str) -> ApiResult<Vec<String>> {
    let path = uri.path().strip_prefix(prefix).unwrap_or_default();
    path.split('/')
        .map(|s| percent_decode_str(s).decode_utf8().map(|s| s.into_owned()).map_err(|_| ApiError::bad("the path is not UTF-8")))
        .collect()
}

/// The query's parameters, in order. Names match whatever their case, and the last one of a
/// name counts: clients add theirs after those of the URL they were given.
pub struct Params(pub Vec<(String, String)>);

impl Params {
    pub fn parse(uri: &Uri) -> ApiResult<Params> {
        let q = Query::<Vec<(String, String)>>::try_from_uri(uri).map_err(|e| ApiError::bad(format!("the query: {e}")))?;
        Ok(Params(q.0))
    }

    /// A parameter that's given and not empty.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.0.iter().rev().find(|(k, v)| k.eq_ignore_ascii_case(name) && !v.trim().is_empty()).map(|(_, v)| v.trim())
    }

    /// Those that may choose what's shown, rather than belong to a service.
    pub fn selection(&self) -> Vec<(String, String)> {
        let chooses = |k: &str| {
            let k = k.to_ascii_lowercase();
            k == "time" || k.starts_with("dim_") || k.starts_with("param_") || !selection::reserved(&k)
        };
        self.0.iter().filter(|(k, v)| chooses(k) && !v.trim().is_empty()).cloned().collect()
    }

    pub fn number(&self, name: &str) -> ApiResult<Option<usize>> {
        self.get(name).map(|v| v.parse().map_err(|_| ApiError::bad(format!("{name} must be a whole number, not {v:?}")))).transpose()
    }

    /// Whether a yes-or-no parameter says yes.
    pub fn flag(&self, name: &str) -> bool {
        self.get(name).is_some_and(|v| matches!(v.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
    }

    /// `n` finite numbers separated by commas.
    pub fn numbers<const N: usize>(&self, name: &str) -> ApiResult<Option<[f64; N]>> {
        let Some(t) = self.get(name) else { return Ok(None) };
        let v: Vec<f64> = t.split(',').filter_map(|x| x.trim().parse().ok()).filter(|x: &f64| x.is_finite()).collect();
        match <[f64; N]>::try_from(v) {
            Ok(v) if t.split(',').count() == N => Ok(Some(v)),
            _ => Err(ApiError::bad(format!("{name} must be {N} numbers separated by commas, not {t:?}"))),
        }
    }
}
