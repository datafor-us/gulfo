//! `reduce` (ANALYSIS §4.5): entries grouped by catalog columns, or an axis reduced whole or
//! binned, folded into aggregates in a fixed order (entry order, axis order; §9.3).

use std::cmp::Ordering;
use std::collections::HashMap;

use serde_json::{Map, Value};

use crate::array::Axis;
use crate::data::DType;
use crate::error::Result;
use crate::table::{ColType, Column, Table};

use super::doc::{ReduceSpec, Weight};
use super::err;
use super::exec::{Region, dedup};
use super::plan::{Analysis, Columns, Key, NodeOp, Schema, default_fill, eval_cols, keys};
use super::tile::{Prep, TILE};
use super::value::{Arr, Col, V, format_date, format_timestamp};

/// Elements a reduction evaluates its source over at a time.
const BATCH: usize = 1 << 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Agg {
    Sum,
    Mean,
    Min,
    Max,
    First,
    Last,
    Mode,
    Count,
    ArgMin,
    ArgMax,
    /// The largest value minus the smallest.
    Range,
    /// The (weighted) population standard deviation.
    Std,
}

impl Agg {
    pub fn parse(s: &str) -> Result<Agg> {
        Ok(match s {
            "sum" => Agg::Sum,
            "mean" => Agg::Mean,
            "min" => Agg::Min,
            "max" => Agg::Max,
            "first" => Agg::First,
            "last" => Agg::Last,
            "mode" => Agg::Mode,
            "count" => Agg::Count,
            "argmin" => Agg::ArgMin,
            "argmax" => Agg::ArgMax,
            "range" => Agg::Range,
            "std" => Agg::Std,
            "count_by_value" | "quantile" => return Err(err(format!("aggregate {s:?} is reserved for a later version"))),
            _ => return Err(err(format!("unknown aggregate {s:?}"))),
        })
    }

    fn takes_weights(self) -> bool {
        matches!(self, Agg::Sum | Agg::Mean | Agg::Mode | Agg::Std)
    }
}

/// Which source elements each output element folds.
#[derive(Clone, Debug)]
pub enum Reduction {
    /// The source entries of each output entry, in entry order.
    Entries { groups: Vec<Vec<usize>> },
    /// Source axis `axis` replaced by `new_axes` axes (none for a whole-axis reduction): the
    /// source positions of each combination of new positions (row-major), in axis order.
    Axis { axis: usize, new_axes: usize, members: Vec<Vec<usize>> },
}

// ---------------------------------------------------------------------------------------
// building
// ---------------------------------------------------------------------------------------

/// The reduction a `reduce` step does on a source with schema `sch`, its aggregate and
/// weights (per source entry or axis position), and the result's schema.
pub(super) fn build(sch: &Schema, r: &ReduceSpec, params: &Map<String, Value>) -> Result<(Reduction, Agg, Option<Vec<f64>>, Schema)> {
    let agg = Agg::parse(&r.aggregate)?;
    if r.weight.is_some() && !agg.takes_weights() {
        return Err(err(format!("{} ignores weights: remove \"weight\"", r.aggregate)));
    }
    let mut schema = sch.clone();
    schema.attrs = Value::Object(Map::new());
    schema.overview = None;
    let (how, weights, arg_axis) = match &r.axis {
        None => {
            if matches!(agg, Agg::ArgMin | Agg::ArgMax) {
                return Err(err(format!("{} reduces an axis: give \"axis\"", r.aggregate)));
            }
            let (groups, catalog) = entry_groups(&sch.catalog, r)?;
            let weights = match &r.weight {
                Some(w) => Some(entry_weights(&sch.catalog, w)?),
                None => None,
            };
            schema.chunks[0] = sch.chunks[0].clamp(1, groups.len().max(1));
            schema.catalog = catalog;
            (Reduction::Entries { groups }, weights, None)
        }
        Some(name) => {
            let i = sch.axis(name).ok_or_else(|| err(format!("no axis {name:?}")))?;
            let a = &sch.axes[i];
            let (members, new) = axis_bins(sch, i, r, params)?;
            let weights = match &r.weight {
                Some(Weight::Text(t)) => Some(axis_weights(a, t, params)?),
                Some(Weight::Map(..)) => return Err(err("along an axis, a weight is an expression")),
                None => None,
            };
            let mut chunks = sch.chunks[..1 + i].to_vec();
            chunks.extend(new.iter().map(|x| x.len().max(1)));
            chunks.extend_from_slice(&sch.chunks[2 + i..]);
            schema.chunks = chunks;
            let n_new = new.len();
            schema.axes.splice(i..i + 1, new);
            (Reduction::Axis { axis: i, new_axes: n_new, members }, weights, Some(a))
        }
    };
    let weighted = weights.is_some();
    let dtype = match agg {
        Agg::Sum if !weighted && !sch.dtype.is_float() => DType::Int64,
        Agg::Sum | Agg::Mean | Agg::Std => DType::Float64,
        Agg::Count => DType::Int64,
        Agg::Range if !sch.dtype.is_float() => DType::Int64,
        Agg::Range => DType::Float64,
        Agg::Min | Agg::Max | Agg::First | Agg::Last | Agg::Mode => sch.dtype,
        Agg::ArgMin | Agg::ArgMax => {
            let a = arg_axis.unwrap();
            match &a.values.ty {
                ColType::Prim(d) if *d != DType::Bool => *d,
                t => {
                    return Err(err(format!(
                        "{} gives values of axis {:?}, whose type {} an array can't hold",
                        r.aggregate,
                        a.name,
                        t.name()
                    )));
                }
            }
        }
    };
    schema.fill = if dtype == sch.dtype { sch.fill } else { default_fill(dtype) };
    schema.dtype = dtype;
    Ok((how, agg, weights, schema))
}

