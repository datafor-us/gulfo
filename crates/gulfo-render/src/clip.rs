//! Cutting rings of points to a box.

/// The part of a ring (closed or not) inside `[xmin, ymin, xmax, ymax]`, not closed. Where
/// it leaves the box and returns, the parts are joined along its edge.
pub fn clip(ring: Vec<[f64; 2]>, b: [f64; 4]) -> Vec<[f64; 2]> {
    let mut ring = ring;
    if ring.len() > 1 && ring.first() == ring.last() {
        ring.pop();
    }
    // each side: the coordinate, its limit, and which side of it is inside
    for (k, limit, sign) in [(0, b[0], 1.0), (0, b[2], -1.0), (1, b[1], 1.0), (1, b[3], -1.0)] {
        let inside = |p: &[f64; 2]| (p[k] - limit) * sign >= 0.0;
        if ring.iter().all(inside) {
            continue;
        }
        let mut out = Vec::with_capacity(ring.len());
        let Some(&last) = ring.last() else { break };
        let mut a = last;
        for &p in &ring {
            if inside(&a) != inside(&p) {
                let t = (limit - a[k]) / (p[k] - a[k]);
                let mut q = [a[0] + (p[0] - a[0]) * t, a[1] + (p[1] - a[1]) * t];
                q[k] = limit;
                out.push(q);
            }
            if inside(&p) {
                out.push(p);
            }
            a = p;
        }
        ring = out;
    }
    ring
}

/// The signed area of a ring (closed or not): positive when it turns from x to y.
pub fn area(ring: &[[f64; 2]]) -> f64 {
    let Some(&o) = ring.first() else { return 0.0 };
    // from one of its points, as coordinates are large next to a cell
    let cross = |w: &[[f64; 2]]| (w[0][0] - o[0]) * (w[1][1] - o[1]) - (w[1][0] - o[0]) * (w[0][1] - o[1]);
    ring.windows(2).map(cross).sum::<f64>() / 2.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clips() {
        let sq = vec![[0.0, 0.0], [10.0, 0.0], [10.0, 10.0], [0.0, 10.0], [0.0, 0.0]];
        assert_eq!(area(&sq), 100.0);
        assert_eq!(area(&clip(sq.clone(), [5.0, 5.0, 20.0, 20.0])), 25.0);
        assert_eq!(area(&clip(sq.clone(), [2.0, 2.0, 4.0, 4.0])), 4.0);
        assert_eq!(area(&clip(sq.clone(), [-5.0, -5.0, 20.0, 20.0])), 100.0);
        assert_eq!(area(&clip(sq, [11.0, 0.0, 20.0, 20.0])), 0.0);
        // a U whose arms pass through the box
        let u = vec![[0.0, 0.0], [9.0, 0.0], [9.0, 9.0], [6.0, 9.0], [6.0, 3.0], [3.0, 3.0], [3.0, 9.0], [0.0, 9.0]];
        assert_eq!(area(&clip(u, [-1.0, 5.0, 10.0, 6.0])), 6.0);
    }
}
