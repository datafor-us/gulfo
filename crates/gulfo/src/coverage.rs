//! Coverage: which axis positions of each entry hold data (SPEC §2.4).
//!
//! An entry's coverage is a list of boxes (one half-open `[lo, hi)` range per axis) in a
//! canonical form: consecutive positions along the first axis whose coverage along the
//! remaining axes is identical (and not empty) form one range, and the remaining axes are
//! split the same way within it. With no axes, a covered entry has one empty box.

use crate::data::strides;
use crate::error::{Result, bail};

pub type CovBox = Vec<(i64, i64)>;

/// Canonical boxes of the true positions of `mask` (shape `shape`), shifted by `offset`.
pub fn boxes_of(mask: &[bool], shape: &[usize], offset: &[i64]) -> Vec<CovBox> {
    if shape.is_empty() {
        return if mask.first().copied().unwrap_or(false) { vec![vec![]] } else { vec![] };
    }
    let n = shape[0];
    let inner: usize = shape[1..].iter().product();
    let mut out = Vec::new();
    if shape.len() == 1 {
        let mut i = 0;
        while i < n {
            if !mask[i] {
                i += 1;
                continue;
            }
            let mut j = i + 1;
            while j < n && mask[j] {
                j += 1;
            }
            out.push(vec![(offset[0] + i as i64, offset[0] + j as i64)]);
            i = j;
        }
        return out;
    }
    let row = |i: usize| &mask[i * inner..(i + 1) * inner];
    let mut i = 0;
    while i < n {
        let sub = row(i);
        if !sub.iter().any(|&b| b) {
            i += 1;
            continue;
        }
        let mut j = i + 1;
        while j < n && row(j) == sub {
            j += 1;
        }
        let rng = (offset[0] + i as i64, offset[0] + j as i64);
        for b in boxes_of(sub, &shape[1..], &offset[1..]) {
            let mut x = vec![rng];
            x.extend(b);
            out.push(x);
        }
        i = j;
    }
    out
}

fn paint(m: &mut [bool], shape: &[usize], boxes: &[CovBox], edges: &[Vec<i64>], value: bool) {
    let st = strides(shape);
    for b in boxes {
        let r: Vec<(usize, usize)> =
            b.iter().zip(edges).map(|(&(lo, hi), e)| (e.partition_point(|&x| x < lo), e.partition_point(|&x| x < hi))).collect();
        if r.iter().any(|(a, b)| a >= b) {
            continue;
        }
        let mut idx: Vec<usize> = r.iter().map(|x| x.0).collect();
        'cells: loop {
            let o: usize = idx.iter().zip(&st).map(|(i, s)| i * s).sum();
            m[o] = value;
            for a in (0..idx.len()).rev() {
                idx[a] += 1;
                if idx[a] < r[a].1 {
                    continue 'cells;
                }
                idx[a] = r[a].0;
            }
            break;
        }
    }
}

/// Coverage after a write: `old` minus `region` (if given: a write that replaced the
/// region's values entirely) plus `new`, in canonical form. `k` is the number of axes.
pub fn update(old: &[CovBox], region: Option<&CovBox>, new: &[CovBox], k: usize) -> Vec<CovBox> {
    if k == 0 {
        return if !new.is_empty() || (!old.is_empty() && region.is_none()) { vec![vec![]] } else { vec![] };
    }
    if old.is_empty() {
        return new.to_vec();
    }
    if region.is_none() && new.is_empty() {
        return old.to_vec();
    }
    let mut edges: Vec<Vec<i64>> = vec![Vec::new(); k];
    for b in old.iter().chain(new).chain(region) {
        for (j, &(lo, hi)) in b.iter().enumerate() {
            edges[j].push(lo);
            edges[j].push(hi);
        }
    }
    for e in &mut edges {
        e.sort_unstable();
        e.dedup();
    }
    let shape: Vec<usize> = edges.iter().map(|e| e.len().saturating_sub(1)).collect();
    let mut m = vec![false; shape.iter().product()];
    paint(&mut m, &shape, old, &edges, true);
    if let Some(r) = region {
        paint(&mut m, &shape, std::slice::from_ref(r), &edges, false);
    }
    paint(&mut m, &shape, new, &edges, true);
    boxes_of(&m, &shape, &vec![0; k])
        .into_iter()
        .map(|b| b.iter().zip(&edges).map(|(&(lo, hi), e)| (e[lo as usize], e[hi as usize])).collect())
        .collect()
}

