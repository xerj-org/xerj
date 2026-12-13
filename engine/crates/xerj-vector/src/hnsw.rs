//! HNSW (Hierarchical Navigable Small World) graph index.
//!
//! Reference: Malkov & Yashunin 2018, "Efficient and Robust Approximate Nearest
//! Neighbor Search Using Hierarchical Navigable Small World Graphs."
//!
//! Design decisions:
//! - M=16 bidirectional connections per layer (good accuracy/memory trade-off)
//! - ef_construction=200 (high recall during build)
//! - Level selection uses the standard ln-based formula
//! - Neighbor selection uses the paper's Algorithm 4 diversity heuristic
//!   (the variant hnswlib and Lucene use) — plain closest-M packs a node's
//!   links into one tight cluster and measurably breaks navigability
//! - Graph is entirely in-memory; persistence is handled by the storage crate
//!
//! In-memory layout (2026-07-12 flat-slab rework): nodes live in a single
//! slot-indexed slab — one contiguous `Vec<f32>` for vectors, `Vec<Vec<u32>>`
//! neighbor lists per layer, and a `Vec<u64>` bitmap for the search-time
//! visited set. The previous `HashMap<u64, Arc<RwLock<Node>>>` paid a hash
//! lookup + two pointer chases + an RwLock acquisition *per neighbor
//! expansion*, which made beam search ~5× slower than the distance math
//! itself. The on-disk format and the public (external-u64-id) API are
//! unchanged.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::RwLock;

use byteorder::{LittleEndian, ReadBytesExt, WriteBytesExt};
use rand::Rng;
use serde::{Deserialize, Serialize};
use tracing::{debug, trace};
use xerj_common::XerjError;

use crate::distance::DistanceMetric;

/// Result alias.
pub type Result<T> = std::result::Result<T, XerjError>;

// ── On-disk format constants ─────────────────────────────────────────────────
//
// Bumped monotonically on any incompatible change. Loader rejects files
// from a version it doesn't recognise (caller falls back to WAL replay).
//
// v1 — initial format (graph + id_map sidecar)
// v2 — adds trailing tombstone block: u32 num + u64 × num
//      (read before the trailing CRC). Loader handles v1 files by
//      treating the tombstone set as empty.
const HNSW_MAGIC: &[u8; 8] = b"XHNS0001";
const HNSW_FORMAT_VERSION: u32 = 2;

#[inline]
fn metric_to_u8(m: DistanceMetric) -> u8 {
    match m {
        DistanceMetric::Cosine => 0,
        DistanceMetric::L2 => 1,
        DistanceMetric::DotProduct => 2,
    }
}

#[inline]
fn u8_to_metric(b: u8) -> Result<DistanceMetric> {
    match b {
        0 => Ok(DistanceMetric::Cosine),
        1 => Ok(DistanceMetric::L2),
        2 => Ok(DistanceMetric::DotProduct),
        other => Err(corrupt(&format!("unknown distance metric byte {other}"))),
    }
}

#[inline]
fn io_to_xerj(e: std::io::Error) -> XerjError {
    XerjError::storage(format!("HNSW persistence I/O: {e}"))
}

#[inline]
fn corrupt(msg: &str) -> XerjError {
    XerjError::storage(format!("HNSW graph corrupt: {msg}"))
}

// ─────────────────────────────────────────────────────────────────────────────
// Half-precision vector storage (#2427)
// ─────────────────────────────────────────────────────────────────────────────

/// Round an `f32` to the nearest IEEE 754 binary16 (ties to even), as bits.
fn f32_to_half_bits(value: f32) -> u16 {
    let bits = value.to_bits();
    let sign = ((bits >> 16) & 0x8000) as u16;
    let exponent = ((bits >> 23) & 0xff) as i32;
    let mantissa = bits & 0x007f_ffff;
    if exponent == 0xff {
        let nan = if mantissa != 0 { 0x0200 } else { 0 };
        return sign | 0x7c00 | nan;
    }
    let half_exponent = exponent - 127 + 15;
    if half_exponent >= 0x1f {
        return sign | 0x7c00;
    }
    if half_exponent <= 0 {
        if half_exponent < -10 {
            return sign;
        }
        // Subnormal half: value / 2^-24, rounded.
        let significand = mantissa | 0x0080_0000;
        let shift = (14 - half_exponent) as u32;
        let halfway = 1u32 << (shift - 1);
        let rest = significand & ((1u32 << shift) - 1);
        let mut rounded = significand >> shift;
        if rest > halfway || (rest == halfway && rounded & 1 == 1) {
            rounded += 1;
        }
        return sign | rounded as u16;
    }
    let mut rounded = ((half_exponent as u32) << 10) | (mantissa >> 13);
    let rest = mantissa & 0x1fff;
    if rest > 0x1000 || (rest == 0x1000 && rounded & 1 == 1) {
        // A carry out of the mantissa bumps the exponent, up to infinity.
        rounded += 1;
    }
    sign | rounded as u16
}

/// Exact `f32` value of binary16 `bits` (the same value F16C produces).
#[inline(always)]
fn half_bits_to_f32(bits: u16) -> f32 {
    let sign = ((bits & 0x8000) as u32) << 16;
    let exponent = ((bits >> 10) & 0x1f) as u32;
    let mantissa = (bits & 0x03ff) as u32;
    if exponent == 0 {
        let magnitude = mantissa as f32 * (1.0 / 16_777_216.0);
        return f32::from_bits(magnitude.to_bits() | sign);
    }
    let out = if exponent == 0x1f {
        sign | 0x7f80_0000 | (mantissa << 13)
    } else {
        sign | ((exponent + 112) << 23) | (mantissa << 13)
    };
    f32::from_bits(out)
}

/// Scalar fallback for encoding a scaled vector into IEEE 754 binary16 codes
/// while accumulating `∑ (v_i − decode(code_i) * scale)^2` in `f64`.
#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline]
fn encode_half_into_scalar(vector: &[f32], scale: f32, inverse: f32, out: &mut Vec<u16>) -> f64 {
    out.reserve(vector.len());
    let mut error = 0.0f64;
    out.extend(vector.iter().map(|&value| {
        let code = f32_to_half_bits(value * inverse);
        let delta = f64::from(value) - f64::from(half_bits_to_f32(code) * scale);
        error += delta * delta;
        code
    }));
    error
}

/// ARM64 NEON hardware `fcvtn`/`fcvtn2` + `fcvtl`/`fcvtl2` half encoder
/// (base ARMv8.0-A).
///
/// Produces bit-identical binary16 codes to [`f32_to_half_bits`] for all
/// finite, subnormal, zero, and infinite inputs (IEEE 754 round-to-nearest-even),
/// and accumulates the exact `f64` squared quantization error in the same pass.
#[cfg(target_arch = "aarch64")]
#[inline]
fn encode_half_into_neon(vector: &[f32], scale: f32, inverse: f32, out: &mut Vec<u16>) -> f64 {
    use core::arch::aarch64::{
        float32x4_t, vaddq_f64, vcvt_f64_f32, vcvt_high_f64_f32, vdupq_n_f32, vdupq_n_f64,
        vget_low_f32, vgetq_lane_f64, vld1q_f32, vmulq_f32, vmulq_f64, vsubq_f64,
    };
    out.reserve(vector.len());
    let (chunks, rem) = vector.as_chunks::<8>();
    let mut error = unsafe {
        let inv_v = vdupq_n_f32(inverse);
        let scale_v = vdupq_n_f32(scale);
        let mut err_acc0 = vdupq_n_f64(0.0);
        let mut err_acc1 = vdupq_n_f64(0.0);
        let start_len = out.len();
        let dst_base = out.as_mut_ptr().add(start_len);
        for (i, x) in chunks.iter().enumerate() {
            let v_lo = vld1q_f32(x.as_ptr());
            let v_hi = vld1q_f32(x.as_ptr().add(4));
            let s_lo = vmulq_f32(v_lo, inv_v);
            let s_hi = vmulq_f32(v_hi, inv_v);
            let d_lo: float32x4_t;
            let d_hi: float32x4_t;
            let dst = dst_base.add(i * 8);
            // SAFETY: `dst` points to 8 writable `u16`s reserved above;
            // `fcvtn`/`fcvtn2`/`fcvtl`/`fcvtl2` are mandatory ARMv8.0-A AdvSIMD.
            core::arch::asm!(
                "fcvtn {h:v}.4h, {slo:v}.4s",
                "fcvtn2 {h:v}.8h, {shi:v}.4s",
                "str {h:q}, [{dst}]",
                "fcvtl {dlo:v}.4s, {h:v}.4h",
                "fcvtl2 {dhi:v}.4s, {h:v}.8h",
                slo = in(vreg) s_lo,
                shi = in(vreg) s_hi,
                dst = in(reg) dst,
                h = out(vreg) _,
                dlo = out(vreg) d_lo,
                dhi = out(vreg) d_hi,
                options(nostack),
            );
            let dec_lo = vmulq_f32(d_lo, scale_v);
            let dec_hi = vmulq_f32(d_hi, scale_v);
            let diff0 = vsubq_f64(
                vcvt_f64_f32(vget_low_f32(v_lo)),
                vcvt_f64_f32(vget_low_f32(dec_lo)),
            );
            let diff1 = vsubq_f64(vcvt_high_f64_f32(v_lo), vcvt_high_f64_f32(dec_lo));
            let diff2 = vsubq_f64(
                vcvt_f64_f32(vget_low_f32(v_hi)),
                vcvt_f64_f32(vget_low_f32(dec_hi)),
            );
            let diff3 = vsubq_f64(vcvt_high_f64_f32(v_hi), vcvt_high_f64_f32(dec_hi));
            err_acc0 = vaddq_f64(err_acc0, vmulq_f64(diff0, diff0));
            err_acc1 = vaddq_f64(err_acc1, vmulq_f64(diff1, diff1));
            err_acc0 = vaddq_f64(err_acc0, vmulq_f64(diff2, diff2));
            err_acc1 = vaddq_f64(err_acc1, vmulq_f64(diff3, diff3));
        }
        out.set_len(start_len + chunks.len() * 8);
        let sum = vaddq_f64(err_acc0, err_acc1);
        vgetq_lane_f64::<0>(sum) + vgetq_lane_f64::<1>(sum)
    };
    for &value in rem {
        let code = f32_to_half_bits(value * inverse);
        let delta = f64::from(value) - f64::from(half_bits_to_f32(code) * scale);
        error += delta * delta;
        out.push(code);
    }
    error
}

/// x86/x86_64 F16C `_mm256_cvtps_ph` half encoder.
///
/// # Safety
///
/// The current CPU must support AVX2, FMA, and F16C.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
#[inline]
unsafe fn encode_half_into_avx2(
    vector: &[f32],
    scale: f32,
    inverse: f32,
    out: &mut Vec<u16>,
) -> f64 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, _mm256_cvtph_ps, _mm256_cvtps_ph, _mm256_loadu_ps, _mm256_mul_ps, _mm256_set1_ps,
        _mm256_storeu_ps, _mm_storeu_si128, _MM_FROUND_TO_NEAREST_INT,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, _mm256_cvtph_ps, _mm256_cvtps_ph, _mm256_loadu_ps, _mm256_mul_ps, _mm256_set1_ps,
        _mm256_storeu_ps, _mm_storeu_si128, _MM_FROUND_TO_NEAREST_INT,
    };
    out.reserve(vector.len());
    let (chunks, rem) = vector.as_chunks::<8>();
    let inv_v = _mm256_set1_ps(inverse);
    let scale_v = _mm256_set1_ps(scale);
    let mut error = 0.0f64;
    let start_len = out.len();
    let dst_base = out.as_mut_ptr().add(start_len);
    let mut decoded_buf = [0.0f32; 8];
    for (i, x) in chunks.iter().enumerate() {
        let v = _mm256_loadu_ps(x.as_ptr());
        let scaled = _mm256_mul_ps(v, inv_v);
        let half = _mm256_cvtps_ph(scaled, _MM_FROUND_TO_NEAREST_INT);
        _mm_storeu_si128(dst_base.add(i * 8) as *mut __m128i, half);
        let dec = _mm256_mul_ps(_mm256_cvtph_ps(half), scale_v);
        _mm256_storeu_ps(decoded_buf.as_mut_ptr(), dec);
        for k in 0..8 {
            let delta = f64::from(x[k]) - f64::from(decoded_buf[k]);
            error += delta * delta;
        }
    }
    out.set_len(start_len + chunks.len() * 8);
    for &value in rem {
        let code = f32_to_half_bits(value * inverse);
        let delta = f64::from(value) - f64::from(half_bits_to_f32(code) * scale);
        error += delta * delta;
        out.push(code);
    }
    error
}

/// x86/x86_64 AVX-512F 16-wide `_mm512_cvtps_ph` half encoder.
///
/// Produces bit-identical binary16 codes to [`f32_to_half_bits`] for all
/// finite, subnormal, zero, and infinite inputs (IEEE 754 round-to-nearest-even),
/// and accumulates the squared quantization error in `f64` using 8-wide ZMM lanes.
///
/// # Safety
///
/// The current CPU must support AVX-512F.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
#[inline]
unsafe fn encode_half_into_avx512(
    vector: &[f32],
    scale: f32,
    inverse: f32,
    out: &mut Vec<u16>,
) -> f64 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, __m256i, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_cvtps_ph, _mm256_loadu_ps,
        _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_si256, _mm512_add_pd, _mm512_castps512_ps256,
        _mm512_castps_pd, _mm512_cvtph_ps, _mm512_cvtps_pd, _mm512_cvtps_ph,
        _mm512_extractf64x4_pd, _mm512_loadu_ps, _mm512_mul_pd, _mm512_mul_ps,
        _mm512_reduce_add_pd, _mm512_set1_ps, _mm512_setzero_pd, _mm512_sub_pd, _mm_storeu_si128,
        _MM_FROUND_TO_NEAREST_INT,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_cvtps_ph, _mm256_loadu_ps,
        _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_si256, _mm512_add_pd, _mm512_castps512_ps256,
        _mm512_castps_pd, _mm512_cvtph_ps, _mm512_cvtps_pd, _mm512_cvtps_ph,
        _mm512_extractf64x4_pd, _mm512_loadu_ps, _mm512_mul_pd, _mm512_mul_ps,
        _mm512_reduce_add_pd, _mm512_set1_ps, _mm512_setzero_pd, _mm512_sub_pd, _mm_storeu_si128,
        _MM_FROUND_TO_NEAREST_INT,
    };
    out.reserve(vector.len());
    let (chunks16, rem16) = vector.as_chunks::<16>();
    let (chunks8, rem) = rem16.as_chunks::<8>();
    let inv_v512 = _mm512_set1_ps(inverse);
    let scale_v512 = _mm512_set1_ps(scale);
    let mut err_acc0 = _mm512_setzero_pd();
    let mut err_acc1 = _mm512_setzero_pd();
    let start_len = out.len();
    let dst_base = out.as_mut_ptr().add(start_len);
    for (i, x) in chunks16.iter().enumerate() {
        let v = _mm512_loadu_ps(x.as_ptr());
        let scaled = _mm512_mul_ps(v, inv_v512);
        let half = _mm512_cvtps_ph::<_MM_FROUND_TO_NEAREST_INT>(scaled);
        _mm256_storeu_si256(dst_base.add(i * 16) as *mut __m256i, half);
        let dec = _mm512_mul_ps(_mm512_cvtph_ps(half), scale_v512);

        let v_lo = _mm512_castps512_ps256(v);
        let v_hi = _mm256_castpd_ps(_mm512_extractf64x4_pd::<1>(_mm512_castps_pd(v)));
        let dec_lo = _mm512_castps512_ps256(dec);
        let dec_hi = _mm256_castpd_ps(_mm512_extractf64x4_pd::<1>(_mm512_castps_pd(dec)));

        let diff_lo = _mm512_sub_pd(_mm512_cvtps_pd(v_lo), _mm512_cvtps_pd(dec_lo));
        let diff_hi = _mm512_sub_pd(_mm512_cvtps_pd(v_hi), _mm512_cvtps_pd(dec_hi));
        err_acc0 = _mm512_add_pd(err_acc0, _mm512_mul_pd(diff_lo, diff_lo));
        err_acc1 = _mm512_add_pd(err_acc1, _mm512_mul_pd(diff_hi, diff_hi));
    }
    let mut written = chunks16.len() * 16;
    if !chunks8.is_empty() {
        let inv_v256 = _mm256_set1_ps(inverse);
        let scale_v256 = _mm256_set1_ps(scale);
        for x in chunks8 {
            let v = _mm256_loadu_ps(x.as_ptr());
            let half = _mm256_cvtps_ph(_mm256_mul_ps(v, inv_v256), _MM_FROUND_TO_NEAREST_INT);
            _mm_storeu_si128(dst_base.add(written) as *mut __m128i, half);
            let dec = _mm256_mul_ps(_mm256_cvtph_ps(half), scale_v256);
            let diff = _mm512_sub_pd(_mm512_cvtps_pd(v), _mm512_cvtps_pd(dec));
            err_acc0 = _mm512_add_pd(err_acc0, _mm512_mul_pd(diff, diff));
            written += 8;
        }
    }
    out.set_len(start_len + written);
    let mut error = _mm512_reduce_add_pd(_mm512_add_pd(err_acc0, err_acc1));
    for &value in rem {
        let code = f32_to_half_bits(value * inverse);
        let delta = f64::from(value) - f64::from(half_bits_to_f32(code) * scale);
        error += delta * delta;
        out.push(code);
    }
    error
}

/// Dispatch half-precision vector encoding to the fastest available SIMD path.
#[inline]
fn encode_half_into(vector: &[f32], scale: f32, inverse: f32, out: &mut Vec<u16>) -> f64 {
    #[cfg(target_arch = "aarch64")]
    {
        encode_half_into_neon(vector, scale, inverse, out)
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            // SAFETY: feature check above guarantees AVX-512F.
            return unsafe { encode_half_into_avx512(vector, scale, inverse, out) };
        }
        if avx2_kernels_available() {
            // SAFETY: feature check above guarantees AVX2, FMA, and F16C.
            return unsafe { encode_half_into_avx2(vector, scale, inverse, out) };
        }
        encode_half_into_scalar(vector, scale, inverse, out)
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86", target_arch = "x86_64")))]
    {
        encode_half_into_scalar(vector, scale, inverse, out)
    }
}

/// Pre-encoded half-precision vector + metadata, built in parallel during
/// `plan_insert` so `alloc_slot_encoded` under the write lock is a plain copy.
struct EncodedVector {
    codes: Vec<u16>,
    scale: f32,
    error: f32,
    inv_norm: f32,
}

fn encode_vector(vector: &[f32], metric: DistanceMetric) -> EncodedVector {
    let scale = half_scale(vector);
    let inverse = 1.0 / scale;
    let mut codes = Vec::with_capacity(vector.len());
    let err_sq = encode_half_into(vector, scale, inverse, &mut codes);
    let error = (err_sq.sqrt() * (1.0 + 1e-6)) as f32 + f32::MIN_POSITIVE;
    let inv_norm = if metric == DistanceMetric::Cosine {
        let n: f32 = vector.iter().map(|x| x * x).sum::<f32>().sqrt();
        if n > 0.0 {
            1.0 / n
        } else {
            0.0
        }
    } else {
        1.0
    };
    EncodedVector {
        codes,
        scale,
        error,
        inv_norm,
    }
}

/// Power-of-two scale that maps a vector into `[-1, 1)` before it is
/// rounded to half precision, so components of any magnitude fit binary16
/// and the scaling itself is exact.
fn half_scale(vector: &[f32]) -> f32 {
    let largest = vector
        .iter()
        .filter(|value| value.is_finite())
        .fold(0.0f32, |acc, value| acc.max(value.abs()));
    let exponent = (largest.to_bits() >> 23) & 0xff;
    if exponent == 0 {
        1.0
    } else {
        f32::from_bits((exponent + 1).min(254) << 23)
    }
}

/// `query · decode(codes)` without the scale, for one 8-wide decoder, with
/// eight independent accumulators.
///
/// A single-accumulator `for` loop is a strict serial f32 dependency chain.
/// LLVM will not reassociate it, so it stays scalar even at `x86-64-v3`.
/// Eight independent chains are what the beam-search inner loop actually
/// vectorizes. The release baseline is `x86-64-v2` (no AVX2; #2161), and
/// the same body is compiled again in [`dot_half_avx2`] with AVX2, FMA and
/// F16C. The half decode is exact either way, and Rust does not contract
/// `acc += x * y` into an FMA, so the two compilations are bit-identical;
/// only the instruction width changes. Callers rescore exact similarities
/// downstream — this value only orders the beam.
macro_rules! half_dot_body {
    ($a:expr, $b:expr, $decode8:expr) => {{
        let (a, b): (&[f32], &[u16]) = ($a, $b);
        let mut acc = [0.0f32; 8];
        let (ca, ra) = a.as_chunks::<8>();
        let (cb, rb) = b.as_chunks::<8>();
        for (x, h) in ca.iter().zip(cb.iter()) {
            let y: [f32; 8] = $decode8(h);
            acc[0] += x[0] * y[0];
            acc[1] += x[1] * y[1];
            acc[2] += x[2] * y[2];
            acc[3] += x[3] * y[3];
            acc[4] += x[4] * y[4];
            acc[5] += x[5] * y[5];
            acc[6] += x[6] * y[6];
            acc[7] += x[7] * y[7];
        }
        let mut s =
            ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
        for (x, &h) in ra.iter().zip(rb.iter()) {
            s += x * half_bits_to_f32(h);
        }
        s
    }};
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline(always)]
fn decode8_scalar(h: &[u16; 8]) -> [f32; 8] {
    h.map(half_bits_to_f32)
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline(always)]
fn dot_half_scalar(a: &[f32], b: &[u16]) -> f32 {
    half_dot_body!(a, b, decode8_scalar)
}

/// [`dot_half_scalar`] with the decode done by F16C.
///
/// # Safety
///
/// The current CPU must support AVX2, FMA and F16C; the `*_avx2` entry
/// points check all three before calling in.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
#[inline]
unsafe fn dot_half_avx2(a: &[f32], b: &[u16]) -> f32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{__m128i, _mm256_cvtph_ps, _mm256_storeu_ps, _mm_loadu_si128};
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{__m128i, _mm256_cvtph_ps, _mm256_storeu_ps, _mm_loadu_si128};
    let decode8 = |h: &[u16; 8]| -> [f32; 8] {
        let mut out = [0.0f32; 8];
        // SAFETY: `h` is 16 readable bytes and `out` 32 writable bytes; the
        // enclosing function requires F16C and AVX.
        unsafe {
            let packed = _mm_loadu_si128(h.as_ptr() as *const __m128i);
            _mm256_storeu_ps(out.as_mut_ptr(), _mm256_cvtph_ps(packed));
        }
        out
    };
    half_dot_body!(a, b, decode8)
}

/// [`dot_half_scalar`] with 16-wide AVX-512F binary16 decode + multiply.
///
/// Decodes and multiplies 16 elements per iteration in a single 512-bit ZMM
/// register (`vcvtph2ps zmm, ymm` + `vmulps zmm`), then folds the low and high
/// 256-bit halves into the same 8 accumulators in the exact same order as
/// `half_dot_body!` (no FMA), so every bit matches [`dot_half_scalar`].
///
/// # Safety
///
/// The current CPU must support AVX-512F.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
#[inline]
unsafe fn dot_half_avx512(a: &[f32], b: &[u16]) -> f32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, __m256i, _mm256_add_ps, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_mul_ps, _mm256_setzero_ps, _mm256_storeu_ps,
        _mm512_castps512_ps256, _mm512_castps_pd, _mm512_cvtph_ps, _mm512_extractf64x4_pd,
        _mm512_loadu_ps, _mm512_mul_ps, _mm_loadu_si128,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_add_ps, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_mul_ps, _mm256_setzero_ps, _mm256_storeu_ps,
        _mm512_castps512_ps256, _mm512_castps_pd, _mm512_cvtph_ps, _mm512_extractf64x4_pd,
        _mm512_loadu_ps, _mm512_mul_ps, _mm_loadu_si128,
    };
    let (ca16, ra16) = a.as_chunks::<16>();
    let (cb16, rb16) = b.as_chunks::<16>();
    let (ca8, ra) = ra16.as_chunks::<8>();
    let (cb8, rb) = rb16.as_chunks::<8>();
    let mut acc = _mm256_setzero_ps();
    for (x, h) in ca16.iter().zip(cb16.iter()) {
        let xv = _mm512_loadu_ps(x.as_ptr());
        let hv = _mm256_loadu_si256(h.as_ptr() as *const __m256i);
        let yv = _mm512_cvtph_ps(hv);
        let prod = _mm512_mul_ps(xv, yv);
        let p_lo = _mm512_castps512_ps256(prod);
        let p_hi = _mm256_castpd_ps(_mm512_extractf64x4_pd::<1>(_mm512_castps_pd(prod)));
        acc = _mm256_add_ps(acc, p_lo);
        acc = _mm256_add_ps(acc, p_hi);
    }
    for (x, h) in ca8.iter().zip(cb8.iter()) {
        let xv = _mm256_loadu_ps(x.as_ptr());
        let hv = _mm_loadu_si128(h.as_ptr() as *const __m128i);
        let yv = _mm256_cvtph_ps(hv);
        acc = _mm256_add_ps(acc, _mm256_mul_ps(xv, yv));
    }
    let mut lanes = [0.0f32; 8];
    _mm256_storeu_ps(lanes.as_mut_ptr(), acc);
    let mut s = ((lanes[0] + lanes[4]) + (lanes[1] + lanes[5]))
        + ((lanes[2] + lanes[6]) + (lanes[3] + lanes[7]));
    for (&x, &h) in ra.iter().zip(rb.iter()) {
        s += x * half_bits_to_f32(h);
    }
    s
}

