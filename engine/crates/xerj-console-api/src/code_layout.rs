//! Geometry for the code map: files packed into directories, directories
//! pulled together by the calls between them. Pure and deterministic, so the
//! same index draws the same picture every time.

/// A placed circle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Circle {
    pub x: f64,
    pub y: f64,
    pub r: f64,
}

/// Put `c` so that it touches both `a` and `b`.
fn place(b: Circle, a: Circle, c: &mut Circle) {
    let (dx, dy) = (b.x - a.x, b.y - a.y);
    let d2 = dx * dx + dy * dy;
    if d2 <= 0.0 {
        c.x = a.x + c.r;
        c.y = a.y;
        return;
    }
    let (a2, b2) = ((a.r + c.r).powi(2), (b.r + c.r).powi(2));
    if a2 > b2 {
        let x = (d2 + b2 - a2) / (2.0 * d2);
        let y = (b2 / d2 - x * x).max(0.0).sqrt();
        c.x = b.x - x * dx - y * dy;
        c.y = b.y - x * dy + y * dx;
    } else {
        let x = (d2 + a2 - b2) / (2.0 * d2);
        let y = (a2 / d2 - x * x).max(0.0).sqrt();
        c.x = a.x + x * dx - y * dy;
        c.y = a.y + x * dy + y * dx;
    }
}

fn overlaps(a: Circle, b: Circle) -> bool {
    let need = a.r + b.r - 1e-6;
    need > 0.0 && need * need > (b.x - a.x).powi(2) + (b.y - a.y).powi(2)
}

/// Front-chain circle packing (Wang et al., "Visualization of large
/// hierarchical data by circle packing", CHI 2006). Returns the circles,
/// centred, and the radius that encloses them.
pub fn pack(radii: &[f64]) -> (Vec<Circle>, f64) {
    let n = radii.len();
    let mut c: Vec<Circle> = radii
        .iter()
        .map(|&r| Circle { x: 0.0, y: 0.0, r })
        .collect();
    if n > 1 {
        c[0].x = -c[1].r;
        c[1].x = c[0].r;
    }
    if n > 2 {
        let (b, a) = (c[1], c[0]);
        place(b, a, &mut c[2]);
        let (mut next, mut prev) = (vec![0usize; n], vec![0usize; n]);
        (next[0], next[1], next[2]) = (1, 2, 0);
        (prev[1], prev[2], prev[0]) = (0, 1, 2);
        let score = |c: &[Circle], next: &[usize], i: usize| {
            let (p, q) = (c[i], c[next[i]]);
            let w = p.r + q.r;
            ((p.x * q.r + q.x * p.r) / w).powi(2) + ((p.y * q.r + q.y * p.r) / w).powi(2)
        };
        let (mut a, mut b, mut i) = (0usize, 1usize, 3usize);
        while i < n {
            let (ca, cb) = (c[a], c[b]);
            place(ca, cb, &mut c[i]);
            // Walk the outline both ways from the gap; the nearest circle in
            // the way becomes the new edge of the gap.
            let (mut j, mut k) = (next[b], prev[a]);
            let (mut sj, mut sk) = (c[b].r, c[a].r);
            let blocked = loop {
                if sj <= sk {
                    if overlaps(c[j], c[i]) {
                        b = j;
                        break true;
                    }
                    sj += c[j].r;
                    j = next[j];
                } else {
                    if overlaps(c[k], c[i]) {
                        a = k;
                        break true;
                    }
                    sk += c[k].r;
                    k = prev[k];
                }
                if j == next[k] {
                    break false;
                }
            };
            if blocked {
                next[a] = b;
                prev[b] = a;
                continue;
            }
            (next[a], prev[i], next[i], prev[b]) = (i, a, b, i);
            // Grow next from the point of the outline nearest the centre.
            let (mut best, mut at) = (score(&c, &next, i), i);
            let mut w = next[i];
            while w != i {
                let v = score(&c, &next, w);
                if v < best {
                    (best, at) = (v, w);
                }
                w = next[w];
            }
            a = at;
            b = next[a];
            i += 1;
        }
    }
    let w: f64 = c.iter().map(|c| c.r * c.r).sum::<f64>().max(1e-9);
    let mx = c.iter().map(|c| c.x * c.r * c.r).sum::<f64>() / w;
    let my = c.iter().map(|c| c.y * c.r * c.r).sum::<f64>() / w;
    let mut outer = 0f64;
    for p in &mut c {
        p.x -= mx;
        p.y -= my;
        outer = outer.max(p.x.hypot(p.y) + p.r);
    }
    (c, outer)
}

