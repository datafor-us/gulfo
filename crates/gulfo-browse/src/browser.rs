//! A browsing session over a library, collection index, file or analysis: the choices to
//! show for a requested selection, and reads of what was chosen.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use gulfo::analysis::levels::Prefer;
use gulfo::analysis::plan::{self, Analysis, Dataset, Paths, Schema};
use gulfo::analysis::remote::{RemoteDataset, Source};
use gulfo::data::NdArray;
use gulfo::{Collection, Error, File, Grid, GridSource, Grids, HttpOptions, Library, ReadOptions, Result, is_url};
use serde_json::{Map, Value, json};

use crate::attribution::{self, Attribution};
use crate::tools::{self, Tool};
use crate::units::Display;
use crate::{cascade, facets, level, ranges, selection, style, urls};

/// An opened dataset.
pub enum Kind {
    File(Arc<File>),
    Collection(Arc<Collection>),
    Analysis(Arc<Analysis>),
    /// A dataset on a Gulfo server (SERVER.md).
    Remote(Arc<RemoteDataset>),
}

pub struct Target {
    /// The dataset's id in its library, or the file name for one opened directly.
    pub id: String,
    pub title: String,
    pub location: PathBuf,
    pub kind: Kind,
}

impl Target {
    fn dataset(&self) -> &dyn Dataset {
        match &self.kind {
            Kind::File(f) => &**f,
            Kind::Collection(c) => &**c,
            Kind::Analysis(a) => &**a,
            Kind::Remote(r) => &**r,
        }
    }

    pub fn array_names(&self) -> Vec<String> {
        self.dataset().array_names()
    }

    pub fn schema(&self, array: &str) -> Result<Schema> {
        self.dataset().schema(array)
    }

    pub fn grid(&self, array: &str) -> Result<Arc<Grid>> {
        Ok(self.schema(array)?.grid)
    }

    /// Coverage rows of a file's array; collections and analyses don't keep coverage.
    pub fn coverage(&self, array: &str) -> Result<Option<Vec<Vec<i64>>>> {
        match &self.kind {
            Kind::File(f) => Ok(Some(f.array(array).ok_or_else(|| value_err(format!("no array {array:?}")))?.coverage()?)),
            Kind::Remote(r) => Ok(r.coverage(array)?.map(|c| (*c).clone())),
            _ => Ok(None),
        }
    }

    /// The cross product of per-dimension positions at `level`; `prefer` applies to analyses.
    pub fn read(&self, array: &str, idx: &[Vec<usize>], level: usize, prefer: Prefer) -> Result<NdArray> {
        match &self.kind {
            Kind::Analysis(a) => a.read_with(array, idx, level, prefer),
            Kind::Remote(r) => r.read_with(array, idx, level, Some(prefer)),
            _ => self.dataset().read(array, idx, level),
        }
    }

    /// Whether reads at `level` with `prefer` give exact values.
    pub fn is_exact(&self, array: &str, level: usize, prefer: Prefer) -> Result<bool> {
        match &self.kind {
            Kind::Analysis(a) => a.is_exact(array, level, prefer),
            Kind::Remote(r) => r.is_exact(array, level, prefer),
            _ => Ok(true),
        }
    }

    pub fn kind_name(&self) -> &'static str {
        match &self.kind {
            Kind::File(_) => "file",
            Kind::Collection(_) => "collection",
            Kind::Analysis(_) => "analysis",
            Kind::Remote(r) => match r.kind.as_str() {
                "analysis" => "analysis",
                "collection" => "collection",
                _ => "file",
            },
        }
    }

    /// The dataset, to read through the `Dataset` trait.
    pub fn as_dataset(&self) -> &dyn Dataset {
        self.dataset()
    }
}

enum Root {
    /// `records` are the datasets to browse; templates are left out, and the dimension
    /// tools among them kept in `tools`.
    Library {
        lib: Arc<Library>,
        facets: Vec<Value>,
        records: Vec<Value>,
        tools: Vec<Tool>,
    },
    Single(Arc<Target>),
}

/// A browsing session (see the crate docs).
pub struct Browser {
    pub location: PathBuf,
    root: Root,
    grids: Arc<Grids>,
    http: HttpOptions,
    opened: Mutex<HashMap<String, Arc<Target>>>,
}

fn value_err(m: impl Into<String>) -> Error {
    Error::Value(m.into())
}

fn is_library(p: &Path) -> bool {
    let s = p.to_string_lossy();
    s.ends_with(gulfo::library::LIBRARY_NAME) || (is_url(p) && s.ends_with('/')) || (!is_url(p) && p.is_dir())
}