/// [`dot_half_scalar`] with ARM64 NEON hardware `fcvtl`/`fcvtl2` (base ARMv8.0-A),
/// 2× unrolled (16-wide) to overlap load + convert + multiply across pipelines.
///
/// Uses separate `vmulq_f32` + `vaddq_f32` (not FMA) and accumulates into the
/// exact same 8 lanes in the exact same order as `half_dot_body!`, so the
/// result is bit-identical to [`dot_half_scalar`] on every finite and special
/// input.
#[cfg(target_arch = "aarch64")]
#[inline]
fn dot_half_neon(a: &[f32], b: &[u16]) -> f32 {
    use core::arch::aarch64::{
        float32x4_t, vaddq_f32, vdupq_n_f32, vld1q_f32, vmulq_f32, vst1q_f32,
    };
    let (ca16, ra16) = a.as_chunks::<16>();
    let (cb16, rb16) = b.as_chunks::<16>();
    let (ca8, ra) = ra16.as_chunks::<8>();
    let (cb8, rb) = rb16.as_chunks::<8>();
    let mut s = unsafe {
        let mut acc_lo = vdupq_n_f32(0.0);
        let mut acc_hi = vdupq_n_f32(0.0);
        for (x, h) in ca16.iter().zip(cb16.iter()) {
            let x0_lo = vld1q_f32(x.as_ptr());
            let x0_hi = vld1q_f32(x.as_ptr().add(4));
            let x1_lo = vld1q_f32(x.as_ptr().add(8));
            let x1_hi = vld1q_f32(x.as_ptr().add(12));
            let y0_lo: float32x4_t;
            let y0_hi: float32x4_t;
            let y1_lo: float32x4_t;
            let y1_hi: float32x4_t;
            // SAFETY: `h` is 16 × u16 (32 readable bytes); `fcvtl`/`fcvtl2`
            // are mandatory base ARMv8.0-A AdvSIMD instructions.
            core::arch::asm!(
                "ldp {t0:q}, {t1:q}, [{ptr}]",
                "fcvtl {lo0:v}.4s, {t0:v}.4h",
                "fcvtl2 {hi0:v}.4s, {t0:v}.8h",
                "fcvtl {lo1:v}.4s, {t1:v}.4h",
                "fcvtl2 {hi1:v}.4s, {t1:v}.8h",
                ptr = in(reg) h.as_ptr(),
                t0 = out(vreg) _,
                t1 = out(vreg) _,
                lo0 = out(vreg) y0_lo,
                hi0 = out(vreg) y0_hi,
                lo1 = out(vreg) y1_lo,
                hi1 = out(vreg) y1_hi,
                options(pure, readonly, nostack),
            );
            let p0_lo = vmulq_f32(x0_lo, y0_lo);
            let p0_hi = vmulq_f32(x0_hi, y0_hi);
            let p1_lo = vmulq_f32(x1_lo, y1_lo);
            let p1_hi = vmulq_f32(x1_hi, y1_hi);
            acc_lo = vaddq_f32(acc_lo, p0_lo);
            acc_hi = vaddq_f32(acc_hi, p0_hi);
            acc_lo = vaddq_f32(acc_lo, p1_lo);
            acc_hi = vaddq_f32(acc_hi, p1_hi);
        }
        for (x, h) in ca8.iter().zip(cb8.iter()) {
            let x_lo = vld1q_f32(x.as_ptr());
            let x_hi = vld1q_f32(x.as_ptr().add(4));
            let y_lo: float32x4_t;
            let y_hi: float32x4_t;
            core::arch::asm!(
                "ldr {tmp:q}, [{ptr}]",
                "fcvtl {lo:v}.4s, {tmp:v}.4h",
                "fcvtl2 {hi:v}.4s, {tmp:v}.8h",
                ptr = in(reg) h.as_ptr(),
                tmp = out(vreg) _,
                lo = out(vreg) y_lo,
                hi = out(vreg) y_hi,
                options(pure, readonly, nostack),
            );
            acc_lo = vaddq_f32(acc_lo, vmulq_f32(x_lo, y_lo));
            acc_hi = vaddq_f32(acc_hi, vmulq_f32(x_hi, y_hi));
        }
        let pair = vaddq_f32(acc_lo, acc_hi);
        let mut lanes = [0.0f32; 4];
        vst1q_f32(lanes.as_mut_ptr(), pair);
        (lanes[0] + lanes[1]) + (lanes[2] + lanes[3])
    };
    for (x, &h) in ra.iter().zip(rb.iter()) {
        s += x * half_bits_to_f32(h);
    }
    s
}

/// Squared L2 distance `∑ (a_i − decode(b_i) * scale)^2`, with eight
/// independent accumulators matching `half_dot_body!`.
macro_rules! half_l2_body {
    ($a:expr, $b:expr, $scale:expr, $decode8:expr) => {{
        let (a, b, scale): (&[f32], &[u16], f32) = ($a, $b, $scale);
        let mut acc = [0.0f32; 8];
        let (ca, ra) = a.as_chunks::<8>();
        let (cb, rb) = b.as_chunks::<8>();
        for (x, h) in ca.iter().zip(cb.iter()) {
            let y: [f32; 8] = $decode8(h);
            let d0 = x[0] - y[0] * scale;
            let d1 = x[1] - y[1] * scale;
            let d2 = x[2] - y[2] * scale;
            let d3 = x[3] - y[3] * scale;
            let d4 = x[4] - y[4] * scale;
            let d5 = x[5] - y[5] * scale;
            let d6 = x[6] - y[6] * scale;
            let d7 = x[7] - y[7] * scale;
            acc[0] += d0 * d0;
            acc[1] += d1 * d1;
            acc[2] += d2 * d2;
            acc[3] += d3 * d3;
            acc[4] += d4 * d4;
            acc[5] += d5 * d5;
            acc[6] += d6 * d6;
            acc[7] += d7 * d7;
        }
        let mut s =
            ((acc[0] + acc[4]) + (acc[1] + acc[5])) + ((acc[2] + acc[6]) + (acc[3] + acc[7]));
        for (&x, &h) in ra.iter().zip(rb.iter()) {
            let d = x - half_bits_to_f32(h) * scale;
            s += d * d;
        }
        s
    }};
}

#[cfg_attr(target_arch = "aarch64", allow(dead_code))]
#[inline(always)]
fn l2_half_scalar(a: &[f32], b: &[u16], scale: f32) -> f32 {
    half_l2_body!(a, b, scale, decode8_scalar)
}

/// [`l2_half_scalar`] with F16C decode + AVX2 vectorization.
///
/// # Safety
///
/// The current CPU must support AVX2, FMA, and F16C.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
#[inline]
unsafe fn l2_half_avx2(a: &[f32], b: &[u16], scale: f32) -> f32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{__m128i, _mm256_cvtph_ps, _mm256_storeu_ps, _mm_loadu_si128};
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{__m128i, _mm256_cvtph_ps, _mm256_storeu_ps, _mm_loadu_si128};
    let decode8 = |h: &[u16; 8]| -> [f32; 8] {
        let mut out = [0.0f32; 8];
        unsafe {
            let packed = _mm_loadu_si128(h.as_ptr() as *const __m128i);
            _mm256_storeu_ps(out.as_mut_ptr(), _mm256_cvtph_ps(packed));
        }
        out
    };
    half_l2_body!(a, b, scale, decode8)
}

/// [`l2_half_scalar`] with 16-wide AVX-512F binary16 decode + scale + diff + square.
///
/// Accumulates into the exact same 8 lanes in the exact same order as
/// `half_l2_body!` (no FMA), so every bit matches [`l2_half_scalar`].
///
/// # Safety
///
/// The current CPU must support AVX-512F.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
#[inline]
unsafe fn l2_half_avx512(a: &[f32], b: &[u16], scale: f32) -> f32 {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, __m256i, _mm256_add_ps, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_mul_ps, _mm256_set1_ps, _mm256_setzero_ps, _mm256_storeu_ps,
        _mm256_sub_ps, _mm512_castps512_ps256, _mm512_castps_pd, _mm512_cvtph_ps,
        _mm512_extractf64x4_pd, _mm512_loadu_ps, _mm512_mul_ps, _mm512_set1_ps, _mm512_sub_ps,
        _mm_loadu_si128,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_add_ps, _mm256_castpd_ps, _mm256_cvtph_ps, _mm256_loadu_ps,
        _mm256_loadu_si256, _mm256_mul_ps, _mm256_set1_ps, _mm256_setzero_ps, _mm256_storeu_ps,
        _mm256_sub_ps, _mm512_castps512_ps256, _mm512_castps_pd, _mm512_cvtph_ps,
        _mm512_extractf64x4_pd, _mm512_loadu_ps, _mm512_mul_ps, _mm512_set1_ps, _mm512_sub_ps,
        _mm_loadu_si128,
    };
    let (ca16, ra16) = a.as_chunks::<16>();
    let (cb16, rb16) = b.as_chunks::<16>();
    let (ca8, ra) = ra16.as_chunks::<8>();
    let (cb8, rb) = rb16.as_chunks::<8>();
    let scale_v512 = _mm512_set1_ps(scale);
    let mut acc = _mm256_setzero_ps();
    for (x, h) in ca16.iter().zip(cb16.iter()) {
        let xv = _mm512_loadu_ps(x.as_ptr());
        let hv = _mm256_loadu_si256(h.as_ptr() as *const __m256i);
        let yv = _mm512_cvtph_ps(hv);
        let diff = _mm512_sub_ps(xv, _mm512_mul_ps(yv, scale_v512));
        let sq = _mm512_mul_ps(diff, diff);
        let sq_lo = _mm512_castps512_ps256(sq);
        let sq_hi = _mm256_castpd_ps(_mm512_extractf64x4_pd::<1>(_mm512_castps_pd(sq)));
        acc = _mm256_add_ps(acc, sq_lo);
        acc = _mm256_add_ps(acc, sq_hi);
    }
    if !ca8.is_empty() {
        let scale_v256 = _mm256_set1_ps(scale);
        for (x, h) in ca8.iter().zip(cb8.iter()) {
            let xv = _mm256_loadu_ps(x.as_ptr());
            let hv = _mm_loadu_si128(h.as_ptr() as *const __m128i);
            let yv = _mm256_cvtph_ps(hv);
            let diff = _mm256_sub_ps(xv, _mm256_mul_ps(yv, scale_v256));
            acc = _mm256_add_ps(acc, _mm256_mul_ps(diff, diff));
        }
    }
    let mut lanes = [0.0f32; 8];
    _mm256_storeu_ps(lanes.as_mut_ptr(), acc);
    let mut s = ((lanes[0] + lanes[4]) + (lanes[1] + lanes[5]))
        + ((lanes[2] + lanes[6]) + (lanes[3] + lanes[7]));
    for (&x, &h) in ra.iter().zip(rb.iter()) {
        let d = x - half_bits_to_f32(h) * scale;
        s += d * d;
    }
    s
}

/// [`l2_half_scalar`] with 2× unrolled ARM64 NEON `fcvtl`/`fcvtl2` (base ARMv8.0-A).
///
/// Bit-identical to [`l2_half_scalar`] across every finite and special input.
#[cfg(target_arch = "aarch64")]
#[inline]
fn l2_half_neon(a: &[f32], b: &[u16], scale: f32) -> f32 {
    use core::arch::aarch64::{
        float32x4_t, vaddq_f32, vdupq_n_f32, vld1q_f32, vmulq_f32, vst1q_f32, vsubq_f32,
    };
    let (ca16, ra16) = a.as_chunks::<16>();
    let (cb16, rb16) = b.as_chunks::<16>();
    let (ca8, ra) = ra16.as_chunks::<8>();
    let (cb8, rb) = rb16.as_chunks::<8>();
    let mut s = unsafe {
        let scale_v = vdupq_n_f32(scale);
        let mut acc_lo = vdupq_n_f32(0.0);
        let mut acc_hi = vdupq_n_f32(0.0);
        for (x, h) in ca16.iter().zip(cb16.iter()) {
            let x0_lo = vld1q_f32(x.as_ptr());
            let x0_hi = vld1q_f32(x.as_ptr().add(4));
            let x1_lo = vld1q_f32(x.as_ptr().add(8));
            let x1_hi = vld1q_f32(x.as_ptr().add(12));
            let y0_lo: float32x4_t;
            let y0_hi: float32x4_t;
            let y1_lo: float32x4_t;
            let y1_hi: float32x4_t;
            core::arch::asm!(
                "ldp {t0:q}, {t1:q}, [{ptr}]",
                "fcvtl {lo0:v}.4s, {t0:v}.4h",
                "fcvtl2 {hi0:v}.4s, {t0:v}.8h",
                "fcvtl {lo1:v}.4s, {t1:v}.4h",
                "fcvtl2 {hi1:v}.4s, {t1:v}.8h",
                ptr = in(reg) h.as_ptr(),
                t0 = out(vreg) _,
                t1 = out(vreg) _,
                lo0 = out(vreg) y0_lo,
                hi0 = out(vreg) y0_hi,
                lo1 = out(vreg) y1_lo,
                hi1 = out(vreg) y1_hi,
                options(pure, readonly, nostack),
            );
            let d0_lo = vsubq_f32(x0_lo, vmulq_f32(y0_lo, scale_v));
            let d0_hi = vsubq_f32(x0_hi, vmulq_f32(y0_hi, scale_v));
            let d1_lo = vsubq_f32(x1_lo, vmulq_f32(y1_lo, scale_v));
            let d1_hi = vsubq_f32(x1_hi, vmulq_f32(y1_hi, scale_v));
            let p0_lo = vmulq_f32(d0_lo, d0_lo);
            let p0_hi = vmulq_f32(d0_hi, d0_hi);
            let p1_lo = vmulq_f32(d1_lo, d1_lo);
            let p1_hi = vmulq_f32(d1_hi, d1_hi);
            acc_lo = vaddq_f32(acc_lo, p0_lo);
            acc_hi = vaddq_f32(acc_hi, p0_hi);
            acc_lo = vaddq_f32(acc_lo, p1_lo);
            acc_hi = vaddq_f32(acc_hi, p1_hi);
        }
        for (x, h) in ca8.iter().zip(cb8.iter()) {
            let x_lo = vld1q_f32(x.as_ptr());
            let x_hi = vld1q_f32(x.as_ptr().add(4));
            let y_lo: float32x4_t;
            let y_hi: float32x4_t;
            core::arch::asm!(
                "ldr {tmp:q}, [{ptr}]",
                "fcvtl {lo:v}.4s, {tmp:v}.4h",
                "fcvtl2 {hi:v}.4s, {tmp:v}.8h",
                ptr = in(reg) h.as_ptr(),
                tmp = out(vreg) _,
                lo = out(vreg) y_lo,
                hi = out(vreg) y_hi,
                options(pure, readonly, nostack),
            );
            let d_lo = vsubq_f32(x_lo, vmulq_f32(y_lo, scale_v));
            let d_hi = vsubq_f32(x_hi, vmulq_f32(y_hi, scale_v));
            acc_lo = vaddq_f32(acc_lo, vmulq_f32(d_lo, d_lo));
            acc_hi = vaddq_f32(acc_hi, vmulq_f32(d_hi, d_hi));
        }
        let pair = vaddq_f32(acc_lo, acc_hi);
        let mut lanes = [0.0f32; 4];
        vst1q_f32(lanes.as_mut_ptr(), pair);
        (lanes[0] + lanes[1]) + (lanes[2] + lanes[3])
    };
    for (&x, &h) in ra.iter().zip(rb.iter()) {
        let d = x - half_bits_to_f32(h) * scale;
        s += d * d;
    }
    s
}

const SIMD_SCALAR: u8 = 0;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const SIMD_AVX2: u8 = 1;
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
const SIMD_AVX512: u8 = 2;

/// Squared L2 distance for a stored half-precision vector, `scale` applied.
#[inline(always)]
fn l2_half<const TIER: u8>(a: &[f32], b: &[u16], scale: f32) -> f32 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if TIER == SIMD_AVX512 {
            // SAFETY: the corresponding `*_avx512` wrapper checked AVX-512F.
            return unsafe { l2_half_avx512(a, b, scale) };
        }
        if TIER == SIMD_AVX2 {
            // SAFETY: the corresponding `*_avx2` wrapper checked AVX2 + FMA + F16C.
            return unsafe { l2_half_avx2(a, b, scale) };
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        l2_half_neon(a, b, scale)
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        l2_half_scalar(a, b, scale)
    }
}

/// `query · vector` for a stored half-precision vector, `scale` applied.
#[inline(always)]
fn dot_half<const TIER: u8>(a: &[f32], b: &[u16], scale: f32) -> f32 {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if TIER == SIMD_AVX512 {
            // SAFETY: the corresponding `*_avx512` wrapper checked AVX-512F.
            return unsafe { dot_half_avx512(a, b) } * scale;
        }
        if TIER == SIMD_AVX2 {
            // SAFETY: the corresponding `*_avx2` wrapper checked the features
            // and carries `target_feature(enable = "avx2,fma,f16c")`.
            return unsafe { dot_half_avx2(a, b) } * scale;
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        dot_half_neon(a, b) * scale
    }
    #[cfg(not(target_arch = "aarch64"))]
    {
        dot_half_scalar(a, b) * scale
    }
}

/// True when the AVX-512F kernels (16-wide F32 + F16C/AVX-512F binary16) can run on this CPU.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn avx512_kernels_available() -> bool {
    std::is_x86_feature_detected!("avx512f")
}

/// True when the AVX2 kernels (AVX2 + FMA + F16C) can run on this CPU.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[inline]
fn avx2_kernels_available() -> bool {
    std::is_x86_feature_detected!("avx2")
        && std::is_x86_feature_detected!("fma")
        && std::is_x86_feature_detected!("f16c")
}

// ─────────────────────────────────────────────────────────────────────────────
// Parameters
// ─────────────────────────────────────────────────────────────────────────────

/// HNSW construction parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HnswParams {
    /// Maximum number of bidirectional connections per node per layer.
    pub m: usize,
    /// Size of the dynamic candidate list during construction.
    pub ef_construction: usize,
    /// Distance metric.
    pub metric: DistanceMetric,
    /// Vector dimensionality.
    pub dim: usize,
}