/// The groups of entries and the output catalog for a reduction over entries.
fn entry_groups(cat: &Table, r: &ReduceSpec) -> Result<(Vec<Vec<usize>>, Table)> {
    let named = r.over.as_ref().or(r.by.as_ref()).unwrap();
    for c in named {
        if cat.column(c).is_none() {
            return Err(err(format!("{c:?} is not a catalog column")));
        }
    }
    let n = cat.rows;
    let col_keys = |c: &Column| -> Result<Vec<Key>> {
        Col::from_column(c)
            .map(|x| keys(&x))
            .map_err(|_| err(format!("can't group by catalog column {:?} of type {}", c.name, c.ty.name())))
    };
    let key_cols: Vec<&Column> = match &r.over {
        Some(over) => cat.columns.iter().filter(|c| !over.contains(&c.name)).collect(),
        None => cat.columns.iter().filter(|c| named.contains(&c.name)).collect(),
    };
    let ks: Vec<Vec<Key>> = key_cols.iter().map(|c| col_keys(c)).collect::<Result<_>>()?;
    let mut index: HashMap<Vec<Key>, usize> = HashMap::new();
    let mut groups: Vec<Vec<usize>> = Vec::new();
    for e in 0..n {
        let k: Vec<Key> = ks.iter().map(|c| c[e].clone()).collect();
        let g = *index.entry(k).or_insert_with(|| {
            groups.push(vec![]);
            groups.len() - 1
        });
        groups[g].push(e);
    }
    if groups.is_empty() && r.by.as_ref().is_some_and(|b| b.is_empty()) {
        groups.push(vec![]);
    }
    let mut keep: Vec<String> = key_cols.iter().map(|c| c.name.clone()).collect();
    if r.by.is_some() {
        // columns that are the same in every entry of each group stay
        for c in &cat.columns {
            if keep.contains(&c.name) {
                continue;
            }
            let Ok(k) = col_keys(c) else { continue };
            if groups.iter().all(|g| g.iter().all(|&e| k[e] == k[g[0]])) {
                keep.push(c.name.clone());
            }
        }
    }
    let firsts: Vec<usize> = groups.iter().map(|g| g.first().copied().unwrap_or(0)).collect();
    let mut out = if n == 0 { Table { rows: groups.len(), columns: vec![] } } else { cat.take(&firsts) };
    out.columns.retain(|c| keep.contains(&c.name));
    Ok((groups, out))
}

fn check_weight(w: f64, what: impl FnOnce() -> String) -> Result<f64> {
    if !w.is_finite() || w < 0.0 {
        return Err(err(format!("{}: weight {w} is not finite and non-negative", what())));
    }
    Ok(w)
}

