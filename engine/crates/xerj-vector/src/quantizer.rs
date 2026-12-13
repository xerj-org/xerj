//! Vector quantization for memory-efficient storage.
//!
//! Quantization trades a small accuracy loss for 4–32x memory savings.
//! The HNSW index stores quantized vectors and uses approximate distances
//! during graph traversal, with optional re-ranking using full-precision
//! vectors for the final top-K.

use serde::{Deserialize, Serialize};
use xerj_common::XerjError;

/// Result alias.
pub type Result<T> = std::result::Result<T, XerjError>;

// ─────────────────────────────────────────────────────────────────────────────
// Quantized data containers
// ─────────────────────────────────────────────────────────────────────────────

/// The result of quantizing a batch of vectors.
#[derive(Debug, Clone)]
pub struct QuantizedVectors {
    /// Number of vectors.
    pub count: usize,
    /// Vector dimensionality.
    pub dim: usize,
    /// Quantized byte data for all vectors, packed contiguously.
    pub data: QuantizedData,
}

/// The actual quantized data, parameterized by the quantization scheme.
#[derive(Debug, Clone)]
pub enum QuantizedData {
    /// Raw f32 (no quantization).
    F32(Vec<f32>),
    /// Scalar-quantized u8 values (8-bit, 4× compression).
    U8 {
        bytes: Vec<u8>,
        /// Per-dimension min values for dequantization.
        mins: Vec<f32>,
        /// Per-dimension scales for dequantization.
        scales: Vec<f32>,
    },
    /// Scalar-quantized 4-bit nibble values packed two-per-byte (8× compression).
    ///
    /// Two consecutive dimensions are packed into a single byte:
    /// - high nibble (bits 7–4) → even dimension `d`
    /// - low  nibble (bits 3–0) → odd  dimension `d+1`
    ///
    /// For odd-dimensional vectors the last dimension is stored in the high
    /// nibble of the final byte with the low nibble set to 0.
    Nibble {
        /// Packed nibble bytes; `ceil(dim/2)` bytes per vector.
        bytes: Vec<u8>,
        /// Per-dimension min values for dequantization.
        mins: Vec<f32>,
        /// Per-dimension scales for dequantization.
        scales: Vec<f32>,
    },
}

