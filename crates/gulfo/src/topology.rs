//! Arc-node topology for polygon coverages (SPEC §3.5): encoding polygons to arcs and faces,
//! and decoding them back.
//!
//! Arcs are polylines on an integer grid (`origin + quantum · q`); a cell's faces are
//! polygons → rings → signed arc indexes (`~i` is arc `i` reversed).

use std::collections::HashMap;

use sha2::{Digest, Sha256};

use crate::codecs::{Pipeline, Step, decode, encode as encode_data};
use crate::data::{DType, Data};
use crate::error::{Result, bail};
use crate::table::{ColType, Column, Values, hex};

/// A ring: closed, its first point repeated at the end.
pub type Ring = Vec<[f64; 2]>;
/// A polygon: exterior ring, then holes.
pub type Polygon = Vec<Ring>;
/// A cell's geometry: one or more polygons.
pub type MultiPolygon = Vec<Polygon>;

/// Decoded arcs: vertices of every arc, concatenated, and offsets (length n_arcs + 1).
#[derive(Clone, Debug, Default)]
pub struct Arcs {
    pub coords: Vec<[i64; 2]>,
    pub offsets: Vec<usize>,
}

fn lengths_pipeline() -> Pipeline {
    Pipeline { filters: vec![], serializer: Step::Pcodec { level: 8 }, compressors: vec![] }
}

fn coords_pipeline() -> Pipeline {
    Pipeline { filters: vec![Step::Delta { axis: 1 }], serializer: Step::Pcodec { level: 8 }, compressors: vec![] }
}

/// Decode an arcs BLOB: `u64 n_arcs, u64 n_vertices, u64 len(L)`, then L (vertex count per
/// arc, int64, pcodec), then the (2, n) int64 x and y rows (delta along the row, pcodec).
pub fn read_arcs(blob: &[u8]) -> Result<Arcs> {
    if blob.len() < 24 {
        bail!("truncated arcs BLOB");
    }
    let u = |i: usize| u64::from_le_bytes(blob[i * 8..i * 8 + 8].try_into().unwrap()) as usize;
    let (n_arcs, n_verts, nl) = (u(0), u(1), u(2));
    if n_arcs == 0 {
        return Ok(Arcs { coords: vec![], offsets: vec![0] });
    }
    if 24 + nl > blob.len() {
        bail!("truncated arcs BLOB");
    }
    let Data::Int64(lens) = decode(&blob[24..24 + nl], &lengths_pipeline(), DType::Int64, &[n_arcs])? else { unreachable!() };
    let Data::Int64(xy) = decode(&blob[24 + nl..], &coords_pipeline(), DType::Int64, &[2, n_verts])? else { unreachable!() };
    let mut offsets = Vec::with_capacity(n_arcs + 1);
    offsets.push(0usize);
    for &l in &lens {
        if l < 0 {
            bail!("negative arc length");
        }
        offsets.push(offsets.last().unwrap() + l as usize);
    }
    if *offsets.last().unwrap() != n_verts {
        bail!("arc lengths sum to {}, BLOB has {n_verts} vertices", offsets.last().unwrap());
    }
    let coords = (0..n_verts).map(|i| [xy[i], xy[n_verts + i]]).collect();
    Ok(Arcs { coords, offsets })
}