/// `[lo, hi)` per axis over all boxes, or None if there are none.
pub fn hull(boxes: &[CovBox], k: usize) -> Option<CovBox> {
    if boxes.is_empty() {
        return None;
    }
    Some((0..k).map(|j| (boxes.iter().map(|b| b[j].0).min().unwrap(), boxes.iter().map(|b| b[j].1).max().unwrap())).collect())
}

/// Rows `(entry_start, entry_stop, lo_0, hi_0, ...)`, flattened: consecutive entries with
/// the same boxes share rows; entries without data have none.
pub fn encode(cov: &[Vec<CovBox>]) -> Vec<i64> {
    let mut rows = Vec::new();
    let mut e = 0;
    while e < cov.len() {
        let mut f = e + 1;
        while f < cov.len() && cov[f] == cov[e] {
            f += 1;
        }
        for b in &cov[e] {
            rows.push(e as i64);
            rows.push(f as i64);
            for &(lo, hi) in b {
                rows.push(lo);
                rows.push(hi);
            }
        }
        e = f;
    }
    rows
}

/// Inverse of `encode`.
pub fn decode(rows: &[i64], n_entries: usize, axis_lens: &[usize]) -> Result<Vec<Vec<CovBox>>> {
    let k = axis_lens.len();
    let w = 2 + 2 * k;
    if !rows.len().is_multiple_of(w) {
        bail!("coverage has {} values, not a multiple of {w}", rows.len());
    }
    let mut cov = vec![Vec::new(); n_entries];
    let mut groups: Vec<((i64, i64), Vec<CovBox>)> = Vec::new();
    for r in rows.chunks_exact(w) {
        let bad = (0..w / 2).any(|j| r[2 * j] < 0 || r[2 * j] >= r[2 * j + 1])
            || r[1] > n_entries as i64
            || axis_lens.iter().enumerate().any(|(j, &m)| r[3 + 2 * j] > m as i64);
        if bad {
            bail!("coverage row out of range");
        }
        let b: CovBox = (0..k).map(|j| (r[2 + 2 * j], r[3 + 2 * j])).collect();
        match groups.iter_mut().find(|g| g.0 == (r[0], r[1])) {
            Some(g) => g.1.push(b),
            None => groups.push(((r[0], r[1]), vec![b])),
        }
    }
    for ((e0, e1), boxes) in groups {
        for c in &mut cov[e0 as usize..e1 as usize] {
            *c = boxes.clone();
        }
    }
    Ok(cov)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boxes_and_update() {
        let m = [true, true, false, true];
        assert_eq!(boxes_of(&m, &[4], &[10]), vec![vec![(10, 12)], vec![(13, 14)]]);
        let m2 = [true, true, true, true, false, true];
        assert_eq!(boxes_of(&m2, &[3, 2], &[0, 0]), vec![vec![(0, 2), (0, 2)], vec![(2, 3), (1, 2)]]);
        let old = vec![vec![(0, 5)]];
        assert_eq!(update(&old, Some(&vec![(2, 3)]), &[], 1), vec![vec![(0, 2)], vec![(3, 5)]]);
        assert_eq!(update(&old, None, &[vec![(5, 7)]], 1), vec![vec![(0, 7)]]);
        let c = vec![vec![vec![(0, 2)]], vec![vec![(0, 2)]], vec![]];
        let rows = encode(&c);
        assert_eq!(rows, vec![0, 2, 0, 2]);
        assert_eq!(decode(&rows, 3, &[2]).unwrap(), c);
    }
}