impl HnswParams {
    pub fn new(dim: usize, metric: DistanceMetric) -> Self {
        Self {
            m: 16,
            ef_construction: 200,
            metric,
            dim,
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Flat slab storage
// ─────────────────────────────────────────────────────────────────────────────

/// Upper bound on one vector-storage chunk (#2427).
///
/// The slab used to keep every vector in one contiguous `Vec<f32>`, which
/// grows by doubling. With 384-dim embeddings a 1 GB autoindex corpus
/// reaches ~393K vectors: the next grow is a single 384 MiB -> 768 MiB
/// `realloc`, so old and new buffers are both live during the copy
/// (~1.15 GB for one index) and the freed half stays dirty in the
/// allocator afterwards. The heap profile of the 1 GB gate attributed the
/// largest untracked allocation on the ingest node to exactly that grow.
/// Fixed-size chunks never move existing vectors, never copy, and leave at
/// most one partly filled chunk of slack.
const VECTOR_CHUNK_BYTES: usize = 4 << 20;

/// Append-only vector storage in fixed-size chunks. `vector(slot)` stays a
/// shift + mask + slice, and a vector never straddles two chunks.
///
/// Vectors are held in half precision (#2427): each one is scaled by a power
/// of two into `[-1, 1)` and rounded to binary16, with the scale kept per
/// slot. The graph only uses them to order its beams (callers rescore exact
/// similarities downstream), and they were ~85% of the resident graph: on
/// the 1 GB gate the 384-d `audit` graph grew to ~1 GB and stayed resident
/// after a restart. Half precision halves that.
struct ChunkedVectors {
    dim: usize,
    /// log2(vectors per chunk).
    chunk_shift: u32,
    chunks: Vec<Vec<u16>>,
    /// slot → power-of-two scale of the stored codes.
    scales: Vec<f32>,
    /// slot → `‖v − decode(slot)‖`, rounded up: bounds how far any graph
    /// distance to the slot can be from the exact one, so callers that
    /// rescore exactly can fetch every candidate that might be in the true
    /// top-k (see [`HnswIndex::search_rescore_candidates`]).
    errors: Vec<f32>,
    len: usize,
}

impl ChunkedVectors {
    fn new(dim: usize) -> Self {
        let per_vector = dim.max(1) * std::mem::size_of::<u16>();
        let per_chunk = (VECTOR_CHUNK_BYTES / per_vector).max(1);
        // Largest power of two <= per_chunk, so slot -> chunk is a shift.
        let chunk_shift = usize::BITS - 1 - per_chunk.leading_zeros();
        Self {
            dim,
            chunk_shift,
            chunks: Vec::new(),
            scales: Vec::new(),
            errors: Vec::new(),
            len: 0,
        }
    }

    #[inline(always)]
    fn per_chunk(&self) -> usize {
        1usize << self.chunk_shift
    }

    fn push_encoded(&mut self, encoded: &EncodedVector) {
        debug_assert_eq!(encoded.codes.len(), self.dim);
        if self.len & (self.per_chunk() - 1) == 0 {
            self.chunks
                .push(Vec::with_capacity(self.per_chunk() * self.dim));
        }
        let chunk = self.chunks.last_mut().expect("chunk allocated above");
        chunk.extend_from_slice(&encoded.codes);
        self.scales.push(encoded.scale);
        self.errors.push(encoded.error);
        self.len += 1;
    }

    /// Half-precision codes of `slot`; multiply by [`Self::scale`] to decode.
    #[inline(always)]
    fn get(&self, slot: u32) -> &[u16] {
        let slot = slot as usize;
        let chunk = &self.chunks[slot >> self.chunk_shift];
        let start = (slot & (self.per_chunk() - 1)) * self.dim;
        &chunk[start..start + self.dim]
    }

    #[inline(always)]
    fn scale(&self, slot: u32) -> f32 {
        self.scales[slot as usize]
    }

    /// Upper bound on `‖v − decode(slot)‖` for the vector stored at `slot`.
    #[inline(always)]
    fn error(&self, slot: u32) -> f32 {
        self.errors[slot as usize]
    }

    /// True when `vector` encodes to exactly what `slot` stores.
    fn matches(&self, slot: u32, vector: &[f32]) -> bool {
        if vector.len() != self.dim {
            return false;
        }
        let scale = half_scale(vector);
        let inverse = 1.0 / scale;
        scale == self.scale(slot)
            && self
                .get(slot)
                .iter()
                .zip(vector)
                .all(|(&code, &value)| code == f32_to_half_bits(value * inverse))
    }

    /// Bytes reserved for vector data (capacity, not length).
    fn reserved_bytes(&self) -> usize {
        self.chunks
            .iter()
            .map(|c| c.capacity() * std::mem::size_of::<u16>())
            .sum::<usize>()
            + self.chunks.capacity() * std::mem::size_of::<Vec<u16>>()
            + self.scales.capacity() * std::mem::size_of::<f32>()
            + self.errors.capacity() * std::mem::size_of::<f32>()
    }

    /// Largest single allocation backing the vectors.
    #[cfg(test)]
    fn largest_allocation_bytes(&self) -> usize {
        self.chunks
            .iter()
            .map(|c| c.capacity() * std::mem::size_of::<u16>())
            .max()
            .unwrap_or(0)
    }
}

/// Slot-indexed node storage. A `slot` is a dense `u32` handle assigned in
/// insertion order; all hot-path state is `slot`-addressed so beam search
/// runs on contiguous arrays with no per-node locks or hashing.
struct SlabGraphStorage {
    dim: usize,
    metric: DistanceMetric,
    /// slot → external node id.
    ids: Vec<u64>,
    /// external node id → slot.
    slot_of: HashMap<u64, u32>,
    /// Vector data by slot, in fixed-size chunks (#2427).
    vectors: ChunkedVectors,
    /// slot → 1/‖v‖ (cosine metric only; 1.0 placeholder otherwise,
    /// 0.0 for zero-norm vectors so their cosine similarity is 0 — the
    /// same value the previous `cosine()` helper produced).
    inv_norms: Vec<f32>,
    /// slot → layer → neighbor slots.
    neighbors: Vec<Vec<Vec<u32>>>,
    /// slot → tombstoned? (soft delete; see `HnswIndex::mark_deleted`).
    tomb: Vec<bool>,
    /// External-id mirror of the tombstone set (for counting and
    /// persistence; may contain ids the graph no longer knows).
    tomb_ids: HashSet<u64>,
    entry_slot: Option<u32>,
    entry_layer: usize,
    /// Sum of `node_level` over all slots (layers above 0), for the O(1)
    /// heap estimate in [`SlabGraphStorage::heap_bytes`].
    upper_layer_slots: usize,
    /// Ids mutated while [`HnswIndex::compact`] rebuilds this graph
    /// (#2796); `None` when no compaction is running.
    journal: Option<CompactionJournal>,
    /// Monotonic generation bumped whenever compaction replaces the slab, so
    /// unlocked wave-commit backlink prunes detect a slab swap cleanly.
    slab_epoch: u64,
}

/// Ids inserted or (un)tombstoned while a compaction rebuilds the graph
/// (#2796). Recorded under the graph write lock, so every mutation the
/// rebuild's snapshot missed is in here, and replayed onto the rebuilt
/// graph before it replaces this one.
#[derive(Default)]
struct CompactionJournal {
    inserted: Vec<u64>,
    flagged: Vec<u64>,
}

impl CompactionJournal {
    fn len(&self) -> usize {
        self.inserted.len() + self.flagged.len()
    }
}

/// One journaled id brought up to date on the rebuilt graph: its current
/// vector when it was (re)inserted, and whether it is tombstoned now.
struct CompactionReplay {
    id: u64,
    vector: Option<Vec<f32>>,
    deleted: bool,
}

impl CompactionReplay {
    fn collect(graph: &SlabGraphStorage, journal: &CompactionJournal) -> Vec<Self> {
        let view = graph.read_view();
        let inserted: HashSet<u64> = journal.inserted.iter().copied().collect();
        let mut seen = HashSet::new();
        journal
            .inserted
            .iter()
            .chain(&journal.flagged)
            .copied()
            .filter(|id| seen.insert(*id))
            .map(|id| CompactionReplay {
                id,
                vector: inserted
                    .contains(&id)
                    .then(|| view.current_slot(id).map(|slot| decode_vector(&view, slot)))
                    .flatten(),
                deleted: graph.tomb_ids.contains(&id),
            })
            .collect()
    }
}

/// A node's external id and vector, as fed to [`HnswIndex::insert_batch`].
type IdVector = (u64, Vec<f32>);

/// What [`HnswIndex::compact`] did (#2796).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactStats {
    /// Nodes before the rebuild, dead ones included.
    pub nodes_before: usize,
    /// Nodes in the rebuilt graph that replaced it.
    pub nodes_after: usize,
}

/// A compaction swaps in the rebuilt graph once the mutations journaled
/// since its last catch-up round are at most this many. The final round
/// replays them serially under the write lock, so this bounds how long
/// searches and inserts wait on the swap.
const COMPACT_FINAL_ROUND_MAX: usize = 256;
/// Unlocked catch-up rounds before a compaction under sustained writes
/// gives up (the graph is left as it was; a later call tries again).
const COMPACT_MAX_CATCH_UP_ROUNDS: usize = 8;

/// Read-only, slot-stable graph storage consumed by HNSW traversal and
/// persistence.
///
/// Algorithms are generic over this private trait, so the current contiguous
/// slab remains statically dispatched and fully inlineable. This is
/// deliberately not a `dyn` facade: a future immutable backend can implement
/// the same reads without adding a virtual call to every neighbor expansion.
trait GraphStorageRead {
    type TombstoneIds<'a>: Iterator<Item = u64>
    where
        Self: 'a;

    fn dimension(&self) -> usize;
    fn metric(&self) -> DistanceMetric;
    fn node_count(&self) -> usize;
    fn external_id(&self, slot: u32) -> u64;
    fn current_slot(&self, id: u64) -> Option<u32>;
    /// Half-precision codes of `slot`; see [`ChunkedVectors`].
    fn vector(&self, slot: u32) -> &[u16];
    /// Scale that decodes [`Self::vector`]: `value = half(code) * scale`.
    fn vector_scale(&self, slot: u32) -> f32;
    fn inverse_norm(&self, slot: u32) -> f32;
    fn layer_count(&self, slot: u32) -> usize;
    fn neighbors(&self, slot: u32, layer: usize) -> &[u32];
    fn prefetch_vector(&self, slot: u32);
    fn tombstoned(&self, slot: u32) -> bool;
    fn contains_tombstone_id(&self, id: u64) -> bool;
    fn tombstone_count(&self) -> usize;
    fn tombstone_ids(&self) -> Self::TombstoneIds<'_>;
    fn entry_slot(&self) -> Option<u32>;
    fn entry_layer(&self) -> usize;
}

/// Borrowed view over the unchanged flat-slab representation.
#[derive(Clone, Copy)]
struct SlabGraphRead<'a> {
    slab: &'a SlabGraphStorage,
}

impl GraphStorageRead for SlabGraphRead<'_> {
    type TombstoneIds<'a>
        = std::iter::Copied<std::collections::hash_set::Iter<'a, u64>>
    where
        Self: 'a;

    #[inline(always)]
    fn dimension(&self) -> usize {
        self.slab.dim
    }

    #[inline(always)]
    fn metric(&self) -> DistanceMetric {
        self.slab.metric
    }

    #[inline(always)]
    fn node_count(&self) -> usize {
        self.slab.ids.len()
    }

    #[inline(always)]
    fn external_id(&self, slot: u32) -> u64 {
        self.slab.ids[slot as usize]
    }

    #[inline(always)]
    fn current_slot(&self, id: u64) -> Option<u32> {
        self.slab.slot_of.get(&id).copied()
    }

    #[inline(always)]
    fn vector(&self, slot: u32) -> &[u16] {
        self.slab.vectors.get(slot)
    }

    #[inline(always)]
    fn vector_scale(&self, slot: u32) -> f32 {
        self.slab.vectors.scale(slot)
    }

    #[inline(always)]
    fn inverse_norm(&self, slot: u32) -> f32 {
        self.slab.inv_norms[slot as usize]
    }

    #[inline(always)]
    fn layer_count(&self, slot: u32) -> usize {
        self.slab.neighbors[slot as usize].len()
    }

    #[inline(always)]
    fn neighbors(&self, slot: u32, layer: usize) -> &[u32] {
        &self.slab.neighbors[slot as usize][layer]
    }

    #[inline(always)]
    fn prefetch_vector(&self, slot: u32) {
        #[cfg(target_arch = "x86_64")]
        unsafe {
            use core::arch::x86_64::{_mm_prefetch, _MM_HINT_T0};
            // Preserve the slab hot path exactly: neighbor lists contain
            // allocated slots, so this direct address calculation is valid.
            let base = self.slab.vectors.get(slot).as_ptr() as *const i8;
            _mm_prefetch(base, _MM_HINT_T0);
            if self.slab.dim > 32 {
                _mm_prefetch(base.add(64), _MM_HINT_T0);
            }
            if self.slab.dim > 64 {
                _mm_prefetch(base.add(128), _MM_HINT_T0);
            }
        }
        #[cfg(target_arch = "aarch64")]
        unsafe {
            let base = self.slab.vectors.get(slot).as_ptr() as *const u8;
            core::arch::asm!(
                "prfm pldl1keep, [{p}]",
                p = in(reg) base,
                options(nostack, preserves_flags),
            );
            if self.slab.dim > 32 {
                core::arch::asm!(
                    "prfm pldl1keep, [{p}, #64]",
                    p = in(reg) base,
                    options(nostack, preserves_flags),
                );
            }
            if self.slab.dim > 64 {
                core::arch::asm!(
                    "prfm pldl1keep, [{p}, #128]",
                    p = in(reg) base,
                    options(nostack, preserves_flags),
                );
            }
        }
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        {
            let _ = slot;
        }
    }

    #[inline(always)]
    fn tombstoned(&self, slot: u32) -> bool {
        self.slab.tomb[slot as usize]
    }

    #[inline(always)]
    fn contains_tombstone_id(&self, id: u64) -> bool {
        self.slab.tomb_ids.contains(&id)
    }

    #[inline(always)]
    fn tombstone_count(&self) -> usize {
        self.slab.tomb_ids.len()
    }

    #[inline]
    fn tombstone_ids(&self) -> Self::TombstoneIds<'_> {
        self.slab.tomb_ids.iter().copied()
    }

    #[inline(always)]
    fn entry_slot(&self) -> Option<u32> {
        self.slab.entry_slot
    }

    #[inline(always)]
    fn entry_layer(&self) -> usize {
        self.slab.entry_layer
    }
}

impl SlabGraphStorage {
    fn new(dim: usize, metric: DistanceMetric) -> Self {
        Self {
            dim,
            metric,
            ids: Vec::new(),
            slot_of: HashMap::new(),
            vectors: ChunkedVectors::new(dim),
            inv_norms: Vec::new(),
            neighbors: Vec::new(),
            tomb: Vec::new(),
            tomb_ids: HashSet::new(),
            entry_slot: None,
            entry_layer: 0,
            upper_layer_slots: 0,
            journal: None,
            slab_epoch: 0,
        }
    }

    /// O(1) estimate of the heap this graph holds (#2427). Vector storage is
    /// exact (reserved capacity); neighbour lists are bounded by the layer
    /// degree caps (`2m` on layer 0, `m` above), which is what pruning keeps
    /// them at; hash tables count one control byte per entry slot.
    fn heap_bytes(&self, m: usize) -> usize {
        use std::mem::size_of;
        let nodes = self.ids.len();
        let layer_slots = nodes + self.upper_layer_slots;
        let neighbor_ids = nodes * 2 * m + self.upper_layer_slots * m;
        self.vectors.reserved_bytes()
            + self.ids.capacity() * size_of::<u64>()
            + self.inv_norms.capacity() * size_of::<f32>()
            + self.tomb.capacity()
            + self.neighbors.capacity() * size_of::<Vec<Vec<u32>>>()
            + layer_slots * size_of::<Vec<u32>>()
            + neighbor_ids * size_of::<u32>()
            + self.slot_of.capacity() * (size_of::<(u64, u32)>() + 1)
            + self.tomb_ids.capacity() * (size_of::<u64>() + 1)
    }

    #[inline(always)]
    fn read_view(&self) -> SlabGraphRead<'_> {
        SlabGraphRead { slab: self }
    }

    /// Append a node to the slab. Returns its slot.
    fn alloc_slot(&mut self, id: u64, vector: Vec<f32>, node_level: usize, m: usize) -> u32 {
        let encoded = encode_vector(&vector, self.metric);
        self.alloc_slot_encoded(id, &encoded, node_level, m)
    }

    /// Append a node whose vector was already pre-encoded to half precision.
    fn alloc_slot_encoded(
        &mut self,
        id: u64,
        encoded: &EncodedVector,
        node_level: usize,
        m: usize,
    ) -> u32 {
        let slot = self.ids.len() as u32;
        self.ids.push(id);
        self.slot_of.insert(id, slot);
        self.vectors.push_encoded(encoded);
        self.inv_norms.push(encoded.inv_norm);
        self.neighbors.push(
            (0..=node_level)
                .map(|l| Vec::with_capacity(if l == 0 { 2 * m } else { m }))
                .collect(),
        );
        self.tomb.push(self.tomb_ids.contains(&id));
        self.upper_layer_slots += node_level;
        slot
    }
}

/// A plan reused at commit time may have been searched on a graph up to
/// `1 / PLAN_STALENESS_DIVISOR` smaller than the one it is linked into.
const PLAN_STALENESS_DIVISOR: usize = 8;
/// Upper bound on the inserts planned concurrently in one wave.
const MAX_PLAN_WAVE: usize = 256;

/// The read-only half of one insert (#2427): the neighbours chosen for a
/// vector, searched under the shared lock, waiting to be linked.
struct PlannedInsert {
    id: u64,
    vector: Vec<f32>,
    encoded: EncodedVector,
    level: usize,
    /// Node count of the graph the plan was searched on.
    nodes: usize,
    /// Entry point `(slot, layer)` of that graph.
    entry: Option<(u32, usize)>,
    /// Selected neighbours per layer (index = layer) for layers
    /// `0..=min(level, entry layer)`; `None` when the graph was empty.
    links: Option<Vec<Vec<(f32, u32)>>>,
}

impl SlabGraphStorage {
    /// Greedy descent plus the `ef`-beam and diverse selection on every
    /// layer the new node links into. Reads the graph only. `None` when the
    /// graph has no entry point yet.
    fn plan_links(
        &self,
        query: &[f32],
        level: usize,
        m: usize,
        ef: usize,
    ) -> Option<Vec<Vec<(f32, u32)>>> {
        let graph = self.read_view();
        let ep_slot = self.entry_slot?;
        let ep_layer = self.entry_layer;
        let q_inv = query_inverse(&graph, query);

        // Greedy descent from the top layer down to level+1.
        let mut curr_ep = ep_slot;
        for layer in (level + 1..=ep_layer).rev() {
            curr_ep = greedy_layer(&graph, query, q_inv, curr_ep, layer).0;
        }

        // Search from min(level, ep_layer) down to 0, selecting up to M
        // diverse nearest per layer (Algorithm 4 heuristic). `beam` returns
        // candidates already sorted ascending by distance, so skip cloning and
        // re-sorting in `select_diverse_sorted`.
        let top = level.min(ep_layer);
        let mut links = vec![Vec::new(); top + 1];
        for layer in (0..=top).rev() {
            let m_layer = if layer == 0 { 2 * m } else { m };
            let candidates = beam(&graph, query, q_inv, curr_ep, ef, layer, &|_| true);
            links[layer] = select_diverse_sorted(&graph, &candidates, m_layer);
            if let Some(&(_, nearest)) = candidates.first() {
                curr_ep = nearest;
            }
        }
        Some(links)
    }
}

#[inline(always)]
fn query_inverse(graph: &impl GraphStorageRead, query: &[f32]) -> f32 {
    if graph.metric() == DistanceMetric::Cosine {
        let norm = query.iter().map(|value| value * value).sum::<f32>().sqrt();
        if norm > 0.0 {
            1.0 / norm
        } else {
            0.0
        }
    } else {
        1.0
    }
}

/// Upper bound on `|graph distance − exact distance|` for one candidate,
/// given `error = ‖v − decode(v)‖` (Cauchy–Schwarz), with slack for the f32
/// arithmetic of both distances.
fn distance_error_bound(
    metric: DistanceMetric,
    graph_distance: f32,
    query_norm: f32,
    error: f32,
    inverse_norm: f32,
) -> f32 {
    let bound = match metric {
        // Unit query: |q̂·(v − ṽ)| / ‖v‖ <= error / ‖v‖.
        DistanceMetric::Cosine => {
            if query_norm > 0.0 {
                error * inverse_norm
            } else {
                0.0
            }
        }
        DistanceMetric::DotProduct => query_norm * error,
        // Squared L2: ‖q − v‖ <= ‖q − ṽ‖ + error.
        DistanceMetric::L2 => {
            let root = graph_distance.max(0.0).sqrt();
            2.0 * root * error + error * error
        }
    };
    bound * (1.0 + 1e-3) + 1e-6 * (1.0 + graph_distance.abs())
}

/// Decode half-precision `codes * scale` into `out` using AVX2 + F16C (8-wide).
///
/// # Safety
///
/// The current CPU must support AVX2, FMA, and F16C.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
#[inline]
unsafe fn decode_codes_into_avx2(codes: &[u16], scale: f32, out: &mut Vec<f32>) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, _mm256_cvtph_ps, _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_ps, _mm_loadu_si128,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, _mm256_cvtph_ps, _mm256_mul_ps, _mm256_set1_ps, _mm256_storeu_ps, _mm_loadu_si128,
    };
    let (chunks, rem) = codes.as_chunks::<8>();
    out.reserve(codes.len());
    let scale_v = _mm256_set1_ps(scale);
    let dst_base = out.as_mut_ptr();
    for (i, h) in chunks.iter().enumerate() {
        let hv = _mm_loadu_si128(h.as_ptr() as *const __m128i);
        let yv = _mm256_mul_ps(_mm256_cvtph_ps(hv), scale_v);
        _mm256_storeu_ps(dst_base.add(i * 8), yv);
    }
    out.set_len(chunks.len() * 8);
    for &code in rem {
        out.push(half_bits_to_f32(code) * scale);
    }
}

/// Decode half-precision `codes * scale` into `out` using AVX-512F (16-wide).
///
/// # Safety
///
/// The current CPU must support AVX-512F.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
#[inline]
unsafe fn decode_codes_into_avx512(codes: &[u16], scale: f32, out: &mut Vec<f32>) {
    #[cfg(target_arch = "x86")]
    use std::arch::x86::{
        __m128i, __m256i, _mm256_cvtph_ps, _mm256_loadu_si256, _mm256_mul_ps, _mm256_set1_ps,
        _mm256_storeu_ps, _mm512_cvtph_ps, _mm512_mul_ps, _mm512_set1_ps, _mm512_storeu_ps,
        _mm_loadu_si128,
    };
    #[cfg(target_arch = "x86_64")]
    use std::arch::x86_64::{
        __m128i, __m256i, _mm256_cvtph_ps, _mm256_loadu_si256, _mm256_mul_ps, _mm256_set1_ps,
        _mm256_storeu_ps, _mm512_cvtph_ps, _mm512_mul_ps, _mm512_set1_ps, _mm512_storeu_ps,
        _mm_loadu_si128,
    };
    let (chunks16, rem16) = codes.as_chunks::<16>();
    let (chunks8, rem) = rem16.as_chunks::<8>();
    out.reserve(codes.len());
    let scale_v512 = _mm512_set1_ps(scale);
    let dst_base = out.as_mut_ptr();
    for (i, h) in chunks16.iter().enumerate() {
        let hv = _mm256_loadu_si256(h.as_ptr() as *const __m256i);
        let yv = _mm512_mul_ps(_mm512_cvtph_ps(hv), scale_v512);
        _mm512_storeu_ps(dst_base.add(i * 16), yv);
    }
    let mut written = chunks16.len() * 16;
    if !chunks8.is_empty() {
        let scale_v256 = _mm256_set1_ps(scale);
        for h in chunks8 {
            let hv = _mm_loadu_si128(h.as_ptr() as *const __m128i);
            let yv = _mm256_mul_ps(_mm256_cvtph_ps(hv), scale_v256);
            _mm256_storeu_ps(dst_base.add(written), yv);
            written += 8;
        }
    }
    out.set_len(written);
    for &code in rem {
        out.push(half_bits_to_f32(code) * scale);
    }
}

/// Decode `slot`'s stored vector into `out` (cleared first).
fn decode_vector_into(graph: &impl GraphStorageRead, slot: u32, out: &mut Vec<f32>) {
    let scale = graph.vector_scale(slot);
    let codes = graph.vector(slot);
    out.clear();
    #[cfg(target_arch = "aarch64")]
    {
        use core::arch::aarch64::{float32x4_t, vdupq_n_f32, vmulq_f32, vst1q_f32};
        let (chunks, rem) = codes.as_chunks::<8>();
        out.reserve(codes.len());
        let scale_v = unsafe { vdupq_n_f32(scale) };
        unsafe {
            let dst_base = out.as_mut_ptr();
            for (i, h) in chunks.iter().enumerate() {
                let y_lo: float32x4_t;
                let y_hi: float32x4_t;
                core::arch::asm!(
                    "ldr {tmp:q}, [{ptr}]",
                    "fcvtl {lo:v}.4s, {tmp:v}.4h",
                    "fcvtl2 {hi:v}.4s, {tmp:v}.8h",
                    ptr = in(reg) h.as_ptr(),
                    tmp = out(vreg) _,
                    lo = out(vreg) y_lo,
                    hi = out(vreg) y_hi,
                    options(pure, readonly, nostack),
                );
                let dst = dst_base.add(i * 8);
                vst1q_f32(dst, vmulq_f32(y_lo, scale_v));
                vst1q_f32(dst.add(4), vmulq_f32(y_hi, scale_v));
            }
            out.set_len(chunks.len() * 8);
        }
        for &code in rem {
            out.push(half_bits_to_f32(code) * scale);
        }
        return;
    }
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            // SAFETY: feature check above guarantees AVX-512F.
            unsafe { decode_codes_into_avx512(codes, scale, out) };
            return;
        }
        if avx2_kernels_available() {
            // SAFETY: feature check above guarantees AVX2, FMA, and F16C.
            unsafe { decode_codes_into_avx2(codes, scale, out) };
            return;
        }
    }
    #[cfg(not(target_arch = "aarch64"))]
    out.extend(codes.iter().map(|&code| half_bits_to_f32(code) * scale));
}

/// `slot`'s stored vector, decoded to `f32`.
fn decode_vector(graph: &impl GraphStorageRead, slot: u32) -> Vec<f32> {
    let mut out = Vec::with_capacity(graph.dimension());
    decode_vector_into(graph, slot, &mut out);
    out
}

#[inline(always)]
fn slot_distance<const TIER: u8>(
    graph: &impl GraphStorageRead,
    query: &[f32],
    query_inverse_norm: f32,
    slot: u32,
) -> f32 {
    let codes = graph.vector(slot);
    let scale = graph.vector_scale(slot);
    match graph.metric() {
        DistanceMetric::Cosine => {
            1.0 - dot_half::<TIER>(query, codes, scale)
                * query_inverse_norm
                * graph.inverse_norm(slot)
        }
        DistanceMetric::DotProduct => -dot_half::<TIER>(query, codes, scale),
        DistanceMetric::L2 => l2_half::<TIER>(query, codes, scale),
    }
}

fn greedy_layer(
    graph: &impl GraphStorageRead,
    query: &[f32],
    query_inverse_norm: f32,
    start: u32,
    layer: usize,
) -> (u32, f32) {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            // SAFETY: AVX-512F is present; `greedy_layer_avx512` enables it.
            return unsafe { greedy_layer_avx512(graph, query, query_inverse_norm, start, layer) };
        }
        if avx2_kernels_available() {
            // SAFETY: AVX2/FMA/F16C are present; `greedy_layer_avx2` enables them.
            return unsafe { greedy_layer_avx2(graph, query, query_inverse_norm, start, layer) };
        }
    }
    greedy_layer_impl::<SIMD_SCALAR>(graph, query, query_inverse_norm, start, layer)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