/// Parse ISO WKB (either byte order) of a Polygon or MultiPolygon, without Z or M.
pub fn from_wkb(b: &[u8]) -> Result<MultiPolygon> {
    struct R<'a> {
        b: &'a [u8],
        pos: usize,
        le: bool,
    }
    impl R<'_> {
        fn take<const N: usize>(&mut self) -> Result<[u8; N]> {
            let Some(s) = self.b.get(self.pos..self.pos + N) else { bail!("truncated WKB") };
            self.pos += N;
            Ok(s.try_into().unwrap())
        }
        fn order(&mut self) -> Result<()> {
            self.le = match self.take::<1>()?[0] {
                0 => false,
                1 => true,
                o => bail!("WKB byte order {o}"),
            };
            Ok(())
        }
        fn u32(&mut self) -> Result<u32> {
            let a = self.take::<4>()?;
            Ok(if self.le { u32::from_le_bytes(a) } else { u32::from_be_bytes(a) })
        }
        fn f64(&mut self) -> Result<f64> {
            let a = self.take::<8>()?;
            Ok(if self.le { f64::from_le_bytes(a) } else { f64::from_be_bytes(a) })
        }
        /// A count of items of at least `size` bytes each, bounded by the bytes left.
        fn count(&mut self, size: usize) -> Result<usize> {
            let n = self.u32()? as usize;
            if n.saturating_mul(size) > self.b.len() - self.pos {
                bail!("WKB count {n} exceeds its length");
            }
            Ok(n)
        }
        fn polygon(&mut self) -> Result<Polygon> {
            let rings = self.count(4)?;
            let mut p = Vec::with_capacity(rings);
            for _ in 0..rings {
                let n = self.count(16)?;
                p.push((0..n).map(|_| Ok([self.f64()?, self.f64()?])).collect::<Result<Ring>>()?);
            }
            Ok(p)
        }
    }
    let mut r = R { b, pos: 0, le: true };
    r.order()?;
    let mp = match r.u32()? {
        3 => vec![r.polygon()?],
        6 => {
            let n = r.count(9)?;
            let mut mp = Vec::with_capacity(n);
            for _ in 0..n {
                r.order()?;
                if r.u32()? != 3 {
                    bail!("WKB MultiPolygon part is not a Polygon");
                }
                mp.push(r.polygon()?);
            }
            mp
        }
        t => bail!("WKB geometry type {t} is not a Polygon or MultiPolygon"),
    };
    if r.pos != b.len() {
        bail!("{} bytes after the WKB geometry", b.len() - r.pos);
    }
    Ok(mp)
}

/// A cell's geometry in the canonical form of the fingerprint (SPEC §3.6): rings open
/// (no closing vertex) and without repeated vertices, exteriors counter-clockwise and holes
/// clockwise, each ring rotated to its smallest vertex sequence, holes and polygons sorted.
pub fn canonical_geometry(mp: &MultiPolygon) -> MultiPolygon {
    fn key(p: &[f64; 2]) -> (u64, u64) {
        // order by x, then y; -0 is already +0, and NaN doesn't occur in valid geometry
        let k = |v: f64| {
            let b = v.to_bits();
            if b >> 63 == 1 { !b } else { b | 1 << 63 }
        };
        (k(p[0]), k(p[1]))
    }
    fn cmp_seq(a: &[[f64; 2]], b: &[[f64; 2]]) -> std::cmp::Ordering {
        a.iter().map(key).cmp(b.iter().map(key))
    }
    fn ring(r: &Ring, exterior: bool) -> Ring {
        let mut v: Ring = Vec::with_capacity(r.len());
        for p in r {
            let p = [p[0] + 0.0, p[1] + 0.0];
            if v.last() != Some(&p) {
                v.push(p);
            }
        }
        while v.len() > 1 && v.first() == v.last() {
            v.pop();
        }
        let n = v.len();
        let mut a2 = 0.0;
        for i in 0..n {
            let (p, q) = (v[i], v[(i + 1) % n]);
            a2 += p[0] * q[1] - q[0] * p[1];
        }
        if (exterior && a2 < 0.0) || (!exterior && a2 > 0.0) {
            v.reverse();
        }
        // smallest rotation: among the rotations starting at the smallest vertex
        let Some(min) = v.iter().map(key).min() else { return v };
        let mut best = 0;
        let mut first = true;
        for i in 0..n {
            if key(&v[i]) != min {
                continue;
            }
            if first || v[i..].iter().chain(&v[..i]).map(key).cmp(v[best..].iter().chain(&v[..best]).map(key)).is_lt() {
                best = i;
                first = false;
            }
        }
        v.rotate_left(best);
        v
    }
    let mut out: MultiPolygon = mp
        .iter()
        .map(|p| {
            let mut rings: Polygon = p.iter().enumerate().map(|(i, r)| ring(r, i == 0)).collect();
            if rings.len() > 2 {
                rings[1..].sort_by(|a, b| cmp_seq(a, b));
            }
            rings
        })
        .collect();
    out.sort_by(|a, b| cmp_seq(a.first().map_or(&[][..], |r| r), b.first().map_or(&[][..], |r| r)));
    out
}