impl QuantizedData {
    /// Get the raw f32 vector for a specific index.
    pub fn get_f32(&self, idx: usize, dim: usize) -> Option<Vec<f32>> {
        match self {
            QuantizedData::F32(data) => {
                let start = idx * dim;
                let end = start + dim;
                if end <= data.len() {
                    Some(data[start..end].to_vec())
                } else {
                    None
                }
            }
            QuantizedData::U8 {
                bytes,
                mins,
                scales,
            } => {
                let start = idx * dim;
                let end = start + dim;
                if end <= bytes.len() {
                    let mut out = vec![0.0f32; dim];
                    Sq8Params::decode_slices_into(mins, scales, &bytes[start..end], &mut out);
                    Some(out)
                } else {
                    None
                }
            }
            QuantizedData::Nibble {
                bytes,
                mins,
                scales,
            } => {
                // Each vector uses `ceil(dim/2)` bytes.
                let bytes_per_vec = dim.div_ceil(2);
                let byte_start = idx * bytes_per_vec;
                let byte_end = byte_start + bytes_per_vec;
                if byte_end > bytes.len() {
                    return None;
                }
                let mut vec = Vec::with_capacity(dim);
                for d in 0..dim {
                    let byte_idx = byte_start + d / 2;
                    let nibble = if d % 2 == 0 {
                        (bytes[byte_idx] >> 4) & 0x0F
                    } else {
                        bytes[byte_idx] & 0x0F
                    };
                    vec.push(mins[d] + (nibble as f32 / 15.0) * scales[d]);
                }
                Some(vec)
            }
        }
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Trait
// ─────────────────────────────────────────────────────────────────────────────

/// A vector quantizer that compresses f32 vectors for space-efficient storage.
pub trait Quantizer: Send + Sync {
    /// Quantize a batch of vectors.
    fn quantize(&self, vectors: &[Vec<f32>]) -> Result<QuantizedVectors>;

    /// Compute an approximate distance from a full-precision query to a
    /// quantized stored vector by index.
    fn distance(&self, query: &[f32], quantized: &QuantizedData, id: usize) -> Result<f32>;

    /// Human-readable name.
    fn name(&self) -> &'static str;
}

// ─────────────────────────────────────────────────────────────────────────────
// NoneQuantizer
// ─────────────────────────────────────────────────────────────────────────────

/// Passthrough — stores raw f32 vectors without compression.
#[derive(Debug, Default, Clone)]
pub struct NoneQuantizer;

impl Quantizer for NoneQuantizer {
    fn quantize(&self, vectors: &[Vec<f32>]) -> Result<QuantizedVectors> {
        let dim = vectors.first().map(|v| v.len()).unwrap_or(0);
        let flat: Vec<f32> = vectors.iter().flat_map(|v| v.iter().copied()).collect();
        Ok(QuantizedVectors {
            count: vectors.len(),
            dim,
            data: QuantizedData::F32(flat),
        })
    }

    fn distance(&self, query: &[f32], quantized: &QuantizedData, id: usize) -> Result<f32> {
        let dim = query.len();
        if let QuantizedData::F32(data) = quantized {
            let start = id * dim;
            let end = start + dim;
            if end <= data.len() {
                return Ok(crate::distance::l2_squared_simd(query, &data[start..end]));
            }
            return Err(XerjError::internal(format!(
                "NoneQuantizer: id {id} out of range"
            )));
        }
        let stored = quantized
            .get_f32(id, dim)
            .ok_or_else(|| XerjError::internal(format!("NoneQuantizer: id {id} out of range")))?;
        Ok(crate::distance::l2_squared_simd(query, &stored))
    }

    fn name(&self) -> &'static str {
        "none"
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Scalar8Quantizer
// ─────────────────────────────────────────────────────────────────────────────

/// Scalar quantization: maps each f32 dimension linearly to a u8.
///
/// Each dimension gets its own `min` and `scale` computed from the training
/// set, so the quantization is adaptive to the actual data distribution.
///
/// Encoding size: 1 byte per dimension vs. 4 bytes for f32 — 4x. On the kNN
/// serving path that ratio is realized by [`crate::sq8_codes::Sq8CodeStore`]
/// (issue #392): codes are written at ingest into a flat, slot-addressed u8
/// array with a codebook fitted from the ingested vectors, and queries score
/// against those codes instead of re-quantizing each candidate's f32 vector.
#[derive(Debug, Default, Clone)]
pub struct Scalar8Quantizer;

impl Scalar8Quantizer {
    /// Encode a single f32 dimension value to u8.
    #[cfg(test)]
    #[inline]
    fn encode_dim(value: f32, min: f32, scale: f32) -> u8 {
        if scale == 0.0 {
            return 0;
        }
        let normalized = (value - min) / scale;
        (normalized * 255.0).round().clamp(0.0, 255.0) as u8
    }

    /// Decode a u8 back to an approximate f32.
    #[cfg(test)]
    #[inline]
    fn decode_dim(byte: u8, min: f32, scale: f32) -> f32 {
        min + (byte as f32 / 255.0) * scale
    }
}

impl Quantizer for Scalar8Quantizer {
    fn quantize(&self, vectors: &[Vec<f32>]) -> Result<QuantizedVectors> {
        if vectors.is_empty() {
            return Ok(QuantizedVectors {
                count: 0,
                dim: 0,
                data: QuantizedData::U8 {
                    bytes: vec![],
                    mins: vec![],
                    scales: vec![],
                },
            });
        }

        let dim = vectors[0].len();

        // Compute per-dimension min and max
        let mut mins = vec![f32::MAX; dim];
        let mut maxs = vec![f32::MIN; dim];

        for vec in vectors {
            if vec.len() != dim {
                return Err(XerjError::invalid_mapping(
                    "Scalar8Quantizer: inconsistent vector dimensions",
                ));
            }
            Sq8Params::update_min_max_simd(vec, &mut mins, &mut maxs);
        }

        let scales: Vec<f32> = mins
            .iter()
            .zip(maxs.iter())
            .map(|(&mn, &mx)| mx - mn)
            .collect();

        // Encode all vectors
        let mut bytes = vec![0u8; vectors.len() * dim];
        for (i, vec) in vectors.iter().enumerate() {
            let start = i * dim;
            Sq8Params::encode_slices_into(&mins, &scales, vec, &mut bytes[start..start + dim]);
        }

        Ok(QuantizedVectors {
            count: vectors.len(),
            dim,
            data: QuantizedData::U8 {
                bytes,
                mins,
                scales,
            },
        })
    }

    fn distance(&self, query: &[f32], quantized: &QuantizedData, id: usize) -> Result<f32> {
        let (bytes, mins, scales) = match quantized {
            QuantizedData::U8 {
                bytes,
                mins,
                scales,
            } => (bytes, mins, scales),
            _ => {
                return Err(XerjError::internal(
                    "Scalar8Quantizer: wrong QuantizedData variant",
                ))
            }
        };

        let dim = query.len();
        let start = id * dim;
        let end = start + dim;

        if end > bytes.len() {
            return Err(XerjError::internal(format!(
                "Scalar8Quantizer: id {id} out of range"
            )));
        }

        Ok(sq8_l2_squared_simd(query, &bytes[start..end], mins, scales))
    }

    fn name(&self) -> &'static str {
        "scalar8"
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Sq8Params — serializable serving-path scalar8 codec
// ─────────────────────────────────────────────────────────────────────────────

/// Serializable per-dimension scalar-quantization (SQ8) parameters.
///
/// This is the serving-path counterpart to [`Scalar8Quantizer`]: instead of
/// packing a whole batch into one blob, it exposes a fitted codec cheap enough
/// to build per query.
///
/// Since issue #392 the PRIMARY serving path no longer builds one of these at
/// all: [`crate::sq8_codes::Sq8CodeStore`] holds the codes and the codebook at
/// ingest time (one flat u8 array, slot-addressed, widened and re-encoded when
/// a vector lands outside the fitted range), and kNN queries score by decoding
/// those codes. A document's score is therefore a function of the index state
/// alone, not of the candidate set the query happens to scan — the property
/// Lucene has and the per-query fit lacked.
///
/// `fit_borrowed` remains as the FALLBACK codec for the windows where the
/// store cannot serve — the open-time walk has not converged yet, a
/// publication is racing source visibility, or coverage is broken by a
/// wrong-dimension write. There the brute-force scan fits one of these over
/// exactly the candidate vectors it is about to score, quantizes each
/// candidate's current vector through it, dequantizes straight back, and drops
/// it. That keeps the #371 guarantee — **no SQ8 state outlives the query**, so
/// an updated document can never be scored on a stale code — at the cost that
/// scores in that fallback window depend on the candidate set (each by at most
/// SQ8's own 1/255 quantization step).
///
/// History (#371): both a per-document `doc_id -> Vec<u8>` code map and a
/// per-field cached codebook were tried before this type existed, and both
/// were write-once in practice: the map never recomputed a document's codes
/// after an update, and the codebook, fitted from the first ~1000 vectors a
/// field was ever scanned with, silently *clamped* every later vector into
/// that range — so a document overwritten with its own negation decoded
/// straight back to its old value and kept ranking first at cosine 1.000000.
/// The ingest-time store does not repeat that defect class structurally: an
/// out-of-range value extends the range and every live code is re-encoded
/// through a decode/encode round trip (each stored value moves by at most the
/// new quantization step), so clamping cannot occur.
///
/// `mins[d]`/`scales[d]` are the per-dimension minimum and range (`max-min`)
/// observed in the fitting sample. `encode` maps `v[d]` linearly to a u8 in
/// `[0,255]`; `decode` reverses it. A zero scale (constant dimension) encodes
/// to 0 and decodes back to `min`. The encode/decode math is bit-for-bit
/// identical to [`Scalar8Quantizer`]'s private `encode_dim`/`decode_dim`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Sq8Params {
    /// Per-dimension minimum value.
    pub mins: Vec<f32>,
    /// Per-dimension scale (`max - min`).
    pub scales: Vec<f32>,
}

impl Sq8Params {
    /// Fit per-dimension min/max over `sample`.
    ///
    /// `dim` is the required vector dimensionality; sample vectors of a
    /// different length are skipped. If no usable vector is present the
    /// params degenerate to zero scale (every code becomes 0, decoding to 0).
    pub fn fit(sample: &[Vec<f32>], dim: usize) -> Sq8Params {
        Sq8Params::fit_borrowed(sample.iter().map(|v| v.as_slice()), dim)
    }

    /// Fit per-dimension min/max over borrowed vectors.
    ///
    /// Identical math to [`Sq8Params::fit`], without requiring the caller to
    /// own the fitting sample. The kNN serving path fits over exactly the
    /// candidate vectors it is about to encode — which it already holds — so
    /// this lets it do that without copying the candidate set to build a
    /// sample. Fitting over the encoded set is also what makes clamping
    /// impossible on that path: every value encoded is inside `[min,max]` by
    /// construction (#371).
    pub fn fit_borrowed<'a, I>(sample: I, dim: usize) -> Sq8Params
    where
        I: IntoIterator<Item = &'a [f32]>,
    {
        let mut mins = vec![f32::MAX; dim];
        let mut maxs = vec![f32::MIN; dim];
        let mut seen = false;
        for v in sample {
            if v.len() != dim {
                continue;
            }
            seen = true;
            Self::update_min_max_simd(v, &mut mins, &mut maxs);
        }
        if !seen {
            mins = vec![0.0; dim];
            maxs = vec![0.0; dim];
        }
        let scales = mins
            .iter()
            .zip(maxs.iter())
            .map(|(&mn, &mx)| mx - mn)
            .collect();
        Sq8Params { mins, scales }
    }

    /// Vector dimensionality this codec was fitted for.
    #[inline]
    pub fn dim(&self) -> usize {
        self.mins.len()
    }

    /// Encode a full-precision vector to one u8 per dimension.
    #[inline]
    pub fn encode(&self, v: &[f32]) -> Vec<u8> {
        let mut out = vec![0u8; v.len()];
        self.encode_into(v, &mut out);
        out
    }

    /// Encode into a caller-provided buffer, avoiding per-document allocation
    /// on the hot kNN scan. `out` must be at least `v.len()` long.
    ///
    /// This is the counterpart to [`Sq8Params::decode_into`]: the scan
    /// quantizes each candidate's current vector and dequantizes it straight
    /// back, so a `scalar8` score is computed from 1-byte-per-dimension codes
    /// without anything having to cache those codes per document.
    #[inline]
    pub fn encode_into(&self, v: &[f32], out: &mut [u8]) {
        Self::encode_slices_into(&self.mins, &self.scales, v, out);
    }

    /// Encode `v` into `out` given borrowed `mins` and `scales` slices without
    /// constructing an owned [`Sq8Params`]. Bit-identical to
    /// [`Scalar8Quantizer::encode_dim`] for every `f32` value (including
    /// `scale == 0.0`, NaN, infinities, and `.5` rounding ties).
    #[inline]
    pub fn encode_slices_into(mins: &[f32], scales: &[f32], v: &[f32], out: &mut [u8]) {
        let n = v.len();
        if mins.len() >= n && scales.len() >= n && out.len() >= n {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: NEON (`asimd`) is mandatory on all aarch64 targets,
                // and all slices were checked to have length >= `n`.
                unsafe {
                    sq8_encode_neon(&mins[..n], &scales[..n], &v[..n], &mut out[..n]);
                }
                return;
            }
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avx512f") {
                    // SAFETY: runtime check confirmed AVX-512F, and all slices
                    // were checked to have length >= `n`.
                    unsafe {
                        sq8_encode_avx512(&mins[..n], &scales[..n], &v[..n], &mut out[..n]);
                    }
                    return;
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: runtime check confirmed AVX2, and all slices
                    // were checked to have length >= `n`.
                    unsafe {
                        sq8_encode_avx2(&mins[..n], &scales[..n], &v[..n], &mut out[..n]);
                    }
                    return;
                }
            }
        }
        for (d, &x) in v.iter().enumerate() {
            let min = mins.get(d).copied().unwrap_or(0.0);
            let scale = scales.get(d).copied().unwrap_or(0.0);
            if scale == 0.0 {
                out[d] = 0u8;
                continue;
            }
            let normalized = (x - min) / scale;
            out[d] = (normalized * 255.0).round().clamp(0.0, 255.0) as u8;
        }
    }

