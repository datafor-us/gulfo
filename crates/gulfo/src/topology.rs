//! Arc-node topology for polygon coverages (SPEC §3.5): decoding faces and arcs to polygons.
//!
//! Arcs are polylines on an integer grid (`origin + quantum · q`); a cell's faces are
//! polygons → rings → signed arc indexes (`~i` is arc `i` reversed).

use sha2::{Digest, Sha256};

use crate::codecs::{Pipeline, Step, decode};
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

/// Digest of an arcs BLOB's content (SPEC §3.6): SHA-256 of `u64 n_arcs, u64 n_vertices`,
/// the int64 arc lengths, then the x row and the y row as int64.
pub fn arcs_digest(blob: &[u8]) -> Result<String> {
    let a = read_arcs(blob)?;
    let mut h = Sha256::new();
    h.update(((a.offsets.len() - 1) as u64).to_le_bytes());
    h.update((a.coords.len() as u64).to_le_bytes());
    for w in a.offsets.windows(2) {
        h.update(((w[1] - w[0]) as i64).to_le_bytes());
    }
    for k in 0..2 {
        for c in &a.coords {
            h.update(c[k].to_le_bytes());
        }
    }
    Ok(hex(&h.finalize()))
}

/// Integer units → coordinates. For decimal quanta (0.1, 1e-4, ...) the integer is divided by
/// a power of ten, giving the double nearest the decimal value.
pub fn to_float(q: [i64; 2], origin: [f64; 2], quantum: f64) -> [f64; 2] {
    let inv = 1.0 / quantum;
    let div = if quantum < 1.0 && (inv - inv.round_ties_even()).abs() < 1e-9 * inv { Some(inv.round_ties_even()) } else { None };
    let mut out = [0.0; 2];
    for k in 0..2 {
        let n = q[k] + (origin[k] / quantum).round_ties_even() as i64;
        out[k] = match div {
            Some(d) => n as f64 / d,
            None => n as f64 * quantum,
        };
    }
    out
}

/// Little-endian WKB of a cell's geometry: a Polygon for one part, otherwise a
/// MultiPolygon (as the reference implementation decodes it).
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
    fn decimal_quanta() {
        assert_eq!(to_float([1, 3], [0.0, 0.0], 0.1), [0.1, 0.3]);
        assert_eq!(to_float([5, 0], [10.0, 2.0], 2.0), [20.0, 2.0]);
    }
}