fn stem(p: &Path) -> String {
    let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    for ext in [".gulfo-analysis.yaml", ".gulfo-analysis.json", ".gulfoc", ".gulfo"] {
        if let Some(s) = name.strip_suffix(ext) {
            return s.to_string();
        }
    }
    name
}

/// Whether a library record is a template: an analysis with a parameter without a default.
fn is_template(rec: &Value) -> bool {
    rec.get("params").and_then(Value::as_object).is_some_and(|p| p.values().any(|d| d.get("default").is_none()))
}

fn title_of(attrs: &Value, id: &str) -> String {
    attrs.get("title").and_then(Value::as_str).unwrap_or(id).to_string()
}

impl Browser {
    /// Open a library (a `gulfo-library.json`, or a directory or URL prefix ending in `/`
    /// holding one), a collection index (`.gulfoc`), an analysis file or a Gulfo file.
    pub fn open(location: impl AsRef<Path>, http: HttpOptions) -> Result<Browser> {
        Browser::open_with(location, vec![], http)
    }

    /// `open`, also looking in `sources` for grids that files name by fingerprint only.
    pub fn open_with(location: impl AsRef<Path>, mut sources: Vec<GridSource>, http: HttpOptions) -> Result<Browser> {
        let loc = location.as_ref().to_path_buf();
        if is_library(&loc) {
            let lib = Arc::new(Library::open_with(&loc, &http)?);
            sources.insert(0, lib.grid_source());
            let grids = Arc::new(Grids::new(sources).with_http(http.clone()));
            return Browser::from_library(lib, grids, http);
        }
        let grids = Arc::new(Grids::new(sources).with_http(http.clone()));
        let id = stem(&loc);
        let t = open_target(&loc, &id, None, &json!({}), &grids, &http)?;
        Ok(Browser { location: loc, root: Root::Single(Arc::new(t)), grids, http, opened: Mutex::new(HashMap::new()) })
    }

    /// A session over a library already read, finding grids in `grids`.
    pub fn from_library(lib: Arc<Library>, grids: Arc<Grids>, http: HttpOptions) -> Result<Browser> {
        let mut lists: Vec<Vec<Value>> = Vec::new();
        let mut records = Vec::new();
        let mut tools = Vec::new();
        lib.walk(&mut |l| {
            lists.push(l.data.get("facets").and_then(Value::as_array).cloned().unwrap_or_default());
            for d in l.datasets() {
                let Some(h) = d.get("href").and_then(Value::as_str) else { continue };
                let mut r = d.clone();
                r["_location"] = l.href(h)?.to_string_lossy().into_owned().into();
                if let Some(t) = Tool::parse(&r) {
                    tools.push(t);
                } else if !is_template(&r) && r.get("listed") != Some(&Value::Bool(false)) {
                    records.push(r);
                }
            }
            Ok(())
        })?;
        let refs: Vec<&[Value]> = lists.iter().map(Vec::as_slice).collect();
        let root = Root::Library { facets: facets::merge(&refs), records, tools, lib: lib.clone() };
        Ok(Browser { location: lib.location.clone(), root, grids, http, opened: Mutex::new(HashMap::new()) })
    }

    /// A session over an analysis given as text (YAML, or JSON if `json_doc`), with paths
    /// relative to `base` and dataset ids looked up in the library at `library`; URLs are
    /// read with `http`.
    pub fn from_analysis(
        text: &str,
        json_doc: bool,
        base: PathBuf,
        library: Option<&Path>,
        id: &str,
        http: HttpOptions,
    ) -> Result<Browser> {
        let lib = library.map(|l| Library::open_with(l, &http)).transpose()?.map(Arc::new);
        let grids = Arc::new(Grids::new(lib.iter().map(|l| l.grid_source()).collect()).with_http(http.clone()));
        let server = lib.as_ref().map(|l| l.server()).transpose()?.flatten();
        let paths = Paths::new(base.clone(), grids.clone(), lib).with_http(http.clone());
        let a = plan::build(gulfo::analysis::doc::parse(text, json_doc)?, &paths, &Map::new())?;
        let title = a.title.clone().unwrap_or_else(|| id.to_string());
        // a server that takes analysis documents evaluates one whose inputs are all library
        // datasets, and sends just the results (SERVER.md §5)
        let pushed = match server {
            Some(c) if c.custom_analyses() && a.inputs.iter().all(|i| i.dataset.is_some() && i.href.is_none()) => {
                let src = Source::Analysis(json!({"doc": text, "format": if json_doc { "json" } else { "yaml" }, "params": {}}));
                RemoteDataset::open(c, src, &grids).ok()
            }
            _ => None,
        };
        let kind = match pushed {
            Some(r) => Kind::Remote(Arc::new(r)),
            None => Kind::Analysis(Arc::new(a)),
        };
        let t = Target { id: id.into(), title, location: base.clone(), kind };
        Ok(Browser { location: base, root: Root::Single(Arc::new(t)), grids, http, opened: Mutex::new(HashMap::new()) })
    }