/// The geometry digest of the fingerprint (SPEC §3.6) over cells in storage order.
pub fn geometry_digest<'a>(cells: impl IntoIterator<Item = Option<&'a MultiPolygon>>) -> String {
    let mut h = Sha256::new();
    for c in cells {
        let Some(mp) = c else {
            h.update(u32::MAX.to_le_bytes());
            continue;
        };
        let mp = canonical_geometry(mp);
        h.update((mp.len() as u32).to_le_bytes());
        for p in &mp {
            h.update((p.len() as u32).to_le_bytes());
            for r in p {
                h.update((r.len() as u32).to_le_bytes());
                for v in r {
                    h.update(v[0].to_le_bytes());
                    h.update(v[1].to_le_bytes());
                }
            }
        }
    }
    hex(&h.finalize())
}

/// Integer units → coordinates. For decimal quanta (0.1, 1e-4, ...) the integer is divided by
/// a power of ten, giving the double nearest the decimal value.
pub fn to_float(q: [i64; 2], origin: [f64; 2], quantum: f64) -> [f64; 2] {
    let inv = 1.0 / quantum;
    let div = if quantum < 1.0 && (inv - inv.round_ties_even()).abs() < 1e-9 * inv { Some(inv.round_ties_even()) } else { None };
    let mut out = [0.0; 2];
    for k in 0..2 {
        let n = q[k].saturating_add((origin[k] / quantum).round_ties_even() as i64);
        out[k] = match div {
            Some(d) => n as f64 / d,
            None => n as f64 * quantum,
        };
    }
    out
}

/// The rings of a coverage, flattened: every ring's coordinates in order (closed: the first
/// point repeated at the end), with the ring of each coordinate (non-decreasing), and for
/// each ring its polygon (a number unique across the coverage) and its face (the cell).
/// Exteriors are counter-clockwise and holes clockwise.
pub struct Rings<'a> {
    pub coords: &'a [[f64; 2]],
    pub coord_ring: &'a [usize],
    pub ring_part: &'a [usize],
    pub ring_face: &'a [usize],
}

/// A cell's faces: polygons → rings → signed arc indexes; `None` for a cell without geometry.
pub type Faces = Vec<Option<Vec<Vec<Vec<i32>>>>>;