    /// Update per-dimension `mins` and `maxs` from `v`, bit-identical to
    /// `if x < mins[d] { mins[d] = x; } if x > maxs[d] { maxs[d] = x; }`.
    #[inline]
    pub(crate) fn update_min_max_simd(v: &[f32], mins: &mut [f32], maxs: &mut [f32]) {
        let n = v.len().min(mins.len()).min(maxs.len());
        #[cfg(target_arch = "aarch64")]
        {
            // SAFETY: NEON is mandatory on aarch64 and slices have len >= `n`.
            unsafe {
                sq8_update_min_max_neon(&v[..n], &mut mins[..n], &mut maxs[..n]);
            }
            return;
        }
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                // SAFETY: runtime check confirmed AVX-512F and slices have len >= `n`.
                unsafe {
                    sq8_update_min_max_avx512(&v[..n], &mut mins[..n], &mut maxs[..n]);
                }
                return;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: runtime check confirmed AVX2 and slices have len >= `n`.
                unsafe {
                    sq8_update_min_max_avx2(&v[..n], &mut mins[..n], &mut maxs[..n]);
                }
                return;
            }
        }
        #[allow(unreachable_code)]
        for d in 0..n {
            let x = v[d];
            if x < mins[d] {
                mins[d] = x;
            }
            if x > maxs[d] {
                maxs[d] = x;
            }
        }
    }

    /// Decode a code slice back to approximate f32 values (allocating).
    #[inline]
    pub fn decode(&self, codes: &[u8]) -> Vec<f32> {
        let mut out = vec![0.0f32; codes.len()];
        self.decode_into(codes, &mut out);
        out
    }

    /// Decode into a caller-provided buffer, avoiding per-score allocation on
    /// the hot kNN scan. `out` must be at least `codes.len()` long.
    #[inline]
    pub fn decode_into(&self, codes: &[u8], out: &mut [f32]) {
        Self::decode_slices_into(&self.mins, &self.scales, codes, out);
    }

    /// Decode `codes` into `out` given borrowed `mins` and `scales` slices.
    /// Bit-identical to `min + (b as f32 / 255.0) * scale`.
    #[inline]
    pub fn decode_slices_into(mins: &[f32], scales: &[f32], codes: &[u8], out: &mut [f32]) {
        let n = codes.len();
        if mins.len() >= n && scales.len() >= n && out.len() >= n {
            #[cfg(target_arch = "aarch64")]
            {
                // SAFETY: NEON is mandatory on aarch64 and slices have len >= `n`.
                unsafe {
                    sq8_decode_neon(&mins[..n], &scales[..n], &codes[..n], &mut out[..n]);
                }
                return;
            }
            #[cfg(target_arch = "x86_64")]
            {
                if std::arch::is_x86_feature_detected!("avx512f") {
                    // SAFETY: runtime check confirmed AVX-512F and slices have len >= `n`.
                    unsafe {
                        sq8_decode_avx512(&mins[..n], &scales[..n], &codes[..n], &mut out[..n]);
                    }
                    return;
                }
                if std::arch::is_x86_feature_detected!("avx2") {
                    // SAFETY: runtime check confirmed AVX2 and slices have len >= `n`.
                    unsafe {
                        sq8_decode_avx2(&mins[..n], &scales[..n], &codes[..n], &mut out[..n]);
                    }
                    return;
                }
            }
        }
        for (d, &b) in codes.iter().enumerate() {
            let min = mins.get(d).copied().unwrap_or(0.0);
            let scale = scales.get(d).copied().unwrap_or(0.0);
            out[d] = min + (b as f32 / 255.0) * scale;
        }
    }

    /// SIMD-accelerated fused squared L2 distance between `query` and encoded
    /// `codes`, decoding in registers without writing an intermediate f32 buffer.
    #[inline]
    pub fn l2_squared_codes(&self, query: &[f32], codes: &[u8]) -> f32 {
        sq8_l2_squared_simd(query, codes, &self.mins, &self.scales)
    }

    /// SIMD-accelerated fused dot product between `query` and encoded `codes`,
    /// decoding in registers without writing an intermediate f32 buffer.
    #[inline]
    pub fn dot_codes(&self, query: &[f32], codes: &[u8]) -> f32 {
        sq8_dot_simd(query, codes, &self.mins, &self.scales)
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// SQ8 SIMD kernels (ARM64 NEON + x86_64 AVX2)
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sq8_update_min_max_neon(v: &[f32], mins: &mut [f32], maxs: &mut [f32]) {
    use std::arch::aarch64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_mut_ptr();
    let pmax = maxs.as_mut_ptr();
    let mut i = 0usize;
    while i + 4 <= n {
        let vx = vld1q_f32(pv.add(i));
        let vmin = vld1q_f32(pmin.add(i));
        let vmax = vld1q_f32(pmax.add(i));
        // Exact IEEE `<` / `>` selection: bit-identical to `if x < min / if x > max`
        // including NaN and -0.0/+0.0 semantics.
        let new_min = vbslq_f32(vcltq_f32(vx, vmin), vx, vmin);
        let new_max = vbslq_f32(vcgtq_f32(vx, vmax), vx, vmax);
        vst1q_f32(pmin.add(i), new_min);
        vst1q_f32(pmax.add(i), new_max);
        i += 4;
    }
    while i < n {
        let x = *pv.add(i);
        if x < *pmin.add(i) {
            *pmin.add(i) = x;
        }
        if x > *pmax.add(i) {
            *pmax.add(i) = x;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sq8_update_min_max_avx2(v: &[f32], mins: &mut [f32], maxs: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_mut_ptr();
    let pmax = maxs.as_mut_ptr();
    let mut i = 0usize;
    while i + 8 <= n {
        let vx = _mm256_loadu_ps(pv.add(i));
        let vmin = _mm256_loadu_ps(pmin.add(i));
        let vmax = _mm256_loadu_ps(pmax.add(i));
        let lt_mask = _mm256_cmp_ps::<_CMP_LT_OQ>(vx, vmin);
        let gt_mask = _mm256_cmp_ps::<_CMP_GT_OQ>(vx, vmax);
        _mm256_storeu_ps(pmin.add(i), _mm256_blendv_ps(vmin, vx, lt_mask));
        _mm256_storeu_ps(pmax.add(i), _mm256_blendv_ps(vmax, vx, gt_mask));
        i += 8;
    }
    while i < n {
        let x = *pv.add(i);
        if x < *pmin.add(i) {
            *pmin.add(i) = x;
        }
        if x > *pmax.add(i) {
            *pmax.add(i) = x;
        }
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sq8_encode_neon(mins: &[f32], scales: &[f32], v: &[f32], out: &mut [u8]) {
    use std::arch::aarch64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let vzero = vdupq_n_f32(0.0);
    let v255 = vdupq_n_f32(255.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let vx0 = vld1q_f32(pv.add(i));
        let vmin0 = vld1q_f32(pmin.add(i));
        let vscale0 = vld1q_f32(pscale.add(i));
        let norm0 = vdivq_f32(vsubq_f32(vx0, vmin0), vscale0);
        // `vrndaq_f32` (`FRINTA`) is IEEE round-ties-away-from-zero, exact match to `f32::round()`.
        let r0 = vrndaq_f32(vmulq_f32(norm0, v255));
        let c0 = vbslq_f32(vcgtq_f32(r0, v255), v255, r0);
        let c0 = vbslq_f32(vcgtq_f32(c0, vzero), c0, vzero);
        let nz0 = vmvnq_u32(vceqq_f32(vscale0, vzero));
        let u0 = vandq_u32(vcvtq_u32_f32(c0), nz0);

        let vx1 = vld1q_f32(pv.add(i + 4));
        let vmin1 = vld1q_f32(pmin.add(i + 4));
        let vscale1 = vld1q_f32(pscale.add(i + 4));
        let norm1 = vdivq_f32(vsubq_f32(vx1, vmin1), vscale1);
        let r1 = vrndaq_f32(vmulq_f32(norm1, v255));
        let c1 = vbslq_f32(vcgtq_f32(r1, v255), v255, r1);
        let c1 = vbslq_f32(vcgtq_f32(c1, vzero), c1, vzero);
        let nz1 = vmvnq_u32(vceqq_f32(vscale1, vzero));
        let u1 = vandq_u32(vcvtq_u32_f32(c1), nz1);

        let u16s = vcombine_u16(vqmovn_u32(u0), vqmovn_u32(u1));
        vst1_u8(pout.add(i), vqmovn_u16(u16s));
        i += 8;
    }
    while i < n {
        let scale = *pscale.add(i);
        if scale == 0.0 {
            *pout.add(i) = 0;
        } else {
            let normalized = (*pv.add(i) - *pmin.add(i)) / scale;
            *pout.add(i) = (normalized * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sq8_encode_avx2(mins: &[f32], scales: &[f32], v: &[f32], out: &mut [u8]) {
    use std::arch::x86_64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let vzero = _mm256_setzero_ps();
    let v255 = _mm256_set1_ps(255.0);
    // `nextafter(0.5f32, 0.0f32)` = 0.49999997f32: for every y in (0, 255),
    // `trunc(y + 0.49999997)` equals `y.round()` (ties-away-from-zero) bit-for-bit.
    let vhalf_down = _mm256_set1_ps(f32::from_bits(0x3eff_ffff));
    let mut i = 0usize;
    while i + 8 <= n {
        let vx = _mm256_loadu_ps(pv.add(i));
        let vmin = _mm256_loadu_ps(pmin.add(i));
        let vscale = _mm256_loadu_ps(pscale.add(i));
        let norm = _mm256_div_ps(_mm256_sub_ps(vx, vmin), vscale);
        let scaled = _mm256_mul_ps(norm, v255);
        // Clamp negative/NaN to 0 and >=255 to 255 before exact positive ties-away rounding.
        let pos_mask = _mm256_cmp_ps::<_CMP_GT_OQ>(scaled, vzero);
        let clamped_lo = _mm256_blendv_ps(vzero, scaled, pos_mask);
        let hi_mask = _mm256_cmp_ps::<_CMP_GT_OQ>(clamped_lo, v255);
        let clamped = _mm256_blendv_ps(clamped_lo, v255, hi_mask);
        let rounded = _mm256_round_ps::<{ _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC }>(_mm256_add_ps(
            clamped, vhalf_down,
        ));
        let nz_mask = _mm256_cmp_ps::<_CMP_NEQ_OQ>(vscale, vzero);
        let masked = _mm256_and_ps(rounded, nz_mask);
        let i32s = _mm256_cvttps_epi32(masked);
        // Pack 8 × i32 in [0, 255] down to 8 × u8.
        let lo128 = _mm256_castsi256_si128(i32s);
        let hi128 = _mm256_extracti128_si256::<1>(i32s);
        let u16s = _mm_packus_epi32(lo128, hi128);
        let u8s = _mm_packus_epi16(u16s, u16s);
        let packed = _mm_cvtsi128_si64(u8s) as u64;
        std::ptr::copy_nonoverlapping(packed.to_ne_bytes().as_ptr(), pout.add(i), 8);
        i += 8;
    }
    while i < n {
        let scale = *pscale.add(i);
        if scale == 0.0 {
            *pout.add(i) = 0;
        } else {
            let normalized = (*pv.add(i) - *pmin.add(i)) / scale;
            *pout.add(i) = (normalized * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        i += 1;
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sq8_decode_neon(mins: &[f32], scales: &[f32], codes: &[u8], out: &mut [f32]) {
    use std::arch::aarch64::*;
    let n = codes.len();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let v255 = vdupq_n_f32(255.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let u8s = vld1_u8(pc.add(i));
        let u16s = vmovl_u8(u8s);
        let f0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16s)));
        let f1 = vcvtq_f32_u32(vmovl_u16(vget_high_u16(u16s)));
        // Separate `vdivq_f32`, `vmulq_f32`, `vaddq_f32` (no FMA) so every bit
        // matches `min + (b as f32 / 255.0) * scale`.
        let d0 = vaddq_f32(
            vld1q_f32(pmin.add(i)),
            vmulq_f32(vdivq_f32(f0, v255), vld1q_f32(pscale.add(i))),
        );
        let d1 = vaddq_f32(
            vld1q_f32(pmin.add(i + 4)),
            vmulq_f32(vdivq_f32(f1, v255), vld1q_f32(pscale.add(i + 4))),
        );
        vst1q_f32(pout.add(i), d0);
        vst1q_f32(pout.add(i + 4), d1);
        i += 8;
    }
    while i < n {
        *pout.add(i) = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sq8_decode_avx2(mins: &[f32], scales: &[f32], codes: &[u8], out: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = codes.len();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let v255 = _mm256_set1_ps(255.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let u8s = _mm_loadl_epi64(pc.add(i) as *const __m128i);
        let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(u8s));
        let d = _mm256_add_ps(
            _mm256_loadu_ps(pmin.add(i)),
            _mm256_mul_ps(_mm256_div_ps(f, v255), _mm256_loadu_ps(pscale.add(i))),
        );
        _mm256_storeu_ps(pout.add(i), d);
        i += 8;
    }
    while i < n {
        *pout.add(i) = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        i += 1;
    }
}

#[inline]
fn sq8_l2_squared_simd(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    let n = query
        .len()
        .min(codes.len())
        .min(mins.len())
        .min(scales.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is mandatory on aarch64 and slices have len >= `n`.
        return unsafe { sq8_l2_squared_neon(&query[..n], &codes[..n], &mins[..n], &scales[..n]) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F and slices have len >= `n`.
            return unsafe {
                sq8_l2_squared_avx512(&query[..n], &codes[..n], &mins[..n], &scales[..n])
            };
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            if std::arch::is_x86_feature_detected!("fma") {
                // SAFETY: runtime check confirmed AVX2 + FMA and slices have len >= `n`.
                return unsafe {
                    sq8_l2_squared_avx2_fma(&query[..n], &codes[..n], &mins[..n], &scales[..n])
                };
            }
            // SAFETY: runtime check confirmed AVX2 and slices have len >= `n`.
            return unsafe {
                sq8_l2_squared_avx2(&query[..n], &codes[..n], &mins[..n], &scales[..n])
            };
        }
    }
    #[allow(unreachable_code)]
    {
        let mut sum = 0.0f32;
        for d in 0..n {
            let stored = mins[d] + (codes[d] as f32 / 255.0) * scales[d];
            let diff = query[d] - stored;
            sum += diff * diff;
        }
        sum
    }
}

#[inline]
fn sq8_dot_simd(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    let n = query
        .len()
        .min(codes.len())
        .min(mins.len())
        .min(scales.len());
    #[cfg(target_arch = "aarch64")]
    {
        // SAFETY: NEON is mandatory on aarch64 and slices have len >= `n`.
        return unsafe { sq8_dot_neon(&query[..n], &codes[..n], &mins[..n], &scales[..n]) };
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F and slices have len >= `n`.
            return unsafe { sq8_dot_avx512(&query[..n], &codes[..n], &mins[..n], &scales[..n]) };
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            if std::arch::is_x86_feature_detected!("fma") {
                // SAFETY: runtime check confirmed AVX2 + FMA and slices have len >= `n`.
                return unsafe {
                    sq8_dot_avx2_fma(&query[..n], &codes[..n], &mins[..n], &scales[..n])
                };
            }
            // SAFETY: runtime check confirmed AVX2 and slices have len >= `n`.
            return unsafe { sq8_dot_avx2(&query[..n], &codes[..n], &mins[..n], &scales[..n]) };
        }
    }
    #[allow(unreachable_code)]
    {
        let mut sum = 0.0f32;
        for d in 0..n {
            let stored = mins[d] + (codes[d] as f32 / 255.0) * scales[d];
            sum += query[d] * stored;
        }
        sum
    }
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sq8_l2_squared_neon(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = vdupq_n_f32(1.0 / 255.0);
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let u16s = vmovl_u8(vld1_u8(pc.add(i)));
        let f0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16s)));
        let f1 = vcvtq_f32_u32(vmovl_u16(vget_high_u16(u16s)));
        let s0 = vfmaq_f32(
            vld1q_f32(pmin.add(i)),
            vmulq_f32(f0, vinv255),
            vld1q_f32(pscale.add(i)),
        );
        let s1 = vfmaq_f32(
            vld1q_f32(pmin.add(i + 4)),
            vmulq_f32(f1, vinv255),
            vld1q_f32(pscale.add(i + 4)),
        );
        let d0 = vsubq_f32(vld1q_f32(pq.add(i)), s0);
        let d1 = vsubq_f32(vld1q_f32(pq.add(i + 4)), s1);
        acc0 = vfmaq_f32(acc0, d0, d0);
        acc1 = vfmaq_f32(acc1, d1, d1);
        i += 8;
    }
    let mut sum = vaddvq_f32(vaddq_f32(acc0, acc1));
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        let diff = *pq.add(i) - stored;
        sum += diff * diff;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "aarch64")]
#[target_feature(enable = "neon")]
unsafe fn sq8_dot_neon(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::aarch64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = vdupq_n_f32(1.0 / 255.0);
    let mut acc0 = vdupq_n_f32(0.0);
    let mut acc1 = vdupq_n_f32(0.0);
    let mut i = 0usize;
    while i + 8 <= n {
        let u16s = vmovl_u8(vld1_u8(pc.add(i)));
        let f0 = vcvtq_f32_u32(vmovl_u16(vget_low_u16(u16s)));
        let f1 = vcvtq_f32_u32(vmovl_u16(vget_high_u16(u16s)));
        let s0 = vfmaq_f32(
            vld1q_f32(pmin.add(i)),
            vmulq_f32(f0, vinv255),
            vld1q_f32(pscale.add(i)),
        );
        let s1 = vfmaq_f32(
            vld1q_f32(pmin.add(i + 4)),
            vmulq_f32(f1, vinv255),
            vld1q_f32(pscale.add(i + 4)),
        );
        acc0 = vfmaq_f32(acc0, vld1q_f32(pq.add(i)), s0);
        acc1 = vfmaq_f32(acc1, vld1q_f32(pq.add(i + 4)), s1);
        i += 8;
    }
    let mut sum = vaddvq_f32(vaddq_f32(acc0, acc1));
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        sum += *pq.add(i) * stored;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn hsum256_sq8(v: std::arch::x86_64::__m256) -> f32 {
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
unsafe fn sq8_l2_squared_avx2(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm256_set1_ps(1.0 / 255.0);
    let mut acc = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= n {
        let u8s = _mm_loadl_epi64(pc.add(i) as *const __m128i);
        let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(u8s));
        let stored = _mm256_add_ps(
            _mm256_loadu_ps(pmin.add(i)),
            _mm256_mul_ps(_mm256_mul_ps(f, vinv255), _mm256_loadu_ps(pscale.add(i))),
        );
        let diff = _mm256_sub_ps(_mm256_loadu_ps(pq.add(i)), stored);
        acc = _mm256_add_ps(acc, _mm256_mul_ps(diff, diff));
        i += 8;
    }
    let mut sum = hsum256_sq8(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        let diff = *pq.add(i) - stored;
        sum += diff * diff;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn sq8_dot_avx2(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm256_set1_ps(1.0 / 255.0);
    let mut acc = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 8 <= n {
        let u8s = _mm_loadl_epi64(pc.add(i) as *const __m128i);
        let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(u8s));
        let stored = _mm256_add_ps(
            _mm256_loadu_ps(pmin.add(i)),
            _mm256_mul_ps(_mm256_mul_ps(f, vinv255), _mm256_loadu_ps(pscale.add(i))),
        );
        acc = _mm256_add_ps(acc, _mm256_mul_ps(_mm256_loadu_ps(pq.add(i)), stored));
        i += 8;
    }
    let mut sum = hsum256_sq8(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        sum += *pq.add(i) * stored;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn sq8_l2_squared_avx2_fma(
    query: &[f32],
    codes: &[u8],
    mins: &[f32],
    scales: &[f32],
) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm256_set1_ps(1.0 / 255.0);
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 16 <= n {
        let f0 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i) as *const __m128i
        )));
        let f1 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i + 8) as *const __m128i
        )));
        let s0 = _mm256_fmadd_ps(
            _mm256_mul_ps(f0, vinv255),
            _mm256_loadu_ps(pscale.add(i)),
            _mm256_loadu_ps(pmin.add(i)),
        );
        let s1 = _mm256_fmadd_ps(
            _mm256_mul_ps(f1, vinv255),
            _mm256_loadu_ps(pscale.add(i + 8)),
            _mm256_loadu_ps(pmin.add(i + 8)),
        );
        let d0 = _mm256_sub_ps(_mm256_loadu_ps(pq.add(i)), s0);
        let d1 = _mm256_sub_ps(_mm256_loadu_ps(pq.add(i + 8)), s1);
        acc0 = _mm256_fmadd_ps(d0, d0, acc0);
        acc1 = _mm256_fmadd_ps(d1, d1, acc1);
        i += 16;
    }
    let mut acc = _mm256_add_ps(acc0, acc1);
    while i + 8 <= n {
        let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i) as *const __m128i
        )));
        let stored = _mm256_fmadd_ps(
            _mm256_mul_ps(f, vinv255),
            _mm256_loadu_ps(pscale.add(i)),
            _mm256_loadu_ps(pmin.add(i)),
        );
        let diff = _mm256_sub_ps(_mm256_loadu_ps(pq.add(i)), stored);
        acc = _mm256_fmadd_ps(diff, diff, acc);
        i += 8;
    }
    let mut sum = hsum256_sq8(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        let diff = *pq.add(i) - stored;
        sum += diff * diff;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,fma")]
unsafe fn sq8_dot_avx2_fma(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm256_set1_ps(1.0 / 255.0);
    let mut acc0 = _mm256_setzero_ps();
    let mut acc1 = _mm256_setzero_ps();
    let mut i = 0usize;
    while i + 16 <= n {
        let f0 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i) as *const __m128i
        )));
        let f1 = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i + 8) as *const __m128i
        )));
        let s0 = _mm256_fmadd_ps(
            _mm256_mul_ps(f0, vinv255),
            _mm256_loadu_ps(pscale.add(i)),
            _mm256_loadu_ps(pmin.add(i)),
        );
        let s1 = _mm256_fmadd_ps(
            _mm256_mul_ps(f1, vinv255),
            _mm256_loadu_ps(pscale.add(i + 8)),
            _mm256_loadu_ps(pmin.add(i + 8)),
        );
        acc0 = _mm256_fmadd_ps(_mm256_loadu_ps(pq.add(i)), s0, acc0);
        acc1 = _mm256_fmadd_ps(_mm256_loadu_ps(pq.add(i + 8)), s1, acc1);
        i += 16;
    }
    let mut acc = _mm256_add_ps(acc0, acc1);
    while i + 8 <= n {
        let f = _mm256_cvtepi32_ps(_mm256_cvtepu8_epi32(_mm_loadl_epi64(
            pc.add(i) as *const __m128i
        )));
        let stored = _mm256_fmadd_ps(
            _mm256_mul_ps(f, vinv255),
            _mm256_loadu_ps(pscale.add(i)),
            _mm256_loadu_ps(pmin.add(i)),
        );
        acc = _mm256_fmadd_ps(_mm256_loadu_ps(pq.add(i)), stored, acc);
        i += 8;
    }
    let mut sum = hsum256_sq8(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        sum += *pq.add(i) * stored;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn sq8_update_min_max_avx512(v: &[f32], mins: &mut [f32], maxs: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_mut_ptr();
    let pmax = maxs.as_mut_ptr();
    let mut i = 0usize;
    while i + 16 <= n {
        let vx = _mm512_loadu_ps(pv.add(i));
        let vmin = _mm512_loadu_ps(pmin.add(i));
        let vmax = _mm512_loadu_ps(pmax.add(i));
        // Exact IEEE `<` / `>` selection: bit-identical to `if x < min / if x > max`
        // including NaN and -0.0/+0.0 semantics.
        let lt_mask = _mm512_cmp_ps_mask::<_CMP_LT_OQ>(vx, vmin);
        let gt_mask = _mm512_cmp_ps_mask::<_CMP_GT_OQ>(vx, vmax);
        _mm512_storeu_ps(pmin.add(i), _mm512_mask_blend_ps(lt_mask, vmin, vx));
        _mm512_storeu_ps(pmax.add(i), _mm512_mask_blend_ps(gt_mask, vmax, vx));
        i += 16;
    }
    while i < n {
        let x = *pv.add(i);
        if x < *pmin.add(i) {
            *pmin.add(i) = x;
        }
        if x > *pmax.add(i) {
            *pmax.add(i) = x;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn sq8_encode_avx512(mins: &[f32], scales: &[f32], v: &[f32], out: &mut [u8]) {
    use std::arch::x86_64::*;
    let n = v.len();
    let pv = v.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let vzero = _mm512_setzero_ps();
    let v255 = _mm512_set1_ps(255.0);
    // `nextafter(0.5f32, 0.0f32)` = 0.49999997f32: for every y in (0, 255),
    // `trunc(y + 0.49999997)` equals `y.round()` (ties-away-from-zero) bit-for-bit.
    let vhalf_down = _mm512_set1_ps(f32::from_bits(0x3eff_ffff));
    let mut i = 0usize;
    while i + 16 <= n {
        let vx = _mm512_loadu_ps(pv.add(i));
        let vmin = _mm512_loadu_ps(pmin.add(i));
        let vscale = _mm512_loadu_ps(pscale.add(i));
        let norm = _mm512_div_ps(_mm512_sub_ps(vx, vmin), vscale);
        let scaled = _mm512_mul_ps(norm, v255);
        let pos_mask = _mm512_cmp_ps_mask::<_CMP_GT_OQ>(scaled, vzero);
        let clamped_lo = _mm512_mask_blend_ps(pos_mask, vzero, scaled);
        let hi_mask = _mm512_cmp_ps_mask::<_CMP_GT_OQ>(clamped_lo, v255);
        let clamped = _mm512_mask_blend_ps(hi_mask, clamped_lo, v255);
        let rounded = _mm512_roundscale_ps::<{ _MM_FROUND_TO_ZERO | _MM_FROUND_NO_EXC }>(
            _mm512_add_ps(clamped, vhalf_down),
        );
        let nz_mask = _mm512_cmp_ps_mask::<_CMP_NEQ_OQ>(vscale, vzero);
        let masked = _mm512_maskz_mov_ps(nz_mask, rounded);
        let i32s = _mm512_cvttps_epi32(masked);
        // Pack 16 × i32 in [0, 255] directly to 16 × u8 (`vpmovusdb`).
        let u8s = _mm512_cvtusepi32_epi8(i32s);
        _mm_storeu_si128(pout.add(i) as *mut __m128i, u8s);
        i += 16;
    }
    while i < n {
        let scale = *pscale.add(i);
        if scale == 0.0 {
            *pout.add(i) = 0;
        } else {
            let normalized = (*pv.add(i) - *pmin.add(i)) / scale;
            *pout.add(i) = (normalized * 255.0).round().clamp(0.0, 255.0) as u8;
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn sq8_decode_avx512(mins: &[f32], scales: &[f32], codes: &[u8], out: &mut [f32]) {
    use std::arch::x86_64::*;
    let n = codes.len();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let pout = out.as_mut_ptr();
    let v255 = _mm512_set1_ps(255.0);
    let mut i = 0usize;
    while i + 16 <= n {
        let u8s = _mm_loadu_si128(pc.add(i) as *const __m128i);
        let f = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(u8s));
        // Separate div/mul/add (no FMA) so every bit matches `min + (b as f32 / 255.0) * scale`.
        let d = _mm512_add_ps(
            _mm512_loadu_ps(pmin.add(i)),
            _mm512_mul_ps(_mm512_div_ps(f, v255), _mm512_loadu_ps(pscale.add(i))),
        );
        _mm512_storeu_ps(pout.add(i), d);
        i += 16;
    }
    while i < n {
        *pout.add(i) = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn sq8_l2_squared_avx512(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm512_set1_ps(1.0 / 255.0);
    let mut acc0 = _mm512_setzero_ps();
    let mut acc1 = _mm512_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        let f0 = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i) as *const __m128i
        )));
        let f1 = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i + 16) as *const __m128i
        )));
        let s0 = _mm512_fmadd_ps(
            _mm512_mul_ps(f0, vinv255),
            _mm512_loadu_ps(pscale.add(i)),
            _mm512_loadu_ps(pmin.add(i)),
        );
        let s1 = _mm512_fmadd_ps(
            _mm512_mul_ps(f1, vinv255),
            _mm512_loadu_ps(pscale.add(i + 16)),
            _mm512_loadu_ps(pmin.add(i + 16)),
        );
        let d0 = _mm512_sub_ps(_mm512_loadu_ps(pq.add(i)), s0);
        let d1 = _mm512_sub_ps(_mm512_loadu_ps(pq.add(i + 16)), s1);
        acc0 = _mm512_fmadd_ps(d0, d0, acc0);
        acc1 = _mm512_fmadd_ps(d1, d1, acc1);
        i += 32;
    }
    let mut acc = _mm512_add_ps(acc0, acc1);
    while i + 16 <= n {
        let f = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i) as *const __m128i
        )));
        let stored = _mm512_fmadd_ps(
            _mm512_mul_ps(f, vinv255),
            _mm512_loadu_ps(pscale.add(i)),
            _mm512_loadu_ps(pmin.add(i)),
        );
        let diff = _mm512_sub_ps(_mm512_loadu_ps(pq.add(i)), stored);
        acc = _mm512_fmadd_ps(diff, diff, acc);
        i += 16;
    }
    let mut sum = _mm512_reduce_add_ps(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        let diff = *pq.add(i) - stored;
        sum += diff * diff;
        i += 1;
    }
    sum
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
unsafe fn sq8_dot_avx512(query: &[f32], codes: &[u8], mins: &[f32], scales: &[f32]) -> f32 {
    use std::arch::x86_64::*;
    let n = query.len();
    let pq = query.as_ptr();
    let pc = codes.as_ptr();
    let pmin = mins.as_ptr();
    let pscale = scales.as_ptr();
    let vinv255 = _mm512_set1_ps(1.0 / 255.0);
    let mut acc0 = _mm512_setzero_ps();
    let mut acc1 = _mm512_setzero_ps();
    let mut i = 0usize;
    while i + 32 <= n {
        let f0 = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i) as *const __m128i
        )));
        let f1 = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i + 16) as *const __m128i
        )));
        let s0 = _mm512_fmadd_ps(
            _mm512_mul_ps(f0, vinv255),
            _mm512_loadu_ps(pscale.add(i)),
            _mm512_loadu_ps(pmin.add(i)),
        );
        let s1 = _mm512_fmadd_ps(
            _mm512_mul_ps(f1, vinv255),
            _mm512_loadu_ps(pscale.add(i + 16)),
            _mm512_loadu_ps(pmin.add(i + 16)),
        );
        acc0 = _mm512_fmadd_ps(_mm512_loadu_ps(pq.add(i)), s0, acc0);
        acc1 = _mm512_fmadd_ps(_mm512_loadu_ps(pq.add(i + 16)), s1, acc1);
        i += 32;
    }
    let mut acc = _mm512_add_ps(acc0, acc1);
    while i + 16 <= n {
        let f = _mm512_cvtepi32_ps(_mm512_cvtepu8_epi32(_mm_loadu_si128(
            pc.add(i) as *const __m128i
        )));
        let stored = _mm512_fmadd_ps(
            _mm512_mul_ps(f, vinv255),
            _mm512_loadu_ps(pscale.add(i)),
            _mm512_loadu_ps(pmin.add(i)),
        );
        acc = _mm512_fmadd_ps(_mm512_loadu_ps(pq.add(i)), stored, acc);
        i += 16;
    }
    let mut sum = _mm512_reduce_add_ps(acc);
    while i < n {
        let stored = *pmin.add(i) + (*pc.add(i) as f32 / 255.0) * *pscale.add(i);
        sum += *pq.add(i) * stored;
        i += 1;
    }
    sum
}

