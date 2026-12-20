//! Distance metrics for vector similarity search.
//!
//! These are single-accumulator loops. LLVM does not reassociate f32
//! addition, so `x86-64-v3` does not vectorize them (measured: the
//! assembly stays scalar `mulss`/`addss`, and a v3 build is not faster
//! than v2). The beam-search hot path is the eight-accumulator kernel in
//! `hnsw`, which dispatches to AVX2 at runtime. Widening the reductions
//! here would change bits that callers treat as exact.

use serde::{Deserialize, Serialize};

/// The distance metric to use during index construction and search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum DistanceMetric {
    /// Cosine similarity (higher = more similar).
    #[default]
    Cosine,
    /// Squared Euclidean (L2) distance (lower = more similar).
    L2,
    /// Dot product (higher = more similar; assumes normalized vectors).
    DotProduct,
}

// ─────────────────────────────────────────────────────────────────────────────
// Core functions
// ─────────────────────────────────────────────────────────────────────────────

/// Cosine similarity between two vectors.
///
/// Returns a value in `[-1, 1]` where 1 means identical direction.
/// Vectors need not be pre-normalized.
#[inline]
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "vectors must have the same dimension");

    let mut dot = 0.0f32;
    let mut norm_a = 0.0f32;
    let mut norm_b = 0.0f32;

    for (&ai, &bi) in a.iter().zip(b.iter()) {
        dot += ai * bi;
        norm_a += ai * ai;
        norm_b += bi * bi;
    }

    let denom = (norm_a * norm_b).sqrt();
    if denom == 0.0 {
        0.0
    } else {
        dot / denom
    }
}

/// Squared Euclidean (L2) distance between two vectors.
///
/// Avoids the sqrt for efficiency; use the square root if the raw L2
/// distance is required.
#[inline]
pub fn l2_squared(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "vectors must have the same dimension");

    let mut sum = 0.0f32;
    for (&ai, &bi) in a.iter().zip(b.iter()) {
        let diff = ai - bi;
        sum += diff * diff;
    }
    sum
}

/// Dot product (inner product) of two vectors.
#[inline]
pub fn dot_product(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "vectors must have the same dimension");

    let mut sum = 0.0f32;
    for (&ai, &bi) in a.iter().zip(b.iter()) {
        sum += ai * bi;
    }
    sum
}

