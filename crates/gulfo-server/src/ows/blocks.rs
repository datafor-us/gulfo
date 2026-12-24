//! What a download reads at a time. A selection is cut into blocks of a few million values,
//! along the array's chunks where that can be, so that a download of any size takes about the
//! same memory and few chunks are decoded twice.

use std::ops::Range;

/// The range of positions a block has of each of the selection's dimensions.
pub type Block = Vec<Range<usize>>;

/// How many times the values it aims for a block may have, to hold whole chunks. It has more
/// only if a single step along the dimension it's cut on does.
const STRETCH: usize = 4;

/// The ranges of `positions` (ascending) that are up to `len` long and end where a chunk
/// does, if one ends within `len`.
fn runs(positions: &[usize], chunk: usize, len: usize) -> Vec<Range<usize>> {
    let n = positions.len();
    let ends = |j: &usize| *j == n || positions[*j] / chunk != positions[*j - 1] / chunk;
    let mut out = vec![];
    let mut from = 0;
    while from < n {
        let last = from.saturating_add(len.max(1)).min(n);
        let to = (from + 1..=last).rev().find(ends).unwrap_or(last);
        out.push(from..to);
        from = to;
    }
    out
}

/// Every combination of one range of each dimension, the last changing fastest.
fn combine(ranges: &[Vec<Range<usize>>]) -> Vec<Block> {
    let mut out: Vec<Block> = vec![vec![]];
    for r in ranges {
        out = out.iter().flat_map(|b| r.iter().map(move |r| [&b[..], std::slice::from_ref(r)].concat())).collect();
    }
    out
}

/// Blocks to read the selection `dims` of an array in stored order: each holds the values
/// that follow the last one's, where the `wide` dimension, which every block has all of,
/// isn't counted, and has about `target` values. A selection of nothing is one block.
pub fn in_order(dims: &[&[usize]], chunks: &[usize], wide: Option<usize>, target: usize) -> Vec<Block> {
    let most = target.saturating_mul(STRETCH);
    let mut ranges: Vec<Vec<Range<usize>>> = dims.iter().map(|d| std::iter::once(0..d.len()).collect()).collect();
    if dims.iter().any(|d| d.is_empty()) {
        return combine(&ranges);
    }
    let order: Vec<usize> = (0..dims.len()).filter(|d| Some(*d) != wide).collect();
    let mut inner = dims.iter().fold(1usize, |n, d| n.saturating_mul(d.len()));
    for d in order {
        inner /= dims[d].len();
        if inner <= most || d + 1 == dims.len() {
            let want = target.div_ceil(inner).next_multiple_of(chunks[d]);
            ranges[d] = runs(dims[d], chunks[d], want.min((most / inner).max(1)));
            break;
        }
        ranges[d] = (0..dims[d].len()).map(|i| i..i + 1).collect();
    }
    combine(&ranges)
}