// ─────────────────────────────────────────────────────────────────────────────
// Scalar4Quantizer
// ─────────────────────────────────────────────────────────────────────────────

/// 4-bit scalar quantization: packs two dimensions into each byte (nibble encoding).
///
/// Each dimension is mapped to a value in `[0, 15]` using per-dimension min/max
/// statistics.  Two adjacent dimensions are stored in the high and low nibbles
/// of a single byte, giving **8× memory compression** vs. full-precision f32.
///
/// This is the recommended quantization scheme when vector count exceeds
/// `hnsw_offload_threshold` and memory must be conserved (see config).
/// Accuracy loss is typically 2–4% vs. 1–2% for [`Scalar8Quantizer`].
///
/// # Memory usage
/// - f32:     4 bytes/dim
/// - Scalar8: 1 byte/dim  (4× compression)
/// - Scalar4: 0.5 byte/dim (8× compression)
#[derive(Debug, Default, Clone)]
pub struct Scalar4Quantizer;

impl Scalar4Quantizer {
    /// Encode a single f32 dimension value to a 4-bit nibble `[0, 15]`.
    #[inline]
    fn encode_dim(value: f32, min: f32, scale: f32) -> u8 {
        if scale == 0.0 {
            return 0;
        }
        let normalized = (value - min) / scale;
        (normalized * 15.0).round().clamp(0.0, 15.0) as u8
    }