/// Force layout of the directories: `edges` (from, to, strength 0..=1) pull
/// together, circles never overlap in the result.
pub fn spread(radii: &[f64], edges: &[(usize, usize, f64)]) -> Vec<Circle> {
    const GAP: f64 = 3.0;
    const ASPECT: f64 = 1.7;
    const STEPS: usize = 160;
    let grown: Vec<f64> = radii.iter().map(|r| r + 2.0).collect();
    let (mut p, _) = pack(&grown);
    for (c, &r) in p.iter_mut().zip(radii) {
        c.x *= 1.25;
        c.y *= 0.8;
        c.r = r;
    }
    let n = p.len();
    for step in 0..STEPS {
        let heat = 1.0 - step as f64 / STEPS as f64;
        for &(s, t, w) in edges {
            let (dx, dy) = (p[t].x - p[s].x, p[t].y - p[s].y);
            let d = dx.hypot(dy).max(1e-6);
            let gap = d - radii[s] - radii[t] - GAP;
            if gap > 0.0 {
                let f = (gap * 0.05).min(4.0) * w * heat;
                let (ms, mt) = (radii[t].powi(2), radii[s].powi(2));
                let (fs, ft) = (f * ms / (ms + mt) / d, f * mt / (ms + mt) / d);
                p[s].x += dx * fs;
                p[s].y += dy * fs;
                p[t].x -= dx * ft;
                p[t].y -= dy * ft;
            }
        }
        for c in &mut p {
            c.x *= 1.0 - 0.012 * heat / ASPECT;
            c.y *= 1.0 - 0.012 * heat * ASPECT;
        }
        let rounds = if step + 1 < STEPS { 3 } else { 400 };
        for _ in 0..rounds {
            let mut order: Vec<usize> = (0..n).collect();
            order.sort_by(|&a, &b| {
                (p[a].x - p[a].r)
                    .total_cmp(&(p[b].x - p[b].r))
                    .then(a.cmp(&b))
            });
            let mut live: Vec<usize> = Vec::new();
            let mut moved = false;
            for i in order {
                live.retain(|&j| p[j].x + p[j].r + GAP > p[i].x - p[i].r);
                for &j in &live {
                    let (dx, dy) = (p[i].x - p[j].x, p[i].y - p[j].y);
                    let need = p[i].r + p[j].r + GAP;
                    let d = dx.hypot(dy);
                    if d + 1e-3 < need {
                        let (ux, uy) = if d < 1e-6 {
                            (1.0, 0.0)
                        } else {
                            (dx / d, dy / d)
                        };
                        let push = need - d;
                        let (mi, mj) = (p[j].r.powi(2), p[i].r.powi(2));
                        let (fi, fj) = (push * mi / (mi + mj), push * mj / (mi + mj));
                        p[i].x += ux * fi;
                        p[i].y += uy * fi;
                        p[j].x -= ux * fj;
                        p[j].y -= uy * fj;
                        moved = true;
                    }
                }
                live.push(i);
            }
            if !moved {
                break;
            }
        }
    }
    p
}

#[cfg(test)]
mod tests {
    use super::*;

    fn radii(n: usize) -> Vec<f64> {
        (0..n).map(|i| 1.0 + ((i * 37) % 23) as f64).collect()
    }

    fn assert_apart(c: &[Circle], slack: f64) {
        for (i, a) in c.iter().enumerate() {
            for b in &c[i + 1..] {
                let d = (a.x - b.x).hypot(a.y - b.y);
                assert!(d + slack >= a.r + b.r, "{a:?} overlaps {b:?}");
            }
        }
    }

    #[test]
    fn packed_circles_never_overlap_and_stay_inside() {
        for n in [0, 1, 2, 3, 4, 50, 400] {
            let (c, outer) = pack(&radii(n));
            assert_eq!(c.len(), n);
            assert_apart(&c, 1e-3);
            assert!(c.iter().all(|c| c.x.hypot(c.y) + c.r <= outer + 1e-6));
        }
    }

    #[test]
    fn equal_circles_pack() {
        let (c, _) = pack(&[1.5; 300]);
        assert_apart(&c, 1e-3);
    }

    #[test]
    fn spread_is_deterministic_and_leaves_no_overlap() {
        let r = radii(200);
        let edges: Vec<_> = (0..400)
            .map(|i| (i % 200, (i * 7 + 3) % 200, 0.5))
            .filter(|e| e.0 != e.1)
            .collect();
        let p = spread(&r, &edges);
        assert_apart(&p, 0.05);
        assert_eq!(p, spread(&r, &edges));
    }
}