/// Encode a coverage of `present.len()` cells (those with `present` false have no geometry) as
/// arcs and faces, with coordinates in integer units of `quantum` from `origin`. Arcs run
/// between nodes (vertices where the faces on either side change); each is stored once, in
/// a canonical direction. Rings that quantization collapses are dropped.
pub fn encode(r: &Rings, present: &[bool], quantum: f64, origin: [f64; 2]) -> Result<(Vec<Vec<[i64; 2]>>, Faces)> {
    let n_rings = r.ring_part.len();
    if r.coord_ring.len() != r.coords.len() || r.ring_face.len() != n_rings {
        bail!("rings: inconsistent lengths");
    }
    if r.coord_ring.windows(2).any(|w| w[1] < w[0]) || r.coord_ring.last().is_some_and(|&x| x >= n_rings) {
        bail!("rings: coordinate ring indexes must be sorted and in range");
    }
    if r.ring_face.iter().any(|&f| f >= present.len() || !present[f]) {
        bail!("rings: face index out of range");
    }
    let o = [(origin[0] / quantum).round_ties_even() as i64, (origin[1] / quantum).round_ties_even() as i64];
    // quantize, dropping each ring's closing vertex and repeated consecutive vertices
    let mut q: Vec<[i64; 2]> = Vec::with_capacity(r.coords.len());
    let mut cr: Vec<usize> = Vec::with_capacity(r.coords.len());
    let n = r.coords.len();
    let mut prev: Option<([i64; 2], usize)> = None;
    for i in 0..n {
        if i + 1 == n || r.coord_ring[i + 1] != r.coord_ring[i] {
            continue;
        }
        let c = r.coords[i];
        let p = [(c[0] / quantum).round_ties_even() as i64 - o[0], (c[1] / quantum).round_ties_even() as i64 - o[1]];
        let ring = r.coord_ring[i];
        if prev != Some((p, ring)) {
            q.push(p);
            cr.push(ring);
        }
        prev = Some((p, ring));
    }
    // vertices, sorted; vid = vertex of each coordinate
    let mut verts = q.clone();
    verts.sort_unstable();
    verts.dedup();
    let vid: Vec<usize> = q.iter().map(|p| verts.binary_search(p).unwrap()).collect();
    let mut ring_start = vec![0usize; n_rings + 1];
    for &x in &cr {
        ring_start[x + 1] += 1;
    }
    for i in 0..n_rings {
        ring_start[i + 1] += ring_start[i];
    }
    // undirected edges between consecutive vertices of each ring, and the faces on their sides
    let m = vid.len();
    let edge = |i: usize| {
        let ring = cr[i];
        let j = if i + 1 == ring_start[ring + 1] { ring_start[ring] } else { i + 1 };
        let (u, v) = (vid[i], vid[j]);
        (u.min(v), u.max(v))
    };
    let mut keys: Vec<(usize, usize)> = (0..m).map(edge).collect();
    keys.sort_unstable();
    keys.dedup();
    let n_e = keys.len();
    let mut f1 = vec![-1i64; n_e];
    let mut f2 = vec![-1i64; n_e];
    let mut seen = vec![false; n_e];
    for i in 0..m {
        let e = keys.binary_search(&edge(i)).unwrap();
        let f = r.ring_face[cr[i]] as i64;
        if seen[e] {
            f2[e] = f;
        } else {
            f1[e] = f;
            seen[e] = true;
        }
    }
    let sig: Vec<(i64, i64)> = (0..n_e).map(|e| (f1[e].min(f2[e]), f1[e].max(f2[e]))).collect();
    // nodes: vertices of degree other than 2, or whose two edges separate different faces
    let mut deg = vec![0usize; verts.len()];
    let mut inc: Vec<[usize; 2]> = vec![[usize::MAX; 2]; verts.len()];
    for (e, &(a, b)) in keys.iter().enumerate() {
        for v in [a, b] {
            if deg[v] < 2 {
                inc[v][deg[v]] = e;
            }
            deg[v] += 1;
        }
    }
    let is_node: Vec<bool> = (0..verts.len()).map(|v| deg[v] != 2 || sig[inc[v][0]] != sig[inc[v][1]]).collect();

    let mut arcs: Vec<Vec<[i64; 2]>> = Vec::new();
    let mut arc_key: HashMap<Vec<usize>, i32> = HashMap::new();
    let mut faces: Faces = present.iter().map(|&p| p.then(Vec::new)).collect();
    let mut poly_of: HashMap<(usize, usize), usize> = HashMap::new();
    for ring in 0..n_rings {
        let ids = &vid[ring_start[ring]..ring_start[ring + 1]];
        if ids.len() < 3 {
            continue; // collapsed by quantization
        }
        let nodes: Vec<usize> = (0..ids.len()).filter(|&i| is_node[ids[i]]).collect();
        let chains: Vec<Vec<usize>> = if nodes.is_empty() {
            // an isolated ring: one closed arc starting at its smallest vertex
            let k = (0..ids.len()).min_by_key(|&i| (ids[i], i)).unwrap();
            let mut c: Vec<usize> = ids[k..].iter().chain(&ids[..k]).copied().collect();
            c.push(c[0]);
            vec![c]
        } else {
            let k = nodes[0];
            let mut c: Vec<usize> = ids[k..].iter().chain(&ids[..k]).copied().collect();
            c.push(c[0]);
            let mut cut: Vec<usize> = nodes.iter().map(|&x| x - k).collect();
            cut.push(ids.len());
            cut.windows(2).map(|w| c[w[0]..=w[1]].to_vec()).collect()
        };
        let mut refs = Vec::with_capacity(chains.len());
        for t in chains {
            let rt: Vec<usize> = t.iter().rev().copied().collect();
            // a closed arc's start is fixed; pick its direction by its second vertex
            let fwd = if t[0] == t[t.len() - 1] { t[1] <= t[t.len() - 2] } else { t <= rt };
            let key = if fwd { t } else { rt };
            let i = match arc_key.get(&key) {
                Some(&i) => i,
                None => {
                    let i = i32::try_from(arcs.len()).map_err(|_| crate::error::format_err("too many arcs"))?;
                    arcs.push(key.iter().map(|&v| verts[v]).collect());
                    arc_key.insert(key, i);
                    i
                }
            };
            refs.push(if fwd { i } else { !i });
        }
        let face = r.ring_face[ring];
        let polys = faces[face].as_mut().unwrap();
        let p = *poly_of.entry((face, r.ring_part[ring])).or_insert_with(|| {
            polys.push(Vec::new());
            polys.len() - 1
        });
        polys[p].push(refs);
    }
    Ok((arcs, faces))
}