/// A catalog value as a weight map key: its JSON text, without quotes for strings.
fn key_text(c: &Col, i: usize) -> Option<String> {
    if !c.is_valid(i) {
        return None;
    }
    Some(match &c.arr {
        Arr::Null(_) => return None,
        Arr::Bool(v) => v[i].to_string(),
        Arr::Int(v) => v[i].to_string(),
        Arr::Float(v) if v[i].fract() == 0.0 && v[i].abs() < 9.0e15 => (v[i] as i64).to_string(),
        Arr::Float(v) => v[i].to_string(),
        Arr::Str(v) => v[i].to_string(),
        Arr::Date(v) => format_date(v[i] as i64),
        Arr::Ts(v, u) => format_timestamp(v[i], *u),
    })
}

fn entry_weights(cat: &Table, w: &Weight) -> Result<Vec<f64>> {
    let (name, map) = match w {
        Weight::Text(c) => (c, None),
        Weight::Map(c, m) => (c, Some(m)),
    };
    let col = cat.column(name).ok_or_else(|| err(format!("weight: {name:?} is not a catalog column")))?;
    let c = Col::from_column(col)?;
    (0..cat.rows)
        .map(|e| {
            let w = match map {
                None => match &c.arr {
                    _ if !c.is_valid(e) => return Err(err(format!("weight column {name:?} is null in entry {e}"))),
                    Arr::Int(v) => v[e] as f64,
                    Arr::Float(v) => v[e],
                    _ => return Err(err(format!("weight column {name:?} is not numeric"))),
                },
                Some(m) => {
                    let k = key_text(&c, e).ok_or_else(|| err(format!("weight: {name:?} is null in entry {e}")))?;
                    m.iter().find(|(x, _)| *x == k).map(|(_, w)| *w).ok_or_else(|| err(format!("weight: no weight for {name} = {k}")))?
                }
            };
            check_weight(w, || format!("entry {e}"))
        })
        .collect()
}

/// `end - start` of an axis's bounds, if it has them.
fn durations(a: &Axis, params: &Map<String, Value>) -> Result<Option<Col>> {
    let Some((s, e)) = &a.bounds else { return Ok(None) };
    let cols = vec![("s".to_string(), Col::from_column(s)?), ("e".to_string(), Col::from_column(e)?)];
    Ok(Some(eval_cols("e - s", Columns { cols, params, functions: vec![] }, a.len())?))
}

fn axis_scope<'a>(a: &Axis, params: &'a Map<String, Value>) -> Result<Columns<'a>> {
    let functions = match durations(a, params)? {
        Some(d) => vec![("duration".to_string(), a.name.clone(), d)],
        None => vec![],
    };
    Ok(Columns { cols: vec![(a.name.clone(), Col::from_column(&a.values)?)], params, functions })
}

fn axis_weights(a: &Axis, text: &str, params: &Map<String, Value>) -> Result<Vec<f64>> {
    if a.bounds.is_none() && text.contains("duration") {
        return Err(err(format!("duration({}) needs the axis's bounds", a.name)));
    }
    let c = eval_cols(text, axis_scope(a, params)?, a.len())?;
    (0..a.len())
        .map(|i| {
            let w = match &c.arr {
                _ if !c.is_valid(i) => return Err(err(format!("weight {text:?} is missing at {} position {i}", a.name))),
                Arr::Int(v) => v[i] as f64,
                Arr::Float(v) => v[i],
                Arr::Bool(v) => v[i] as u8 as f64,
                _ => return Err(err(format!("weight {text:?} is not numeric"))),
            };
            check_weight(w, || format!("{} position {i}", a.name))
        })
        .collect()
}

/// Order of two valid elements of a column.
fn cmp_at(c: &Col, i: usize, j: usize) -> Option<Ordering> {
    match &c.arr {
        Arr::Null(_) => None,
        Arr::Bool(v) => Some(v[i].cmp(&v[j])),
        Arr::Int(v) => Some(v[i].cmp(&v[j])),
        Arr::Float(v) => v[i].partial_cmp(&v[j]),
        Arr::Str(v) => Some(v[i].as_bytes().cmp(v[j].as_bytes())),
        Arr::Date(v) => Some(v[i].cmp(&v[j])),
        Arr::Ts(v, _) => Some(v[i].cmp(&v[j])),
    }
}