    /// "library", or the kind of the dataset opened directly.
    pub fn kind(&self) -> &'static str {
        match &self.root {
            Root::Library { .. } => "library",
            Root::Single(t) => t.kind_name(),
        }
    }

    /// The library's title, or the dataset's.
    pub fn title(&self) -> String {
        match &self.root {
            Root::Library { lib, .. } => {
                lib.title().map(String::from).unwrap_or_else(|| stem(lib.location.parent().unwrap_or(&lib.location)))
            }
            Root::Single(t) => t.title.clone(),
        }
    }

    /// The dataset with `id`, opened once.
    pub fn target(&self, id: &str) -> Result<Arc<Target>> {
        match &self.root {
            Root::Single(t) if t.id == id || id.is_empty() => Ok(t.clone()),
            Root::Single(_) => Err(value_err(format!("no dataset {id:?}"))),
            Root::Library { lib, records, .. } => {
                if let Some(t) = self.opened.lock().unwrap().get(id) {
                    return Ok(t.clone());
                }
                let r = records
                    .iter()
                    .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
                    .ok_or_else(|| value_err(format!("no dataset {id:?} in the library")))?;
                let loc = PathBuf::from(r["_location"].as_str().unwrap_or_default());
                let t = Arc::new(match lib.server()? {
                    Some(c) => remote_target(c, Source::Id(id.to_string()), id, &loc, r, &self.grids)?,
                    None => open_target(&loc, id, Some(lib), r, &self.grids, &self.http)?,
                });
                self.opened.lock().unwrap().insert(id.to_string(), t.clone());
                Ok(t)
            }
        }
    }

    /// The datasets a session offers, in library order (one, for a dataset opened directly):
    /// `[{id, title, kind, description?, facets}]`, with `facets` the dataset's facet values.
    pub fn datasets(&self) -> Value {
        match &self.root {
            Root::Single(t) => json!([{"id": t.id, "title": t.title, "kind": t.kind_name(), "facets": {}}]),
            Root::Library { records, .. } => records
                .iter()
                .map(|r| {
                    let mut d = json!({
                        "id": r.get("id").cloned().unwrap_or(Value::Null),
                        "title": facets::title(r),
                        "kind": r.get("kind").and_then(Value::as_str).unwrap_or("file"),
                        "facets": r.pointer("/attrs/facets").filter(|f| f.is_object()).cloned().unwrap_or_else(|| json!({})),
                    });
                    if let Some(x) = r.get("description").filter(|x| x.is_string()) {
                        d["description"] = x.clone();
                    }
                    d
                })
                .collect(),
        }
    }

    /// The choices for the selection `req` (`{"facets", "dataset", "array", "dims"}`, each
    /// optional), and what they select:
    ///
    /// - `choices`: facet, dataset, array, then catalog column and axis choices, in order,
    ///   each `{stage, key, long_name, options: [{value, label, available}], value}`;
    /// - `selection`: the full selection, in the shape of `req`;
    /// - `read`: `{dataset, array, entry, positions}`, or null when nothing can be read;
    /// - `array`: the chosen array's `dtype`, `fill_value`, `levels`, `attrs`, `grid` and
    ///   `title`, and its `attribution`, whom to credit: a list of `{text, url}`, the `url` only if
    ///   there is one (`attribution::of`); `style`: its symbology (`style::resolve`);
    ///   `display`: the `units` values are shown in, the `scale` to multiply them by, and their
    ///   `decimals` (`units::Display`); `name`: a layer name;
    /// - `maps`: URLs of maps of it (`urls::map_urls`), when a Gulfo server draws them.
    ///
    /// With `"compact": true` in `req`, a choice of many regular values has `ranges` in place
    /// of its `options` (`ranges::compact`).
    pub fn state(&self, req: &Value) -> Result<Value> {
        let dims = req.get("dims").and_then(Value::as_object).cloned().unwrap_or_default();
        self.state_of(req, &|_| dims.clone())
    }

    /// The same for a selection written as the parameters of a URL, decoded: `dataset`,
    /// `array`, `facet_<name>`, dimensions as map URLs have them (`selection`), `tool` as JSON
    /// and `compact=true`. As in `state`, what names nothing is ignored.
    pub fn state_query(&self, query: &[(String, String)]) -> Result<Value> {
        let mut req = json!({"facets": {}});
        let mut dims = vec![];
        for (k, v) in query {
            match k.as_str() {
                "dataset" | "array" => req[k] = v.clone().into(),
                "compact" => req[k] = (v == "true").into(),
                "tool" => req[k] = serde_json::from_str(v).map_err(|e| value_err(format!("tool isn't JSON: {e}")))?,
                _ => match k.strip_prefix("facet_") {
                    Some(name) => {
                        let Root::Library { records, .. } = &self.root else { continue };
                        let values: Vec<Value> = records.iter().map(|r| facets::facet(r, name)).collect();
                        if let Some(x) = selection::find(&values, v) {
                            req["facets"][name] = x;
                        }
                    }
                    None => dims.push((k.clone(), v.clone())),
                },
            }
        }
        self.state_of(&req, &|sc| selection::wanted(sc, &dims))
    }

    /// The state for `req`, whose values for the dimensions of an array are `dims`.
    fn state_of(&self, req: &Value, dims: &dyn Fn(&Schema) -> Map<String, Value>) -> Result<Value> {
        let mut st = self.choose(req, dims)?;
        if req["compact"] == true
            && let Some(c) = st["choices"].as_array_mut()
        {
            c.iter_mut().for_each(ranges::compact);
        }
        Ok(st)
    }

    fn choose(&self, req: &Value, asked: &dyn Fn(&Schema) -> Map<String, Value>) -> Result<Value> {
        let obj = |k: &str| req.get(k).and_then(Value::as_object).cloned().unwrap_or_default();
        let s = |k: &str| req.get(k).and_then(Value::as_str);
        let mut choices = Vec::new();
        let mut selection = json!({});
        let mut here: Vec<&Tool> = vec![];
        let target = match &self.root {
            Root::Single(t) => t.clone(),
            Root::Library { facets: f, records, tools, .. } => {
                let (ch, fsel, i) = facets::cascade(f, records, &obj("facets"), s("dataset"));
                choices.extend(ch);
                selection["facets"] = Value::Object(fsel);
                let Some(i) = i else {
                    return Ok(json!({"choices": choices, "selection": selection, "read": null}));
                };
                here = tools.iter().filter(|t| t.applies(&records[i])).collect();
                self.target(records[i]["id"].as_str().unwrap_or_default())?
            }
        };
        selection["dataset"] = target.id.clone().into();
        let names = target.array_names();
        let schemas: Vec<Schema> = names.iter().map(|n| target.schema(n)).collect::<Result<_>>()?;
        let array = s("array").and_then(|a| names.iter().position(|n| n == a)).unwrap_or(0);
        let Some(name) = names.get(array) else {
            return Ok(json!({"choices": choices, "selection": selection, "read": null}));
        };
        let opts: Vec<Value> = names
            .iter()
            .zip(&schemas)
            .map(|(n, sc)| json!({"value": n, "label": sc.attrs.get("long_name").and_then(Value::as_str).unwrap_or(n), "available": true}))
            .collect();
        choices.push(json!({"stage": "array", "key": "array", "long_name": "Array", "options": opts, "value": name}));
        selection["array"] = name.clone().into();
        let sc = &schemas[array];
        here.retain(|t| t.takes_array(&sc.attrs));
        let cov = target.coverage(name)?;
        let mut d = cascade::cascade(&sc.catalog, &sc.axes, sc.shape(0)[0], cov.as_deref(), &sc.attrs, &asked(sc));
        if !here.is_empty() {
            let list: Vec<Value> = here.iter().map(|t| t.summary()).collect();
            d.choices.iter_mut().for_each(|c| c["tools"] = list.clone().into());
        }
        let base_title = if names.len() > 1 || target.title == *name {
            format!("{} – {}", target.title, style::title(&sc.attrs, name))
        } else {
            target.title.clone()
        };
        let tool = req.get("tool").and_then(|t| {
            let tool = here.iter().find(|x| t.get("id").and_then(Value::as_str) == Some(x.id.as_str()))?;
            let dim = t.get("dimension").and_then(Value::as_str)?;
            let row = d.choices.iter().position(|c| c["key"] == dim)?;
            Some((*tool, row, t))
        });
        let Some((tool, row, treq)) = tool else {
            selection["dims"] = Value::Object(d.selection.clone());
            let rows = std::mem::take(&mut d.choices);
            return self.finish(choices, rows, selection, &target, name, sc, d, base_title);
        };
        // a dimension tool on row `row`: its parameters replace the row's value
        let dim = d.choices[row]["key"].as_str().unwrap_or_default().to_string();
        let dflt = sc.attrs.get("default").and_then(|x| x.get(&dim));
        let treq_params = treq.get("params").and_then(Value::as_object).cloned().unwrap_or_default();
        let (pchoices, pvals) = tools::param_choices(tool, &d.choices[row], &treq_params, dflt);
        let mut tsel = json!({"id": tool.id, "dimension": dim, "params": pvals});
        let mut params = pvals.clone();
        tool.bind(&mut params, &target.id, &dim, name);
        let mut base = d.choices;
        base[row]["tool"] = tool.id.clone().into();
        let mut dims = d.selection;
        dims.remove(&dim);
        let inst = match self.instance(tool, &params) {
            Ok(t) => t,
            Err(e) => {
                base.splice(row + 1..row + 1, pchoices);
                choices.extend(base);
                selection["dims"] = Value::Object(dims);
                selection["tool"] = tsel;
                return Ok(json!({"choices": choices, "selection": selection, "read": null, "error": e.to_string()}));
            }
        };
        let onames = inst.array_names();
        let out = treq.get("output").and_then(Value::as_str).and_then(|o| onames.iter().position(|n| n == o)).unwrap_or(0);
        let Some(oname) = onames.get(out) else {
            return Ok(json!({"choices": choices, "selection": selection, "read": null, "error": "the tool has no outputs"}));
        };
        let osc = inst.schema(oname)?;
        let mut want = asked(&osc);
        want.remove(&dim);
        let d2 = cascade::cascade(&osc.catalog, &osc.axes, osc.shape(0)[0], None, &osc.attrs, &want);
        // the input's rows, in order, with the output's choices for the dimensions it keeps
        let mut rows = Vec::new();
        for (i, c) in base.into_iter().enumerate() {
            if i == row {
                rows.push(c);
                rows.extend(pchoices.iter().cloned());
            } else if let Some(c2) = d2.choices.iter().find(|x| x["key"] == c["key"]) {
                let mut c2 = c2.clone();
                if let Some(t) = c.get("tools") {
                    c2["tools"] = t.clone();
                }
                rows.push(c2);
            }
        }
        let extra: Vec<Value> =
            d2.choices.iter().filter(|x| !rows.iter().any(|r| r["stage"] == "dims" && r["key"] == x["key"])).cloned().collect();
        rows.extend(extra);
        if onames.len() > 1 {
            let opts: Vec<Value> = onames.iter().map(|n| json!({"value": n, "label": n, "available": true})).collect();
            rows.insert(
                row + 1 + pchoices.len(),
                json!({"stage": "output", "key": "output", "long_name": "Output", "options": opts, "value": oname}),
            );
            tsel["output"] = oname.clone().into();
        }
        let label = |c: &Value| -> Option<String> {
            c["options"].as_array()?.iter().find(|o| cascade::same(&o["value"], &c["value"]))?["label"].as_str().map(String::from)
        };
        // "(year: 2040, 2030; Scale 2)": the values along the dimension, then the literals
        let one = |c: &Value, v: &Value| {
            let o = c["options"].as_array().and_then(|os| os.iter().find(|o| cascade::same(&o["value"], v)));
            o.and_then(|o| o["label"].as_str()).map(String::from).unwrap_or_else(|| cascade::display(v))
        };
        // a `values` parameter shows each of its values
        let shown_value = |c: &Value| match &c["value"] {
            Value::Array(xs) => xs.iter().map(|v| one(c, v)).collect::<Vec<_>>().join(", "),
            v => label(c).unwrap_or_else(|| one(c, v)),
        };
        let (vparams, lparams): (Vec<&Value>, Vec<&Value>) = pchoices.iter().partition(|c| c.get("dimension").is_some());
        let dname = rows[row]["long_name"].as_str().unwrap_or(&dim).to_string();
        // a tool with no values, such as a spread, is named by its dimension alone: "(year)"
        let mut vals = if vparams.is_empty() {
            dname
        } else {
            format!("{dname}: {}", vparams.iter().map(|c| shown_value(c)).collect::<Vec<_>>().join(", "))
        };
        for c in lparams {
            vals += &format!("; {} {}", c["long_name"].as_str().unwrap_or_default(), shown_value(c));
        }
        let title = format!("{base_title} – {} ({vals})", tool.title);
        for (k, v) in &d2.selection {
            dims.insert(k.clone(), v.clone());
        }
        selection["dims"] = Value::Object(dims);
        selection["tool"] = tsel;
        let shown: Vec<Value> = rows.iter().filter(|r| r["stage"] == "dims" && r["key"] != dim.as_str()).cloned().collect();
        let mut st = self.finish(choices, rows, selection, &inst, oname, &osc, d2, title)?;
        // the layer name lists the output's dimension values, not the parameters again
        let labels: Vec<String> = shown.iter().filter_map(label).collect();
        if !labels.is_empty() {
            st["name"] = format!("{base_title} – {} ({vals}): {}", tool.title, labels.join(", ")).into();
        }
        Ok(st)
    }

    /// A tool's instance with `params`, opened once.
    fn instance(&self, tool: &Tool, params: &Map<String, Value>) -> Result<Arc<Target>> {
        let Root::Library { lib, .. } = &self.root else { return Err(value_err("tools need a library")) };
        let key = format!("{}?{}", tool.id, Value::Object(params.clone()));
        if let Some(t) = self.opened.lock().unwrap().get(&key) {
            return Ok(t.clone());
        }
        let t = if let Some(c) = lib.server()? {
            let src = Source::Analysis(json!({"id": tool.id, "params": params}));
            let r = RemoteDataset::open(c, src, &self.grids)?;
            let title = r.title.clone().unwrap_or_else(|| tool.title.clone());
            Arc::new(Target { id: key.clone(), title, location: lib.location.clone(), kind: Kind::Remote(Arc::new(r)) })
        } else {
            let paths = Paths::new(PathBuf::new(), self.grids.clone(), Some(lib.clone())).with_http(self.http.clone());
            let a = paths.analysis_by_id(&tool.id, params)?;
            let title = a.title.clone().unwrap_or_else(|| tool.title.clone());
            Arc::new(Target { id: key.clone(), title, location: lib.location.clone(), kind: Kind::Analysis(Arc::new(a)) })
        };
        self.opened.lock().unwrap().insert(key, t.clone());
        Ok(t)
    }

    /// The state for the cascade `d` over array `name` of `target`, with `choices` before
    /// the dimension rows `rows`, and `title` the layer name before the dimension labels.
    #[allow(clippy::too_many_arguments)]
    fn finish(
        &self,
        mut choices: Vec<Value>,
        rows: Vec<Value>,
        selection: Value,
        target: &Target,
        name: &str,
        sc: &Schema,
        d: cascade::Dims,
        title: String,
    ) -> Result<Value> {
        let labels: Vec<String> = rows
            .iter()
            .filter(|c| c["stage"] == "dims")
            .filter_map(|c| {
                c["options"].as_array()?.iter().find(|o| cascade::same(&o["value"], &c["value"]))?["label"].as_str().map(String::from)
            })
            .collect();
        choices.extend(rows);
        let positions: Option<Vec<usize>> = d.positions.iter().copied().collect();
        let read = match (d.entry, positions) {
            (Some(e), Some(p)) => json!({"dataset": target.id, "array": name, "entry": e, "positions": p}),
            _ => Value::Null,
        };
        let layer = if labels.is_empty() { title } else { format!("{title}: {}", labels.join(", ")) };
        let mut st = json!({
            "choices": choices,
            "selection": selection,
            "read": read,
            "array": {
                "dtype": sc.dtype.name(),
                "fill_value": sc.fill.map(|f| f.to_json()),
                "levels": sc.levels,
                "attrs": sc.attrs,
                "grid": grid_info(&sc.grid),
                "title": style::title(&sc.attrs, name),
                "kind": target.kind_name(),
                "attribution": attribution::of(&sc.attrs, &target.dataset().attrs()).iter().map(Attribution::to_json).collect::<Vec<_>>(),
            },
            "style": style::resolve(&sc.attrs),
            "display": Display::of(&sc.attrs).to_json(),
            "name": layer,
        });
        if !st["read"].is_null()
            && let Root::Library { lib, .. } = &self.root
            && let Some(m) = self.maps(&st, &lib.location.to_string_lossy(), &lib.data["server"])
        {
            st["maps"] = m;
        }
        Ok(st)
    }

    /// The URLs of maps of what `st`, a state, selects, if the library at URL `location`, whose
    /// record's `server` object is `server`, has a server that draws them (`urls::map_urls`).
    pub fn maps(&self, st: &Value, location: &str, server: &Value) -> Option<Value> {
        let Root::Library { lib, tools, .. } = &self.root else { return None };
        let none = Map::new();
        let mut query = vec![];
        let selection = &st["selection"];
        let mut id = st["read"]["dataset"].as_str()?;
        let name = st["read"]["array"].as_str()?;
        let grid = self.grid(id, name).ok()?;
        if let Some(t) = selection["tool"]["id"].as_str() {
            // the tool's analysis, with its parameters
            let tool = tools.iter().find(|x| x.id == t)?;
            let mut params = selection["tool"]["params"].as_object().cloned().unwrap_or_default();
            tool.bind(&mut params, selection["dataset"].as_str()?, selection["tool"]["dimension"].as_str()?, selection["array"].as_str()?);
            let (_, rec) = lib.dataset_by_id(t).ok()??;
            query = urls::params_query(&rec["params"], &params)?;
            id = t;
        }
        query.extend(urls::dims_query(selection["dims"].as_object().unwrap_or(&none)));
        let whole = if let Grid::Subset(s) = &*grid { &s.grid } else { &grid };
        let cells = whole.fingerprint().filter(|_| matches!(&**whole, Grid::Irregular(_)));
        urls::map_urls(location, server, id, name, &query, cells)
    }

    /// Read what `read` (from `state`) selects at `spatial` positions (rows and columns of a
    /// regular grid, or cells) and `level`: an array of the spatial shape.
    pub fn read(&self, read: &Value, spatial: Vec<Vec<usize>>, level: usize, prefer: Prefer) -> Result<NdArray> {
        let (t, name, mut idx) = self.request(read)?;
        let shape: Vec<usize> = spatial.iter().map(Vec::len).collect();
        idx.extend(spatial);
        let mut a = t.read(&name, &idx, level, prefer)?;
        a.shape = shape;
        Ok(a)
    }

    /// The target, array and leading positions (entry, axes) of a `read` object.
    fn request(&self, read: &Value) -> Result<(Arc<Target>, String, Vec<Vec<usize>>)> {
        let id = read.get("dataset").and_then(Value::as_str).unwrap_or_default();
        let name = read.get("array").and_then(Value::as_str).ok_or_else(|| value_err("read has no array"))?;
        let entry = read.get("entry").and_then(Value::as_u64).ok_or_else(|| value_err("read has no entry"))? as usize;
        let t = self.target(id)?;
        let mut idx = vec![vec![entry]];
        for p in read.get("positions").and_then(Value::as_array).map(Vec::as_slice).unwrap_or_default() {
            idx.push(vec![p.as_u64().ok_or_else(|| value_err("positions must be integers"))? as usize]);
        }
        Ok((t, name.to_string(), idx))
    }

    /// Whether reading `read` at `level` with `prefer` gives exact values.
    pub fn is_exact(&self, read: &Value, level: usize, prefer: Prefer) -> Result<bool> {
        let (t, name, _) = self.request(read)?;
        t.is_exact(&name, level, prefer)
    }

    /// The grid of an array.
    pub fn grid(&self, dataset: &str, array: &str) -> Result<Arc<Grid>> {
        self.target(dataset)?.grid(array)
    }

    /// The overview level to draw `array` at with `pixel_size` map units per screen pixel
    /// (`level::level_for`).
    pub fn level_for(&self, dataset: &str, array: &str, pixel_size: f64, min_pixels: f64) -> Result<usize> {
        let sc = self.target(dataset)?.schema(array)?;
        Ok(level::level_for(&level::cell_sizes(&sc.grid, sc.levels)?, pixel_size, min_pixels))
    }

    /// Check an analysis document against this session's library: its outputs' schemas,
    /// or the error.
    pub fn validate_analysis(&self, text: &str, json_doc: bool, base: PathBuf) -> Value {
        let lib = match &self.root {
            Root::Library { lib, .. } => Some(lib.clone()),
            Root::Single(_) => None,
        };
        let paths = Paths::new(base, self.grids.clone(), lib).with_http(self.http.clone());
        let r = gulfo::analysis::doc::parse(text, json_doc).and_then(|d| plan::build(d, &paths, &Map::new()));
        match r {
            Ok(a) => {
                let outs: Vec<Value> = a
                    .outputs
                    .iter()
                    .filter_map(|o| {
                        let sc = a.schema(&o.name).ok()?;
                        Some(json!({
                            "name": o.name, "dtype": sc.dtype.name(), "levels": sc.levels,
                            "entries": sc.shape(0)[0], "axes": sc.axes.iter().map(|x| &x.name).collect::<Vec<_>>(),
                            "catalog": sc.catalog.names(),
                        }))
                    })
                    .collect();
                json!({"ok": true, "outputs": outs, "hash": a.hash})
            }
            Err(e) => json!({"ok": false, "error": e.to_string()}),
        }
    }

    /// The library's location, if this session browses one.
    pub fn library(&self) -> Option<&Path> {
        match &self.root {
            Root::Library { lib, .. } => Some(&lib.location),
            Root::Single(_) => None,
        }
    }

    /// The library's own record: its `gulfo-library.json`, if this session browses one.
    pub fn library_record(&self) -> Option<&Value> {
        match &self.root {
            Root::Library { lib, .. } => Some(&lib.data),
            Root::Single(_) => None,
        }
    }

    /// The library record of the dataset with `id`, if it's one to browse.
    pub fn record(&self, id: &str) -> Option<&Value> {
        match &self.root {
            Root::Library { records, .. } => records.iter().find(|r| r["id"] == id),
            Root::Single(_) => None,
        }
    }

    /// The grids found so far, and where others are looked for.
    pub fn grids(&self) -> &Arc<Grids> {
        &self.grids
    }

    /// Whether the session reads through a Gulfo server (SERVER.md) rather than the files.
    pub fn served(&self) -> bool {
        match &self.root {
            Root::Library { lib, .. } => matches!(lib.server(), Ok(Some(_))),
            Root::Single(t) => matches!(t.kind, Kind::Remote(_)),
        }
    }
}