/// An arcs BLOB (SPEC §3.5): `u64 n_arcs, u64 n_vertices, u64 len(L)`, then L, the vertex
/// count of each arc (int64, pcodec), then every arc's vertices as a (2, n) int64 array of
/// the x row then the y row, delta-coded along the row (pcodec).
pub fn arcs_blob(arcs: &[Vec<[i64; 2]>]) -> Result<Vec<u8>> {
    let lens: Vec<i64> = arcs.iter().map(|a| a.len() as i64).collect();
    let n: usize = arcs.iter().map(Vec::len).sum();
    let mut xy = Vec::with_capacity(2 * n);
    for k in 0..2 {
        xy.extend(arcs.iter().flatten().map(|c| c[k]));
    }
    let l = if lens.is_empty() { vec![] } else { encode_data(&Data::Int64(lens), &[arcs.len()], &lengths_pipeline())?.unwrap() };
    let c = if n == 0 { vec![] } else { encode_data(&Data::Int64(xy), &[2, n], &coords_pipeline())?.unwrap() };
    let mut out = Vec::with_capacity(24 + l.len() + c.len());
    for v in [arcs.len(), n, l.len()] {
        out.extend((v as u64).to_le_bytes());
    }
    out.extend(l);
    out.extend(c);
    Ok(out)
}

/// A `faces` column (list<list<list<int32>>>) of a cells table.
pub fn faces_column(faces: &Faces) -> Column {
    let mut l1 = Vec::with_capacity(faces.len());
    let (mut l2, mut l3, mut refs) = (Vec::new(), Vec::new(), Vec::new());
    for f in faces {
        let polys = f.as_deref().unwrap_or_default();
        l1.push(polys.len() as i32);
        for p in polys {
            l2.push(p.len() as i32);
            for ring in p {
                l3.push(ring.len() as i32);
                refs.extend_from_slice(ring);
            }
        }
    }
    let list = |t: ColType| ColType::List(Box::new(t));
    let ty = list(list(list(ColType::Prim(DType::Int32))));
    let values = Values::List {
        lens: l1,
        child: Box::new(Values::List {
            lens: l2,
            child: Box::new(Values::List { lens: l3, child: Box::new(Values::Prim(Data::Int32(refs))) }),
        }),
    };
    let mut c = Column::new("faces", ty, values);
    if faces.iter().any(Option::is_none) {
        c.validity = Some(faces.iter().map(Option::is_some).collect());
    }
    c
}

/// Little-endian WKB of a cell's geometry: a Polygon for one part, otherwise a
/// MultiPolygon.
pub fn to_wkb(mp: &MultiPolygon) -> Vec<u8> {
    fn polygon(out: &mut Vec<u8>, p: &Polygon) {
        out.push(1);
        out.extend(3u32.to_le_bytes());
        out.extend((p.len() as u32).to_le_bytes());
        for ring in p {
            out.extend((ring.len() as u32).to_le_bytes());
            for [x, y] in ring {
                out.extend(x.to_le_bytes());
                out.extend(y.to_le_bytes());
            }
        }
    }
    let mut out = Vec::new();
    if mp.len() == 1 {
        polygon(&mut out, &mp[0]);
    } else {
        out.push(1);
        out.extend(6u32.to_le_bytes());
        out.extend((mp.len() as u32).to_le_bytes());
        for p in mp {
            polygon(&mut out, p);
        }
    }
    out
}