unsafe fn greedy_layer_avx512(
    graph: &impl GraphStorageRead,
    query: &[f32],
    query_inverse_norm: f32,
    start: u32,
    layer: usize,
) -> (u32, f32) {
    greedy_layer_impl::<SIMD_AVX512>(graph, query, query_inverse_norm, start, layer)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn greedy_layer_avx2(
    graph: &impl GraphStorageRead,
    query: &[f32],
    query_inverse_norm: f32,
    start: u32,
    layer: usize,
) -> (u32, f32) {
    greedy_layer_impl::<SIMD_AVX2>(graph, query, query_inverse_norm, start, layer)
}

#[inline(always)]
fn greedy_layer_impl<const TIER: u8>(
    graph: &impl GraphStorageRead,
    query: &[f32],
    query_inverse_norm: f32,
    start: u32,
    layer: usize,
) -> (u32, f32) {
    let mut best = start;
    let mut best_distance = slot_distance::<TIER>(graph, query, query_inverse_norm, start);
    loop {
        let mut improved = false;
        if layer >= graph.layer_count(best) {
            break;
        }
        for &neighbor in graph.neighbors(best, layer) {
            let distance = slot_distance::<TIER>(graph, query, query_inverse_norm, neighbor);
            if distance < best_distance {
                best_distance = distance;
                best = neighbor;
                improved = true;
            }
        }
        if !improved {
            break;
        }
    }
    (best, best_distance)
}

fn beam<G, A>(
    graph: &G,
    query: &[f32],
    query_inverse_norm: f32,
    entry: u32,
    ef: usize,
    layer: usize,
    admit: &A,
) -> Vec<(f32, u32)>
where
    G: GraphStorageRead,
    A: Fn(u32) -> bool + ?Sized,
{
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            // SAFETY: AVX-512F is present; `beam_avx512` enables it.
            return unsafe {
                beam_avx512(graph, query, query_inverse_norm, entry, ef, layer, admit)
            };
        }
        if avx2_kernels_available() {
            // SAFETY: AVX2/FMA/F16C are present; `beam_avx2` enables them.
            return unsafe { beam_avx2(graph, query, query_inverse_norm, entry, ef, layer, admit) };
        }
    }
    beam_impl::<G, A, SIMD_SCALAR>(graph, query, query_inverse_norm, entry, ef, layer, admit)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
unsafe fn beam_avx512<G, A>(
    graph: &G,
    query: &[f32],
    query_inverse_norm: f32,
    entry: u32,
    ef: usize,
    layer: usize,
    admit: &A,
) -> Vec<(f32, u32)>
where
    G: GraphStorageRead,
    A: Fn(u32) -> bool + ?Sized,
{
    beam_impl::<G, A, SIMD_AVX512>(graph, query, query_inverse_norm, entry, ef, layer, admit)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn beam_avx2<G, A>(
    graph: &G,
    query: &[f32],
    query_inverse_norm: f32,
    entry: u32,
    ef: usize,
    layer: usize,
    admit: &A,
) -> Vec<(f32, u32)>
where
    G: GraphStorageRead,
    A: Fn(u32) -> bool + ?Sized,
{
    beam_impl::<G, A, SIMD_AVX2>(graph, query, query_inverse_norm, entry, ef, layer, admit)
}

/// Thread-local reusable buffers for HNSW beam search, diversity pruning, and
/// back-link distance scoring so steady-state queries and inserts perform zero
/// scratch heap allocations.
#[derive(Default)]
struct BeamScratch {
    visited_bits: Vec<u64>,
    dirty_words: Vec<u32>,
    candidates: BinaryHeap<Reverse<(ordered_float::OrderedFloat, u32)>>,
    results: BinaryHeap<(ordered_float::OrderedFloat, u32)>,
    decode_buf: Vec<f32>,
    dist_buf: Vec<(f32, u32)>,
}

thread_local! {
    static BEAM_SCRATCH: RefCell<BeamScratch> = RefCell::new(BeamScratch::default());
}

/// Borrow the thread-local [`BeamScratch`], falling back to a fresh stack-owned
/// instance if a caller ever re-enters HNSW traversal recursively.
#[inline(always)]
fn with_beam_scratch<R>(f: impl FnOnce(&mut BeamScratch) -> R) -> R {
    BEAM_SCRATCH.with(|cell| match cell.try_borrow_mut() {
        Ok(mut scratch) => f(&mut scratch),
        Err(_) => {
            let mut local = BeamScratch::default();
            f(&mut local)
        }
    })
}

/// RAII cleaner guaranteeing `visited_bits` is always reset to zero on exit
/// (including unwinding from a user filter predicate).
struct VisitedReset<'a> {
    bits: &'a mut [u64],
    dirty: &'a mut Vec<u32>,
    track_dirty: bool,
}

impl Drop for VisitedReset<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.track_dirty {
            for &word in self.dirty.iter() {
                self.bits[word as usize] = 0;
            }
            self.dirty.clear();
        } else {
            self.bits.fill(0);
        }
    }
}

/// Up to 512 × 64 = 32,768 nodes (4 KiB): clearing the whole bitset with a
/// single `memset` is faster than tracking dirty words and keeps the bitset
/// hot in L1 cache with zero extra branches in `test_and_set`.
const VISITED_FULL_CLEAR_WORDS: usize = 512;

#[inline(always)]
fn beam_impl<G, A, const TIER: u8>(
    graph: &G,
    query: &[f32],
    query_inverse_norm: f32,
    entry: u32,
    ef: usize,
    layer: usize,
    admit: &A,
) -> Vec<(f32, u32)>
where
    G: GraphStorageRead,
    A: Fn(u32) -> bool + ?Sized,
{
    let node_count = graph.node_count();
    if entry as usize >= node_count {
        return vec![];
    }
    with_beam_scratch(|scratch| {
        let words = node_count.div_ceil(64);
        if scratch.visited_bits.len() < words {
            scratch.visited_bits.resize(words, 0);
        }
        scratch.candidates.clear();
        scratch.results.clear();
        if scratch.candidates.capacity() < ef * 4 {
            scratch
                .candidates
                .reserve(ef * 4 - scratch.candidates.len());
        }
        if scratch.results.capacity() < ef + 1 {
            scratch.results.reserve(ef + 1 - scratch.results.len());
        }

        let track_dirty = words > VISITED_FULL_CLEAR_WORDS;
        let mut guard = VisitedReset {
            bits: &mut scratch.visited_bits[..words],
            dirty: &mut scratch.dirty_words,
            track_dirty,
        };
        #[inline(always)]
        fn test_and_set(guard: &mut VisitedReset<'_>, slot: u32) -> bool {
            let word = (slot >> 6) as usize;
            let mask = 1u64 << (slot & 63);
            let prev = guard.bits[word];
            if prev & mask != 0 {
                return true;
            }
            if guard.track_dirty && prev == 0 {
                guard.dirty.push(word as u32);
            }
            guard.bits[word] = prev | mask;
            false
        }

        let entry_distance = slot_distance::<TIER>(graph, query, query_inverse_norm, entry);
        let candidates = &mut scratch.candidates;
        let results = &mut scratch.results;

        candidates.push(Reverse((
            ordered_float::OrderedFloat(entry_distance),
            entry,
        )));
        if admit(entry) {
            results.push((ordered_float::OrderedFloat(entry_distance), entry));
        }
        test_and_set(&mut guard, entry);

        while let Some(Reverse((candidate_distance, candidate))) = candidates.pop() {
            if let Some(&(farthest, _)) = results.peek() {
                if candidate_distance > farthest && results.len() >= ef {
                    break;
                }
            }
            if layer >= graph.layer_count(candidate) {
                continue;
            }
            let neighbors = graph.neighbors(candidate, layer);
            for &neighbor in neighbors.iter().take(2) {
                graph.prefetch_vector(neighbor);
            }
            for (index, &neighbor) in neighbors.iter().enumerate() {
                if index + 2 < neighbors.len() {
                    graph.prefetch_vector(neighbors[index + 2]);
                }
                if test_and_set(&mut guard, neighbor) {
                    continue;
                }
                let distance = slot_distance::<TIER>(graph, query, query_inverse_norm, neighbor);
                let farthest = results
                    .peek()
                    .map(|&(distance, _)| distance.0)
                    .unwrap_or(f32::MAX);
                if distance < farthest || results.len() < ef {
                    candidates.push(Reverse((ordered_float::OrderedFloat(distance), neighbor)));
                    if admit(neighbor) {
                        results.push((ordered_float::OrderedFloat(distance), neighbor));
                        if results.len() > ef {
                            results.pop();
                        }
                    }
                }
            }
        }

        drop(guard);
        let mut ordered: Vec<(f32, u32)> = results
            .drain()
            .map(|(distance, slot)| (distance.0, slot))
            .collect();
        ordered.sort_unstable_by(|left, right| left.0.partial_cmp(&right.0).unwrap());
        ordered
    })
}

/// Algorithm 4 diverse-neighbor selection on candidates that are ALREADY
/// sorted ascending by distance (e.g. direct output of [`beam`]).
fn select_diverse_sorted(
    graph: &impl GraphStorageRead,
    sorted_candidates: &[(f32, u32)],
    max_neighbors: usize,
) -> Vec<(f32, u32)> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            // SAFETY: AVX-512F is present; `select_diverse_sorted_avx512` enables it.
            return unsafe {
                select_diverse_sorted_avx512(graph, sorted_candidates, max_neighbors)
            };
        }
        if avx2_kernels_available() {
            // SAFETY: AVX2/FMA/F16C are present; `select_diverse_sorted_avx2` enables them.
            return unsafe { select_diverse_sorted_avx2(graph, sorted_candidates, max_neighbors) };
        }
    }
    select_diverse_sorted_impl::<SIMD_SCALAR>(graph, sorted_candidates, max_neighbors)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
unsafe fn select_diverse_sorted_avx512(
    graph: &impl GraphStorageRead,
    sorted_candidates: &[(f32, u32)],
    max_neighbors: usize,
) -> Vec<(f32, u32)> {
    select_diverse_sorted_impl::<SIMD_AVX512>(graph, sorted_candidates, max_neighbors)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn select_diverse_sorted_avx2(
    graph: &impl GraphStorageRead,
    sorted_candidates: &[(f32, u32)],
    max_neighbors: usize,
) -> Vec<(f32, u32)> {
    select_diverse_sorted_impl::<SIMD_AVX2>(graph, sorted_candidates, max_neighbors)
}

#[inline(always)]
fn select_diverse_sorted_impl<const TIER: u8>(
    graph: &impl GraphStorageRead,
    sorted_candidates: &[(f32, u32)],
    max_neighbors: usize,
) -> Vec<(f32, u32)> {
    with_beam_scratch(|scratch| {
        let mut kept: Vec<(f32, u32)> = Vec::with_capacity(max_neighbors);
        let vector = &mut scratch.decode_buf;
        for &(candidate_distance, candidate) in sorted_candidates {
            if kept.len() >= max_neighbors {
                break;
            }
            if kept.is_empty() {
                kept.push((candidate_distance, candidate));
                continue;
            }
            decode_vector_into(graph, candidate, vector);
            let inverse_norm = graph.inverse_norm(candidate);
            let diverse = kept.iter().all(|&(_, retained)| {
                slot_distance::<TIER>(graph, vector, inverse_norm, retained) >= candidate_distance
            });
            if diverse {
                kept.push((candidate_distance, candidate));
            }
        }
        kept
    })
}

/// Compute distances from `base` to `candidates`, sort ascending in place, and
/// return up to `max_neighbors` diverse neighbor slots using zero-alloc
/// thread-local scratch.
fn prune_backlinks(
    graph: &impl GraphStorageRead,
    base: u32,
    candidates: &[u32],
    max_neighbors: usize,
) -> Vec<u32> {
    #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
    {
        if avx512_kernels_available() {
            return unsafe { prune_backlinks_avx512(graph, base, candidates, max_neighbors) };
        }
        if avx2_kernels_available() {
            return unsafe { prune_backlinks_avx2(graph, base, candidates, max_neighbors) };
        }
    }
    prune_backlinks_impl::<SIMD_SCALAR>(graph, base, candidates, max_neighbors)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx512f")]
unsafe fn prune_backlinks_avx512(
    graph: &impl GraphStorageRead,
    base: u32,
    candidates: &[u32],
    max_neighbors: usize,
) -> Vec<u32> {
    prune_backlinks_impl::<SIMD_AVX512>(graph, base, candidates, max_neighbors)
}

#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
#[target_feature(enable = "avx2,fma,f16c")]
unsafe fn prune_backlinks_avx2(
    graph: &impl GraphStorageRead,
    base: u32,
    candidates: &[u32],
    max_neighbors: usize,
) -> Vec<u32> {
    prune_backlinks_impl::<SIMD_AVX2>(graph, base, candidates, max_neighbors)
}

#[inline(always)]
fn prune_backlinks_impl<const TIER: u8>(
    graph: &impl GraphStorageRead,
    base: u32,
    candidates: &[u32],
    max_neighbors: usize,
) -> Vec<u32> {
    with_beam_scratch(|scratch| {
        let vector = &mut scratch.decode_buf;
        let dists = &mut scratch.dist_buf;
        decode_vector_into(graph, base, vector);
        let base_inv = graph.inverse_norm(base);
        dists.clear();
        dists.extend(candidates.iter().map(|&neighbor| {
            (
                slot_distance::<TIER>(graph, vector, base_inv, neighbor),
                neighbor,
            )
        }));
        dists.sort_unstable_by(|left, right| left.0.partial_cmp(&right.0).unwrap());

        let mut kept: Vec<u32> = Vec::with_capacity(max_neighbors);
        for &(candidate_distance, candidate) in dists.iter() {
            if kept.len() >= max_neighbors {
                break;
            }
            if kept.is_empty() {
                kept.push(candidate);
                continue;
            }
            decode_vector_into(graph, candidate, vector);
            let inverse_norm = graph.inverse_norm(candidate);
            let diverse = kept.iter().all(|&retained| {
                slot_distance::<TIER>(graph, vector, inverse_norm, retained) >= candidate_distance
            });
            if diverse {
                kept.push(candidate);
            }
        }
        kept
    })
}

/// True when `slot` is the current slot for its external ID. A reused
/// external ID orphans its old slot: the orphan stays in the slab as
/// traversal-only topology and must never surface as a hit or be
/// persisted as graph metadata.
#[inline]
fn is_live_slot(graph: &impl GraphStorageRead, slot: u32) -> bool {
    graph.current_slot(graph.external_id(slot)) == Some(slot)
}

/// The live slot with the highest layer, preferring the stored entry
/// point when it is still live. This is the entry the graph should
/// advertise: after an external-ID reuse the stored `entry_slot` /
/// `entry_layer` pair can describe an orphan slot (or pair the current
/// identity with the orphan's layer), which persisted as a corrupt
/// header and resurfaced stale vectors.
fn highest_live_entry(graph: &impl GraphStorageRead) -> Option<(u32, usize)> {
    let slot_layer = |slot: u32| graph.layer_count(slot).saturating_sub(1);
    let mut best = graph
        .entry_slot()
        .filter(|&slot| is_live_slot(graph, slot))
        .map(|slot| (slot, slot_layer(slot)));
    for slot in 0..graph.node_count() as u32 {
        if !is_live_slot(graph, slot) {
            continue;
        }
        let layer = slot_layer(slot);
        if best.is_none_or(|(_, best_layer)| layer > best_layer) {
            best = Some((slot, layer));
        }
    }
    best
}

/// Feeds every byte read through it into a CRC32 hasher.
struct CrcReader<R> {
    inner: R,
    hasher: crc32fast::Hasher,
}

impl<R: Read> Read for CrcReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }
}

#[cfg(test)]
fn encode_graph_bytes(
    params: &HnswParams,
    graph: &impl GraphStorageRead,
) -> Result<(Vec<u8>, usize)> {
    encode_graph_to(params, graph, Vec::with_capacity(1024 * 1024))
}

/// Feeds every byte written through it into a CRC32 hasher.
struct CrcWriter<W> {
    inner: W,
    hasher: crc32fast::Hasher,
}

impl<W: Write> Write for CrcWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Counts the bytes written through it.
struct CountingWriter<W> {
    inner: W,
    count: u64,
}

impl<W> CountingWriter<W> {
    fn new(inner: W) -> Self {
        Self { inner, count: 0 }
    }
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Encode the graph into `out` and return it with the live node count.
///
/// This is the whole on-disk format; nothing proportional to the graph is held in memory. Saving a
/// graph used to build the whole file in a `Vec` that grew by doubling, so
/// every save — each flush, including the memory-pressure drain — added
/// one to two times the graph size to RSS (#2427: +1.0 GB for a 0.93 GB
/// graph). Writes go through a 1 MiB buffer and the CRC is computed over
/// the same stream.
fn encode_graph_to<W: Write>(
    params: &HnswParams,
    graph: &impl GraphStorageRead,
    out: W,
) -> Result<(W, usize)> {
    let mut buffer = std::io::BufWriter::with_capacity(
        1024 * 1024,
        CrcWriter {
            inner: out,
            hasher: crc32fast::Hasher::new(),
        },
    );
    buffer.write_all(HNSW_MAGIC).map_err(io_to_xerj)?;
    buffer
        .write_u32::<LittleEndian>(HNSW_FORMAT_VERSION)
        .map_err(io_to_xerj)?;
    buffer
        .write_u32::<LittleEndian>(params.m as u32)
        .map_err(io_to_xerj)?;
    buffer
        .write_u32::<LittleEndian>(params.ef_construction as u32)
        .map_err(io_to_xerj)?;
    buffer
        .write_u8(metric_to_u8(params.metric))
        .map_err(io_to_xerj)?;
    buffer
        .write_u32::<LittleEndian>(graph.dimension() as u32)
        .map_err(io_to_xerj)?;

    // Derive the entry header from live topology rather than trusting the
    // stored entry metadata: after an external-ID reuse the stored pair can
    // name an orphan slot or an inflated layer, and a reload would reject
    // or mis-descend the graph.
    let live_entry = highest_live_entry(graph);
    let entry_id = live_entry.map(|(slot, _)| graph.external_id(slot));
    buffer
        .write_u64::<LittleEndian>(entry_id.unwrap_or(u64::MAX))
        .map_err(io_to_xerj)?;
    buffer
        .write_u32::<LittleEndian>(live_entry.map_or(0, |(_, layer)| layer) as u32)
        .map_err(io_to_xerj)?;

    // Live slots only (a reused external ID orphans its old slot).
    let live: Vec<u32> = (0..graph.node_count() as u32)
        .filter(|&slot| is_live_slot(graph, slot))
        .collect();
    buffer
        .write_u32::<LittleEndian>(live.len() as u32)
        .map_err(io_to_xerj)?;
    for &slot in &live {
        buffer
            .write_u64::<LittleEndian>(graph.external_id(slot))
            .map_err(io_to_xerj)?;
        buffer
            .write_u32::<LittleEndian>(graph.layer_count(slot).saturating_sub(1) as u32)
            .map_err(io_to_xerj)?;
        for value in decode_vector(graph, slot) {
            buffer
                .write_f32::<LittleEndian>(value)
                .map_err(io_to_xerj)?;
        }
        for layer in 0..graph.layer_count(slot) {
            let neighbors = graph.neighbors(slot, layer);
            buffer
                .write_u32::<LittleEndian>(neighbors.len() as u32)
                .map_err(io_to_xerj)?;
            for &neighbor in neighbors {
                buffer
                    .write_u64::<LittleEndian>(graph.external_id(neighbor))
                    .map_err(io_to_xerj)?;
            }
        }
    }

    buffer
        .write_u32::<LittleEndian>(graph.tombstone_count() as u32)
        .map_err(io_to_xerj)?;
    for tombstone in graph.tombstone_ids() {
        buffer
            .write_u64::<LittleEndian>(tombstone)
            .map_err(io_to_xerj)?;
    }
    let CrcWriter { mut inner, hasher } = buffer
        .into_inner()
        .map_err(|e| io_to_xerj(e.into_error()))?;
    inner
        .write_u32::<LittleEndian>(hasher.finalize())
        .map_err(io_to_xerj)?;
    Ok((inner, live.len()))
}

// ─────────────────────────────────────────────────────────────────────────────
// HNSW index
// ─────────────────────────────────────────────────────────────────────────────

/// A thread-safe HNSW approximate nearest-neighbor index.
///
/// Soft deletes: deleting a doc removes its entry from the caller's id
/// maps but the node and its neighbour edges stay in the graph until
/// [`HnswIndex::compact`] rebuilds it from the live nodes (#2796).
/// Tombstoned nodes are skipped as results but still traversed.
/// Tombstones persist with the graph (format v2+).
pub struct HnswIndex {
    params: HnswParams,
    inner: RwLock<SlabGraphStorage>,
    /// Test probe: how many construction searches ran at once (#2427).
    #[cfg(test)]
    plan_probe: PlanProbe,
}

#[cfg(test)]
#[derive(Default)]
struct PlanProbe {
    in_flight: std::sync::atomic::AtomicUsize,
    max_in_flight: std::sync::atomic::AtomicUsize,
}

impl HnswIndex {
    /// Estimated heap bytes held by this graph (vectors, neighbour lists,
    /// id maps, tombstones). O(1); takes the read lock briefly. Reported as
    /// the `vector_graph` ingest-memory category (#2427).
    pub fn heap_bytes(&self) -> usize {
        self.inner.read().unwrap().heap_bytes(self.params.m)
    }

    /// Create a new empty index.
    pub fn new(params: HnswParams) -> Self {
        let inner = SlabGraphStorage::new(params.dim, params.metric);
        Self {
            params,
            inner: RwLock::new(inner),
            #[cfg(test)]
            plan_probe: PlanProbe::default(),
        }
    }

    /// Mark `id` as deleted. Search will skip the node and never
    /// return it as a hit. The node and its neighbour edges remain
    /// until [`Self::compact`] (#2796). Idempotent.
    pub fn mark_deleted(&self, id: u64) {
        let mut g = self.inner.write().unwrap();
        if let Some(&slot) = g.slot_of.get(&id) {
            g.tomb[slot as usize] = true;
        }
        g.tomb_ids.insert(id);
        if let Some(journal) = g.journal.as_mut() {
            journal.flagged.push(id);
        }
    }

    /// Reverse of `mark_deleted` — used in tests and on un-delete /
    /// reindex paths.
    pub fn unmark_deleted(&self, id: u64) {
        let mut g = self.inner.write().unwrap();
        if let Some(&slot) = g.slot_of.get(&id) {
            g.tomb[slot as usize] = false;
        }
        g.tomb_ids.remove(&id);
        if let Some(journal) = g.journal.as_mut() {
            journal.flagged.push(id);
        }
    }

    /// True if `id` has been tombstoned via `mark_deleted`.
    pub fn is_deleted(&self, id: u64) -> bool {
        self.inner
            .read()
            .unwrap()
            .read_view()
            .contains_tombstone_id(id)
    }

    /// Number of tombstones currently held. Operators can monitor
    /// this to decide when to schedule a compaction.
    pub fn tombstone_count(&self) -> usize {
        self.inner.read().unwrap().read_view().tombstone_count()
    }

    /// `(live, dead)` node counts (#2796). A node is dead when it is
    /// tombstoned or was superseded by a later insert under the same id;
    /// dead nodes keep their vector and edges in memory and in the saved
    /// graph until [`Self::compact`] drops them. O(live).
    pub fn live_and_dead_counts(&self) -> (usize, usize) {
        let g = self.inner.read().unwrap();
        let live = g
            .slot_of
            .values()
            .filter(|&&slot| !g.tomb[slot as usize])
            .count();
        (live, g.ids.len() - live)
    }

    /// Rebuild the graph from its live nodes only, dropping every
    /// tombstoned or superseded node and the tombstone list (#2796).
    ///
    /// External ids and vectors are unchanged, so callers' id maps stay
    /// valid. The rebuild runs without holding the graph lock, planning
    /// inserts in parallel on the caller's rayon pool; searches and
    /// inserts continue against the old graph meanwhile. Mutations made
    /// during the rebuild are journaled and replayed onto the new graph,
    /// in unlocked rounds until at most `COMPACT_FINAL_ROUND_MAX` remain,
    /// and the final round and the swap happen under the write lock.
    ///
    /// Peak memory is the old graph plus the new one (live nodes only).
    /// Returns `Ok(None)` without changing anything when another
    /// compaction is running, or when writes outpace the catch-up rounds.
    /// Tombstones of dropped nodes are forgotten: re-inserting such an id
    /// later makes it live, as on a graph that never held it.
    pub fn compact(&self) -> Result<Option<CompactStats>> {
        let Some((nodes_before, items)) = self.compact_begin() else {
            return Ok(None);
        };
        let fresh = HnswIndex::new(self.params.clone());
        let outcome = self.compact_into(&fresh, items, nodes_before);
        if !matches!(outcome, Ok(Some(_))) {
            self.inner.write().unwrap().journal = None;
        }
        outcome
    }

    /// Start journaling and snapshot the live nodes in slot order.
    /// `None` when a compaction is already running.
    fn compact_begin(&self) -> Option<(usize, Vec<IdVector>)> {
        {
            let mut g = self.inner.write().unwrap();
            if g.journal.is_some() {
                return None;
            }
            g.journal = Some(CompactionJournal::default());
        }
        // Journaling is on before the snapshot, so a write landing between
        // the two is replayed (at worst twice, which leaves a dead node).
        let g = self.inner.read().unwrap();
        let view = g.read_view();
        let items = (0..view.node_count() as u32)
            .filter(|&slot| is_live_slot(&view, slot) && !view.tombstoned(slot))
            .map(|slot| (view.external_id(slot), decode_vector(&view, slot)))
            .collect();
        Some((view.node_count(), items))
    }