/// The dataset `source` of the server `client` talks to, as library record `rec` at `loc`.
fn remote_target(
    client: Arc<gulfo::protocol::Client>,
    source: Source,
    id: &str,
    loc: &Path,
    rec: &Value,
    grids: &Arc<Grids>,
) -> Result<Target> {
    let r = RemoteDataset::open(client, source, grids)?;
    let title = rec.get("title").and_then(Value::as_str).map(String::from).unwrap_or_else(|| match &r.title {
        Some(t) => t.clone(),
        None => title_of(&r.attrs(), id),
    });
    Ok(Target { id: id.into(), title, location: loc.to_path_buf(), kind: Kind::Remote(Arc::new(r)) })
}

/// Open the dataset with `id` in `lib` or a child library, listed or not: through the
/// library's server when it has one (SERVER.md), else from its file, read with the
/// library's HTTP options.
pub fn open_dataset(lib: &Arc<Library>, id: &str, grids: &Arc<Grids>) -> Result<Target> {
    let (loc, rec) = lib.dataset_by_id(id)?.ok_or_else(|| value_err(format!("no dataset {id:?} in the library")))?;
    match lib.server()? {
        Some(c) => remote_target(c, Source::Id(id.to_string()), id, &loc, &rec, grids),
        None => open_target(&loc, id, Some(lib), &rec, grids, &lib.http),
    }
}