/// Geometry of every cell from a `faces` column (list<list<list<int32>>>) and an arcs BLOB;
/// `None` for null faces.
pub fn decode_faces(faces: &Column, arcs_blob: &[u8], origin: [f64; 2], quantum: f64) -> Result<Vec<Option<MultiPolygon>>> {
    let i32_list3 = ColType::List(Box::new(ColType::List(Box::new(ColType::List(Box::new(ColType::Prim(DType::Int32)))))));
    if faces.ty != i32_list3 {
        bail!("faces column has type {}", faces.ty.name());
    }
    let arcs = read_arcs(arcs_blob)?;
    let Values::List { lens: plens, child: polys } = &faces.values else { unreachable!() };
    let Values::List { lens: rlens, child: rings } = polys.as_ref() else { unreachable!() };
    let Values::List { lens: alens, child: refs } = rings.as_ref() else { unreachable!() };
    let Values::Prim(Data::Int32(refs)) = refs.as_ref() else { unreachable!() };
    let (po, ro, ao) = (Values::offsets(plens), Values::offsets(rlens), Values::offsets(alens));
    let n_arcs = arcs.offsets.len() - 1;
    let mut out = Vec::with_capacity(plens.len());
    for f in 0..plens.len() {
        if !faces.is_valid(f) {
            out.push(None);
            continue;
        }
        let mut mp = Vec::new();
        for p in po[f]..po[f + 1] {
            let mut poly = Vec::new();
            for r in ro[p]..ro[p + 1] {
                let mut ring: Ring = Vec::new();
                for &x in &refs[ao[r]..ao[r + 1]] {
                    let (rev, a) = if x < 0 { (true, !x as usize) } else { (false, x as usize) };
                    if a >= n_arcs {
                        bail!("face refers to arc {a}; there are {n_arcs}");
                    }
                    let (s, e) = (arcs.offsets[a], arcs.offsets[a + 1]);
                    if e <= s {
                        continue;
                    }
                    if rev {
                        ring.extend((s + 1..e).rev().map(|i| to_float(arcs.coords[i], origin, quantum)));
                    } else {
                        ring.extend((s..e - 1).map(|i| to_float(arcs.coords[i], origin, quantum)));
                    }
                }
                if let Some(&first) = ring.first() {
                    ring.push(first);
                }
                poly.push(ring);
            }
            mp.push(poly);
        }
        out.push(Some(mp));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two unit squares side by side, a cell without geometry, and a lone square far away.
    #[test]
    fn encode_roundtrip() {
        let sq = |x: f64, y: f64| vec![[x, y], [x + 1.0, y], [x + 1.0, y + 1.0], [x, y + 1.0], [x, y]];
        let coords: Vec<[f64; 2]> = [sq(0.0, 0.0), sq(1.0, 0.0), sq(5.0, 5.0)].concat();
        let coord_ring: Vec<usize> = (0..15).map(|i| i / 5).collect();
        let rings = Rings { coords: &coords, coord_ring: &coord_ring, ring_part: &[0, 1, 2], ring_face: &[0, 1, 3] };
        let present = [true, true, false, true];
        let (arcs, faces) = encode(&rings, &present, 0.5, [0.0, 0.0]).unwrap();
        // shared edge, the two outer chains, the lone square's closed ring
        assert_eq!(arcs.len(), 4);
        assert!(faces[2].is_none());
        let shared: Vec<i32> = faces[0].as_ref().unwrap()[0][0].iter().map(|&r| if r < 0 { !r } else { r }).collect();
        assert!(faces[1].as_ref().unwrap()[0][0].iter().any(|&r| shared.contains(&(if r < 0 { !r } else { r }))));
        let blob = arcs_blob(&arcs).unwrap();
        let back = decode_faces(&faces_column(&faces), &blob, [0.0, 0.0], 0.5).unwrap();
        assert!(back[2].is_none());
        for (k, x, y) in [(0, 0.0, 0.0), (1, 1.0, 0.0), (3, 5.0, 5.0)] {
            let ring = &back[k].as_ref().unwrap()[0][0];
            assert_eq!(ring.len(), 5);
            let mut got: Vec<[i64; 2]> = ring[..4].iter().map(|p| [p[0] as i64, p[1] as i64]).collect();
            got.sort_unstable();
            let mut want: Vec<[i64; 2]> = sq(x, y)[..4].iter().map(|p| [p[0] as i64, p[1] as i64]).collect();
            want.sort_unstable();
            assert_eq!(got, want);
        }
        assert!(encode(&Rings { ring_face: &[0, 1, 2], ..rings }, &present, 0.5, [0.0, 0.0]).is_err());
    }

    #[test]
    fn wkb() {
        let sq: Polygon = vec![vec![[0.0, 0.0], [1.0, 0.0], [1.0, 1.0], [0.0, 0.0]]];
        let one = to_wkb(&vec![sq.clone()]);
        assert_eq!(one.len(), 1 + 4 + 4 + 4 + 4 * 16);
        assert_eq!(&one[..13], &[1, 3, 0, 0, 0, 1, 0, 0, 0, 4, 0, 0, 0]);
        assert_eq!(&one[13 + 16..13 + 24], &1.0f64.to_le_bytes());
        let two = to_wkb(&vec![sq.clone(), sq]);
        assert_eq!(&two[..9], &[1, 6, 0, 0, 0, 2, 0, 0, 0]);
        assert_eq!(&two[9..], [one.as_slice(), one.as_slice()].concat());
    }

    #[test]
    fn canonical_form() {
        // a clockwise exterior with a repeated vertex, and two holes out of order
        let ext = vec![[0.0, 4.0], [4.0, 4.0], [4.0, 4.0], [4.0, 0.0], [-0.0, 0.0], [0.0, 4.0]];
        let h1 = vec![[1.0, 1.0], [1.0, 2.0], [2.0, 2.0], [1.0, 1.0]];
        let h2 = vec![[3.0, 3.0], [2.5, 3.0], [2.5, 2.5], [3.0, 3.0]];
        let a = vec![vec![ext.clone(), h2.clone(), h1.clone()]];
        let c = canonical_geometry(&a);
        assert_eq!(c[0][0], vec![[0.0, 0.0], [4.0, 0.0], [4.0, 4.0], [0.0, 4.0]]);
        assert_eq!(c[0][1], vec![[1.0, 1.0], [1.0, 2.0], [2.0, 2.0]]);
        assert_eq!(c[0][2][0], [2.5, 2.5]);
        assert!(c[0][0][0][0].is_sign_positive());
        // the same cell as counter-clockwise WKB with other starting points and part order
        let far = vec![vec![[9.0, 9.0], [10.0, 9.0], [10.0, 10.0], [9.0, 9.0]]];
        let b = vec![far.clone(), vec![vec![[4.0, 0.0], [4.0, 4.0], [0.0, 4.0], [0.0, 0.0], [4.0, 0.0]], h1, h2]];
        let b = from_wkb(&to_wkb(&b)).unwrap();
        let a = vec![a[0].clone(), far];
        assert_eq!(geometry_digest([Some(&a), None]), geometry_digest([Some(&b), None]));
        assert_ne!(geometry_digest([Some(&a)]), geometry_digest([Some(&a), None]));
        let one = to_wkb(&vec![vec![vec![[0.0, 0.0], [1.0, 0.0], [0.0, 1.0], [0.0, 0.0]]]]);
        assert!(from_wkb(&one[..one.len() - 1]).is_err());
        assert!(from_wkb(&[one.clone(), vec![0]].concat()).is_err());
    }

    #[test]
    fn decimal_quanta() {
        assert_eq!(to_float([1, 3], [0.0, 0.0], 0.1), [0.1, 0.3]);
        assert_eq!(to_float([5, 0], [10.0, 2.0], 2.0), [20.0, 2.0]);
    }
}