    /// Decode a nibble `[0, 15]` back to an approximate f32.
    #[inline]
    fn decode_dim(nibble: u8, min: f32, scale: f32) -> f32 {
        min + (nibble as f32 / 15.0) * scale
    }
}

impl Quantizer for Scalar4Quantizer {
    fn quantize(&self, vectors: &[Vec<f32>]) -> Result<QuantizedVectors> {
        if vectors.is_empty() {
            return Ok(QuantizedVectors {
                count: 0,
                dim: 0,
                data: QuantizedData::Nibble {
                    bytes: vec![],
                    mins: vec![],
                    scales: vec![],
                },
            });
        }

        let dim = vectors[0].len();

        // Compute per-dimension min and max.
        let mut mins = vec![f32::MAX; dim];
        let mut maxs = vec![f32::MIN; dim];

        for vec in vectors {
            if vec.len() != dim {
                return Err(XerjError::invalid_mapping(
                    "Scalar4Quantizer: inconsistent vector dimensions",
                ));
            }
            for (d, &v) in vec.iter().enumerate() {
                if v < mins[d] {
                    mins[d] = v;
                }
                if v > maxs[d] {
                    maxs[d] = v;
                }
            }
        }

        let scales: Vec<f32> = mins
            .iter()
            .zip(maxs.iter())
            .map(|(&mn, &mx)| mx - mn)
            .collect();

        // Each vector takes `ceil(dim/2)` bytes.
        let bytes_per_vec = dim.div_ceil(2);
        let mut bytes = Vec::with_capacity(vectors.len() * bytes_per_vec);

        for vec in vectors {
            let mut d = 0;
            while d < dim {
                let hi = Self::encode_dim(vec[d], mins[d], scales[d]);
                let lo = if d + 1 < dim {
                    Self::encode_dim(vec[d + 1], mins[d + 1], scales[d + 1])
                } else {
                    0u8
                };
                bytes.push((hi << 4) | (lo & 0x0F));
                d += 2;
            }
        }

        Ok(QuantizedVectors {
            count: vectors.len(),
            dim,
            data: QuantizedData::Nibble {
                bytes,
                mins,
                scales,
            },
        })
    }