/// Source positions per combination of new axis positions, and the new axes, for a
/// reduction along axis `i`.
fn axis_bins(sch: &Schema, i: usize, r: &ReduceSpec, params: &Map<String, Value>) -> Result<(Vec<Vec<usize>>, Vec<Axis>)> {
    let a = &sch.axes[i];
    let n = a.len();
    if r.to.is_empty() {
        return Ok((vec![(0..n).collect()], vec![]));
    }
    let mut new = Vec::new();
    let mut slots: Vec<Vec<Option<usize>>> = Vec::new();
    for b in &r.to {
        let clash = sch.axes.iter().enumerate().any(|(j, x)| j != i && x.name == b.name)
            || sch.catalog.column(&b.name).is_some()
            || new.iter().any(|x: &Axis| x.name == b.name);
        if clash {
            return Err(err(format!("bin name {:?} is already an axis or catalog column", b.name)));
        }
        let kc = eval_cols(&b.key, axis_scope(a, params)?, n)?;
        if matches!(kc.arr, Arr::Null(_)) {
            return Err(err(format!("bin key {:?} is always missing", b.key)));
        }
        let ks = keys(&kc);
        let mut index: HashMap<&Key, usize> = HashMap::new();
        let mut firsts: Vec<usize> = Vec::new();
        let mut slot = vec![None; n];
        for (p, k) in ks.iter().enumerate() {
            if *k == Key::Null {
                continue;
            }
            let s = *index.entry(k).or_insert_with(|| {
                firsts.push(p);
                firsts.len() - 1
            });
            slot[p] = Some(s);
        }
        // sorted if the keys increase along the axis once equal neighbours are merged
        let runs: Vec<usize> = (0..n).filter(|&p| slot[p].is_some()).collect();
        let mut sorted = true;
        let mut prev: Option<usize> = None;
        for &p in &runs {
            if let Some(q) = prev
                && slot[q] != slot[p]
                && cmp_at(&kc, q, p) != Some(Ordering::Less)
            {
                sorted = false;
                break;
            }
            prev = Some(p);
        }
        let values = kc.take(&firsts).to_column(&b.name);
        let mut ax = Axis {
            name: b.name.clone(),
            sorted,
            dtype: values.ty.name(),
            values,
            values_ref: None,
            bounds: None,
            bounds_ref: None,
            attrs: a.attrs.clone(),
            extra: Map::new(),
        };
        if let Some((s, e)) = &a.bounds {
            let (sc, ec) = (Col::from_column(s)?, Col::from_column(e)?);
            let mut lo: Vec<Option<usize>> = vec![None; firsts.len()];
            let mut hi: Vec<Option<usize>> = vec![None; firsts.len()];
            for (p, &k) in slot.iter().enumerate() {
                let Some(k) = k else { continue };
                if sc.is_valid(p) && lo[k].is_none_or(|q| cmp_at(&sc, p, q) == Some(Ordering::Less)) {
                    lo[k] = Some(p);
                }
                if ec.is_valid(p) && hi[k].is_none_or(|q| cmp_at(&ec, p, q) == Some(Ordering::Greater)) {
                    hi[k] = Some(p);
                }
            }
            if lo.iter().chain(&hi).all(Option::is_some) {
                let lo: Vec<usize> = lo.into_iter().flatten().collect();
                let hi: Vec<usize> = hi.into_iter().flatten().collect();
                ax.bounds = Some((s.take(&lo), e.take(&hi)));
            }
        }
        new.push(ax);
        slots.push(slot);
    }
    let lens: Vec<usize> = new.iter().map(Axis::len).collect();
    let total: usize = lens.iter().product();
    if total > 1 << 24 {
        return Err(err(format!("the bins make {total} combinations")));
    }
    let mut members = vec![Vec::new(); total];
    'pos: for p in 0..n {
        let mut flat = 0;
        for (j, s) in slots.iter().enumerate() {
            let Some(k) = s[p] else { continue 'pos };
            flat = flat * lens[j] + k;
        }
        members[flat].push(p);
    }
    Ok((members, new))
}

// ---------------------------------------------------------------------------------------
// evaluation
// ---------------------------------------------------------------------------------------

