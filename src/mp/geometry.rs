//! Head pose from face landmarks: a port of MediaPipe's face geometry pipeline
//! (`geometry_pipeline.cc` / `procrustes_solver.cc`, Apache-2.0). The screen landmarks are
//! put into a metric space with a virtual perspective camera, then the canonical face model
//! is fitted to them with a weighted orthogonal Procrustes solve. The result is the
//! "facial transformation matrix": rotation and translation (cm) of the head.

use super::canon::BASIS;

type V3 = [f64; 3];
type M3 = [[f64; 3]; 3];

fn mul(a: &M3, b: &M3) -> M3 {
    let mut m = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = (0..3).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    m
}

fn transpose(a: &M3) -> M3 {
    let mut m = [[0.0; 3]; 3];
    for i in 0..3 {
        for j in 0..3 {
            m[i][j] = a[j][i];
        }
    }
    m
}

fn det(a: &M3) -> f64 {
    a[0][0] * (a[1][1] * a[2][2] - a[1][2] * a[2][1]) - a[0][1] * (a[1][0] * a[2][2] - a[1][2] * a[2][0]) + a[0][2] * (a[1][0] * a[2][1] - a[1][1] * a[2][0])
}

/// Eigen decomposition of a symmetric 3x3 matrix (cyclic Jacobi). Returns (values, vectors
/// as columns).
fn sym_eigen(mut a: M3) -> (V3, M3) {
    let mut v: M3 = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];
    for _ in 0..60 {
        let off = a[0][1].abs() + a[0][2].abs() + a[1][2].abs();
        if off < 1e-15 {
            break;
        }
        for (p, q) in [(0usize, 1usize), (0, 2), (1, 2)] {
            if a[p][q].abs() < 1e-300 {
                continue;
            }
            let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
            let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
            let t = if theta == 0.0 { 1.0 } else { t };
            let c = 1.0 / (t * t + 1.0).sqrt();
            let s = t * c;
            for k in 0..3 {
                let (akp, akq) = (a[k][p], a[k][q]);
                a[k][p] = c * akp - s * akq;
                a[k][q] = s * akp + c * akq;
            }
            for k in 0..3 {
                let (apk, aqk) = (a[p][k], a[q][k]);
                a[p][k] = c * apk - s * aqk;
                a[q][k] = s * apk + c * aqk;
            }
            for k in 0..3 {
                let (vkp, vkq) = (v[k][p], v[k][q]);
                v[k][p] = c * vkp - s * vkq;
                v[k][q] = s * vkp + c * vkq;
            }
        }
    }
    ([a[0][0], a[1][1], a[2][2]], v)
}

/// The rotation closest to `d` (maximises trace(Rᵀ d)): U Vᵀ of the SVD, with the column of
/// the smallest singular value flipped when that is needed for det = +1.
fn optimal_rotation(d: &M3) -> M3 {
    // d = U S Vᵀ  →  dᵀd = V S² Vᵀ.
    let (vals, v) = sym_eigen(mul(&transpose(d), d));
    let mut order = [0usize, 1, 2];
    order.sort_by(|&a, &b| vals[b].partial_cmp(&vals[a]).unwrap_or(std::cmp::Ordering::Equal));
    let col = |m: &M3, j: usize| -> V3 { [m[0][j], m[1][j], m[2][j]] };
    let mat_vec = |m: &M3, x: V3| -> V3 { [m[0][0] * x[0] + m[0][1] * x[1] + m[0][2] * x[2], m[1][0] * x[0] + m[1][1] * x[1] + m[1][2] * x[2], m[2][0] * x[0] + m[2][1] * x[1] + m[2][2] * x[2]] };
    let norm = |x: V3| (x[0] * x[0] + x[1] * x[1] + x[2] * x[2]).sqrt();
    let cross = |a: V3, b: V3| -> V3 { [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]] };
    let vs: [V3; 3] = [col(&v, order[0]), col(&v, order[1]), col(&v, order[2])];
    // U columns: d v / sigma for the two largest singular values; the third completes a
    // right-handed frame up to sign, which is then fixed by the determinant rule.
    let mut us: [V3; 3] = [[0.0; 3]; 3];
    for k in 0..2 {
        let x = mat_vec(d, vs[k]);
        let n = norm(x).max(1e-300);
        us[k] = [x[0] / n, x[1] / n, x[2] / n];
    }
    // Re-orthogonalise the second against the first (nearly rank-deficient input).
    let dot = us[0][0] * us[1][0] + us[0][1] * us[1][1] + us[0][2] * us[1][2];
    let x = [us[1][0] - dot * us[0][0], us[1][1] - dot * us[0][1], us[1][2] - dot * us[0][2]];
    let n = norm(x).max(1e-300);
    us[1] = [x[0] / n, x[1] / n, x[2] / n];
    us[2] = cross(us[0], us[1]);
    let v3 = cross(vs[0], vs[1]);
    // With u3 = u1×u2 and v3 = v1×v2 both frames are right-handed, so U Vᵀ has det +1.
    let mut r = [[0.0; 3]; 3];
    let vv = [vs[0], vs[1], v3];
    for i in 0..3 {
        for j in 0..3 {
            r[i][j] = (0..3).map(|k| us[k][i] * vv[k][j]).sum();
        }
    }
    debug_assert!((det(&r) - 1.0).abs() < 1e-6);
    r
}