    fn compact_into(
        &self,
        fresh: &HnswIndex,
        items: Vec<IdVector>,
        nodes_before: usize,
    ) -> Result<Option<CompactStats>> {
        fresh.insert_batch(items)?;
        for _ in 0..=COMPACT_MAX_CATCH_UP_ROUNDS {
            let journal = {
                let mut g = self.inner.write().unwrap();
                let pending = g.journal.as_ref().map_or(0, CompactionJournal::len);
                if pending <= COMPACT_FINAL_ROUND_MAX {
                    // Final round: serial inserts only. A rayon wait here
                    // could steal a job that needs this graph's lock.
                    let journal = g.journal.take().unwrap_or_default();
                    for replay in CompactionReplay::collect(&g, &journal) {
                        fresh.apply_replay(replay, false)?;
                    }
                    let mut slab = std::mem::replace(
                        &mut *fresh.inner.write().unwrap(),
                        SlabGraphStorage::new(self.params.dim, self.params.metric),
                    );
                    slab.slab_epoch = g.slab_epoch.wrapping_add(1);
                    let nodes_after = slab.ids.len();
                    let old = std::mem::replace(&mut *g, slab);
                    drop(g);
                    drop(old);
                    debug!(nodes_before, nodes_after, "HNSW graph compacted");
                    return Ok(Some(CompactStats {
                        nodes_before,
                        nodes_after,
                    }));
                }
                std::mem::take(g.journal.as_mut().expect("journal checked above"))
            };
            let replays = {
                let g = self.inner.read().unwrap();
                CompactionReplay::collect(&g, &journal)
            };
            let (with_vectors, flags_only): (Vec<_>, Vec<_>) =
                replays.into_iter().partition(|r| r.vector.is_some());
            fresh.insert_batch(
                with_vectors
                    .iter()
                    .map(|r| (r.id, r.vector.clone().expect("partitioned on vector")))
                    .collect(),
            )?;
            for replay in with_vectors.into_iter().chain(flags_only) {
                fresh.apply_replay(replay, true)?;
            }
        }
        Ok(None)
    }

    /// Bring one journaled id up to date on a graph being rebuilt by
    /// [`Self::compact`]. `inserted` says the vector is already in.
    fn apply_replay(&self, replay: CompactionReplay, inserted: bool) -> Result<()> {
        if let Some(vector) = replay.vector.filter(|_| !inserted) {
            self.insert(replay.id, vector)?;
        }
        if replay.deleted {
            self.mark_deleted(replay.id);
        } else {
            self.unmark_deleted(replay.id);
        }
        Ok(())
    }

    /// True when node `id` exists and stores exactly what `v` encodes to
    /// (bit-exact compare of the half-precision codes and scale). Used by the stale-graph rebuild (RC4 W2 item 17) to skip
    /// re-inserting docs whose graph vector already matches the document
    /// source, making a rebuild pass O(N·dim) compares + O(changed·log N)
    /// inserts instead of a full O(N·log N) reconstruction.
    pub fn vector_matches(&self, id: u64, v: &[f32]) -> bool {
        let g = self.inner.read().unwrap();
        let graph = g.read_view();
        match graph.current_slot(id) {
            Some(slot) => g.vectors.matches(slot, v),
            None => false,
        }
    }

    pub fn params(&self) -> &HnswParams {
        &self.params
    }

    /// Number of indexed vectors.
    pub fn len(&self) -> usize {
        self.inner.read().unwrap().read_view().node_count()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    // ── Level selection ───────────────────────────────────────────────────

    fn random_level(&self) -> usize {
        let mut rng = rand::thread_rng();
        let ml = 1.0 / (self.params.m as f64).ln();
        let level = (-rng.gen::<f64>().ln() * ml) as usize;
        level.min(16) // cap at 16 layers
    }

    // ── Core HNSW algorithm ───────────────────────────────────────────────

    /// Insert a single vector with the given ID.
    ///
    /// # Panics
    /// Does not panic — returns `Err` if the vector dimension doesn't match.
    pub fn insert(&self, id: u64, vector: Vec<f32>) -> Result<()> {
        self.insert_at_level(id, vector, self.random_level())
    }

    fn insert_at_level(&self, id: u64, vector: Vec<f32>, node_level: usize) -> Result<()> {
        self.check_dim(&vector)?;
        let plan = self.plan_insert(id, vector, node_level);
        self.commit_planned(plan);
        Ok(())
    }

    fn check_dim(&self, vector: &[f32]) -> Result<()> {
        if vector.len() != self.params.dim {
            return Err(XerjError::invalid_mapping(format!(
                "HNSW insert: vector dim {} != index dim {}",
                vector.len(),
                self.params.dim
            )));
        }
        Ok(())
    }

    /// Phase 1 of an insert (#2427): the construction search — greedy
    /// descent, the `ef_construction` beam on every linked layer and the
    /// diverse-neighbour selection — runs under the SHARED read lock and
    /// touches nothing. This is where nearly all insert CPU goes, so plans
    /// for different vectors can be computed concurrently.
    fn plan_insert(&self, id: u64, vector: Vec<f32>, level: usize) -> PlannedInsert {
        let encoded = encode_vector(&vector, self.params.metric);
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            let now = self.plan_probe.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            self.plan_probe
                .max_in_flight
                .fetch_max(now, Ordering::SeqCst);
        }
        let g = self.inner.read().unwrap();
        let links = g.plan_links(&vector, level, self.params.m, self.params.ef_construction);
        #[cfg(test)]
        self.plan_probe
            .in_flight
            .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
        PlannedInsert {
            id,
            vector,
            encoded,
            level,
            nodes: g.ids.len(),
            entry: g.entry_slot.map(|slot| (slot, g.entry_layer)),
            links,
        }
    }

    /// Phase 2 of an insert: allocate the slot and wire the planned links
    /// and back-links under the exclusive write lock. All graph mutation
    /// stays serial, so neighbour lists never race. A plan searched on a
    /// graph that has since grown by more than `nodes / PLAN_STALENESS_DIVISOR`
    /// (or whose entry point moved above the plan's top layer) is searched
    /// again here, so a stale snapshot can never cost link quality beyond
    /// what a bounded number of concurrent in-flight inserts would.
    fn commit_planned(&self, plan: PlannedInsert) {
        let m = self.params.m;
        let ef = self.params.ef_construction;
        let PlannedInsert {
            id,
            vector,
            encoded,
            level,
            nodes,
            entry,
            links,
        } = plan;

        let mut g = self.inner.write().unwrap();
        if let Some(journal) = g.journal.as_mut() {
            journal.inserted.push(id);
        }
        let current_entry = g.entry_slot.map(|slot| (slot, g.entry_layer));
        let grown = g.ids.len().saturating_sub(nodes);
        let entry_rose =
            current_entry != entry && entry.is_none_or(|(_, planned_layer)| level > planned_layer);
        let links = if links.is_none() || entry_rose || grown > nodes / PLAN_STALENESS_DIVISOR {
            g.plan_links(&vector, level, m, ef)
        } else {
            links
        };

        let reuses_entry_identity = g
            .entry_slot
            .is_some_and(|entry| g.ids[entry as usize] == id);

        // The new slot has no in-edges yet, and the plan was searched without
        // it, so allocating it now cannot perturb the planned links — and it
        // means the back-link re-selection below can score the new node like
        // any other neighbor (the pre-slab code dropped the fresh back-link
        // on the floor here, disconnecting the graph: layer-0 BFS from the
        // entry reached 34 of 50k nodes and recall@10 was 0.000).
        let slot = g.alloc_slot_encoded(id, &encoded, level, m);

        // Handle first insertion.
        let Some(links) = links else {
            g.entry_slot = Some(slot);
            g.entry_layer = level;
            debug!("HNSW: first node id={id} level={level}");
            return;
        };

        for (layer, selected) in links.iter().enumerate().rev() {
            let m_layer = if layer == 0 { 2 * m } else { m };
            // Connect new node → selected.
            g.neighbors[slot as usize][layer] = selected.iter().map(|&(_, s)| s).collect();

            // Back-links: add new node to each selected neighbor, and
            // re-select when a neighbor exceeds its link budget.
            for &(_, sel) in selected {
                g.neighbors[sel as usize][layer].push(slot);
                if g.neighbors[sel as usize][layer].len() > m_layer {
                    let pruned = prune_backlinks(
                        &g.read_view(),
                        sel,
                        &g.neighbors[sel as usize][layer],
                        m_layer,
                    );
                    g.neighbors[sel as usize][layer] = pruned;
                }
            }
        }

        // Update entry point if the new node reached a higher layer.
        if reuses_entry_identity {
            let (entry, layer) = highest_live_entry(&g.read_view()).unwrap_or((slot, level));
            g.entry_slot = Some(entry);
            g.entry_layer = layer;
        } else if level > g.entry_layer {
            g.entry_slot = Some(slot);
            g.entry_layer = level;
        }

        trace!("HNSW: inserted id={id} level={level}");
    }

    /// Commit a planned wave with 3-phase lock-free parallel backlink pruning:
    ///
    /// - **Phase A (single write lock):** allocate every wave slot from its
    ///   pre-encoded vector, wire forward links and non-full back-links
    ///   directly, and collect deduplicated overflowed `(sel, layer)` back-link
    ///   candidates without exceeding `m_layer` in the live graph.
    /// - **Phase B (parallel Rayon, no lock held across join):** each worker
    ///   chunk acquires a short shared read lock and computes Algorithm 4
    ///   diversity pruning for its disjoint `(sel, layer)` entries.
    /// - **Phase C (single write lock):** install the pruned neighbor lists;
    ///   if a concurrent writer modified a specific `(sel, layer)` between
    ///   Phase A and Phase C, merge the new backlinks and re-prune that node
    ///   serially.
    fn commit_wave(&self, plans: Vec<PlannedInsert>) {
        use rayon::prelude::*;

        if plans.len() <= 1 {
            for plan in plans {
                self.commit_planned(plan);
            }
            return;
        }

        let m = self.params.m;
        let ef = self.params.ef_construction;
        let mut pending_prunes: HashMap<(u32, usize), (Vec<u32>, Vec<u32>)> =
            HashMap::with_capacity(plans.len() * 8);
        let epoch: u64;

        // Phase A: allocate slots, wire forward links + non-full backlinks,
        // and stage overflowed backlink sets under one write lock.
        {
            let mut g = self.inner.write().unwrap();
            epoch = g.slab_epoch;
            for plan in plans {
                let PlannedInsert {
                    id,
                    vector,
                    encoded,
                    level,
                    nodes,
                    entry,
                    links,
                } = plan;

                if let Some(journal) = g.journal.as_mut() {
                    journal.inserted.push(id);
                }
                let current_entry = g.entry_slot.map(|slot| (slot, g.entry_layer));
                let grown = g.ids.len().saturating_sub(nodes);
                let entry_rose = current_entry != entry
                    && entry.is_none_or(|(_, planned_layer)| level > planned_layer);
                let links =
                    if links.is_none() || entry_rose || grown > nodes / PLAN_STALENESS_DIVISOR {
                        g.plan_links(&vector, level, m, ef)
                    } else {
                        links
                    };

                let reuses_entry_identity = g
                    .entry_slot
                    .is_some_and(|entry| g.ids[entry as usize] == id);
                let slot = g.alloc_slot_encoded(id, &encoded, level, m);

                let Some(links) = links else {
                    g.entry_slot = Some(slot);
                    g.entry_layer = level;
                    debug!("HNSW: first node id={id} level={level}");
                    continue;
                };

                for (layer, selected) in links.iter().enumerate().rev() {
                    let m_layer = if layer == 0 { 2 * m } else { m };
                    g.neighbors[slot as usize][layer] = selected.iter().map(|&(_, s)| s).collect();

                    for &(_, sel) in selected {
                        if let Some((_, added)) = pending_prunes.get_mut(&(sel, layer)) {
                            added.push(slot);
                        } else if g.neighbors[sel as usize][layer].len() < m_layer {
                            g.neighbors[sel as usize][layer].push(slot);
                        } else {
                            let orig = g.neighbors[sel as usize][layer].clone();
                            pending_prunes.insert((sel, layer), (orig, vec![slot]));
                        }
                    }
                }

                if reuses_entry_identity {
                    let (entry, layer) =
                        highest_live_entry(&g.read_view()).unwrap_or((slot, level));
                    g.entry_slot = Some(entry);
                    g.entry_layer = layer;
                } else if level > g.entry_layer {
                    g.entry_slot = Some(slot);
                    g.entry_layer = level;
                }
            }
        }

        if pending_prunes.is_empty() {
            return;
        }

        // Phase B: compute Algorithm 4 diversity prunes in parallel without
        // holding any lock across a Rayon join.
        let prune_jobs: Vec<((u32, usize), Vec<u32>, Vec<u32>)> = pending_prunes
            .into_iter()
            .map(|(key, (orig, added))| (key, orig, added))
            .collect();

        let prune_one = |view: &SlabGraphRead<'_>,
                         sel: u32,
                         layer: usize,
                         orig: &[u32],
                         added: &[u32],
                         combined: &mut Vec<u32>|
         -> Vec<u32> {
            let m_layer = if layer == 0 { 2 * m } else { m };
            combined.clear();
            combined.extend_from_slice(orig);
            combined.extend_from_slice(added);
            prune_backlinks(view, sel, combined, m_layer)
        };

        let pruned_results: Vec<((u32, usize), Vec<u32>, Vec<u32>, Vec<u32>)> = if prune_jobs.len()
            <= 8
        {
            let g = self.inner.read().unwrap();
            if g.slab_epoch != epoch {
                return;
            }
            let view = g.read_view();
            let mut combined = Vec::with_capacity(2 * m + 8);
            prune_jobs
                .into_iter()
                .map(|((sel, layer), orig, added)| {
                    let pruned = prune_one(&view, sel, layer, &orig, &added, &mut combined);
                    ((sel, layer), orig, added, pruned)
                })
                .collect()
        } else {
            const CHUNK: usize = 16;
            prune_jobs
                .into_par_iter()
                .chunks(CHUNK)
                .flat_map_iter(|chunk| {
                    let g = self.inner.read().unwrap();
                    if g.slab_epoch != epoch {
                        return Vec::new();
                    }
                    let view = g.read_view();
                    let mut combined = Vec::with_capacity(2 * m + 8);
                    chunk
                        .into_iter()
                        .map(|((sel, layer), orig, added)| {
                            let pruned = prune_one(&view, sel, layer, &orig, &added, &mut combined);
                            ((sel, layer), orig, added, pruned)
                        })
                        .collect::<Vec<_>>()
                })
                .collect()
        };

        // Phase C: install pruned neighbor lists under one short write lock.
        let mut g = self.inner.write().unwrap();
        if g.slab_epoch != epoch {
            return;
        }
        for ((sel, layer), orig, added, pruned) in pruned_results {
            let m_layer = if layer == 0 { 2 * m } else { m };
            if g.neighbors[sel as usize][layer] == orig {
                g.neighbors[sel as usize][layer] = pruned;
            } else {
                // Another concurrent writer modified this node's neighbor list
                // between Phase A and Phase C; merge our backlinks and re-prune.
                let list = &mut g.neighbors[sel as usize][layer];
                for &slot in &added {
                    if !list.contains(&slot) {
                        list.push(slot);
                    }
                }
                if list.len() > m_layer {
                    let repruned = prune_backlinks(
                        &g.read_view(),
                        sel,
                        &g.neighbors[sel as usize][layer],
                        m_layer,
                    );
                    g.neighbors[sel as usize][layer] = repruned;
                }
            }
        }
    }

    /// K-nearest neighbor search.
    ///
    /// Returns up to `k` `(id, distance)` pairs sorted by distance ascending.
    pub fn search(&self, query: &[f32], k: usize, ef: usize) -> Result<Vec<(u64, f32)>> {
        self.search_filtered(query, k, ef, &|_| true)
    }

    /// KNN search with a filter predicate applied during graph traversal.
    ///
    /// `filter(id)` returns `true` if the document with that ID should be
    /// included in results. The filter is pushed into the beam search to avoid
    /// retrieving far more candidates than necessary.
    pub fn search_filtered(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        filter: &dyn Fn(u64) -> bool,
    ) -> Result<Vec<(u64, f32)>> {
        Ok(self
            .search_bounded(query, k, ef, filter)?
            .into_iter()
            .take(k)
            .map(|(id, distance, _)| (id, distance))
            .collect())
    }