/// Source values for folding: integers (and bools as 0 and 1) exactly, or floats.
pub(super) enum Src<'a> {
    Int(&'a [i64]),
    Bool(&'a [bool]),
    Float(&'a [f64]),
    Null,
}

impl Src<'_> {
    pub(super) fn of(c: &Col) -> Src<'_> {
        match &c.arr {
            Arr::Int(v) => Src::Int(v),
            Arr::Bool(v) => Src::Bool(v),
            Arr::Float(v) => Src::Float(v),
            _ => Src::Null,
        }
    }
}

/// Per-element accumulators, in the integer or float domain of the source.
pub(super) struct Acc {
    agg: Agg,
    float: bool,
    count: Vec<u64>,
    isum: Vec<i64>,
    fsum: Vec<f64>,
    wsum: Vec<f64>,
    ibest: Vec<i64>,
    fbest: Vec<f64>,
    pos: Vec<usize>,
    modes: Vec<Vec<(u64, f64)>>,
    /// `range`: the smallest values (`ibest`/`fbest` hold the largest).
    iworst: Vec<i64>,
    fworst: Vec<f64>,
    /// `std`: the sum of weighted squared deviations from the running mean (in `fsum`).
    m2: Vec<f64>,
}

impl Acc {
    pub(super) fn new(agg: Agg, float: bool, int_sum: bool, n: usize) -> Acc {
        let v = |b: bool| if b { n } else { 0 };
        let best = matches!(agg, Agg::Min | Agg::Max | Agg::First | Agg::Last | Agg::ArgMin | Agg::ArgMax | Agg::Range);
        Acc {
            agg,
            float,
            count: vec![0; n],
            isum: vec![0; v(agg == Agg::Sum && int_sum)],
            fsum: vec![0.0; v(matches!(agg, Agg::Mean | Agg::Std) || (agg == Agg::Sum && !int_sum))],
            wsum: vec![0.0; v(matches!(agg, Agg::Mean | Agg::Std))],
            ibest: vec![0; v(best && !float)],
            fbest: vec![0.0; v(best && float)],
            pos: vec![0; v(matches!(agg, Agg::ArgMin | Agg::ArgMax))],
            modes: vec![Vec::new(); v(agg == Agg::Mode)],
            iworst: vec![0; v(agg == Agg::Range && !float)],
            fworst: vec![0.0; v(agg == Agg::Range && float)],
            m2: vec![0.0; v(agg == Agg::Std)],
        }
    }

    /// Fold source element `i` (valid) into output element `o`, with weight `w`, from
    /// source axis position `p`.
    #[inline]
    pub(super) fn fold(&mut self, o: usize, src: &Src, i: usize, w: f64, p: usize) -> Result<()> {
        let (iv, fv) = match src {
            Src::Int(v) => (v[i], v[i] as f64),
            Src::Bool(v) => (v[i] as i64, v[i] as u8 as f64),
            Src::Float(v) => (0, v[i]),
            Src::Null => return Ok(()),
        };
        let first = self.count[o] == 0;
        self.count[o] += 1;
        match self.agg {
            Agg::Count => {}
            Agg::Sum if !self.isum.is_empty() => {
                self.isum[o] = self.isum[o].checked_add(iv).ok_or_else(|| err("an integer sum overflows int64"))?;
            }
            Agg::Sum => self.fsum[o] += w * fv,
            Agg::Mean => {
                self.fsum[o] += w * fv;
                self.wsum[o] += w;
            }
            Agg::Std => {
                // weighted Welford (West, 1979), folded in a fixed order
                let ws = self.wsum[o] + w;
                if ws > 0.0 {
                    let delta = fv - self.fsum[o];
                    self.fsum[o] += delta * (w / ws);
                    self.m2[o] += w * delta * (fv - self.fsum[o]);
                }
                self.wsum[o] = ws;
            }
            Agg::Range => {
                if self.float {
                    if first || fv > self.fbest[o] {
                        self.fbest[o] = fv;
                    }
                    if first || fv < self.fworst[o] {
                        self.fworst[o] = fv;
                    }
                } else {
                    if first || iv > self.ibest[o] {
                        self.ibest[o] = iv;
                    }
                    if first || iv < self.iworst[o] {
                        self.iworst[o] = iv;
                    }
                }
            }
            Agg::Mode => {
                let bits = if self.float { (if fv == 0.0 { 0.0 } else { fv }).to_bits() } else { iv as u64 };
                let m = &mut self.modes[o];
                match m.iter_mut().find(|(b, _)| *b == bits) {
                    Some((_, t)) => *t += w,
                    None => m.push((bits, w)),
                }
            }
            agg => {
                let better = first
                    || match agg {
                        Agg::Min | Agg::ArgMin => {
                            if self.float {
                                fv < self.fbest[o]
                            } else {
                                iv < self.ibest[o]
                            }
                        }
                        Agg::Max | Agg::ArgMax => {
                            if self.float {
                                fv > self.fbest[o]
                            } else {
                                iv > self.ibest[o]
                            }
                        }
                        Agg::Last => true,
                        _ => false,
                    };
                if better {
                    if self.float {
                        self.fbest[o] = fv;
                    } else {
                        self.ibest[o] = iv;
                    }
                    if let Some(x) = self.pos.get_mut(o) {
                        *x = p;
                    }
                }
            }
        }
        Ok(())
    }