    fn distance(&self, query: &[f32], quantized: &QuantizedData, id: usize) -> Result<f32> {
        let (bytes, mins, scales) = match quantized {
            QuantizedData::Nibble {
                bytes,
                mins,
                scales,
            } => (bytes, mins, scales),
            _ => {
                return Err(XerjError::internal(
                    "Scalar4Quantizer: wrong QuantizedData variant",
                ))
            }
        };

        let dim = query.len();
        let bytes_per_vec = dim.div_ceil(2);
        let byte_start = id * bytes_per_vec;
        let byte_end = byte_start + bytes_per_vec;

        if byte_end > bytes.len() {
            return Err(XerjError::internal(format!(
                "Scalar4Quantizer: id {id} out of range"
            )));
        }

        let dist: f32 = (0..dim)
            .map(|d| {
                let byte_idx = byte_start + d / 2;
                let nibble = if d % 2 == 0 {
                    (bytes[byte_idx] >> 4) & 0x0F
                } else {
                    bytes[byte_idx] & 0x0F
                };
                let stored = Self::decode_dim(nibble, mins[d], scales[d]);
                let diff = query[d] - stored;
                diff * diff
            })
            .sum();

        Ok(dist)
    }

    fn name(&self) -> &'static str {
        "scalar4"
    }
}

