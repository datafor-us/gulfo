//! Libraries (SPEC §8.3): a `weft-library.json` index of datasets, grids and crosswalks.
//! Only what grid lookup needs is implemented here.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use crate::error::{Result, bail};
use crate::remote::{is_url, join, read_all};

pub const LIBRARY_NAME: &str = "weft-library.json";
pub const VERSION: u64 = 1;

pub struct Library {
    pub location: PathBuf,
    pub data: Value,
    kids: Mutex<HashMap<String, Arc<Library>>>,
}

impl Library {
    /// Read a library: a `weft-library.json` path or URL, or a directory or URL prefix
    /// (ending in `/`) that holds one.
    pub fn open(location: impl AsRef<Path>) -> Result<Library> {
        let mut loc = location.as_ref().to_path_buf();
        if is_url(&loc) {
            if let Some(s) = loc.to_str().filter(|s| s.ends_with('/')) {
                loc = PathBuf::from(format!("{s}{LIBRARY_NAME}"));
            }
        } else if loc.is_dir() {
            loc.push(LIBRARY_NAME);
        }
        let data: Value = serde_json::from_slice(&read_all(&loc)?)?;
        if data.get("weft_library").and_then(Value::as_u64) != Some(VERSION) {
            bail!("{}: not a weft library (version {})", loc.display(), data.get("weft_library").unwrap_or(&Value::Null));
        }
        Ok(Library { location: loc, data, kids: Mutex::new(HashMap::new()) })
    }

    fn list(&self, key: &str) -> &[Value] {
        self.data.get(key).and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default()
    }

    /// `href` resolved against the library's location.
    pub fn href(&self, href: &str) -> PathBuf {
        join(&self.location, href)
    }

    fn child(&self, href: &str) -> Result<Arc<Library>> {
        let mut kids = self.kids.lock().unwrap();
        if let Some(k) = kids.get(href) {
            return Ok(k.clone());
        }
        let k = Arc::new(Library::open(self.href(href))?);
        kids.insert(href.to_string(), k.clone());
        Ok(k)
    }

    /// A file holding the grid with `fingerprint`: this library's grid records first, then
    /// the children that list it.
    pub fn grid_href(&self, fingerprint: &str) -> Result<Option<PathBuf>> {
        for g in self.list("grids") {
            if g.get("fingerprint").and_then(Value::as_str) == Some(fingerprint) {
                if let Some(h) = g.get("href").and_then(Value::as_str) {
                    return Ok(Some(self.href(h)));
                }
            }
        }
        for c in self.list("children") {
            let lists = c.get("grids").and_then(Value::as_array).is_some_and(|g| g.iter().any(|x| x.as_str() == Some(fingerprint)));
            if let (true, Some(h)) = (lists, c.get("href").and_then(Value::as_str)) {
                if let Some(p) = self.child(h)?.grid_href(fingerprint)? {
                    return Ok(Some(p));
                }
            }
        }
        Ok(None)
    }
}