    /// Fold source elements `at..at + len` of `col`, element `at + t` into output element
    /// `to(t).0` with weight `to(t).1`, from source axis position `p`, as `fold` does one by
    /// one. Sums, means and counts take a direct loop.
    #[inline]
    pub(super) fn fold_run(
        &mut self,
        col: &Col,
        src: &Src,
        at: usize,
        len: usize,
        p: usize,
        to: impl Fn(usize) -> (usize, f64),
    ) -> Result<()> {
        let ok = |t: usize| col.valid.as_ref().is_none_or(|v| v[at + t]);
        // runs of values for one output element fold into registers, in the same order
        match (self.agg, src) {
            (Agg::Count, Src::Int(_) | Src::Bool(_)) => {
                for t in 0..len {
                    if ok(t) {
                        self.count[to(t).0] += 1;
                    }
                }
            }
            (Agg::Sum | Agg::Mean, Src::Float(v)) if self.isum.is_empty() => {
                let mean = self.agg == Agg::Mean;
                let mut cur = usize::MAX;
                let (mut n, mut fs, mut ws) = (0u64, 0.0, 0.0);
                for (t, &x) in v[at..at + len].iter().enumerate() {
                    if ok(t) && !x.is_nan() {
                        let (o, w) = to(t);
                        if o != cur {
                            if cur != usize::MAX {
                                self.flush_f(cur, n, fs, ws, mean);
                            }
                            (cur, n, fs, ws) = (o, self.count[o], self.fsum[o], if mean { self.wsum[o] } else { 0.0 });
                        }
                        n += 1;
                        fs += w * x;
                        ws += w;
                    }
                }
                if cur != usize::MAX {
                    self.flush_f(cur, n, fs, ws, mean);
                }
            }
            (Agg::Sum, Src::Int(v)) if !self.isum.is_empty() => {
                let mut cur = usize::MAX;
                let (mut n, mut is) = (0u64, 0i64);
                for (t, &x) in v[at..at + len].iter().enumerate() {
                    if ok(t) {
                        let o = to(t).0;
                        if o != cur {
                            if cur != usize::MAX {
                                (self.count[cur], self.isum[cur]) = (n, is);
                            }
                            (cur, n, is) = (o, self.count[o], self.isum[o]);
                        }
                        n += 1;
                        is = is.checked_add(x).ok_or_else(|| err("an integer sum overflows int64"))?;
                    }
                }
                if cur != usize::MAX {
                    (self.count[cur], self.isum[cur]) = (n, is);
                }
            }
            _ => {
                for t in 0..len {
                    if is_valid(col, src, at + t) {
                        let (o, w) = to(t);
                        self.fold(o, src, at + t, w, p)?;
                    }
                }
            }
        }
        Ok(())
    }

    fn flush_f(&mut self, o: usize, n: u64, fs: f64, ws: f64, mean: bool) {
        (self.count[o], self.fsum[o]) = (n, fs);
        if mean {
            self.wsum[o] = ws;
        }
    }