    /// Candidates for a caller that rescores exactly and keeps the best `k`.
    ///
    /// Graph distances are computed against half-precision vectors (#2427),
    /// so the graph's own top-`k` can differ from the exact top-`k` among
    /// near-ties. This returns the graph top-`k` plus every other admitted
    /// beam candidate whose distance error bound means it could still beat
    /// the `k`-th: `distance − bound <= kth(distance + bound)`. Rescoring
    /// these exactly and truncating to `k` gives the same answer exact
    /// storage would for the candidates the beam reached. Sorted by graph
    /// distance ascending; usually only a few longer than `k`.
    pub fn search_rescore_candidates(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> Result<Vec<(u64, f32)>> {
        let candidates = self.search_bounded(query, k, ef, &|_| true)?;
        if candidates.len() <= k || k == 0 {
            return Ok(candidates
                .into_iter()
                .map(|(id, distance, _)| (id, distance))
                .collect());
        }
        let mut uppers: Vec<f32> = candidates
            .iter()
            .map(|&(_, distance, bound)| distance + bound)
            .collect();
        let (_, kth, _) = uppers.select_nth_unstable_by(k - 1, |a, b| a.total_cmp(b));
        let kth = *kth;
        Ok(candidates
            .into_iter()
            .enumerate()
            .filter(|&(rank, (_, distance, bound))| rank < k || distance - bound <= kth)
            .map(|(_, (id, distance, _))| (id, distance))
            .collect())
    }

    /// Beam search returning every admitted candidate (up to `ef.max(k)`),
    /// sorted by graph distance, with each one's distance error bound.
    fn search_bounded(
        &self,
        query: &[f32],
        k: usize,
        ef: usize,
        filter: &dyn Fn(u64) -> bool,
    ) -> Result<Vec<(u64, f32, f32)>> {
        if query.len() != self.params.dim {
            return Err(XerjError::invalid_query(format!(
                "HNSW search: query dim {} != index dim {}",
                query.len(),
                self.params.dim
            )));
        }

        let g = self.inner.read().unwrap();
        let graph = g.read_view();
        let ep_slot = match graph.entry_slot() {
            Some(s) => s,
            None => return Ok(vec![]),
        };
        let q_inv = query_inverse(&graph, query);

        // Greedy descent from the top layer to layer 1.
        let mut curr_ep = ep_slot;
        for layer in (1..=graph.entry_layer()).rev() {
            curr_ep = greedy_layer(&graph, query, q_inv, curr_ep, layer).0;
        }

        // Beam search at layer 0. Tombstoned slots are kept as *traversal*
        // candidates (otherwise we lose access to their neighbours and
        // recall collapses) but excluded from the result set. The whole
        // search runs under one read guard, so it sees a consistent
        // tombstone set even if mark_deleted runs mid-query.
        let admit = |slot: u32| {
            is_live_slot(&graph, slot) && !graph.tombstoned(slot) && filter(graph.external_id(slot))
        };
        let candidates = beam(&graph, query, q_inv, curr_ep, ef.max(k), 0, &admit);

        let query_norm = query.iter().map(|value| value * value).sum::<f32>().sqrt();
        Ok(candidates
            .into_iter()
            .filter(|&(_, s)| admit(s))
            .map(|(dist, slot)| {
                let bound = distance_error_bound(
                    graph.metric(),
                    dist,
                    query_norm,
                    g.vectors.error(slot),
                    graph.inverse_norm(slot),
                );
                (graph.external_id(slot), dist, bound)
            })
            .collect())
    }

    /// Insert a batch of `(id, vector)` items.
    ///
    /// The batch goes in waves (#2427). Each wave's construction searches
    /// ([`plan_insert`](Self::plan_insert), read-only) run in parallel on
    /// the caller's rayon pool against the same graph snapshot; the plans
    /// are then committed one by one under the write lock, so every
    /// neighbour-list mutation stays serial and the graph stays consistent.
    /// A wave is at most `len / PLAN_STALENESS_DIVISOR` items (capped at
    /// `MAX_PLAN_WAVE`, at least one), so an item never misses more than
    /// that fraction of the graph as candidate neighbours — on a small
    /// graph the waves are single items and insertion is exactly serial.
    ///
    /// Items are validated in order (dimension check); on a mismatch the
    /// items before it are inserted and `Err` is returned (this API is not
    /// transactional).
    pub fn insert_batch(&self, items: Vec<(u64, Vec<f32>)>) -> Result<()> {
        use rayon::prelude::*;

        let mut items = items;
        let invalid = items
            .iter()
            .position(|(_, vector)| vector.len() != self.params.dim);
        let error = invalid.map(|at| self.check_dim(&items[at].1).unwrap_err());
        if let Some(at) = invalid {
            items.truncate(at);
        }

        let mut pending = items
            .into_iter()
            .map(|(id, vector)| (id, vector, self.random_level()))
            .peekable();
        while pending.peek().is_some() {
            let wave_len = (self.len() / PLAN_STALENESS_DIVISOR).clamp(1, MAX_PLAN_WAVE);
            let wave: Vec<(u64, Vec<f32>, usize)> = pending.by_ref().take(wave_len).collect();
            let plans: Vec<PlannedInsert> = if wave.len() == 1 {
                wave.into_iter()
                    .map(|(id, vector, level)| self.plan_insert(id, vector, level))
                    .collect()
            } else {
                wave.into_par_iter()
                    .map(|(id, vector, level)| self.plan_insert(id, vector, level))
                    .collect()
            };
            self.commit_wave(plans);
        }
        match error {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    // ── Persistence ──────────────────────────────────────────────────────
    //
    // Wire format (little-endian, single file, written atomically via
    // tmp + rename):
    //
    //   magic:        8 bytes  = "XHNS0001"
    //   format_ver:   u32      = HNSW_FORMAT_VERSION
    //   m:            u32
    //   ef_construction:u32
    //   metric:       u8       = DistanceMetric repr (0=cosine,1=l2,2=dot)
    //   dim:          u32
    //   entry_point:  u64      = entry node id (u64::MAX = no entry)
    //   entry_layer:  u32
    //   num_nodes:    u32
    //   for each node:
    //     id:          u64
    //     max_layer:   u32   (so neighbours.len() = max_layer + 1)
    //     vector:      f32 × dim
    //     for layer 0..=max_layer:
    //       num_neigh: u32
    //       neigh_ids: u64 × num_neigh
    //   [v2] tombstones: u32 num + u64 × num
    //   crc32c:       u32   (over all preceding bytes)
    //
    // Pre-v0.6.2 the graph was rebuilt on every restart by replaying
    // every vector from the WAL — O(N log N) startup cost on a 10 M-
    // vector index. With save_to / load_from that startup cost
    // becomes O(file size / disk bw) and the graph is byte-identical
    // to what was running pre-restart.

    /// Atomically **and durably** write the graph to `path` (temp file +
    /// fsync + rename + parent-dir fsync via `xerj_common::fsio`), so a
    /// crash or power loss during save leaves either the old file or the
    /// complete new file (caller falls back to WAL replay when absent).
    pub fn save_to(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(io_to_xerj)?;
        }
        // Atomic + durable publish (RC4 W2 item 19). The previous
        // fs::write + rename left both the file bytes and the directory
        // entry in the volatile page cache: a power loss shortly after a
        // flush could leave a truncated/empty graph.bin (CRC-rejected at
        // the next open) or no file at all — and because the id-map/graph
        // pair then fails to load or fails its freshness stamp, every kNN
        // after recovery silently degraded to permanent-stale/brute.
        // write_file_durable_streaming fsyncs the temp file, renames, then fsyncs
        // the parent directory so the rename itself survives power loss.
        // Stream straight into the temp file (#2427): the read lock is held
        // while the bytes go to the page cache, and released before fsync.
        let mut written = (0u64, 0usize);
        xerj_common::fsio::write_file_durable_streaming(path, |file| {
            let g = self.inner.read().unwrap();
            let (mut out, node_count) =
                encode_graph_to(&self.params, &g.read_view(), CountingWriter::new(file))
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
            drop(g);
            out.flush()?;
            written = (out.count, node_count);
            Ok(())
        })
        .map_err(io_to_xerj)?;
        let (bytes, node_count) = written;

        debug!(
            path = %path.display(),
            bytes,
            nodes = node_count,
            "HNSW graph persisted"
        );
        Ok(())
    }

    /// Read a graph back from disk. Validates magic + version + CRC.
    /// Returns `Err(...)` on any inconsistency so the caller can fall
    /// back to WAL replay rather than silently load a corrupt graph.
    pub fn load_from(path: &Path) -> Result<Self> {
        // Stream the file instead of reading it whole (#2427): the old
        // `fs::read` held a copy of the graph file next to the graph being
        // built, ~1 GB extra at startup for a 0.93 GB graph. The CRC is
        // computed while parsing and checked before the graph is returned,
        // and every allocation sized by a file field is capped by the bytes
        // actually left, so a corrupt count fails as a short read instead of
        // a huge allocation.
        let file = std::fs::File::open(path).map_err(io_to_xerj)?;
        let file_len = file.metadata().map_err(io_to_xerj)?.len();
        if file_len < (HNSW_MAGIC.len() + 4 + 4) as u64 {
            return Err(corrupt("file too small"));
        }
        let payload_len = file_len - 4;
        let mut cur = CrcReader {
            inner: std::io::BufReader::with_capacity(1024 * 1024, file).take(payload_len),
            hasher: crc32fast::Hasher::new(),
        };
        let budget = |c: &CrcReader<std::io::Take<std::io::BufReader<std::fs::File>>>| {
            c.inner.limit() as usize
        };
        let mut magic = [0u8; 8];
        cur.read_exact(&mut magic).map_err(io_to_xerj)?;
        if &magic != HNSW_MAGIC {
            return Err(corrupt(&format!(
                "bad magic: expected {HNSW_MAGIC:?}, got {magic:?}"
            )));
        }
        let format_ver = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)?;
        if !(1..=HNSW_FORMAT_VERSION).contains(&format_ver) {
            return Err(corrupt(&format!(
                "unsupported format version {format_ver}, this build supports 1..={HNSW_FORMAT_VERSION}"
            )));
        }

        let m = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
        let ef_construction = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
        let metric = u8_to_metric(cur.read_u8().map_err(io_to_xerj)?)?;
        let dim = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
        let ep_raw = cur.read_u64::<LittleEndian>().map_err(io_to_xerj)?;
        let entry_layer = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
        let num_nodes = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;

        let params = HnswParams {
            m,
            ef_construction,
            metric,
            dim,
        };

        // Pass 1: read raw nodes (neighbors keyed by external id).
        let mut g = SlabGraphStorage::new(dim, metric);
        if dim.saturating_mul(4) > budget(&cur) {
            return Err(corrupt(&format!("dimension {dim} exceeds file size")));
        }
        // A node is at least id + layer + vector + one neighbour count.
        let min_node = 8 + 4 + dim * 4 + 4;
        let mut raw_neighbors: Vec<Vec<Vec<u64>>> =
            Vec::with_capacity(num_nodes.min(budget(&cur) / min_node));
        for _ in 0..num_nodes {
            let id = cur.read_u64::<LittleEndian>().map_err(io_to_xerj)?;
            let max_layer = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
            let mut vector = vec![0f32; dim];
            cur.read_f32_into::<LittleEndian>(&mut vector)
                .map_err(io_to_xerj)?;
            if max_layer >= budget(&cur) / 4 {
                return Err(corrupt(&format!(
                    "node {id}: layer {max_layer} exceeds file size"
                )));
            }
            let mut neighbors: Vec<Vec<u64>> = Vec::with_capacity(max_layer + 1);
            for _ in 0..=max_layer {
                let nn = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
                if nn > budget(&cur) / 8 {
                    return Err(corrupt(&format!(
                        "node {id}: {nn} neighbours exceed file size"
                    )));
                }
                let mut layer = vec![0u64; nn];
                cur.read_u64_into::<LittleEndian>(&mut layer)
                    .map_err(io_to_xerj)?;
                neighbors.push(layer);
            }
            g.alloc_slot(id, vector, max_layer, m);
            raw_neighbors.push(neighbors);
        }

        // Pass 2: map neighbor external ids → slots (ids referencing
        // unknown nodes are dropped, mirroring the old map's `get` skips).
        for (slot, layers) in raw_neighbors.into_iter().enumerate() {
            let converted: Vec<Vec<u32>> = layers
                .into_iter()
                .map(|layer| {
                    layer
                        .into_iter()
                        .filter_map(|nid| g.slot_of.get(&nid).copied())
                        .collect()
                })
                .collect();
            g.neighbors[slot] = converted;
        }

        g.entry_slot = if ep_raw == u64::MAX {
            None
        } else {
            match g.slot_of.get(&ep_raw).copied() {
                Some(s) => Some(s),
                None => return Err(corrupt("entry point references unknown node id")),
            }
        };
        g.entry_layer = entry_layer;

        // v2+: read trailing tombstone block. v1 files have no
        // tombstones and we treat the set as empty.
        if format_ver >= 2 {
            let num_t = cur.read_u32::<LittleEndian>().map_err(io_to_xerj)? as usize;
            for _ in 0..num_t {
                let t = cur.read_u64::<LittleEndian>().map_err(io_to_xerj)?;
                if let Some(&slot) = g.slot_of.get(&t) {
                    g.tomb[slot as usize] = true;
                }
                g.tomb_ids.insert(t);
            }
        }

        // The CRC covers the whole payload, including any bytes this
        // version does not parse; hash the rest, then compare.
        std::io::copy(&mut cur, &mut std::io::sink()).map_err(io_to_xerj)?;
        let CrcReader { inner, hasher } = cur;
        let computed_crc = hasher.finalize();
        let stored_crc = inner
            .into_inner()
            .read_u32::<LittleEndian>()
            .map_err(io_to_xerj)?;
        if stored_crc != computed_crc {
            return Err(corrupt(&format!(
                "CRC mismatch: stored={stored_crc:#x} computed={computed_crc:#x}"
            )));
        }

        Ok(Self {
            params,
            inner: RwLock::new(g),
            #[cfg(test)]
            plan_probe: PlanProbe::default(),
        })
    }

    // ── Debug / diagnostic hooks (dev tooling only) ──────────────────────

    /// Run the layer-0 beam search from an explicit entry node (bypassing
    /// the hierarchy descent). Lets a probe distinguish "descent lands in
    /// the wrong region" from "layer-0 beam cannot navigate".
    pub fn debug_search_from(
        &self,
        entry: u64,
        query: &[f32],
        k: usize,
        ef: usize,
    ) -> Vec<(u64, f32)> {
        let g = self.inner.read().unwrap();
        let graph = g.read_view();
        let entry_slot = match graph.current_slot(entry) {
            Some(slot) => slot,
            None => return vec![],
        };
        let q_inv = query_inverse(&graph, query);
        let admit = |slot: u32| !graph.tombstoned(slot);
        let candidates = beam(&graph, query, q_inv, entry_slot, ef.max(k), 0, &admit);
        candidates
            .into_iter()
            .take(k)
            .map(|(dist, slot)| (graph.external_id(slot), dist))
            .collect()
    }

    /// The layer-0 start node the hierarchy descent chooses for `query`,
    /// plus its distance.
    pub fn debug_descent(&self, query: &[f32]) -> Option<(u64, f32)> {
        let g = self.inner.read().unwrap();
        let graph = g.read_view();
        let ep = graph.entry_slot()?;
        let q_inv = query_inverse(&graph, query);
        let mut curr = ep;
        let mut curr_dist = slot_distance::<SIMD_SCALAR>(&graph, query, q_inv, curr);
        for layer in (1..=graph.entry_layer()).rev() {
            let (s, d) = greedy_layer(&graph, query, q_inv, curr, layer);
            curr = s;
            curr_dist = d;
        }
        Some((graph.external_id(curr), curr_dist))
    }

    /// Graph structure summary: (entry_point, entry_layer, level histogram,
    /// layer-0 out-degree histogram, layer-0 BFS reachable-node count from
    /// the entry point).
    #[allow(clippy::type_complexity)]
    pub fn debug_structure(
        &self,
    ) -> (
        Option<u64>,
        usize,
        Vec<(usize, usize)>,
        Vec<(usize, usize)>,
        usize,
    ) {
        let g = self.inner.read().unwrap();
        let graph = g.read_view();
        let ep = graph.entry_slot().map(|slot| graph.external_id(slot));
        let mut level_hist: std::collections::BTreeMap<usize, usize> = Default::default();
        let mut deg0_hist: std::collections::BTreeMap<usize, usize> = Default::default();
        for slot in 0..graph.node_count() as u32 {
            *level_hist.entry(graph.layer_count(slot) - 1).or_default() += 1;
            *deg0_hist.entry(graph.neighbors(slot, 0).len()).or_default() += 1;
        }
        let mut reach = 0usize;
        if let Some(start) = graph.entry_slot() {
            let mut seen = vec![false; graph.node_count()];
            let mut stack = vec![start];
            seen[start as usize] = true;
            while let Some(c) = stack.pop() {
                reach += 1;
                for &nb in graph.neighbors(c, 0) {
                    if !seen[nb as usize] {
                        seen[nb as usize] = true;
                        stack.push(nb);
                    }
                }
            }
        }
        (
            ep,
            graph.entry_layer(),
            level_hist.into_iter().collect(),
            deg0_hist.into_iter().collect(),
            reach,
        )
    }
}

// ordered_float for BinaryHeap ordering
mod ordered_float {
    #[derive(Clone, Copy, PartialEq)]
    pub struct OrderedFloat(pub f32);

    impl Eq for OrderedFloat {}

    impl PartialOrd for OrderedFloat {
        fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
            Some(self.cmp(other))
        }
    }

    impl Ord for OrderedFloat {
        fn cmp(&self, other: &Self) -> std::cmp::Ordering {
            self.0
                .partial_cmp(&other.0)
                .unwrap_or(std::cmp::Ordering::Equal)
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::distance::compute_distance;

    /// What the slab stores for `v`: its half codes and scale (#2427).
    fn half_encode(v: &[f32]) -> (Vec<u16>, f32) {
        let scale = half_scale(v);
        let inverse = 1.0 / scale;
        (
            v.iter().map(|&x| f32_to_half_bits(x * inverse)).collect(),
            scale,
        )
    }

    /// `v` after the slab's half-precision round trip.
    fn half_round_trip(v: &[f32]) -> Vec<f32> {
        let (codes, scale) = half_encode(v);
        codes.iter().map(|&c| half_bits_to_f32(c) * scale).collect()
    }

    /// #2427: the software binary16 conversion rounds to nearest-even and
    /// decodes exactly, including subnormals, signed zero and infinities.
    #[test]
    fn half_conversion_round_trips_and_rounds_to_even() {
        for bits in 0..=u16::MAX {
            let value = half_bits_to_f32(bits);
            if value.is_nan() {
                assert!(half_bits_to_f32(f32_to_half_bits(value)).is_nan());
                continue;
            }
            assert_eq!(f32_to_half_bits(value), bits, "bits {bits:#06x}");
        }
        assert_eq!(f32_to_half_bits(1.0), 0x3c00);
        assert_eq!(f32_to_half_bits(-2.0), 0xc000);
        assert_eq!(f32_to_half_bits(65504.0), 0x7bff);
        assert_eq!(f32_to_half_bits(65520.0), 0x7c00);
        assert_eq!(f32_to_half_bits(1.0e-9), 0);
        // Halfway between 1.0 and the next half (1 + 2^-10): ties to even.
        assert_eq!(f32_to_half_bits(1.0 + 2f32.powi(-11)), 0x3c00);
        assert_eq!(f32_to_half_bits(1.0 + 3.0 * 2f32.powi(-11)), 0x3c02);
        // Smallest subnormal and halfway below it.
        assert_eq!(f32_to_half_bits(2f32.powi(-24)), 0x0001);
        assert_eq!(f32_to_half_bits(2f32.powi(-25)), 0x0000);
        assert_eq!(f32_to_half_bits(3.0 * 2f32.powi(-25)), 0x0002);
    }

    /// #2427: scaling keeps any magnitude inside binary16, and the stored
    /// vector stays within half-precision error of the original.
    #[test]
    fn half_storage_keeps_large_and_small_vectors_accurate() {
        for magnitude in [1.0e-30f32, 1.0e-3, 1.0, 1.0e3, 1.0e6, 1.0e30] {
            let v: Vec<f32> = (0..64)
                .map(|i| magnitude * ((i as f32 * 0.37).sin()))
                .collect();
            let back = half_round_trip(&v);
            let largest = v.iter().fold(0.0f32, |a, x| a.max(x.abs()));
            for (x, y) in v.iter().zip(&back) {
                assert!(y.is_finite());
                assert!(
                    (x - y).abs() <= largest * 2f32.powi(-10),
                    "magnitude {magnitude}: {x} -> {y}"
                );
            }
            assert_eq!(half_round_trip(&back), back, "re-encoding is stable");
        }
        assert_eq!(half_round_trip(&[0.0; 4]), vec![0.0; 4]);
    }

    /// #2427: the slab's vector storage must grow in bounded chunks. One
    /// contiguous `Vec<f32>` doubled on every grow; at the 1 GB gate's ~393K
    /// 384-dim vectors that is a single 384 MiB -> 768 MiB realloc with both
    /// buffers live, the largest untracked allocation in the ingest heap
    /// profile. Chunks keep every allocation <= VECTOR_CHUNK_BYTES and the
    /// unused tail <= one chunk, and vectors read back intact across chunk
    /// boundaries.
    #[test]
    fn slab_vector_storage_grows_in_bounded_chunks_2427() {
        let dim = 384;
        let per_vector = dim * std::mem::size_of::<u16>();
        let n = 3 * (VECTOR_CHUNK_BYTES / per_vector) + 7;
        let mut slab = SlabGraphStorage::new(dim, DistanceMetric::Cosine);
        let vector_of = |i: usize| -> Vec<f32> { (0..dim).map(|d| (i * dim + d) as f32).collect() };
        for i in 0..n {
            slab.alloc_slot(i as u64, vector_of(i), 0, 16);
        }
        let view = slab.read_view();
        for i in (0..n).step_by(97).chain([n - 1]) {
            assert_eq!(view.vector(i as u32).len(), dim);
            let v = decode_vector(&view, i as u32);
            assert_eq!(v, half_round_trip(&vector_of(i)), "slot {i}");
            assert!(slab.vectors.matches(i as u32, &vector_of(i)), "slot {i}");
        }
        let largest = slab.vectors.largest_allocation_bytes();
        assert!(
            largest <= VECTOR_CHUNK_BYTES,
            "largest vector allocation {largest} B exceeds the {VECTOR_CHUNK_BYTES} B chunk bound"
        );
        let used = n * per_vector;
        let slack = slab.vectors.reserved_bytes() - used;
        assert!(
            slack <= VECTOR_CHUNK_BYTES + 4096,
            "vector storage reserves {slack} B beyond the {used} B in use"
        );
        assert!(slab.heap_bytes(16) >= used);
    }

    /// #2427: `HnswIndex::heap_bytes` is what the `vector_graph` trace
    /// category reports; it must cover the vectors and grow with inserts.
    #[test]
    fn hnsw_heap_bytes_tracks_inserted_vectors_2427() {
        let dim = 16;
        let index = HnswIndex::new(HnswParams::new(dim, DistanceMetric::Cosine));
        let empty = index.heap_bytes();
        for i in 0..200u64 {
            let v: Vec<f32> = (0..dim)
                .map(|d| ((i as usize * 31 + d) % 17) as f32 + 1.0)
                .collect();
            index.insert(i, v).unwrap();
        }
        let full = index.heap_bytes();
        assert!(full > empty);
        assert!(full >= 200 * dim * std::mem::size_of::<u16>());
    }

    struct FragmentedTestGraph {
        ids: Vec<u64>,
        /// Half codes and scale per slot, as the slab stores them.
        vectors: Vec<(Vec<u16>, f32)>,
        inverse_norms: Vec<f32>,
        neighbors: Vec<Vec<Vec<u32>>>,
        tombstones: Vec<u64>,
        entry: Option<u32>,
    }

    impl GraphStorageRead for FragmentedTestGraph {
        type TombstoneIds<'a>
            = std::iter::Copied<std::slice::Iter<'a, u64>>
        where
            Self: 'a;

        fn dimension(&self) -> usize {
            self.vectors.first().map_or(0, |(codes, _)| codes.len())
        }

        fn metric(&self) -> DistanceMetric {
            DistanceMetric::Cosine
        }

        fn node_count(&self) -> usize {
            self.ids.len()
        }

        fn external_id(&self, slot: u32) -> u64 {
            self.ids[slot as usize]
        }

        fn current_slot(&self, id: u64) -> Option<u32> {
            self.ids
                .iter()
                .rposition(|candidate| *candidate == id)
                .map(|slot| slot as u32)
        }

        fn vector(&self, slot: u32) -> &[u16] {
            &self.vectors[slot as usize].0
        }

        fn vector_scale(&self, slot: u32) -> f32 {
            self.vectors[slot as usize].1
        }

        fn inverse_norm(&self, slot: u32) -> f32 {
            self.inverse_norms[slot as usize]
        }

        fn layer_count(&self, slot: u32) -> usize {
            self.neighbors[slot as usize].len()
        }

        fn neighbors(&self, slot: u32, layer: usize) -> &[u32] {
            &self.neighbors[slot as usize][layer]
        }

        fn prefetch_vector(&self, _slot: u32) {}

        fn tombstoned(&self, slot: u32) -> bool {
            self.tombstones.contains(&self.external_id(slot))
        }

        fn contains_tombstone_id(&self, id: u64) -> bool {
            self.tombstones.contains(&id)
        }

        fn tombstone_count(&self) -> usize {
            self.tombstones.len()
        }

        fn tombstone_ids(&self) -> Self::TombstoneIds<'_> {
            self.tombstones.iter().copied()
        }

        fn entry_slot(&self) -> Option<u32> {
            self.entry
        }

        fn entry_layer(&self) -> usize {
            0
        }
    }

    fn unit_vec(dim: usize, hot: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; dim];
        v[hot] = 1.0;
        v
    }

    fn make_index(dim: usize) -> HnswIndex {
        HnswIndex::new(HnswParams::new(dim, DistanceMetric::Cosine))
    }

    fn checked_in_pre_view_v2_fixture() -> Vec<u8> {
        let hex = include_str!("../tests/fixtures/hnsw-v2-pre-storage-view.hex").trim();
        assert_eq!(hex.len() % 2, 0);
        // `as_chunks::<2>()` over `chunks_exact(2)` (clippy 1.98); the
        // `% 2 == 0` assert above guarantees an empty remainder.
        let (pairs, _rem) = hex.as_bytes().as_chunks::<2>();
        pairs
            .iter()
            .map(|pair| {
                let digit = |byte: u8| match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    b'A'..=b'F' => byte - b'A' + 10,
                    _ => panic!("checked-in fixture contains non-hex byte"),
                };
                digit(pair[0]) << 4 | digit(pair[1])
            })
            .collect()
    }

    fn legacy_encode_graph_bytes(params: &HnswParams, graph: &SlabGraphStorage) -> Vec<u8> {
        let mut buffer = Vec::with_capacity(1024 * 1024);
        buffer.write_all(HNSW_MAGIC).unwrap();
        buffer
            .write_u32::<LittleEndian>(HNSW_FORMAT_VERSION)
            .unwrap();
        buffer.write_u32::<LittleEndian>(params.m as u32).unwrap();
        buffer
            .write_u32::<LittleEndian>(params.ef_construction as u32)
            .unwrap();
        buffer.write_u8(metric_to_u8(params.metric)).unwrap();
        buffer.write_u32::<LittleEndian>(params.dim as u32).unwrap();
        buffer
            .write_u64::<LittleEndian>(
                graph
                    .entry_slot
                    .map(|slot| graph.ids[slot as usize])
                    .unwrap_or(u64::MAX),
            )
            .unwrap();
        buffer
            .write_u32::<LittleEndian>(graph.entry_layer as u32)
            .unwrap();
        let live: Vec<u32> = (0..graph.ids.len() as u32)
            .filter(|&slot| graph.slot_of.get(&graph.ids[slot as usize]) == Some(&slot))
            .collect();
        buffer.write_u32::<LittleEndian>(live.len() as u32).unwrap();
        for &slot in &live {
            buffer
                .write_u64::<LittleEndian>(graph.ids[slot as usize])
                .unwrap();
            let layers = &graph.neighbors[slot as usize];
            buffer
                .write_u32::<LittleEndian>(layers.len().saturating_sub(1) as u32)
                .unwrap();
            for value in decode_vector(&graph.read_view(), slot) {
                buffer.write_f32::<LittleEndian>(value).unwrap();
            }
            for neighbors in layers {
                buffer
                    .write_u32::<LittleEndian>(neighbors.len() as u32)
                    .unwrap();
                for &neighbor in neighbors {
                    buffer
                        .write_u64::<LittleEndian>(graph.ids[neighbor as usize])
                        .unwrap();
                }
            }
        }
        buffer
            .write_u32::<LittleEndian>(graph.tomb_ids.len() as u32)
            .unwrap();
        for &id in &graph.tomb_ids {
            buffer.write_u64::<LittleEndian>(id).unwrap();
        }
        let crc = crc32fast::hash(&buffer);
        buffer.write_u32::<LittleEndian>(crc).unwrap();
        buffer
    }

    fn legacy_search(
        graph: &SlabGraphStorage,
        query: &[f32],
        k: usize,
        ef: usize,
        filter: &dyn Fn(u64) -> bool,
    ) -> Vec<(u64, f32)> {
        let Some(mut entry) = graph.entry_slot else {
            return vec![];
        };
        let query_inverse_norm = if graph.metric == DistanceMetric::Cosine {
            let norm = query.iter().map(|value| value * value).sum::<f32>().sqrt();
            if norm > 0.0 {
                1.0 / norm
            } else {
                0.0
            }
        } else {
            1.0
        };
        let distance = |slot: u32| {
            let vector = decode_vector(&graph.read_view(), slot);
            match graph.metric {
                DistanceMetric::Cosine => {
                    1.0 - dot_half_scalar(query, graph.vectors.get(slot))
                        * graph.vectors.scale(slot)
                        * query_inverse_norm
                        * graph.inv_norms[slot as usize]
                }
                metric => compute_distance(metric, query, &vector),
            }
        };
        for layer in (1..=graph.entry_layer).rev() {
            let mut best_distance = distance(entry);
            while let Some(neighbors) = graph.neighbors[entry as usize].get(layer) {
                let mut improved = false;
                for &neighbor in neighbors {
                    let candidate_distance = distance(neighbor);
                    if candidate_distance < best_distance {
                        entry = neighbor;
                        best_distance = candidate_distance;
                        improved = true;
                    }
                }
                if !improved {
                    break;
                }
            }
        }

        let mut visited = vec![0u64; graph.ids.len().div_ceil(64)];
        let test_and_set = |bits: &mut [u64], slot: u32| {
            let (word, bit) = ((slot / 64) as usize, slot % 64);
            let seen = bits[word] & (1 << bit) != 0;
            bits[word] |= 1 << bit;
            seen
        };
        let admit = |slot: u32| !graph.tomb[slot as usize] && filter(graph.ids[slot as usize]);
        let width = ef.max(k);
        let mut candidates: BinaryHeap<Reverse<(ordered_float::OrderedFloat, u32)>> =
            BinaryHeap::with_capacity(width * 4);
        let mut results: BinaryHeap<(ordered_float::OrderedFloat, u32)> =
            BinaryHeap::with_capacity(width + 1);
        candidates.push(Reverse((
            ordered_float::OrderedFloat(distance(entry)),
            entry,
        )));
        if admit(entry) {
            results.push((ordered_float::OrderedFloat(distance(entry)), entry));
        }
        test_and_set(&mut visited, entry);
        while let Some(Reverse((candidate_distance, candidate))) = candidates.pop() {
            if let Some(&(farthest, _)) = results.peek() {
                if candidate_distance > farthest && results.len() >= width {
                    break;
                }
            }
            let Some(neighbors) = graph.neighbors[candidate as usize].first() else {
                continue;
            };
            for &neighbor in neighbors {
                if test_and_set(&mut visited, neighbor) {
                    continue;
                }
                let neighbor_distance = distance(neighbor);
                let farthest = results
                    .peek()
                    .map(|&(value, _)| value.0)
                    .unwrap_or(f32::MAX);
                if neighbor_distance < farthest || results.len() < width {
                    candidates.push(Reverse((
                        ordered_float::OrderedFloat(neighbor_distance),
                        neighbor,
                    )));
                    if admit(neighbor) {
                        results.push((ordered_float::OrderedFloat(neighbor_distance), neighbor));
                        if results.len() > width {
                            results.pop();
                        }
                    }
                }
            }
        }
        let mut ordered: Vec<_> = results
            .into_iter()
            .map(|(value, slot)| (value.0, slot))
            .collect();
        ordered.sort_unstable_by(|left, right| left.0.partial_cmp(&right.0).unwrap());
        ordered
            .into_iter()
            .filter(|&(_, slot)| admit(slot))
            .take(k)
            .map(|(value, slot)| (graph.ids[slot as usize], value))
            .collect()
    }