// ─────────────────────────────────────────────────────────────────────────────
// Tests
// ─────────────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f32, b: f32, tol: f32) -> bool {
        (a - b).abs() < tol
    }

    #[test]
    fn none_quantizer_roundtrip() {
        let q = NoneQuantizer;
        let vecs = vec![vec![1.0, 2.0, 3.0], vec![4.0, 5.0, 6.0]];
        let qv = q.quantize(&vecs).unwrap();

        let v0 = qv.data.get_f32(0, 3).unwrap();
        assert_eq!(v0, vec![1.0, 2.0, 3.0]);

        let v1 = qv.data.get_f32(1, 3).unwrap();
        assert_eq!(v1, vec![4.0, 5.0, 6.0]);
    }

    #[test]
    fn scalar8_roundtrip_approx() {
        let q = Scalar8Quantizer;
        let vecs = vec![vec![0.0, 0.5, 1.0], vec![0.2, 0.7, 0.9]];
        let qv = q.quantize(&vecs).unwrap();

        // Dequantized values should be close to originals (within ~1% error)
        let recovered = qv.data.get_f32(0, 3).unwrap();
        for (orig, rec) in vecs[0].iter().zip(recovered.iter()) {
            assert!(approx_eq(*orig, *rec, 0.02), "expected ~{orig}, got {rec}");
        }
    }

    #[test]
    fn scalar8_empty_input() {
        let q = Scalar8Quantizer;
        let qv = q.quantize(&[]).unwrap();
        assert_eq!(qv.count, 0);
    }

    #[test]
    fn scalar8_distance_ordering() {
        let q = Scalar8Quantizer;
        let vecs = vec![
            vec![1.0, 0.0, 0.0], // close to query
            vec![0.0, 0.0, 1.0], // far from query
        ];
        let qv = q.quantize(&vecs).unwrap();

        let query = vec![1.0, 0.0, 0.0];
        let d0 = q.distance(&query, &qv.data, 0).unwrap();
        let d1 = q.distance(&query, &qv.data, 1).unwrap();
        assert!(d0 < d1, "closer vector should have smaller distance");
    }

    #[test]
    fn scalar4_roundtrip_approx() {
        let q = Scalar4Quantizer;
        let vecs = vec![vec![0.0, 0.5, 1.0], vec![0.2, 0.7, 0.9]];
        let qv = q.quantize(&vecs).unwrap();
        // 4-bit gives 16 levels over the range — tolerance of ~7%
        let recovered = qv.data.get_f32(0, 3).unwrap();
        for (orig, rec) in vecs[0].iter().zip(recovered.iter()) {
            assert!((orig - rec).abs() < 0.08, "expected ~{orig}, got {rec}");
        }
    }

    #[test]
    fn scalar4_empty_input() {
        let q = Scalar4Quantizer;
        let qv = q.quantize(&[]).unwrap();
        assert_eq!(qv.count, 0);
    }

    #[test]
    fn scalar4_distance_ordering() {
        let q = Scalar4Quantizer;
        let vecs = vec![
            vec![1.0, 0.0, 0.0], // close to query
            vec![0.0, 0.0, 1.0], // far from query
        ];
        let qv = q.quantize(&vecs).unwrap();

        let query = vec![1.0, 0.0, 0.0];
        let d0 = q.distance(&query, &qv.data, 0).unwrap();
        let d1 = q.distance(&query, &qv.data, 1).unwrap();
        assert!(
            d0 < d1,
            "closer vector should have smaller distance (4-bit)"
        );
    }

    #[test]
    fn scalar4_memory_is_half_scalar8() {
        // For N vectors of dim D:
        //   scalar8 → N * D bytes
        //   scalar4 → N * ceil(D/2) bytes  ≈ N * D/2 bytes
        let q4 = Scalar4Quantizer;
        let q8 = Scalar8Quantizer;
        let vecs: Vec<Vec<f32>> = (0..10).map(|i| vec![i as f32; 64]).collect();

        let qv4 = q4.quantize(&vecs).unwrap();
        let qv8 = q8.quantize(&vecs).unwrap();

        let bytes4 = match &qv4.data {
            QuantizedData::Nibble { bytes, .. } => bytes.len(),
            _ => panic!(),
        };
        let bytes8 = match &qv8.data {
            QuantizedData::U8 { bytes, .. } => bytes.len(),
            _ => panic!(),
        };

        // scalar4 should use ≤ 55% of scalar8 byte count (target is 50%)
        assert!(
            bytes4 <= bytes8 * 55 / 100,
            "scalar4 ({bytes4} B) should be ~50% of scalar8 ({bytes8} B)"
        );
    }

    // ── Sq8Params (serving-path codec) ────────────────────────────────────────

    /// Tiny deterministic xorshift RNG so the recall/memory tests are
    /// reproducible without pulling in the `rand` crate.
    struct XorShift(u64);
    impl XorShift {
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        /// Standard-normal-ish sample via sum of 4 uniforms (CLT), in ~[-2,2].
        fn next_gauss(&mut self) -> f32 {
            let mut s = 0.0f32;
            for _ in 0..4 {
                s += (self.next_u64() as f64 / u64::MAX as f64) as f32;
            }
            s - 2.0 // mean 0
        }
    }

    fn l2_normalize(v: &mut [f32]) {
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
    }

    fn cosine_sim(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        if na > 0.0 && nb > 0.0 {
            dot / (na * nb)
        } else {
            0.0
        }
    }

    /// (b) MEMORY: SQ8 codes are ~4× smaller than the f32 vectors they encode.
    /// This is a property of the codec, measured here on the codec; since #392
    /// the engine realizes it on the kNN path too — the serving scan scores
    /// against the ingest-time code array ([`crate::sq8_codes::Sq8CodeStore`]),
    /// not the f32 `_source` vectors.
    #[test]
    fn sq8_store_is_quarter_of_f32() {
        let n = 2000usize;
        let dim = 128usize;
        let mut rng = XorShift(0x1234_5678_9abc_def0);
        let vecs: Vec<Vec<f32>> = (0..n)
            .map(|_| {
                let mut v: Vec<f32> = (0..dim).map(|_| rng.next_gauss()).collect();
                l2_normalize(&mut v);
                v
            })
            .collect();
        let params = Sq8Params::fit(&vecs, dim);
        let code_bytes: usize = vecs.iter().map(|v| params.encode(v).len()).sum();
        // params overhead is 2 * dim * 4 bytes, shared across all N vectors.
        let params_bytes = (params.mins.len() + params.scales.len()) * std::mem::size_of::<f32>();
        let f32_bytes = n * dim * std::mem::size_of::<f32>();
        let ratio = f32_bytes as f64 / (code_bytes + params_bytes) as f64;
        println!(
            "SQ8 memory: f32={f32_bytes}B codes={code_bytes}B params={params_bytes}B ratio={ratio:.3}x"
        );
        assert!(
            ratio >= 3.5,
            "SQ8 store should be >=3.5x smaller than f32, got {ratio:.3}x"
        );
    }

    /// (c) RECALL: scalar8 serving-path scoring keeps recall@10 >= 0.90 vs the
    /// exact (none) path over >=2000 vectors / >=100 queries at dim>=64.
    #[test]
    fn sq8_recall_at_10_above_090() {
        let n = 2000usize;
        let dim = 128usize;
        let k = 10usize;
        let queries = 100usize;
        let mut rng = XorShift(0xdead_beef_cafe_0001);

        // Corpus, L2-normalized (cosine convention, as the serving path does).
        let corpus: Vec<Vec<f32>> = (0..n)
            .map(|_| {
                let mut v: Vec<f32> = (0..dim).map(|_| rng.next_gauss()).collect();
                l2_normalize(&mut v);
                v
            })
            .collect();

        // Fit params from the first 1000 vectors (mirrors the engine's sample).
        let sample: Vec<Vec<f32>> = corpus.iter().take(1000).cloned().collect();
        let params = Sq8Params::fit(&sample, dim);
        let codes: Vec<Vec<u8>> = corpus.iter().map(|v| params.encode(v)).collect();

        let mut recall_sum = 0.0f64;
        let mut decoded = vec![0.0f32; dim];
        for _ in 0..queries {
            let q: Vec<f32> = (0..dim).map(|_| rng.next_gauss()).collect();

            // Exact (ground truth) top-k by cosine on the raw f32 corpus.
            let mut exact: Vec<(usize, f32)> = corpus
                .iter()
                .enumerate()
                .map(|(i, v)| (i, cosine_sim(&q, v)))
                .collect();
            exact.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
            let truth: std::collections::HashSet<usize> =
                exact.iter().take(k).map(|(i, _)| *i).collect();

            // Approximate top-k by cosine on the DECODED SQ8 codes.
            let mut approx: Vec<(usize, f32)> = codes
                .iter()
                .enumerate()
                .map(|(i, c)| {
                    params.decode_into(c, &mut decoded);
                    (i, cosine_sim(&q, &decoded))
                })
                .collect();
            approx.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());

            let hit = approx
                .iter()
                .take(k)
                .filter(|(i, _)| truth.contains(i))
                .count();
            recall_sum += hit as f64 / k as f64;
        }
        let mean_recall = recall_sum / queries as f64;
        println!("SQ8 recall@{k}: {mean_recall:.4} over {queries} queries / {n} vectors dim={dim}");
        assert!(
            mean_recall >= 0.90,
            "SQ8 recall@{k} should be >=0.90, got {mean_recall:.4}"
        );
    }

    #[test]
    fn sq8_simd_encode_decode_fit_are_bit_identical_to_scalar() {
        let mut rng = XorShift(0xface_b00c_1337_cafe);
        for dim in [1usize, 3, 4, 7, 8, 9, 15, 16, 17, 64, 128, 131] {
            let sample: Vec<Vec<f32>> = (0..32)
                .map(|_| (0..dim).map(|_| rng.next_gauss() * 3.0).collect())
                .collect();
            let params = Sq8Params::fit(&sample, dim);
            // Scalar reference fit
            let mut ref_mins = vec![f32::MAX; dim];
            let mut ref_maxs = vec![f32::MIN; dim];
            for v in &sample {
                for d in 0..dim {
                    if v[d] < ref_mins[d] {
                        ref_mins[d] = v[d];
                    }
                    if v[d] > ref_maxs[d] {
                        ref_maxs[d] = v[d];
                    }
                }
            }
            let ref_scales: Vec<f32> = ref_mins
                .iter()
                .zip(ref_maxs.iter())
                .map(|(&mn, &mx)| mx - mn)
                .collect();
            assert_eq!(params.mins, ref_mins, "dim={dim} mins mismatch");
            assert_eq!(params.scales, ref_scales, "dim={dim} scales mismatch");

            // Check bit-identical encode & decode on sample + out-of-range + tie vectors.
            for v in &sample {
                let got_codes = params.encode(v);
                let ref_codes: Vec<u8> = (0..dim)
                    .map(|d| Scalar8Quantizer::encode_dim(v[d], ref_mins[d], ref_scales[d]))
                    .collect();
                assert_eq!(got_codes, ref_codes, "dim={dim} encode mismatch");

                let got_dec = params.decode(&got_codes);
                let ref_dec: Vec<f32> = (0..dim)
                    .map(|d| Scalar8Quantizer::decode_dim(got_codes[d], ref_mins[d], ref_scales[d]))
                    .collect();
                for d in 0..dim {
                    assert_eq!(
                        got_dec[d].to_bits(),
                        ref_dec[d].to_bits(),
                        "dim={dim} d={d} decode bit mismatch"
                    );
                }

                // Fused SIMD distance matches decoded reference within float tolerance.
                let q = &sample[0];
                let ref_l2: f32 = q
                    .iter()
                    .zip(ref_dec.iter())
                    .map(|(a, b)| (a - b) * (a - b))
                    .sum();
                let got_l2 = params.l2_squared_codes(q, &got_codes);
                assert!(
                    (ref_l2 - got_l2).abs() <= 1e-3 * (1.0 + ref_l2.abs()),
                    "dim={dim} l2_squared_codes ref={ref_l2} got={got_l2}"
                );
                let ref_dot: f32 = q.iter().zip(ref_dec.iter()).map(|(a, b)| a * b).sum();
                let got_dot = params.dot_codes(q, &got_codes);
                assert!(
                    (ref_dot - got_dot).abs() <= 1e-3 * (1.0 + ref_dot.abs()),
                    "dim={dim} dot_codes ref={ref_dot} got={got_dot}"
                );
            }
        }

        // Edge cases: zero scale, exact .5 ties, 0.49999997, NaN, +/-inf, out-of-range.
        let mins = vec![0.0f32; 16];
        let mut scales = vec![255.0f32; 16];
        scales[0] = 0.0;
        let edge_v = vec![
            42.0,
            0.0,
            -5.0,
            300.0,
            0.5,
            1.5,
            2.5,
            254.5,
            f32::from_bits(0x3eff_ffff), // 0.49999997 -> must round to 0, NOT 1
            1.4999999,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
            -0.0,
            127.5,
            255.0,
        ];
        let params = Sq8Params {
            mins: mins.clone(),
            scales: scales.clone(),
        };
        let got = params.encode(&edge_v);
        let expected: Vec<u8> = (0..16)
            .map(|d| Scalar8Quantizer::encode_dim(edge_v[d], mins[d], scales[d]))
            .collect();
        assert_eq!(got, expected, "edge-case encode must be bit-identical");

        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx512f") {
            let mut avx512_out = vec![0u8; 16];
            unsafe { sq8_encode_avx512(&mins, &scales, &edge_v, &mut avx512_out) };
            assert_eq!(avx512_out, expected, "avx512 edge-case encode mismatch");
            let mut avx512_dec = vec![0.0f32; 16];
            unsafe { sq8_decode_avx512(&mins, &scales, &avx512_out, &mut avx512_dec) };
            for d in 0..16 {
                let ref_d = Scalar8Quantizer::decode_dim(avx512_out[d], mins[d], scales[d]);
                assert_eq!(avx512_dec[d].to_bits(), ref_d.to_bits());
            }
        }
    }
}