    /// The results, valid where at least `min_count` (and one) values were folded.
    pub(super) fn finish(self, dtype: DType, min_count: u64, axis: Option<&Axis>) -> Result<Col> {
        let n = self.count.len();
        let mut valid: Vec<bool> = self.count.iter().map(|&c| c > 0 && c >= min_count).collect();
        let arr = match self.agg {
            Agg::Count => {
                valid = self.count.iter().map(|&c| c >= min_count).collect();
                Arr::Int(self.count.iter().map(|&c| c as i64).collect())
            }
            Agg::Sum if !self.isum.is_empty() => Arr::Int(self.isum),
            Agg::Sum => Arr::Float(self.fsum),
            Agg::Mean => {
                for (ok, w) in valid.iter_mut().zip(&self.wsum) {
                    *ok &= *w > 0.0;
                }
                Arr::Float(self.fsum.iter().zip(&self.wsum).map(|(s, w)| if *w > 0.0 { s / w } else { 0.0 }).collect())
            }
            Agg::Std => {
                for (ok, w) in valid.iter_mut().zip(&self.wsum) {
                    *ok &= *w > 0.0;
                }
                Arr::Float(self.m2.iter().zip(&self.wsum).map(|(m, w)| if *w > 0.0 { (m.max(0.0) / w).sqrt() } else { 0.0 }).collect())
            }
            Agg::Range if self.float => Arr::Float(self.fbest.iter().zip(&self.fworst).map(|(hi, lo)| hi - lo).collect()),
            Agg::Range => Arr::Int(
                self.ibest
                    .iter()
                    .zip(&self.iworst)
                    .map(|(hi, lo)| hi.checked_sub(*lo).ok_or_else(|| err("a range overflows int64")))
                    .collect::<Result<_>>()?,
            ),
            Agg::ArgMin | Agg::ArgMax => {
                let c = Col::from_column(&axis.unwrap().values)?.take(&self.pos);
                for (k, ok) in valid.iter_mut().enumerate() {
                    *ok &= c.is_valid(k);
                }
                c.arr
            }
            Agg::Mode => {
                let mut iv = vec![0i64; n];
                let mut fv = vec![0f64; n];
                for (o, m) in self.modes.iter().enumerate() {
                    let mut best: Option<(u64, f64)> = None;
                    for &(b, w) in m {
                        let smaller = |x: u64, y: u64| {
                            if self.float { f64::from_bits(x) < f64::from_bits(y) } else { (x as i64) < (y as i64) }
                        };
                        if best.is_none_or(|(bb, bw)| w > bw || (w == bw && smaller(b, bb))) {
                            best = Some((b, w));
                        }
                    }
                    if let Some((b, _)) = best {
                        iv[o] = b as i64;
                        fv[o] = f64::from_bits(b);
                    }
                }
                if self.float { Arr::Float(fv) } else { int_or_bool(iv, dtype) }
            }
            _ => {
                if self.float {
                    Arr::Float(self.fbest)
                } else {
                    int_or_bool(self.ibest, dtype)
                }
            }
        };
        Ok(Col::new(arr, Some(valid)))
    }
}

pub(super) fn int_or_bool(v: Vec<i64>, dtype: DType) -> Arr {
    if dtype == DType::Bool { Arr::Bool(v.into_iter().map(|x| x != 0).collect()) } else { Arr::Int(v) }
}

pub(super) fn is_valid(c: &Col, src: &Src, i: usize) -> bool {
    c.is_valid(i) && !matches!(src, Src::Float(v) if v[i].is_nan())
}

/// Fold a source's values, tile by tile, into `acc`. The source has `rows` rows of `inner`
/// elements; row `o * nu + u` (with `nu = contrib.len()`) adds, for each `(c, w, p)` of
/// `contrib[u]`, to output row `o * n_c + c` with weight `w` from source axis position `p`.
/// Each output element receives its values in row order, as a whole-batch fold would.
fn fold_tiles(acc: &mut Acc, src: &Prep, rows: usize, inner: usize, n_c: usize, contrib: &[Vec<(usize, f64, usize)>]) -> Result<()> {
    let n = rows * inner;
    let nu = contrib.len();
    for s0 in (0..n).step_by(TILE) {
        let e = (s0 + TILE).min(n);
        let col = src.tile(s0..e)?;
        let s = Src::of(&col);
        let mut f = s0;
        while f < e {
            let (row, t0) = (f / inner, f % inner);
            let len = (inner - t0).min(e - f);
            let (o, u, at) = (row / nu, row % nu, f - s0);
            for &(c, w, p) in &contrib[u] {
                let bo = (o * n_c + c) * inner + t0;
                acc.fold_run(&col, &s, at, len, p, |t| (bo + t, w))?;
            }
            f += len;
        }
    }
    Ok(())
}