    #[test]
    fn insert_and_search_basic() {
        let idx = make_index(4);
        idx.insert(0, vec![1.0, 0.0, 0.0, 0.0]).unwrap();
        idx.insert(1, vec![0.0, 1.0, 0.0, 0.0]).unwrap();
        idx.insert(2, vec![0.0, 0.0, 1.0, 0.0]).unwrap();
        idx.insert(3, vec![0.0, 0.0, 0.0, 1.0]).unwrap();

        let query = vec![1.0, 0.0, 0.0, 0.0];
        let results = idx.search(&query, 1, 10).unwrap();
        assert!(!results.is_empty());
        assert_eq!(results[0].0, 0, "nearest should be id=0");
    }

    #[test]
    fn insert_batch_serial_is_correct() {
        // insert_batch is a serial wrapper over insert; a batch build must
        // produce a queryable graph whose nearest neighbour is exact.
        let idx = make_index(4);
        let items: Vec<(u64, Vec<f32>)> = vec![
            (0, vec![1.0, 0.0, 0.0, 0.0]),
            (1, vec![0.0, 1.0, 0.0, 0.0]),
            (2, vec![0.0, 0.0, 1.0, 0.0]),
            (3, vec![0.0, 0.0, 0.0, 1.0]),
        ];
        idx.insert_batch(items).unwrap();
        assert_eq!(idx.len(), 4, "all batched items must be inserted");

        let results = idx.search(&[0.0, 0.0, 1.0, 0.0], 1, 10).unwrap();
        assert_eq!(results[0].0, 2, "nearest to the id=2 unit vector is id=2");
    }

    #[test]
    fn insert_batch_dim_mismatch_errors_and_is_not_atomic() {
        // A bad item mid-batch returns Err; items before it are already in
        // the graph (documented non-transactional behaviour).
        let idx = make_index(4);
        let err = idx
            .insert_batch(vec![
                (0, vec![1.0, 0.0, 0.0, 0.0]),
                (1, vec![0.0, 1.0]), // wrong dim
                (2, vec![0.0, 0.0, 1.0, 0.0]),
            ])
            .unwrap_err();
        assert!(matches!(err, XerjError::InvalidMapping { .. }));
        assert_eq!(idx.len(), 1, "only the pre-error item was inserted");
    }

    /// #2427: a batch's construction searches run concurrently on the
    /// caller's rayon pool (only the link writes are serial), and the
    /// resulting graph keeps the recall of a serial build.
    #[test]
    fn insert_batch_plans_in_parallel_and_keeps_recall_2427() {
        let dim = 16;
        let n = 4000usize;
        let vector_for = |i: usize| -> Vec<f32> {
            (0..dim as u64)
                .map(|d| {
                    let h = (i as u64 * dim as u64 + d + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    ((h >> 40) % 2001) as f32 / 1000.0 - 1.0
                })
                .collect()
        };
        let idx = make_index(dim);
        let items: Vec<(u64, Vec<f32>)> = (0..n).map(|i| (i as u64, vector_for(i))).collect();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        pool.install(|| idx.insert_batch(items)).unwrap();
        assert_eq!(idx.len(), n);
        let max_in_flight = idx
            .plan_probe
            .max_in_flight
            .load(std::sync::atomic::Ordering::SeqCst);
        assert!(
            max_in_flight > 1,
            "construction searches never overlapped (max in flight {max_in_flight})"
        );

        let cosine = |a: &[f32], b: &[f32]| compute_distance(DistanceMetric::Cosine, a, b);
        let mut hits = 0usize;
        let queries = 50usize;
        for q in 0..queries {
            let query = vector_for(n + q);
            let mut exact: Vec<(f32, u64)> = (0..n)
                .map(|i| (cosine(&query, &vector_for(i)), i as u64))
                .collect();
            exact.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let truth: HashSet<u64> = exact.iter().take(10).map(|&(_, id)| id).collect();
            let found = idx.search(&query, 10, 100).unwrap();
            hits += found.iter().filter(|(id, _)| truth.contains(id)).count();
        }
        let recall = hits as f64 / (queries * 10) as f64;
        assert!(recall >= 0.95, "recall@10 {recall:.3} < 0.95");
    }

    /// #2427: inserts from many threads at once (plans racing other
    /// threads' commits, including stale-plan re-searches) leave a
    /// consistent graph: every node is present, neighbour lists are in
    /// bounds and within their degree caps, and recall holds.
    #[test]
    fn concurrent_inserts_keep_the_graph_consistent_2427() {
        let dim = 16;
        let threads = 8usize;
        let per_thread = 400usize;
        let n = threads * per_thread;
        let vector_for = |i: usize| -> Vec<f32> {
            (0..dim as u64)
                .map(|d| {
                    let h = (i as u64 * dim as u64 + d + 7).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                    ((h >> 40) % 2001) as f32 / 1000.0 - 1.0
                })
                .collect()
        };
        let idx = std::sync::Arc::new(make_index(dim));
        std::thread::scope(|scope| {
            for t in 0..threads {
                let idx = std::sync::Arc::clone(&idx);
                scope.spawn(move || {
                    for i in (t * per_thread)..((t + 1) * per_thread) {
                        idx.insert(i as u64, vector_for(i)).unwrap();
                    }
                });
            }
        });
        assert_eq!(idx.len(), n);
        {
            let g = idx.inner.read().unwrap();
            let m = idx.params.m;
            for (slot, layers) in g.neighbors.iter().enumerate() {
                for (layer, list) in layers.iter().enumerate() {
                    let cap = if layer == 0 { 2 * m } else { m };
                    assert!(list.len() <= cap, "slot {slot} layer {layer} over cap");
                    for &neighbor in list {
                        assert!((neighbor as usize) < n);
                        assert_ne!(neighbor as usize, slot, "self link");
                        assert!(g.neighbors[neighbor as usize].len() > layer);
                    }
                }
            }
        }
        let cosine = |a: &[f32], b: &[f32]| compute_distance(DistanceMetric::Cosine, a, b);
        let mut hits = 0usize;
        let queries = 50usize;
        for q in 0..queries {
            let query = vector_for(n + q);
            let mut exact: Vec<(f32, u64)> = (0..n)
                .map(|i| (cosine(&query, &vector_for(i)), i as u64))
                .collect();
            exact.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let truth: HashSet<u64> = exact.iter().take(10).map(|&(_, id)| id).collect();
            let found = idx.search(&query, 10, 100).unwrap();
            hits += found.iter().filter(|(id, _)| truth.contains(id)).count();
        }
        let recall = hits as f64 / (queries * 10) as f64;
        assert!(recall >= 0.95, "recall@10 {recall:.3} < 0.95");
        for i in (0..n).step_by(97) {
            let found = idx.search(&vector_for(i), 1, 64).unwrap();
            // Half-precision storage (11-bit significand) cannot order the
            // generator's near-duplicates, which sit within ~1e-4 cosine
            // distance of each other; any of them is a hit.
            let nearest = found[0].0 as usize;
            assert!(
                nearest == i || cosine(&vector_for(i), &vector_for(nearest)) < 5e-4,
                "node {i} not found as its own nearest (got {nearest})"
            );
        }
    }

    #[test]
    fn empty_index_returns_empty() {
        let idx = make_index(4);
        let results = idx.search(&[1.0, 0.0, 0.0, 0.0], 5, 10).unwrap();
        assert!(results.is_empty());
    }

    #[test]
    fn filtered_search_excludes_nodes() {
        let idx = make_index(4);
        for i in 0..10u64 {
            idx.insert(i, unit_vec(4, (i % 4) as usize)).unwrap();
        }

        // Only allow even IDs
        let results = idx
            .search_filtered(&[1.0, 0.0, 0.0, 0.0], 5, 20, &|id| id % 2 == 0)
            .unwrap();

        for (id, _) in &results {
            assert_eq!(id % 2, 0, "only even ids expected, got {id}");
        }
    }

    #[test]
    fn dimension_mismatch_errors() {
        let idx = make_index(4);
        let err = idx.insert(0, vec![1.0, 0.0]).unwrap_err();
        assert!(matches!(err, XerjError::InvalidMapping { .. }));
    }

    #[test]
    fn search_returns_at_most_k() {
        let idx = make_index(4);
        for i in 0..20u64 {
            idx.insert(i, vec![i as f32, 0.0, 0.0, 0.0]).unwrap();
        }
        let results = idx.search(&[5.0, 0.0, 0.0, 0.0], 3, 10).unwrap();
        assert!(results.len() <= 3);
    }

    #[test]
    fn save_load_roundtrip() {
        // Build a small index, save to a tempfile, reload, verify the
        // loaded graph returns the same neighbours for the same query.
        let idx = make_index(4);
        for i in 0..50u64 {
            let v = vec![(i as f32).sin(), (i as f32).cos(), 0.5, -0.5];
            idx.insert(i, v).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hnsw.bin");
        idx.save_to(&path).expect("save");

        let reloaded = HnswIndex::load_from(&path).expect("load");
        assert_eq!(idx.len(), reloaded.len());

        let q = vec![0.3_f32, 0.7, 0.5, -0.5];
        let a = idx.search(&q, 5, 32).unwrap();
        let b = reloaded.search(&q, 5, 32).unwrap();
        assert_eq!(a.len(), b.len());
        // The graph reload must reproduce the same neighbour set; allow
        // permutations only when distances tie exactly.
        let aset: std::collections::HashSet<u64> = a.iter().map(|(id, _)| *id).collect();
        let bset: std::collections::HashSet<u64> = b.iter().map(|(id, _)| *id).collect();
        assert_eq!(aset, bset, "neighbour set differs after save/load");
    }

    #[test]
    fn reused_entry_external_id_with_lower_layer_saves_a_reloadable_graph() {
        let idx = HnswIndex::new(HnswParams::new(2, DistanceMetric::Cosine));
        idx.insert_at_level(7, vec![1.0, 0.0], 3).unwrap();
        idx.insert_at_level(7, vec![0.0, 1.0], 0).unwrap();

        let structure = idx.debug_structure();
        assert_eq!(structure.0, Some(7));
        assert_eq!(structure.1, 0);
        let runtime_hit = idx.search(&[1.0, 0.0], 1, 8).unwrap()[0];
        assert_eq!(runtime_hit.0, 7);
        assert!(
            runtime_hit.1 > 0.9,
            "the superseded slot must be traversal-only, not a stale hit"
        );

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.bin");
        idx.save_to(&path).unwrap();
        let reopened = HnswIndex::load_from(&path).unwrap();

        assert_eq!(reopened.len(), 1);
        assert!(reopened.vector_matches(7, &[0.0, 1.0]));
        let structure = reopened.debug_structure();
        assert_eq!(structure.0, Some(7));
        assert_eq!(structure.1, 0);
    }

    #[test]
    fn reused_entry_id_falls_back_to_the_highest_remaining_live_node() {
        let idx = HnswIndex::new(HnswParams::new(2, DistanceMetric::L2));
        for (id, vector, level) in [
            (7, vec![1.0, 0.0], 3),
            (8, vec![0.5, 0.5], 2),
            (7, vec![0.0, 1.0], 0),
        ] {
            idx.insert_at_level(id, vector, level).unwrap();
        }

        let structure = idx.debug_structure();
        assert_eq!(structure.0, Some(8));
        assert_eq!(structure.1, 2);
        assert_eq!(idx.search(&[0.0, 1.0], 1, 16).unwrap()[0].0, 7);
        assert_eq!(idx.search(&[0.5, 0.5], 1, 16).unwrap()[0].0, 8);

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.bin");
        idx.save_to(&path).unwrap();
        let reopened = HnswIndex::load_from(&path).unwrap();
        assert_eq!(reopened.len(), 2);
        let structure = reopened.debug_structure();
        assert_eq!(structure.0, Some(8));
        assert_eq!(structure.1, 2);
        assert_eq!(reopened.search(&[0.0, 1.0], 1, 16).unwrap()[0].0, 7);
        assert_eq!(reopened.search(&[0.5, 0.5], 1, 16).unwrap()[0].0, 8);
    }

    #[test]
    fn writer_repairs_a_stale_reused_id_entry_header() {
        let idx = HnswIndex::new(HnswParams::new(2, DistanceMetric::Cosine));
        idx.insert_at_level(7, vec![1.0, 0.0], 3).unwrap();
        idx.insert_at_level(7, vec![0.0, 1.0], 0).unwrap();

        // Recreate the stale in-memory state produced before this fix.
        // Persistence must derive its header from live topology rather than
        // pairing the orphan slot's layer with the current slot's identity.
        {
            let mut graph = idx.inner.write().unwrap();
            graph.entry_slot = Some(0);
            graph.entry_layer = 3;
        }

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("graph.bin");
        idx.save_to(&path).unwrap();
        let reopened = HnswIndex::load_from(&path).unwrap();
        assert_eq!(reopened.len(), 1);
        assert!(reopened.vector_matches(7, &[0.0, 1.0]));
        let structure = reopened.debug_structure();
        assert_eq!(structure.0, Some(7));
        assert_eq!(structure.1, 0);
    }

    #[test]
    fn slab_read_view_preserves_search_and_graph_bytes() {
        for metric in [
            DistanceMetric::Cosine,
            DistanceMetric::L2,
            DistanceMetric::DotProduct,
        ] {
            let index = HnswIndex::new(HnswParams::new(3, metric));
            let ids = [17, (1u64 << 48) + 9, 23, 41, 99];
            let vectors = [
                vec![1.0, 0.0, 0.0],
                vec![1.0, 0.0, 0.0],
                vec![0.5, 0.5, 0.0],
                vec![0.0, 1.0, 0.0],
                vec![0.0, 0.0, 1.0],
            ];
            for (&id, vector) in ids.iter().zip(vectors) {
                index.insert(id, vector).unwrap();
            }
            index.mark_deleted(ids[4]);
            index.mark_deleted(999_999_999_999);

            for query in [[1.0, 0.0, 0.0], [0.25, 0.75, 0.0]] {
                let expected = {
                    let slab = index.inner.read().unwrap();
                    legacy_search(&slab, &query, 4, 32, &|id| id != ids[3])
                };
                let actual = index
                    .search_filtered(&query, 4, 32, &|id| id != ids[3])
                    .unwrap();
                assert_eq!(
                    actual, expected,
                    "metric, tie, or filter behavior changed for {metric:?}"
                );
            }

            let slab = index.inner.read().unwrap();
            let view = slab.read_view();
            assert_eq!(view.node_count(), slab.ids.len());
            assert_eq!(view.entry_slot(), slab.entry_slot);
            assert_eq!(view.entry_layer(), slab.entry_layer);
            for slot in 0..view.node_count() as u32 {
                assert_eq!(view.external_id(slot), slab.ids[slot as usize]);
                assert_eq!(
                    view.current_slot(view.external_id(slot)),
                    slab.slot_of.get(&slab.ids[slot as usize]).copied()
                );
                assert_eq!(view.vector(slot), slab.vectors.get(slot));
                assert_eq!(view.inverse_norm(slot), slab.inv_norms[slot as usize]);
                assert_eq!(view.layer_count(slot), slab.neighbors[slot as usize].len());
                assert_eq!(view.tombstoned(slot), slab.tomb[slot as usize]);
                for layer in 0..view.layer_count(slot) {
                    assert_eq!(
                        view.neighbors(slot, layer),
                        slab.neighbors[slot as usize][layer]
                    );
                }
            }
            assert_eq!(
                encode_graph_bytes(&index.params, &view).unwrap().0,
                legacy_encode_graph_bytes(&index.params, &slab),
                "writer bytes changed for {metric:?}"
            );
        }
    }

    #[test]
    fn streamed_save_writes_legacy_bytes_and_round_trips() {
        let index = HnswIndex::new(HnswParams::new(8, DistanceMetric::Cosine));
        for id in 0..600u64 {
            let v: Vec<f32> = (0..8)
                .map(|d| ((id * 31 + d * 7) % 97) as f32 + 1.0)
                .collect();
            index.insert(id + (1 << 40), v).unwrap();
        }
        for id in (0..600u64).step_by(7) {
            index.mark_deleted(id + (1 << 40));
        }
        let expected = {
            let slab = index.inner.read().unwrap();
            legacy_encode_graph_bytes(&index.params, &slab)
        };
        // Bigger than the 1 MiB write buffer would be ideal, but the CRC and
        // byte layout are what can break; 600 nodes span many buffer refills
        // of the BufWriter's partial-write path through CountingWriter.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.bin");
        index.save_to(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        let loaded = HnswIndex::load_from(&path).unwrap();
        assert_eq!(loaded.len(), index.len());
        let leftovers = std::fs::read_dir(dir.path()).unwrap().count();
        assert_eq!(leftovers, 1, "temp file left behind");
    }

    #[test]
    fn generic_read_boundary_accepts_fragmented_backend() {
        let graph = FragmentedTestGraph {
            ids: vec![17, (1u64 << 48) + 5, 91],
            vectors: [[1.0, 0.0], [0.8, 0.2], [0.0, 1.0]]
                .iter()
                .map(|v| half_encode(v))
                .collect(),
            inverse_norms: vec![1.0, 1.0 / 0.68f32.sqrt(), 1.0],
            neighbors: vec![vec![vec![1]], vec![vec![0, 2]], vec![vec![1]]],
            tombstones: vec![91],
            entry: Some(0),
        };
        let query = [1.0, 0.0];
        let inverse = query_inverse(&graph, &query);
        let candidates = beam(
            &graph,
            &query,
            inverse,
            graph.entry_slot().unwrap(),
            8,
            0,
            &|slot| !graph.tombstoned(slot),
        );
        let hits: Vec<_> = candidates
            .into_iter()
            .map(|(distance, slot)| (graph.external_id(slot), distance))
            .collect();
        assert_eq!(hits[0], (17, 0.0));
        assert_eq!(hits.len(), 2);

        let params = HnswParams::new(2, DistanceMetric::Cosine);
        let (bytes, nodes) = encode_graph_bytes(&params, &graph).unwrap();
        assert_eq!(nodes, 3);
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("fragmented.bin");
        std::fs::write(&path, bytes).unwrap();
        let loaded = HnswIndex::load_from(&path).unwrap();
        assert_eq!(loaded.len(), 3);
        assert!(loaded.is_deleted(91));
        assert_eq!(loaded.search(&query, 3, 8).unwrap()[0], (17, 0.0));
    }

    #[test]
    fn checked_in_pre_view_v2_fixture_reads_and_current_writer_reopens() {
        let directory = tempfile::tempdir().unwrap();
        let fixture_path = directory.path().join("pre-view.bin");
        std::fs::write(&fixture_path, checked_in_pre_view_v2_fixture()).unwrap();
        let old = HnswIndex::load_from(&fixture_path).unwrap();
        let large_id = (1u64 << 48) + 3;
        assert_eq!(old.len(), 2);
        assert!(old.vector_matches(17, &[1.0, 0.0]));
        assert!(old.is_deleted(large_id));
        assert!(old.is_deleted(999_999_999_999));
        assert_eq!(old.search(&[1.0, 0.0], 2, 16).unwrap(), vec![(17, 0.0)]);

        let output_path = directory.path().join("current-writer.bin");
        old.save_to(&output_path).unwrap();
        let reopened = HnswIndex::load_from(&output_path).unwrap();
        assert_eq!(
            reopened.search(&[1.0, 0.0], 2, 16).unwrap(),
            vec![(17, 0.0)]
        );
        assert!(reopened.is_deleted(large_id));
        assert!(reopened.is_deleted(999_999_999_999));
    }

    #[test]
    fn reused_external_id_writer_omits_orphaned_slot() {
        let index = make_index(3);
        index.insert(17, vec![1.0, 0.0, 0.0]).unwrap();
        index.insert(23, vec![0.0, 1.0, 0.0]).unwrap();
        index.insert(17, vec![0.0, 0.0, 1.0]).unwrap();
        assert_eq!(index.len(), 3, "old slot remains in the mutable slab");
        assert!(index.vector_matches(17, &[0.0, 0.0, 1.0]));

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("reused-id.bin");
        index.save_to(&path).unwrap();
        let reopened = HnswIndex::load_from(&path).unwrap();
        assert_eq!(reopened.len(), 2);
        assert!(reopened.vector_matches(17, &[0.0, 0.0, 1.0]));
        assert!(reopened.vector_matches(23, &[0.0, 1.0, 0.0]));
    }

    #[test]
    fn load_rejects_corrupt_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hnsw.bin");
        std::fs::write(&path, b"garbage").unwrap();
        assert!(HnswIndex::load_from(&path).is_err());
    }

    #[test]
    fn streamed_load_rejects_every_single_byte_flip_and_truncation() {
        let index = HnswIndex::new(HnswParams::new(3, DistanceMetric::Cosine));
        for id in 0..12u64 {
            let f = id as f32;
            index.insert(id + 100, vec![f + 1.0, 7.0 - f, 0.5]).unwrap();
        }
        index.mark_deleted(104);
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.bin");
        index.save_to(&good).unwrap();
        let bytes = std::fs::read(&good).unwrap();
        let reloaded = HnswIndex::load_from(&good).unwrap();
        assert_eq!(reloaded.len(), index.len());

        let bad = dir.path().join("bad.bin");
        for pos in 0..bytes.len() {
            let mut flipped = bytes.clone();
            flipped[pos] ^= 0x41;
            std::fs::write(&bad, &flipped).unwrap();
            assert!(
                HnswIndex::load_from(&bad).is_err(),
                "flip at {pos} accepted"
            );
        }
        for len in 0..bytes.len() {
            std::fs::write(&bad, &bytes[..len]).unwrap();
            assert!(
                HnswIndex::load_from(&bad).is_err(),
                "truncation to {len} accepted"
            );
        }
        // A huge node count / dimension / layer must not allocate its claim.
        for (offset, value) in [
            (21usize, u32::MAX),
            (8 + 4 + 4 + 4 + 1 + 4 + 8 + 4, u32::MAX),
        ] {
            let mut forged = bytes[..bytes.len() - 4].to_vec();
            forged[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            let crc = crc32fast::hash(&forged);
            forged.extend_from_slice(&crc.to_le_bytes());
            std::fs::write(&bad, &forged).unwrap();
            assert!(
                HnswIndex::load_from(&bad).is_err(),
                "forged u32 at {offset} accepted"
            );
        }
    }

    #[test]
    fn tombstone_excludes_from_search_results() {
        let idx = make_index(4);
        for i in 0..20u64 {
            idx.insert(i, vec![i as f32, 0.0, 0.0, 0.0]).unwrap();
        }
        // Tombstone id=5; query for it.
        idx.mark_deleted(5);
        assert!(idx.is_deleted(5));
        assert_eq!(idx.tombstone_count(), 1);

        let results = idx.search(&[5.0, 0.0, 0.0, 0.0], 5, 32).unwrap();
        for (id, _) in &results {
            assert_ne!(*id, 5, "tombstoned id should never be returned");
        }
    }

    #[test]
    fn tombstones_persist_across_save_load() {
        let idx = make_index(4);
        for i in 0..30u64 {
            idx.insert(i, vec![i as f32, 0.0, 0.0, 0.0]).unwrap();
        }
        idx.mark_deleted(7);
        idx.mark_deleted(12);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hnsw.bin");
        idx.save_to(&path).unwrap();

        let reloaded = HnswIndex::load_from(&path).unwrap();
        assert!(reloaded.is_deleted(7));
        assert!(reloaded.is_deleted(12));
        assert!(!reloaded.is_deleted(8));
        assert_eq!(reloaded.tombstone_count(), 2);

        // And the search still respects them.
        let r = reloaded.search(&[7.0, 0.0, 0.0, 0.0], 10, 32).unwrap();
        for (id, _) in &r {
            assert_ne!(*id, 7);
            assert_ne!(*id, 12);
        }
    }

    #[test]
    fn large_random_build_recall_regression() {
        // Regression for two 2026-07-12 defects that only show at scale:
        //  1. back-link pruning dropped the new node (map-miss), leaving
        //     the graph disconnected — recall@10 was 0.000 at 50k;
        //  2. closest-M neighbor selection (no diversity heuristic) gave a
        //     much flatter recall/ef curve.
        // 5k × 32-d keeps the test fast while still exercising saturated
        // back-link pruning (>> M² nodes). At ef=400 over 5k random
        // vectors, a healthy graph is essentially exact.
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> f32 {
                // xorshift64*
                self.0 ^= self.0 >> 12;
                self.0 ^= self.0 << 25;
                self.0 ^= self.0 >> 27;
                ((self.0.wrapping_mul(0x2545F4914F6CDD1D) >> 33) as f64 / 2147483648.0) as f32 - 1.0
            }
        }
        let (n, dim, k) = (5000usize, 32usize, 10usize);
        let mut rng = Rng(0xC0FFEE);
        let vecs: Vec<Vec<f32>> = (0..n)
            .map(|_| (0..dim).map(|_| rng.next()).collect())
            .collect();
        let idx = make_index(dim);
        for (i, v) in vecs.iter().enumerate() {
            idx.insert(i as u64, v.clone()).unwrap();
        }
        // Layer-0 BFS from the entry must reach (almost) every node.
        let (_, _, _, _, reach) = idx.debug_structure();
        assert!(
            reach as f64 >= 0.99 * n as f64,
            "layer-0 graph disconnected: BFS reached {reach}/{n}"
        );

        let cos = |a: &[f32], b: &[f32]| -> f32 {
            let (mut d, mut na, mut nb) = (0f32, 0f32, 0f32);
            for i in 0..a.len() {
                d += a[i] * b[i];
                na += a[i] * a[i];
                nb += b[i] * b[i];
            }
            d / (na.sqrt() * nb.sqrt()).max(1e-12)
        };
        let mut total_hits = 0usize;
        let queries = 20usize;
        for qi in 0..queries {
            let q: Vec<f32> = (0..dim).map(|_| rng.next()).collect();
            let mut scored: Vec<(u64, f32)> = vecs
                .iter()
                .enumerate()
                .map(|(i, v)| (i as u64, cos(&q, v)))
                .collect();
            scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let exact: std::collections::HashSet<u64> =
                scored[..k].iter().map(|&(i, _)| i).collect();
            let got = idx.search(&q, k, 400).unwrap();
            total_hits += got.iter().filter(|(id, _)| exact.contains(id)).count();
            let _ = qi;
        }
        let recall = total_hits as f64 / (queries * k) as f64;
        assert!(
            recall >= 0.9,
            "recall@10 regression: got {recall:.3}, expected >= 0.9"
        );
    }

    /// The AVX2 compilation of the beam-search dot product must return the
    /// same bits as the scalar compilation. Lengths cover the 8-wide chunk,
    /// the remainder, and an unaligned window.
    #[test]
    fn avx2_dot_matches_scalar_bits() {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if !avx2_kernels_available() {
                return;
            }
            let mut state = 0xC0FFEE_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data = Vec::with_capacity(2048);
            for _ in 0..2048 {
                data.push(next());
            }
            data[3] = 0.0;
            data[4] = -0.0;
            data[10] = 1.0e20;
            data[11] = -1.0e-20;
            for &len in &[0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 63, 64, 768] {
                for &off in &[0usize, 1] {
                    if off + len * 2 > data.len() {
                        continue;
                    }
                    let a = &data[off..off + len];
                    let (b, _) = half_encode(&data[off + len..off + len * 2]);
                    let scalar = dot_half_scalar(a, &b);
                    // SAFETY: the feature check above succeeded.
                    let avx = unsafe { dot_half_avx2(a, &b) };
                    assert_eq!(
                        scalar.to_bits(),
                        avx.to_bits(),
                        "len {len} off {off}: scalar {scalar} avx2 {avx}"
                    );
                }
            }
        }
    }

    /// x86/x86_64 AVX-512F dot, L2, half-encode, and half-decode kernels must
    /// match the scalar compilations bit-for-bit across aligned, unaligned,
    /// 16-wide, 8-wide, and remainder lengths.
    #[test]
    fn avx512_kernels_match_scalar_bits() {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if !avx512_kernels_available() {
                return;
            }
            let mut state = 0x512F_CAFE_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data = Vec::with_capacity(2048);
            for _ in 0..2048 {
                data.push(next());
            }
            data[3] = 0.0;
            data[4] = -0.0;
            data[10] = 1.0e20;
            data[11] = -1.0e-20;
            for &len in &[
                0usize, 1, 7, 8, 9, 15, 16, 17, 24, 31, 32, 33, 63, 64, 128, 384, 768,
            ] {
                for &off in &[0usize, 1] {
                    if off + len * 2 > data.len() {
                        continue;
                    }
                    let a = &data[off..off + len];
                    let b_slice = &data[off + len..off + len * 2];
                    let (b, scale) = half_encode(b_slice);

                    let dot_s = dot_half_scalar(a, &b);
                    let dot_512 = unsafe { dot_half_avx512(a, &b) };
                    assert_eq!(
                        dot_s.to_bits(),
                        dot_512.to_bits(),
                        "dot len {len} off {off}: scalar {dot_s} avx512 {dot_512}"
                    );

                    let l2_s = l2_half_scalar(a, &b, scale);
                    let l2_512 = unsafe { l2_half_avx512(a, &b, scale) };
                    assert_eq!(
                        l2_s.to_bits(),
                        l2_512.to_bits(),
                        "l2 len {len} off {off}: scalar {l2_s} avx512 {l2_512}"
                    );

                    let mut scalar_codes = Vec::new();
                    let mut avx512_codes = Vec::new();
                    let inv = 1.0 / scale;
                    let s_err = encode_half_into_scalar(b_slice, scale, inv, &mut scalar_codes);
                    let a_err =
                        unsafe { encode_half_into_avx512(b_slice, scale, inv, &mut avx512_codes) };
                    assert_eq!(
                        scalar_codes, avx512_codes,
                        "encode len {len} off {off} mismatch"
                    );
                    if s_err.is_finite() {
                        assert!(
                            (s_err - a_err).abs() <= s_err.abs() * 1e-12 + 1e-30,
                            "encode err len {len} off {off}: scalar={s_err} avx512={a_err}"
                        );
                    }

                    let mut dec_512 = Vec::new();
                    unsafe { decode_codes_into_avx512(&b, scale, &mut dec_512) };
                    let dec_s: Vec<f32> = b.iter().map(|&c| half_bits_to_f32(c) * scale).collect();
                    assert_eq!(dec_512, dec_s, "decode len {len} off {off} mismatch");
                }
            }
        }
    }