/// Open the dataset at `loc` (a library record `rec` of `lib`, or `{}`).
pub fn open_target(
    loc: &Path,
    id: &str,
    lib: Option<&Arc<Library>>,
    rec: &Value,
    grids: &Arc<Grids>,
    http: &HttpOptions,
) -> Result<Target> {
    let s = loc.to_string_lossy();
    let kind = rec.get("kind").and_then(Value::as_str).unwrap_or(if plan::is_analysis(&s) {
        "analysis"
    } else if s.ends_with(".gulfoc") {
        "collection"
    } else {
        "file"
    });
    let (kind, attrs) = match kind {
        "analysis" => {
            let a = match lib {
                Some(l) => {
                    Paths::new(PathBuf::new(), grids.clone(), Some(l.clone())).with_http(http.clone()).analysis_by_id(id, &Map::new())?
                }
                None => {
                    let base = loc.parent().map(Path::to_path_buf).unwrap_or_default();
                    Paths::new(base, grids.clone(), None).with_http(http.clone()).analysis(loc, &Map::new())?
                }
            };
            let attrs = json!({"title": a.title});
            (Kind::Analysis(Arc::new(a)), attrs)
        }
        "collection" => {
            let opts = ReadOptions { http: http.clone(), ..ReadOptions::default() };
            let c = Collection::open_with(loc, grids.clone(), opts)?;
            (Kind::Collection(Arc::new(c)), json!({}))
        }
        "file" => {
            let f = File::open_with(loc, grids, http)?;
            let attrs = f.attrs().clone();
            (Kind::File(Arc::new(f)), attrs)
        }
        k => return Err(value_err(format!("dataset {id:?} has unknown kind {k:?}"))),
    };
    let title = rec.get("title").and_then(Value::as_str).map(String::from).unwrap_or_else(|| title_of(&attrs, id));
    Ok(Target { id: id.into(), title, location: loc.to_path_buf(), kind })
}

/// A grid's description: `type`, `crs` (the grid's CRS string), `levels`, `shapes` (spatial
/// shape per level), and a regular grid's `transform`.
pub fn grid_info(g: &Grid) -> Value {
    let mut v = json!({
        "type": g.kind(), "crs": g.crs(), "fingerprint": g.fingerprint(), "levels": g.levels(),
        "shapes": (0..=g.levels()).map(|l| g.spatial_shape(l)).collect::<Vec<_>>(),
    });
    if let Grid::Regular(r) = g {
        v["transform"] = json!(r.transform);
    }
    v
}