/// Weighted orthogonal Procrustes: finds scale `s`, rotation `R`, translation `t` that
/// minimise Σ w |s R source + t − target|². Returns (s, R, t).
pub fn solve_weighted(sources: &[V3], targets: &[V3], weights: &[f64]) -> (f64, M3, V3) {
    let total: f64 = weights.iter().sum();
    let mut com = [0.0; 3];
    for (s, w) in sources.iter().zip(weights) {
        for k in 0..3 {
            com[k] += s[k] * w / total;
        }
    }
    // design = Σ w target (source − com)ᵀ
    let mut d = [[0.0; 3]; 3];
    for ((s, t), w) in sources.iter().zip(targets).zip(weights) {
        for i in 0..3 {
            for j in 0..3 {
                d[i][j] += w * t[i] * (s[j] - com[j]);
            }
        }
    }
    let r = optimal_rotation(&d);
    let rot = |x: V3| -> V3 { [r[0][0] * x[0] + r[0][1] * x[1] + r[0][2] * x[2], r[1][0] * x[0] + r[1][1] * x[1] + r[1][2] * x[2], r[2][0] * x[0] + r[2][1] * x[1] + r[2][2] * x[2]] };
    let (mut num, mut den) = (0.0, 0.0);
    for ((s, t), w) in sources.iter().zip(targets).zip(weights) {
        let c = [s[0] - com[0], s[1] - com[1], s[2] - com[2]];
        let rc = rot(c);
        num += w * (rc[0] * t[0] + rc[1] * t[1] + rc[2] * t[2]);
        den += w * (c[0] * s[0] + c[1] * s[1] + c[2] * s[2]);
    }
    let scale = if den.abs() > 1e-12 { num / den } else { 1.0 };
    let mut tr = [0.0; 3];
    for ((s, t), w) in sources.iter().zip(targets).zip(weights) {
        let rs = rot(*s);
        for k in 0..3 {
            tr[k] += w * (t[k] - scale * rs[k]) / total;
        }
    }
    (scale, r, tr)
}

/// Head pose: rotation matrix (row-major) and translation in cm, in MediaPipe's camera
/// space (x right, y up, z towards the viewer; the face sits at negative z).
pub struct Pose {
    pub rot: M3,
    pub translation: [f32; 3],
}