/// Compute a distance score for two vectors using the specified metric.
///
/// The returned value is always oriented as **lower = more similar** to keep
/// priority queues consistent regardless of metric:
/// - Cosine: returns `1.0 - cosine_similarity`
/// - L2: returns `l2_squared`
/// - DotProduct: returns `-dot_product`
#[inline]
pub fn compute_distance(metric: DistanceMetric, a: &[f32], b: &[f32]) -> f32 {
    match metric {
        DistanceMetric::Cosine => 1.0 - cosine(a, b),
        DistanceMetric::L2 => l2_squared(a, b),
        DistanceMetric::DotProduct => -dot_product(a, b),
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SIMD-accelerated multi-accumulator kernels (approximate f32 reduction order)
// ─────────────────────────────────────────────────────────────────────────────

/// SIMD-accelerated dot product using 4-wide (NEON), 8-wide (AVX2/FMA), or
/// 16-wide (AVX-512F) accumulators. Faster than [`dot_product`] for non-exact
/// callers (such as quantizer distance scoring); callers that rely on strict
/// single-accumulator bit-identity must keep calling [`dot_product`].
#[inline]
pub fn dot_product_simd(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "vectors must have the same dimension");
    let len = a.len().min(b.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (`asimd`) is mandatory on all aarch64 targets.
        return unsafe { dot_product_neon(&a[..len], &b[..len]) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F support.
            return unsafe { dot_product_avx512(&a[..len], &b[..len]) };
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            if std::arch::is_x86_feature_detected!("fma") {
                // SAFETY: runtime check confirmed AVX2 + FMA support.
                return unsafe { dot_product_avx2_fma(&a[..len], &b[..len]) };
            }
            // SAFETY: runtime check confirmed AVX2 support.
            return unsafe { dot_product_avx2(&a[..len], &b[..len]) };
        }
    }
    #[allow(unreachable_code)]
    dot_product_unrolled(&a[..len], &b[..len])
}

/// SIMD-accelerated squared L2 distance using 4-wide (NEON), 8-wide (AVX2/FMA),
/// or 16-wide (AVX-512F) accumulators. Faster than [`l2_squared`] for
/// non-exact callers; callers relying on single-accumulator bit-identity must
/// keep calling [`l2_squared`].
#[inline]
pub fn l2_squared_simd(a: &[f32], b: &[f32]) -> f32 {
    debug_assert_eq!(a.len(), b.len(), "vectors must have the same dimension");
    let len = a.len().min(b.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON (`asimd`) is mandatory on all aarch64 targets.
        return unsafe { l2_squared_neon(&a[..len], &b[..len]) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F support.
            return unsafe { l2_squared_avx512(&a[..len], &b[..len]) };
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            if std::arch::is_x86_feature_detected!("fma") {
                // SAFETY: runtime check confirmed AVX2 + FMA support.
                return unsafe { l2_squared_avx2_fma(&a[..len], &b[..len]) };
            }
            // SAFETY: runtime check confirmed AVX2 support.
            return unsafe { l2_squared_avx2(&a[..len], &b[..len]) };
        }
    }
    #[allow(unreachable_code)]
    l2_squared_unrolled(&a[..len], &b[..len])
}

#[allow(dead_code)]
#[inline]
fn dot_product_unrolled(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut i = 0usize;
    let n = a.len();
    while i + 4 <= n {
        s0 += a[i] * b[i];
        s1 += a[i + 1] * b[i + 1];
        s2 += a[i + 2] * b[i + 2];
        s3 += a[i + 3] * b[i + 3];
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        sum += a[i] * b[i];
        i += 1;
    }
    sum
}

#[allow(dead_code)]
#[inline]
fn l2_squared_unrolled(a: &[f32], b: &[f32]) -> f32 {
    let mut s0 = 0.0f32;
    let mut s1 = 0.0f32;
    let mut s2 = 0.0f32;
    let mut s3 = 0.0f32;
    let mut i = 0usize;
    let n = a.len();
    while i + 4 <= n {
        let d0 = a[i] - b[i];
        let d1 = a[i + 1] - b[i + 1];
        let d2 = a[i + 2] - b[i + 2];
        let d3 = a[i + 3] - b[i + 3];
        s0 += d0 * d0;
        s1 += d1 * d1;
        s2 += d2 * d2;
        s3 += d3 * d3;
        i += 4;
    }
    let mut sum = (s0 + s1) + (s2 + s3);
    while i < n {
        let d = a[i] - b[i];
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn dot_product_neon(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut acc2 = vdupq_n_f32(0.0);
    let mut acc3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    while i + 16 <= n {
        acc0 = vfmaq_f32(acc0, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
        acc1 = vfmaq_f32(acc1, vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
        acc2 = vfmaq_f32(acc2, vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
        acc3 = vfmaq_f32(acc3, vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
        i += 16;
    }
    let mut acc = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
    while i + 4 <= n {
        acc = vfmaq_f32(acc, vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
        i += 4;
    }
    let mut sum = vaddvq_f32(acc);
    while i < n {
        sum += *pa.add(i) * *pb.add(i);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn l2_squared_neon(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut acc2 = vdupq_n_f32(0.0);
    let mut acc3 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    while i + 16 <= n {
        let d0 = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
        let d1 = vsubq_f32(vld1q_f32(pa.add(i + 4)), vld1q_f32(pb.add(i + 4)));
        let d2 = vsubq_f32(vld1q_f32(pa.add(i + 8)), vld1q_f32(pb.add(i + 8)));
        let d3 = vsubq_f32(vld1q_f32(pa.add(i + 12)), vld1q_f32(pb.add(i + 12)));
        acc0 = vfmaq_f32(acc0, d0, d0);
        acc1 = vfmaq_f32(acc1, d1, d1);
        acc2 = vfmaq_f32(acc2, d2, d2);
        acc3 = vfmaq_f32(acc3, d3, d3);
        i += 16;
    }
    let mut acc = vaddq_f32(vaddq_f32(acc0, acc1), vaddq_f32(acc2, acc3));
    while i + 4 <= n {
        let d = vsubq_f32(vld1q_f32(pa.add(i)), vld1q_f32(pb.add(i)));
        acc = vfmaq_f32(acc, d, d);
        i += 4;
    }
    let mut sum = vaddvq_f32(acc);
    while i < n {
        let d = *pa.add(i) - *pb.add(i);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hsum256_ps(v: std::arch::x86_64::__m256) -> f32 {
    use std::arch::x86_64::*;
    let lo = _mm256_castps256_ps128(v);
    let hi = _mm256_extractf128_ps(v, 1);
    let sum128 = _mm_add_ps(lo, hi);
    let shuf = _mm_movehdup_ps(sum128);
    let sums = _mm_add_ps(sum128, shuf);
    let shuf2 = _mm_movehl_ps(sums, sums);
    _mm_cvtss_f32(_mm_add_ss(sums, shuf2))
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn dot_product_avx2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        acc0 = _mm256_add_ps(
            acc0,
            _mm256_mul_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i))),
        );
        acc1 = _mm256_add_ps(
            acc1,
            _mm256_mul_ps(
                _mm256_loadu_ps(pa.add(i + 8)),
                _mm256_loadu_ps(pb.add(i + 8)),
            ),
        );
        acc2 = _mm256_add_ps(
            acc2,
            _mm256_mul_ps(
                _mm256_loadu_ps(pa.add(i + 16)),
                _mm256_loadu_ps(pb.add(i + 16)),
            ),
        );
        acc3 = _mm256_add_ps(
            acc3,
            _mm256_mul_ps(
                _mm256_loadu_ps(pa.add(i + 24)),
                _mm256_loadu_ps(pb.add(i + 24)),
            ),
        );
        i += 32;
    }
    let mut acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
    while i + 8 <= n {
        acc = _mm256_add_ps(
            acc,
            _mm256_mul_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i))),
        );
        i += 8;
    }
    let mut sum = hsum256_ps(acc);
    while i < n {
        sum += *pa.add(i) * *pb.add(i);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn l2_squared_avx2(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
        let d1 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 8)),
            _mm256_loadu_ps(pb.add(i + 8)),
        );
        let d2 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 16)),
            _mm256_loadu_ps(pb.add(i + 16)),
        );
        let d3 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 24)),
            _mm256_loadu_ps(pb.add(i + 24)),
        );
        acc0 = _mm256_add_ps(acc0, _mm256_mul_ps(d0, d0));
        acc1 = _mm256_add_ps(acc1, _mm256_mul_ps(d1, d1));
        acc2 = _mm256_add_ps(acc2, _mm256_mul_ps(d2, d2));
        acc3 = _mm256_add_ps(acc3, _mm256_mul_ps(d3, d3));
        i += 32;
    }
    let mut acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
    while i + 8 <= n {
        let d = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
        acc = _mm256_add_ps(acc, _mm256_mul_ps(d, d));
        i += 8;
    }
    let mut sum = hsum256_ps(acc);
    while i < n {
        let d = *pa.add(i) - *pb.add(i);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn dot_product_avx2_fma(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        acc0 = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), acc0);
        acc1 = _mm256_fmadd_ps(
            _mm256_loadu_ps(pa.add(i + 8)),
            _mm256_loadu_ps(pb.add(i + 8)),
            acc1,
        );
        acc2 = _mm256_fmadd_ps(
            _mm256_loadu_ps(pa.add(i + 16)),
            _mm256_loadu_ps(pb.add(i + 16)),
            acc2,
        );
        acc3 = _mm256_fmadd_ps(
            _mm256_loadu_ps(pa.add(i + 24)),
            _mm256_loadu_ps(pb.add(i + 24)),
            acc3,
        );
        i += 32;
    }
    let mut acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
    while i + 8 <= n {
        acc = _mm256_fmadd_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)), acc);
        i += 8;
    }
    let mut sum = hsum256_ps(acc);
    while i < n {
        sum += *pa.add(i) * *pb.add(i);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn l2_squared_avx2_fma(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut acc2 = _mm256_setzero_ps();
    let mut acc3 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        let d0 = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
        let d1 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 8)),
            _mm256_loadu_ps(pb.add(i + 8)),
        );
        let d2 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 16)),
            _mm256_loadu_ps(pb.add(i + 16)),
        );
        let d3 = _mm256_sub_ps(
            _mm256_loadu_ps(pa.add(i + 24)),
            _mm256_loadu_ps(pb.add(i + 24)),
        );
        acc0 = _mm256_fmadd_ps(d0, d0, acc0);
        acc1 = _mm256_fmadd_ps(d1, d1, acc1);
        acc2 = _mm256_fmadd_ps(d2, d2, acc2);
        acc3 = _mm256_fmadd_ps(d3, d3, acc3);
        i += 32;
    }
    let mut acc = _mm256_add_ps(_mm256_add_ps(acc0, acc1), _mm256_add_ps(acc2, acc3));
    while i + 8 <= n {
        let d = _mm256_sub_ps(_mm256_loadu_ps(pa.add(i)), _mm256_loadu_ps(pb.add(i)));
        acc = _mm256_fmadd_ps(d, d, acc);
        i += 8;
    }
    let mut sum = hsum256_ps(acc);
    while i < n {
        let d = *pa.add(i) - *pb.add(i);
        sum += d * d;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn dot_product_avx512(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm512_setzero_ps();
    let mut acc1 = _mm512_setzero_ps();
    let mut acc2 = _mm512_setzero_ps();
    let mut acc3 = _mm512_setzero_ps();
    let mut i = 0usize;
    while i + 64 <= n {
        acc0 = _mm512_fmadd_ps(_mm512_loadu_ps(pa.add(i)), _mm512_loadu_ps(pb.add(i)), acc0);
        acc1 = _mm512_fmadd_ps(
            _mm512_loadu_ps(pa.add(i + 16)),
            _mm512_loadu_ps(pb.add(i + 16)),
            acc1,
        );
        acc2 = _mm512_fmadd_ps(
            _mm512_loadu_ps(pa.add(i + 32)),
            _mm512_loadu_ps(pb.add(i + 32)),
            acc2,
        );
        acc3 = _mm512_fmadd_ps(
            _mm512_loadu_ps(pa.add(i + 48)),
            _mm512_loadu_ps(pb.add(i + 48)),
            acc3,
        );
        i += 64;
    }
    let mut acc = _mm512_add_ps(_mm512_add_ps(acc0, acc1), _mm512_add_ps(acc2, acc3));
    while i + 16 <= n {
        acc = _mm512_fmadd_ps(_mm512_loadu_ps(pa.add(i)), _mm512_loadu_ps(pb.add(i)), acc);
        i += 16;
    }
    let mut sum = _mm512_reduce_add_ps(acc);
    while i < n {
        sum += *pa.add(i) * *pb.add(i);
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn l2_squared_avx512(a: &[f32], b: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = a.len();
    let pa = a.as_ptr();
    let pb = b.as_ptr();
    let mut acc0 = _mm512_setzero_ps();
    let mut acc1 = _mm512_setzero_ps();
    let mut acc2 = _mm512_setzero_ps();
    let mut acc3 = _mm512_setzero_ps();
    let mut i = 0usize;
    while i + 64 <= n {
        let d0 = _mm512_sub_ps(_mm512_loadu_ps(pa.add(i)), _mm512_loadu_ps(pb.add(i)));
        let d1 = _mm512_sub_ps(
            _mm512_loadu_ps(pa.add(i + 16)),
            _mm512_loadu_ps(pb.add(i + 16)),
        );
        let d2 = _mm512_sub_ps(
            _mm512_loadu_ps(pa.add(i + 32)),
            _mm512_loadu_ps(pb.add(i + 32)),
        );
        let d3 = _mm512_sub_ps(
            _mm512_loadu_ps(pa.add(i + 48)),
            _mm512_loadu_ps(pb.add(i + 48)),
        );
        acc0 = _mm512_fmadd_ps(d0, d0, acc0);
        acc1 = _mm512_fmadd_ps(d1, d1, acc1);
        acc2 = _mm512_fmadd_ps(d2, d2, acc2);
        acc3 = _mm512_fmadd_ps(d3, d3, acc3);
        i += 64;
    }
    let mut acc = _mm512_add_ps(_mm512_add_ps(acc0, acc1), _mm512_add_ps(acc2, acc3));
    while i + 16 <= n {
        let d = _mm512_sub_ps(_mm512_loadu_ps(pa.add(i)), _mm512_loadu_ps(pb.add(i)));
        acc = _mm512_fmadd_ps(d, d, acc);
        i += 16;
    }
    let mut sum = _mm512_reduce_add_ps(acc);
    while i < n {
        let d = *pa.add(i) - *pb.add(i);
        sum += d * d;
        i += 1;
    }
    sum
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32) -> bool {
        (a - b).abs() < 1e-5
    }

    #[test]
    fn cosine_identical() {
        let v = vec![1.0, 2.0, 3.0];
        assert!(approx_eq(cosine(&v, &v), 1.0));
    }

    #[test]
    fn cosine_orthogonal() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(approx_eq(cosine(&a, &b), 0.0));
    }

    #[test]
    fn cosine_opposite() {
        let a = vec![1.0, 0.0];
        let b = vec![-1.0, 0.0];
        assert!(approx_eq(cosine(&a, &b), -1.0));
    }

    #[test]
    fn l2_zero_distance() {
        let v = vec![3.0, 4.0];
        assert!(approx_eq(l2_squared(&v, &v), 0.0));
    }

    #[test]
    fn l2_known_distance() {
        let a = vec![0.0, 0.0];
        let b = vec![3.0, 4.0];
        // l2_squared = 9 + 16 = 25
        assert!(approx_eq(l2_squared(&a, &b), 25.0));
    }

    #[test]
    fn dot_product_orthogonal() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        assert!(approx_eq(dot_product(&a, &b), 0.0));
    }

    #[test]
    fn compute_distance_orientation() {
        let a = vec![1.0, 0.0];
        let b = vec![0.0, 1.0];
        // All metrics should return >= 0 for orthogonal vectors
        assert!(compute_distance(DistanceMetric::Cosine, &a, &b) >= 0.0);
        assert!(compute_distance(DistanceMetric::L2, &a, &b) >= 0.0);
        // DotProduct of orthogonal unit vectors is 0, so -0.0 >= 0
        assert!(compute_distance(DistanceMetric::DotProduct, &a, &b) <= 0.01);
    }

    #[test]
    fn cosine_zero_vector() {
        let a = vec![0.0, 0.0];
        let b = vec![1.0, 0.0];
        // Should not panic, returns 0
        assert_eq!(cosine(&a, &b), 0.0);
    }

    #[test]
    fn simd_kernels_match_scalar_across_dimensions() {
        for dim in [0usize, 1, 3, 4, 7, 8, 15, 16, 31, 32, 33, 128, 384, 769] {
            let a: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.137).sin()) * 1.5 - 0.2)
                .collect();
            let b: Vec<f32> = (0..dim)
                .map(|i| ((i as f32 * 0.293).cos()) * 1.2 + 0.1)
                .collect();
            let dot_ref = dot_product(&a, &b);
            let dot_fast = dot_product_simd(&a, &b);
            assert!(
                (dot_ref - dot_fast).abs() <= 1e-4 * (1.0 + dot_ref.abs()),
                "dim={dim}: dot_ref={dot_ref}, dot_fast={dot_fast}"
            );
            let l2_ref = l2_squared(&a, &b);
            let l2_fast = l2_squared_simd(&a, &b);
            assert!(
                (l2_ref - l2_fast).abs() <= 1e-4 * (1.0 + l2_ref.abs()),
                "dim={dim}: l2_ref={l2_ref}, l2_fast={l2_fast}"
            );
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avx2")
                    && std::arch::is_x86_feature_detected!("fma")
                {
                    let dot_fma = unsafe { dot_product_avx2_fma(&a, &b) };
                    assert!((dot_ref - dot_fma).abs() <= 1e-4 * (1.0 + dot_ref.abs()));
                    let l2_fma = unsafe { l2_squared_avx2_fma(&a, &b) };
                    assert!((l2_ref - l2_fma).abs() <= 1e-4 * (1.0 + l2_ref.abs()));
                }
                if std::arch::is_x86_feature_detected!("avx512f") {
                    let dot_512 = unsafe { dot_product_avx512(&a, &b) };
                    assert!((dot_ref - dot_512).abs() <= 1e-4 * (1.0 + dot_ref.abs()));
                    let l2_512 = unsafe { l2_squared_avx512(&a, &b) };
                    assert!((l2_ref - l2_512).abs() <= 1e-4 * (1.0 + l2_ref.abs()));
                }
            }
        }
    }

    /// The committed x86_64 rustflags and C/C++ build-script flags must not
    /// force AVX2/BMI2. Release builds pin `x86-64-v2` for both `rustc` and
    /// `cc-rs` C dependencies (jemalloc, vendored OpenSSL, SQLite, tree-sitter,
    /// zstd; #2161, #4078) and pick AVX2 up at runtime in the HNSW kernel.
    /// Explicit environment overrides can still opt a local build into the host
    /// CPU; this test locks the committed file.
    #[test]
    fn x86_64_release_baseline_is_v2_not_v3() {
        let config = include_str!("../../../.cargo/config.toml");
        let code = config
            .lines()
            .filter(|line| {
                let trimmed = line.trim();
                !trimmed.is_empty() && !trimmed.starts_with('#')
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            !code.contains("x86-64-v3") && !code.contains("march=native"),
            "non-comment flags must not force x86-64-v3 or march=native:\n{code}"
        );
        for target in [
            "x86_64-unknown-linux-gnu",
            "x86_64-unknown-linux-musl",
            "x86_64-apple-darwin",
            "x86_64-pc-windows-msvc",
        ] {
            let section = code
                .split("[target.")
                .find(|part| part.starts_with(target))
                .unwrap_or_else(|| panic!("missing [target.{target}]"));
            assert!(
                section.contains("target-cpu=x86-64-v2"),
                "{target} must pin target-cpu=x86-64-v2, section was:\n{section}"
            );
        }
        let env_section = code
            .split("[env]")
            .nth(1)
            .and_then(|part| part.split("\n[").next())
            .unwrap_or_else(|| panic!("missing [env] section in engine/.cargo/config.toml"));
        for triple in [
            "x86_64_unknown_linux_gnu",
            "x86_64_unknown_linux_musl",
            "x86_64_apple_darwin",
        ] {
            for prefix in ["CFLAGS", "CXXFLAGS"] {
                let key = format!("{prefix}_{triple}");
                let has_v2 = env_section.lines().any(|line| {
                    let mut parts = line.splitn(2, '=');
                    parts.next().map(str::trim) == Some(key.as_str())
                        && parts
                            .next()
                            .is_some_and(|val| val.contains("-march=x86-64-v2"))
                });
                assert!(
                    has_v2,
                    "[env] must pin {key} = \"-march=x86-64-v2\" so C dependencies do not emit AVX2/BMI2, [env] was:\n{env_section}"
                );
            }
        }
    }
}