/// Evaluate reduce node `n` over region `r` at `level`.
pub(super) fn eval(a: &Analysis, n: usize, r: &Region, level: usize) -> Result<V> {
    let node = &a.nodes[n];
    let NodeOp::Reduce { src, how, agg, weights, min_count } = &node.op else { unreachable!() };
    let src_schema = &a.nodes[*src].schema;
    let float = src_schema.dtype.is_float();
    let int_sum = node.schema.dtype == DType::Int64 && *agg == Agg::Sum;
    let shape = r.shape();
    let total: usize = shape.iter().product();
    let mut acc = Acc::new(*agg, float, int_sum, total);
    let mut arg_axis = None;
    match how {
        Reduction::Entries { groups } => {
            let inner: usize = shape[1..].iter().product();
            let pairs: Vec<(usize, usize)> =
                r.entries.iter().enumerate().flat_map(|(k, &e)| groups[e].iter().map(move |&s| (k, s))).collect();
            if let Some(per) = BATCH.checked_div(inner) {
                for batch in pairs.chunks(per.max(1)) {
                    let (uniq, inv) = dedup(&batch.iter().map(|p| p.1).collect::<Vec<_>>());
                    let mut contrib = vec![Vec::new(); uniq.len()];
                    for (j, &(k, se)) in batch.iter().enumerate() {
                        contrib[inv[j]].push((k, weights.as_ref().map_or(1.0, |w| w[se]), 0));
                    }
                    let sr = Region { entries: uniq, axes: r.axes.clone(), spatial: r.spatial.clone() };
                    fold_tiles(&mut acc, &a.prepare(*src, &sr, level)?, contrib.len(), inner, shape[0], &contrib)?;
                }
            }
        }
        Reduction::Axis { axis, new_axes, members } => {
            let (ax, k) = (*axis, *new_axes);
            arg_axis = Some(&src_schema.axes[ax]);
            let out_lens: Vec<usize> = node.schema.axes[ax..ax + k].iter().map(Axis::len).collect();
            let outer = r.entries.len() * r.axes[..ax].iter().map(Vec::len).product::<usize>();
            let inner = r.axes[ax + k..].iter().chain(&r.spatial).map(Vec::len).product::<usize>();
            // combinations of the region's new positions, as indexes into `members`
            let mut combos: Vec<usize> = vec![0];
            for (j, len) in out_lens.iter().enumerate() {
                combos = combos.iter().flat_map(|&c| r.axes[ax + j].iter().map(move |&p| c * len + p)).collect();
            }
            let n_c = combos.len();
            let mut start = 0;
            while start < n_c && outer * inner > 0 {
                // a batch of combinations whose source positions fit in BATCH elements
                let mut end = start;
                let mut seen = HashMap::new();
                let mut uniq = Vec::new();
                while end < n_c {
                    let add = members[combos[end]].iter().filter(|p| !seen.contains_key(*p)).count();
                    if end > start && (uniq.len() + add) * outer * inner > BATCH {
                        break;
                    }
                    for &p in &members[combos[end]] {
                        seen.entry(p).or_insert_with(|| {
                            uniq.push(p);
                            uniq.len() - 1
                        });
                    }
                    end += 1;
                }
                let mut axes: Vec<Vec<usize>> = r.axes[..ax].to_vec();
                axes.push(uniq.clone());
                axes.extend(r.axes[ax + k..].iter().cloned());
                let mut contrib = vec![Vec::new(); uniq.len()];
                for c in start..end {
                    for &p in &members[combos[c]] {
                        contrib[seen[&p]].push((c, weights.as_ref().map_or(1.0, |w| w[p]), p));
                    }
                }
                let sr = Region { entries: r.entries.clone(), axes, spatial: r.spatial.clone() };
                fold_tiles(&mut acc, &a.prepare(*src, &sr, level)?, outer * uniq.len(), inner, n_c, &contrib)?;
                start = end;
            }
        }
    }
    let col = acc.finish(node.schema.dtype, *min_count, arg_axis).map_err(|e| err(format!("{}: {e}", node.label)))?;
    Ok(V { col, shape })
}