/// `lm`: normalised screen landmarks (x, y in 0..1 of the frame, z in the same scale as x).
pub fn head_pose(lm: &[[f32; 3]], frame_w: f32, frame_h: f32) -> Option<Pose> {
    if lm.len() < 468 || frame_w < 1.0 || frame_h < 1.0 {
        return None;
    }
    // Virtual perspective camera: vertical FOV 63°, near plane at 1 cm.
    let near = 1.0f64;
    let h_near = 2.0 * near * (0.5 * 63.0f64.to_radians()).tan();
    let w_near = frame_w as f64 * h_near / frame_h as f64;
    let (left, bottom) = (-0.5 * w_near, -0.5 * h_near);
    // ProjectXY: screen → near-plane coordinates; z gets the x scale.
    let screen: Vec<V3> = BASIS.iter().map(|(i, _, _)| [lm[*i][0] as f64 * w_near + left, (1.0 - lm[*i][1] as f64) * h_near + bottom, lm[*i][2] as f64 * w_near]).collect();
    // The depth offset is the mean z of all 468 landmarks.
    let depth_offset = lm[..468].iter().map(|p| p[2] as f64 * w_near).sum::<f64>() / 468.0;
    let canon: Vec<V3> = BASIS.iter().map(|b| b.2).collect();
    let weights: Vec<f64> = BASIS.iter().map(|b| b.1).collect();
    let handed = |p: &V3| -> V3 { [p[0], p[1], -p[2]] };
    let scale_of = |pts: &[V3]| solve_weighted(&canon, pts, &weights).0;
    let unproject = |pts: &[V3], scale: f64| -> Vec<V3> {
        pts.iter()
            .map(|p| {
                let z = (p[2] - depth_offset + near) / scale;
                handed(&[p[0] * z / near, p[1] * z / near, z])
            })
            .collect()
    };
    let first = scale_of(&screen.iter().map(handed).collect::<Vec<_>>());
    if !(first.is_finite() && first > 1e-9) {
        return None;
    }
    let second = scale_of(&unproject(&screen, first));
    if !(second.is_finite() && second > 1e-9) {
        return None;
    }
    let metric = unproject(&screen, first * second);
    let (_, rot, t) = solve_weighted(&canon, &metric, &weights);
    Some(Pose { rot, translation: [t[0] as f32, t[1] as f32, t[2] as f32] })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rot_xyz(rx: f64, ry: f64, rz: f64) -> M3 {
        let (sx, cx, sy, cy, sz, cz) = (rx.sin(), rx.cos(), ry.sin(), ry.cos(), rz.sin(), rz.cos());
        let x = [[1.0, 0.0, 0.0], [0.0, cx, -sx], [0.0, sx, cx]];
        let y = [[cy, 0.0, sy], [0.0, 1.0, 0.0], [-sy, 0.0, cy]];
        let z = [[cz, -sz, 0.0], [sz, cz, 0.0], [0.0, 0.0, 1.0]];
        mul(&z, &mul(&y, &x))
    }

    #[test]
    fn procrustes_recovers_a_known_transform() {
        let src: Vec<V3> = BASIS.iter().map(|b| b.2).collect();
        let w: Vec<f64> = BASIS.iter().map(|b| b.1).collect();
        let r = rot_xyz(0.2, -0.4, 0.1);
        let (s, t) = (1.7, [3.0, -2.0, -45.0]);
        let dst: Vec<V3> = src.iter().map(|p| [0, 1, 2].map(|i| s * (r[i][0] * p[0] + r[i][1] * p[1] + r[i][2] * p[2]) + t[i])).collect();
        let (s2, r2, t2) = solve_weighted(&src, &dst, &w);
        assert!((s2 - s).abs() < 1e-9, "scale {s2}");
        for i in 0..3 {
            assert!((t2[i] - t[i]).abs() < 1e-8, "translation {t2:?}");
            for j in 0..3 {
                assert!((r2[i][j] - r[i][j]).abs() < 1e-9, "rotation {r2:?}");
            }
        }
    }

    /// Project the canonical face with a known pose through the same virtual camera and
    /// check that the pose comes back.
    #[test]
    fn head_pose_roundtrip() {
        let (fw, fh) = (640.0f32, 480.0f32);
        let near = 1.0f64;
        let h_near = 2.0 * near * (0.5 * 63.0f64.to_radians()).tan();
        let w_near = fw as f64 * h_near / fh as f64;
        let r = rot_xyz(0.15, 0.35, -0.1);
        let t = [2.0, 1.0, -50.0];
        let mut lm = vec![[0.5f32, 0.5, 0.0]; 468];
        // Only the basis landmarks matter for the fit; the others just feed the mean depth.
        let mut zs = Vec::new();
        for (i, _, p) in BASIS.iter() {
            let m = [0, 1, 2].map(|k| r[k][0] * p[0] + r[k][1] * p[1] + r[k][2] * p[2] + t[k]);
            let depth = -m[2];
            let (x, y) = (m[0] * near / depth, m[1] * near / depth);
            // z in screen units: relative depth scaled like x (weak perspective at the face).
            let z = (depth - 50.0) / 50.0 * near;
            lm[*i] = [((x + 0.5 * w_near) / w_near) as f32, (1.0 - (y + 0.5 * h_near) / h_near) as f32, (z / w_near) as f32];
            zs.push(lm[*i][2]);
        }
        let mean = zs.iter().sum::<f32>() / zs.len() as f32;
        for (k, p) in lm.iter_mut().enumerate() {
            if !BASIS.iter().any(|b| b.0 == k) {
                p[2] = mean;
            }
        }
        let pose = head_pose(&lm, fw, fh).unwrap();
        for i in 0..3 {
            for j in 0..3 {
                assert!((pose.rot[i][j] - r[i][j]).abs() < 0.03, "rotation\n{:?}\n{:?}", pose.rot, r);
            }
        }
        assert!((pose.translation[2] as f64 - t[2]).abs() < 3.0, "depth {:?}", pose.translation);
        assert!((pose.translation[0] as f64 - t[0]).abs() < 0.5 && (pose.translation[1] as f64 - t[1]).abs() < 0.5, "xy {:?}", pose.translation);
    }
}