/// Blocks of about `target` values to read a selection of `lens` positions in whatever order
/// suits it: of `natural` size, or several of them, or if that's too much, less, in multiples
/// of `least`.
pub fn boxes(lens: &[usize], natural: &[usize], least: &[usize], target: usize) -> Vec<Block> {
    let most = target.saturating_mul(STRETCH);
    let mut size: Vec<usize> = natural.iter().zip(lens).map(|(c, n)| (*c).min(*n).max(1)).collect();
    let count = |size: &[usize]| size.iter().fold(1usize, |n, x| n.saturating_mul(*x));
    for d in 0..size.len() {
        let n = count(&size);
        if n > most && size[d] > least[d] {
            size[d] = (most / (n / size[d]) / least[d]).max(1) * least[d];
        }
    }
    for d in (0..size.len()).rev() {
        let n = count(&size);
        if n < target {
            size[d] = (size[d] * target.div_ceil(n).min(most / n)).min(lens[d].max(1));
        }
    }
    let cut = |(n, size): (&usize, &usize)| (0..*n).step_by(*size).map(|i| i..(i + size).min(*n)).collect();
    combine(&lens.iter().zip(&size).map(cut).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    const TARGET: usize = 1 << 21;
    const MOST: usize = TARGET * STRETCH;

    fn count(b: &Block) -> usize {
        b.iter().map(|r| r.len()).product()
    }

    #[test]
    fn runs_end_with_chunks() {
        let all: Vec<usize> = (0..10).collect();
        assert_eq!(runs(&all, 4, 5), [0..4, 4..8, 8..10]);
        assert_eq!(runs(&all, 4, 8), [0..8, 8..10]);
        assert_eq!(runs(&all, 4, 3), [0..3, 3..4, 4..7, 7..10]);
        assert_eq!(runs(&[1, 2, 5, 9, 11], 4, 2), [0..2, 2..3, 3..5]);
        assert_eq!(runs(&[], 4, 2), []);
    }

    /// The numbers, in stored order, of the values of each block.
    fn places(lens: &[usize], b: &Block) -> Vec<usize> {
        let mut at = vec![0];
        for (n, r) in lens.iter().zip(b) {
            at = at.iter().flat_map(|i| r.clone().map(move |j| i * n + j)).collect();
        }
        at
    }

    #[test]
    fn in_order_leaves_nothing_out() {
        for lens in [vec![3, 5000, 900], vec![2, 3, 3000, 1000], vec![1, 1, 12_000_000], vec![4, 2]] {
            let dims: Vec<Vec<usize>> = lens.iter().map(|&n| (0..n).collect()).collect();
            let dims: Vec<&[usize]> = dims.iter().map(Vec::as_slice).collect();
            let blocks = in_order(&dims, &vec![512; lens.len()], None, TARGET);
            assert!(blocks.iter().all(|b| count(b) <= MOST));
            let mut next = 0;
            for b in &blocks {
                let at = places(&lens, b);
                assert!(at.iter().copied().eq(next..next + at.len()));
                next += at.len();
            }
            assert_eq!(next, lens.iter().product::<usize>());
        }
        assert_eq!(in_order(&[&[0, 1], &[]], &[1, 1], None, TARGET), [[0..2, 0..0]]);
    }

    #[test]
    fn wide_dimensions_stay_whole() {
        let days: Vec<usize> = (0..20_000).collect();
        let cells: Vec<usize> = (0..5_000).collect();
        let blocks = in_order(&[&[0, 1], &days, &cells], &[1, 365, 256], Some(1), TARGET);
        assert!(blocks.iter().all(|b| b[1] == (0..20_000) && count(b) <= MOST));
        assert_eq!(blocks.iter().map(count).sum::<usize>(), 2 * 20_000 * 5_000);
        // one more than a block can hold
        let days: Vec<usize> = (0..MOST + 1).collect();
        assert_eq!(in_order(&[&[0], &days, &[0, 1]], &[1, 1, 1], Some(1), TARGET).len(), 2);
    }

    #[test]
    fn boxes_cover() {
        for (lens, natural, least) in [
            (vec![2, 400, 1000, 3000], vec![1, 365, 512, 512], vec![1, 1, 512, 512]),
            (vec![1, 5000, 7000], vec![1, 4096, 4096], vec![1, 512, 512]),
            (vec![2, 3, 10], vec![1, 1, 4], vec![1, 1, 4]),
        ] {
            let blocks = boxes(&lens, &natural, &least, TARGET);
            assert!(blocks.iter().all(|b| count(b) <= MOST));
            assert_eq!(blocks.iter().map(count).sum::<usize>(), lens.iter().product::<usize>());
            assert!(blocks.iter().all(|b| b.iter().zip(&least).all(|(r, l)| r.start % l == 0)));
        }
        assert_eq!(boxes(&[2, 3, 10], &[1, 1, 4], &[1, 1, 4], TARGET).len(), 1);
    }
}
