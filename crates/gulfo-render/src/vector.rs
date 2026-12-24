//! Mapbox Vector Tiles (version 2.1) of an irregular grid's cells.
//!
//! Vertices are rounded to a grid of the tile's units that all tiles of a zoom level share.
//! Cells that share a vertex round it alike, so they still fit together without gaps, at any
//! scale: cells too small to see close up to nothing, and what they covered goes to their
//! neighbours.

use std::collections::HashMap;

use crate::cells::Cells;
use crate::clip::clip;

/// The units a tile is wide.
pub const EXTENT: u32 = 4096;
/// The units drawn around it, so that the outlines of cells cut at its edge aren't seen.
pub const BUFFER: u32 = 64;

/// The value of a feature's property.
#[derive(Clone, Debug, PartialEq)]
pub enum Tag {
    Text(String),
    Float(f32),
    Double(f64),
    Int(i64),
    Bool(bool),
}

fn varint(mut n: u64, out: &mut Vec<u8>) {
    while n >= 0x80 {
        out.push(n as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// A whole number field.
fn number(field: u32, n: u64, out: &mut Vec<u8>) {
    varint(u64::from(field) << 3, out);
    varint(n, out);
}

/// A field of bytes.
fn bytes(field: u32, b: &[u8], out: &mut Vec<u8>) {
    varint(u64::from(field) << 3 | 2, out);
    varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

/// A field of packed whole numbers.
fn packed(field: u32, v: &[u32], out: &mut Vec<u8>) {
    let mut b = Vec::with_capacity(v.len() * 2);
    v.iter().for_each(|&n| varint(u64::from(n), &mut b));
    bytes(field, &b, out);
}

fn zigzag(n: i32) -> u32 {
    ((n << 1) ^ (n >> 31)) as u32
}

impl Tag {
    fn encode(&self) -> Vec<u8> {
        let mut b = vec![];
        match self {
            Tag::Text(s) => bytes(1, s.as_bytes(), &mut b),
            Tag::Float(x) => {
                b.push(2 << 3 | 5);
                b.extend(x.to_le_bytes());
            }
            Tag::Double(x) => {
                b.push(3 << 3 | 1);
                b.extend(x.to_le_bytes());
            }
            Tag::Int(n) => number(6, ((n << 1) ^ (n >> 63)) as u64, &mut b),
            Tag::Bool(x) => number(7, u64::from(*x), &mut b),
        }
        b
    }
}

/// A tile's layer, while it's written.
pub struct Layer {
    name: String,
    keys: Vec<String>,
    /// Each distinct value, encoded, by its place.
    values: HashMap<Vec<u8>, u32>,
    features: Vec<u8>,
}

impl Layer {
    /// A layer whose features have the properties `keys`, or some of them.
    pub fn new(name: &str, keys: Vec<String>) -> Layer {
        Layer { name: name.to_string(), keys, values: HashMap::new(), features: vec![] }
    }

    /// Add a polygon feature: its geometry as `polygons` gives it, and for each of the keys
    /// its value, if it has one.
    pub fn feature(&mut self, id: Option<u64>, geometry: &[u32], tags: impl Iterator<Item = Option<Tag>>) {
        self.add(id, 3, geometry, tags);
    }

    /// Add a point feature, at a place in the tile's units, y down.
    pub fn point(&mut self, id: Option<u64>, [x, y]: [i32; 2], tags: impl Iterator<Item = Option<Tag>>) {
        self.add(id, 1, &[1 << 3 | 1, zigzag(x), zigzag(y)], tags);
    }

    fn add(&mut self, id: Option<u64>, kind: u64, geometry: &[u32], tags: impl Iterator<Item = Option<Tag>>) {
        let mut refs = vec![];
        for (k, t) in tags.enumerate() {
            let Some(t) = t else { continue };
            let n = self.values.len() as u32;
            refs.extend([k as u32, *self.values.entry(t.encode()).or_insert(n)]);
        }
        let mut f = vec![];
        if let Some(id) = id {
            number(1, id, &mut f);
        }
        packed(2, &refs, &mut f);
        number(3, kind, &mut f);
        packed(4, geometry, &mut f);
        bytes(2, &f, &mut self.features);
    }

    /// The tile that holds the layer; empty without features. Tiles one after another are a tile
    /// with the layers of all.
    pub fn finish(self) -> Vec<u8> {
        if self.features.is_empty() {
            return vec![];
        }
        let mut b = vec![];
        number(15, 2, &mut b);
        bytes(1, self.name.as_bytes(), &mut b);
        b.extend(&self.features);
        self.keys.iter().for_each(|k| bytes(3, k.as_bytes(), &mut b));
        let mut values: Vec<(Vec<u8>, u32)> = self.values.into_iter().collect();
        values.sort_unstable_by_key(|v| v.1);
        values.iter().for_each(|(v, _)| bytes(4, v, &mut b));
        number(5, u64::from(EXTENT), &mut b);
        let mut out = vec![];
        bytes(3, &b, &mut out);
        out
    }
}

/// The cells that show in the tile over `bbox`, each with its geometry encoded for `Layer`.
/// Vertices are rounded to multiples of `snap` units, which must divide `EXTENT`.
pub fn polygons(cells: &Cells, bbox: [f64; 4], snap: u32) -> Vec<(u32, Vec<u32>)> {
    let n = f64::from(EXTENT);
    let scale = [n / (bbox[2] - bbox[0]), n / (bbox[3] - bbox[1])];
    let edge = f64::from(BUFFER);
    let around = [bbox[0] - edge / scale[0], bbox[1] - edge / scale[1], bbox[2] + edge / scale[0], bbox[3] + edge / scale[1]];
    let s = f64::from(snap);
    let round = |x: f64| ((x / s).round() * s) as i32;
    let mut out = vec![];
    for i in cells.meeting(&around) {
        let mut geometry = vec![];
        let mut at = [0i32; 2];
        let mut shown = false;
        for (outer, ring) in cells.rings(i) {
            if !outer && !shown {
                continue;
            }
            let ring = ring.iter().map(|p| [(p[0] - bbox[0]) * scale[0], (bbox[3] - p[1]) * scale[1]]).collect();
            let ring = clip(ring, [-edge, -edge, n + edge, n + edge]);
            let ring = tidy(ring.into_iter().map(|p| [round(p[0]), round(p[1])]));
            let kept = write(ring, outer, &mut at, &mut geometry);
            if outer {
                shown = kept;
            }
        }
        if !geometry.is_empty() {
            out.push((i as u32, geometry));
        }
    }
    out
}

/// Whether the three points are on a line (or two of them are the same).
fn straight(a: [i32; 2], b: [i32; 2], c: [i32; 2]) -> bool {
    let d = |p: [i32; 2], k: usize| i64::from(p[k]) - i64::from(b[k]);
    d(a, 0) * d(c, 1) == d(a, 1) * d(c, 0)
}

/// A ring without the points that don't change its shape.
fn tidy(points: impl Iterator<Item = [i32; 2]>) -> Vec<[i32; 2]> {
    let mut r: Vec<[i32; 2]> = vec![];
    for p in points {
        while r.len() > 1 && straight(r[r.len() - 2], r[r.len() - 1], p) {
            r.pop();
        }
        if r.last() != Some(&p) {
            r.push(p);
        }
    }
    let mut start = 0;
    loop {
        let n = r.len();
        if n - start < 3 {
            return vec![];
        }
        if straight(r[n - 2], r[n - 1], r[start]) {
            r.pop();
        } else if straight(r[n - 1], r[start], r[start + 1]) {
            start += 1;
        } else {
            return r.split_off(start);
        }
    }
}

/// Add a ring's commands, unless it has no area. Outsides turn one way and holes the other.
fn write(mut ring: Vec<[i32; 2]>, outer: bool, at: &mut [i32; 2], out: &mut Vec<u32>) -> bool {
    let next = ring.iter().cycle().skip(1);
    let area: i64 = ring.iter().zip(next).map(|(a, b)| i64::from(a[0]) * i64::from(b[1]) - i64::from(b[0]) * i64::from(a[1])).sum();
    if area == 0 {
        return false;
    }
    if (area > 0) != outer {
        ring.reverse();
    }
    let mut to = |p: [i32; 2], out: &mut Vec<u32>| {
        out.extend([zigzag(p[0] - at[0]), zigzag(p[1] - at[1])]);
        *at = p;
    };
    out.push(1 << 3 | 1);
    to(ring[0], out);
    out.push((ring.len() as u32 - 1) << 3 | 2);
    ring[1..].iter().for_each(|&p| to(p, out));
    out.push(1 << 3 | 7);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crs::{Crs, Transform};

    /// Twice the signed area of an encoded geometry.
    fn area(g: &[u32]) -> i64 {
        let (mut i, mut at, mut sum) = (0, [0i64; 2], 0);
        let back = |n: u32| i64::from((n >> 1) as i32 ^ -((n & 1) as i32));
        let mut ring: Vec<[i64; 2]> = vec![];
        while i < g.len() {
            let (id, n) = (g[i] & 7, g[i] >> 3);
            i += 1;
            if id == 7 {
                sum += (0..ring.len()).map(|k| (ring[k], ring[(k + 1) % ring.len()])).map(|(a, b)| a[0] * b[1] - b[0] * a[1]).sum::<i64>();
                ring.clear();
                continue;
            }
            for _ in 0..n {
                at = [at[0] + back(g[i]), at[1] + back(g[i + 1])];
                ring.push(at);
                i += 2;
            }
        }
        sum
    }

    #[test]
    fn meshes_cover_the_tile_once() {
        let n = 40;
        let at = |i: usize, j: usize| {
            let w = |k: usize| (((i * 7919 + j * 104_729 + k * 31) % 997) as f64 / 997.0 - 0.5) * 0.7;
            [i as f64 + w(1), j as f64 + w(2)]
        };
        let quad = |i: usize, j: usize| Some(vec![vec![vec![at(i, j), at(i + 1, j), at(i + 1, j + 1), at(i, j + 1), at(i, j)]]]);
        let id = Transform::new(&Crs::lon_lat(), &Crs::lon_lat()).unwrap();
        let cells = Cells::new((0..n * n).map(|k| quad(k % n, k / n)), &id);
        // inside the mesh, from cells that fill the tile to ones it hardly shows
        for snap in [1, 8, 256] {
            for bbox in [[2.0, 2.0, 38.0, 38.0], [10.2, 11.1, 10.9, 11.8]] {
                let tiles = polygons(&cells, bbox, snap);
                let side = i64::from(EXTENT + 2 * BUFFER);
                let snapped = if snap == 256 { 4096 * 4096 } else { side * side };
                let sum: i64 = tiles.iter().map(|(_, g)| area(g)).sum();
                // folded cells count twice, but are rare
                assert!(
                    (sum - 2 * snapped).abs() <= if snap == 256 { snapped / 4 } else { snapped / 500 },
                    "{snap} {bbox:?}: {sum} {snapped}"
                );
                assert!(tiles.iter().all(|(_, g)| area(g) > 0));
            }
        }
    }

    #[test]
    fn holes_stay_holes() {
        let sq = |a: f64, s: f64| vec![[a, a], [a + s, a], [a + s, a + s], [a, a + s], [a, a]];
        let id = Transform::new(&Crs::lon_lat(), &Crs::lon_lat()).unwrap();
        let cells = Cells::new([Some(vec![vec![sq(0.0, 8.0), sq(2.0, 4.0)]])].into_iter(), &id);
        let g = &polygons(&cells, [0.0, 0.0, 16.0, 16.0], 1)[0].1;
        assert_eq!(area(g), 2 * 256 * 256 * (64 - 16));
    }

    #[test]
    fn encodes_the_example_of_the_specification() {
        // §4.3.5.4 of the specification, a polygon
        let mut out = vec![];
        write(vec![[3, 6], [8, 12], [20, 34]], true, &mut [0, 0], &mut out);
        assert_eq!(out, [9, 6, 12, 18, 10, 12, 24, 44, 15]);
        let mut l = Layer::new("l", vec!["a".into(), "b".into()]);
        l.feature(Some(7), &out, [Some(Tag::Int(-1)), None].into_iter());
        let feature = [&[0x08, 7, 0x12, 2, 0, 0, 0x18, 3, 0x22, 9][..], &[9, 6, 12, 18, 10, 12, 24, 44, 15]].concat();
        let mut want = vec![0x78, 2, 0x0a, 1, b'l', 0x12, feature.len() as u8];
        want.extend(feature);
        want.extend([0x1a, 1, b'a', 0x1a, 1, b'b', 0x22, 2, 0x30, 1, 0x28, 0x80, 0x20]);
        assert_eq!(l.finish(), [vec![0x1a, want.len() as u8], want].concat());
    }
}