    /// The ARM64 NEON compilation of the beam-search dot product must return
    /// the exact same bits as the scalar compilation across chunked, unaligned,
    /// and remainder lengths.
    #[test]
    fn neon_dot_matches_scalar_bits() {
        #[cfg(target_arch = "aarch64")]
        {
            let mut state = 0xC0FFEE_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data = Vec::with_capacity(2048);
            for _ in 0..2048 {
                data.push(next());
            }
            data[3] = 0.0;
            data[4] = -0.0;
            data[10] = 1.0e20;
            data[11] = -1.0e-20;
            for &len in &[
                0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 63, 64, 128, 384, 768,
            ] {
                for &off in &[0usize, 1] {
                    if off + len * 2 > data.len() {
                        continue;
                    }
                    let a = &data[off..off + len];
                    let (b, _) = half_encode(&data[off + len..off + len * 2]);
                    let scalar = dot_half_scalar(a, &b);
                    let neon = dot_half_neon(a, &b);
                    assert_eq!(
                        scalar.to_bits(),
                        neon.to_bits(),
                        "len {len} off {off}: scalar {scalar} neon {neon}"
                    );
                }
            }
        }
    }

    /// Production search (AVX2 kernel on this host, scalar otherwise) must
    /// agree bit-for-bit with the scalar eight-accumulator formula.
    #[test]
    fn search_cosine_distance_matches_scalar_dot() {
        let dim = 32usize;
        let idx = make_index(dim);
        let mut state = 0xA11CE_u64;
        let mut next = || {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
            (((state >> 33) as u32) as f32) / 2147483648.0 * 2.0 - 1.0
        };
        let mut vecs = Vec::new();
        for i in 0..40u64 {
            let v: Vec<f32> = (0..dim).map(|_| next()).collect();
            idx.insert(i, v.clone()).unwrap();
            vecs.push(v);
        }
        let q = vecs[0].clone();
        let q_norm = q.iter().map(|x| x * x).sum::<f32>().sqrt();
        let q_inv = if q_norm > 0.0 { 1.0 / q_norm } else { 0.0 };
        let hits = idx.search(&q, 8, 64).unwrap();
        assert!(!hits.is_empty());
        for (id, dist) in hits {
            let v = &vecs[id as usize];
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            let inv = if n > 0.0 { 1.0 / n } else { 0.0 };
            let (codes, scale) = half_encode(v);
            let expect = 1.0 - dot_half_scalar(&q, &codes) * scale * q_inv * inv;
            assert_eq!(
                dist.to_bits(),
                expect.to_bits(),
                "id {id}: search {dist} scalar {expect}"
            );
        }
    }

    /// ARM64 NEON `fcvtn`/`fcvtn2` half encoder must produce bit-identical
    /// binary16 codes to scalar `f32_to_half_bits` across all 65,536 binary16
    /// values, halfway ties-to-even, subnormals, overflows, and random vectors.
    #[test]
    fn neon_half_encode_matches_scalar_bits() {
        #[cfg(target_arch = "aarch64")]
        {
            // All finite binary16 values decoded to f32 must round-trip bit-exact with 0 error.
            let mut all_finite = Vec::new();
            for bits in 0..=u16::MAX {
                let v = half_bits_to_f32(bits);
                if v.is_finite() {
                    all_finite.push(v);
                }
            }
            let mut scalar_codes = Vec::new();
            let mut neon_codes = Vec::new();
            let scalar_err = encode_half_into_scalar(&all_finite, 1.0, 1.0, &mut scalar_codes);
            let neon_err = encode_half_into_neon(&all_finite, 1.0, 1.0, &mut neon_codes);
            assert_eq!(
                scalar_codes, neon_codes,
                "binary16 finite round-trip mismatch"
            );
            assert_eq!(scalar_err, 0.0);
            assert_eq!(neon_err, 0.0);

            // Infinities must also encode bit-identically.
            let infs = [
                f32::INFINITY,
                f32::NEG_INFINITY,
                1.0,
                -1.0,
                0.0,
                -0.0,
                f32::INFINITY,
                f32::NEG_INFINITY,
            ];
            scalar_codes.clear();
            neon_codes.clear();
            let _ = encode_half_into_scalar(&infs, 1.0, 1.0, &mut scalar_codes);
            let _ = encode_half_into_neon(&infs, 1.0, 1.0, &mut neon_codes);
            assert_eq!(scalar_codes, neon_codes, "binary16 infinity mismatch");

            // Halfway ties-to-even, subnormals, underflow, overflow, and random floats
            // across chunked, unaligned, and remainder lengths.
            let mut state = 0x5EED_CAFE_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data: Vec<f32> = vec![
                0.0,
                -0.0,
                1.0,
                -2.0,
                1.0 + 2f32.powi(-11),
                1.0 + 3.0 * 2f32.powi(-11),
                2f32.powi(-24),
                2f32.powi(-25),
                3.0 * 2f32.powi(-25),
                65504.0,
                65520.0,
                -65520.0,
                1.0e-9,
                -1.0e-9,
                f32::INFINITY,
                f32::NEG_INFINITY,
            ];
            while data.len() < 1024 {
                data.push(next());
            }
            for &len in &[0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 63, 64, 128, 384] {
                for &off in &[0usize, 1] {
                    let slice = &data[off..off + len];
                    let scale = half_scale(slice);
                    let inv = 1.0 / scale;
                    scalar_codes.clear();
                    neon_codes.clear();
                    let s_err = encode_half_into_scalar(slice, scale, inv, &mut scalar_codes);
                    let n_err = encode_half_into_neon(slice, scale, inv, &mut neon_codes);
                    assert_eq!(
                        scalar_codes, neon_codes,
                        "len {len} off {off}: half codes differ"
                    );
                    if s_err.is_finite() {
                        assert!(
                            (s_err - n_err).abs() <= s_err.abs() * 1e-12 + 1e-30,
                            "len {len} off {off}: error mismatch scalar={s_err} neon={n_err}"
                        );
                    }
                }
            }
        }
    }

    /// x86/x86_64 F16C `_mm256_cvtps_ph` half encoder must match scalar bits.
    #[test]
    fn avx2_half_encode_matches_scalar_bits() {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if !avx2_kernels_available() {
                return;
            }
            let mut all_valid = Vec::new();
            for bits in 0..=u16::MAX {
                let v = half_bits_to_f32(bits);
                if !v.is_nan() {
                    all_valid.push(v);
                }
            }
            let mut scalar_codes = Vec::new();
            let mut avx_codes = Vec::new();
            let _ = encode_half_into_scalar(&all_valid, 1.0, 1.0, &mut scalar_codes);
            let _ = unsafe { encode_half_into_avx2(&all_valid, 1.0, 1.0, &mut avx_codes) };
            assert_eq!(scalar_codes, avx_codes, "binary16 round-trip mismatch");
        }
    }

    /// ARM64 NEON 2× unrolled L2 distance must return bit-identical results
    /// to `l2_half_scalar`.
    #[test]
    fn neon_l2_matches_scalar_bits() {
        #[cfg(target_arch = "aarch64")]
        {
            let mut state = 0xDEADBEEF_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data = Vec::with_capacity(2048);
            for _ in 0..2048 {
                data.push(next());
            }
            data[3] = 0.0;
            data[4] = -0.0;
            for &len in &[
                0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 63, 64, 128, 384, 768,
            ] {
                for &off in &[0usize, 1] {
                    if off + len * 2 > data.len() {
                        continue;
                    }
                    let a = &data[off..off + len];
                    let (b, scale) = half_encode(&data[off + len..off + len * 2]);
                    let scalar = l2_half_scalar(a, &b, scale);
                    let neon = l2_half_neon(a, &b, scale);
                    assert_eq!(
                        scalar.to_bits(),
                        neon.to_bits(),
                        "len {len} off {off}: scalar {scalar} neon {neon}"
                    );
                }
            }
        }
    }

    /// x86/x86_64 AVX2/F16C L2 distance must match `l2_half_scalar` bits.
    #[test]
    fn avx2_l2_matches_scalar_bits() {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if !avx2_kernels_available() {
                return;
            }
            let mut state = 0xDEADBEEF_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let mut data = Vec::with_capacity(2048);
            for _ in 0..2048 {
                data.push(next());
            }
            for &len in &[0usize, 1, 7, 8, 9, 15, 16, 17, 31, 32, 63, 64, 128, 384] {
                for &off in &[0usize, 1] {
                    if off + len * 2 > data.len() {
                        continue;
                    }
                    let a = &data[off..off + len];
                    let (b, scale) = half_encode(&data[off + len..off + len * 2]);
                    let scalar = l2_half_scalar(a, &b, scale);
                    let avx = unsafe { l2_half_avx2(a, &b, scale) };
                    assert_eq!(
                        scalar.to_bits(),
                        avx.to_bits(),
                        "len {len} off {off}: scalar {scalar} avx2 {avx}"
                    );
                }
            }
        }
    }

    /// x86/x86_64 AVX2/F16C half decode must match scalar bits across aligned,
    /// unaligned, 8-wide, and remainder lengths.
    #[test]
    fn avx2_decode_matches_scalar_bits() {
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if !avx2_kernels_available() {
                return;
            }
            let mut state = 0x2222_CAFE_u64;
            let mut next = || {
                state = state.wrapping_mul(6364136223846793005).wrapping_add(1);
                let unit = ((state >> 33) as u32 as f32) / 2147483648.0;
                unit * 4.0 - 2.0
            };
            let data: Vec<f32> = (0..1024).map(|_| next()).collect();
            for &len in &[0usize, 1, 7, 8, 9, 15, 16, 17, 64, 128, 384] {
                for &off in &[0usize, 1] {
                    let (b, scale) = half_encode(&data[off..off + len]);
                    let mut dec_avx2 = Vec::new();
                    unsafe { decode_codes_into_avx2(&b, scale, &mut dec_avx2) };
                    let dec_s: Vec<f32> = b.iter().map(|&c| half_bits_to_f32(c) * scale).collect();
                    assert_eq!(dec_avx2, dec_s, "decode len {len} off {off} mismatch");
                }
            }
        }
    }

    /// Concurrent `insert_batch` calls on a shared rayon pool must never
    /// deadlock and must preserve every degree cap and recall invariant.
    #[test]
    fn concurrent_insert_batches_preserve_invariants() {
        let dim = 16;
        let batches = 4usize;
        let per_batch = 500usize;
        let n = batches * per_batch;
        let idx = std::sync::Arc::new(make_index(dim));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(4)
            .build()
            .unwrap();
        std::thread::scope(|scope| {
            for b in 0..batches {
                let idx = std::sync::Arc::clone(&idx);
                let pool_ref = &pool;
                scope.spawn(move || {
                    let items: Vec<(u64, Vec<f32>)> = ((b * per_batch)..((b + 1) * per_batch))
                        .map(|i| (i as u64, spread_vec(i as u64, dim)))
                        .collect();
                    pool_ref.install(|| idx.insert_batch(items)).unwrap();
                });
            }
        });
        assert_eq!(idx.len(), n);
        {
            let g = idx.inner.read().unwrap();
            let m = idx.params.m;
            for (slot, layers) in g.neighbors.iter().enumerate() {
                for (layer, list) in layers.iter().enumerate() {
                    let cap = if layer == 0 { 2 * m } else { m };
                    assert!(list.len() <= cap, "slot {slot} layer {layer} over cap");
                    for &neighbor in list {
                        assert!((neighbor as usize) < n);
                        assert_ne!(neighbor as usize, slot, "self link");
                        assert!(g.neighbors[neighbor as usize].len() > layer);
                    }
                }
            }
        }
        let cosine = |a: &[f32], b: &[f32]| compute_distance(DistanceMetric::Cosine, a, b);
        let mut hits = 0usize;
        let queries = 30usize;
        for q in 0..queries {
            let query = spread_vec((n + q) as u64, dim);
            let mut exact: Vec<(f32, u64)> = (0..n)
                .map(|i| (cosine(&query, &spread_vec(i as u64, dim)), i as u64))
                .collect();
            exact.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap());
            let truth: HashSet<u64> = exact.iter().take(10).map(|&(_, id)| id).collect();
            let found = idx.search(&query, 10, 100).unwrap();
            hits += found.iter().filter(|(id, _)| truth.contains(id)).count();
        }
        let recall = hits as f64 / (queries * 10) as f64;
        assert!(recall >= 0.95, "recall@10 {recall:.3} < 0.95");
    }

    fn spread_vec(seed: u64, dim: usize) -> Vec<f32> {
        (0..dim as u64)
            .map(|d| {
                let h = (seed * dim as u64 + d + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15);
                ((h >> 40) % 2001) as f32 / 1000.0 - 1.0
            })
            .collect()
    }

    /// #2796: overwriting docs the way the engine does (a fresh node id
    /// per write, the old node tombstoned) left every old vector in the
    /// graph and in `graph.bin` forever. `compact` must drop them and keep
    /// every live node findable under its id.
    #[test]
    fn compact_drops_dead_nodes_and_keeps_live_ones_2796() {
        const DIM: usize = 16;
        const LIVE: usize = 200;
        const ROUNDS: u64 = 5;
        let idx = make_index(DIM);
        let mut next_id = 0u64;
        let mut current: Vec<(u64, Vec<f32>)> = Vec::new();
        for doc in 0..LIVE {
            let v = spread_vec(doc as u64, DIM);
            idx.insert(next_id, v.clone()).unwrap();
            current.push((next_id, v));
            next_id += 1;
        }
        let mut superseded = Vec::new();
        for round in 1..=ROUNDS {
            for (doc, slot) in current.iter_mut().enumerate() {
                let v = spread_vec(round * 10_000 + doc as u64, DIM);
                idx.mark_deleted(slot.0);
                superseded.push((slot.0, slot.1.clone()));
                idx.insert(next_id, v.clone()).unwrap();
                *slot = (next_id, v);
                next_id += 1;
            }
        }
        // A same-id re-insert orphans the earlier slot, which is dead too.
        idx.insert(current[0].0, current[0].1.clone()).unwrap();

        let dead_before = LIVE * ROUNDS as usize + 1;
        assert_eq!(idx.live_and_dead_counts(), (LIVE, dead_before));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("graph.bin");
        idx.save_to(&path).unwrap();
        let bytes_before = std::fs::metadata(&path).unwrap().len();

        let stats = idx.compact().unwrap().expect("no concurrent writer");
        assert_eq!(stats.nodes_before, LIVE + dead_before);
        assert_eq!(stats.nodes_after, LIVE);
        assert_eq!(idx.live_and_dead_counts(), (LIVE, 0));
        assert_eq!(idx.len(), LIVE);
        assert_eq!(idx.tombstone_count(), 0);

        idx.save_to(&path).unwrap();
        let bytes_after = std::fs::metadata(&path).unwrap().len();
        assert!(
            bytes_after * 5 < bytes_before,
            "graph.bin {bytes_before} -> {bytes_after} bytes for {LIVE} live of {} nodes",
            LIVE + dead_before
        );

        for (id, v) in &current {
            assert!(idx.vector_matches(*id, v));
            assert_eq!(idx.search(v, 1, 64).unwrap()[0].0, *id);
        }
        for (id, v) in &superseded {
            assert!(!idx.vector_matches(*id, v), "dead node {id} survived");
        }
        let reloaded = HnswIndex::load_from(&path).unwrap();
        assert_eq!(reloaded.live_and_dead_counts(), (LIVE, 0));
        let (id, v) = &current[LIVE / 2];
        assert_eq!(reloaded.search(v, 1, 64).unwrap()[0].0, *id);
    }

    /// #2796: writes landing while `compact` rebuilds must not be lost.
    /// More than `COMPACT_FINAL_ROUND_MAX` of them force an unlocked
    /// catch-up round before the locked final one.
    #[test]
    fn compact_replays_writes_made_during_the_rebuild_2796() {
        const DIM: usize = 16;
        let idx = make_index(DIM);
        for id in 0..300u64 {
            idx.insert(id, spread_vec(id, DIM)).unwrap();
        }
        idx.mark_deleted(3);

        let (nodes_before, items) = idx.compact_begin().expect("not running");
        assert_eq!(items.len(), 299, "the snapshot skips the dead node");
        // Writes made between the snapshot and the swap.
        let added = 300..300 + COMPACT_FINAL_ROUND_MAX as u64 * 2;
        for id in added.clone() {
            idx.insert(id, spread_vec(id, DIM)).unwrap();
        }
        idx.mark_deleted(5);
        idx.mark_deleted(400);
        let moved = spread_vec(99_999, DIM);
        idx.insert(7, moved.clone()).unwrap();
        assert!(idx.compact().unwrap().is_none(), "one compaction at a time");

        let fresh = HnswIndex::new(idx.params.clone());
        let stats = idx
            .compact_into(&fresh, items, nodes_before)
            .unwrap()
            .expect("catch-up converges without further writes");
        assert_eq!(stats.nodes_before, 300);
        assert!(idx.inner.read().unwrap().journal.is_none());

        let live = 300 - 1 + added.clone().count() - 2;
        assert_eq!(idx.live_and_dead_counts().0, live);
        assert!(!idx.is_deleted(3), "dropped node's tombstone is gone");
        assert!(idx.is_deleted(5) && idx.is_deleted(400));
        assert!(idx.vector_matches(7, &moved));
        assert_eq!(idx.search(&moved, 1, 64).unwrap()[0].0, 7);
        for id in [0u64, 299, 300, 555, added.end - 1] {
            assert_eq!(idx.search(&spread_vec(id, DIM), 1, 64).unwrap()[0].0, id);
        }
        for (id, _) in idx.search(&spread_vec(5, DIM), 10, 64).unwrap() {
            assert!(id != 5 && id != 400, "tombstoned node {id} returned");
        }
    }
}
