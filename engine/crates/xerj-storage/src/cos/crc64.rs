//! Pure-Rust CRC-64/XZ (ECMA-182 reflected) implementation with GF(2) matrix
//! combination for Tencent Cloud COS `x-cos-hash-crc64ecma`.
//!
//! Tencent Cloud COS (matching AWS S3 and Alibaba Cloud OSS) computes
//! `x-cos-hash-crc64ecma` with the **CRC-64/XZ** parameter set:
//! - Reflected polynomial: `0xC96C5795D7870F42` (forward `0x42F0E1EBA9EA3693`)
//! - `Init = 0xFFFFFFFFFFFFFFFF`, `RefIn = true`, `RefOut = true`,
//!   `XorOut = 0xFFFFFFFFFFFFFFFF`
//! - Check value for `b"123456789"`: `0x995DC9BBDF1939FA`
//!   (`"11051210869376104954"` as an unsigned decimal header value)
//!
//! For multipart uploads, [`crc64_combine`] merges per-part CRC64 values in
//! $O(\log(\text{len}_2))$ time using GF(2) 64×64 matrix squaring so the
//! client can verify the whole-object `x-cos-hash-crc64ecma` returned by
//! `CompleteMultipartUpload` without re-reading the file.

/// Reflected ECMA-182 polynomial (`bitrev64(0x42F0E1EBA9EA3693)`).
const POLY: u64 = 0xC96C_5795_D787_0F42;

const fn build_table() -> [u64; 256] {
    let mut table = [0u64; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u64;
        let mut bit = 0;
        while bit < 8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ POLY;
            } else {
                crc >>= 1;
            }
            bit += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
}

static CRC64_TABLE: [u64; 256] = build_table();

/// Incremental CRC-64/XZ hasher.
#[derive(Debug, Clone)]
pub struct Crc64Hasher {
    state: u64,
}

impl Default for Crc64Hasher {
    fn default() -> Self {
        Self::new()
    }
}

impl Crc64Hasher {
    pub const fn new() -> Self {
        Self { state: u64::MAX }
    }

    #[inline]
    pub fn update(&mut self, bytes: &[u8]) {
        let mut crc = self.state;
        for &b in bytes {
            let idx = ((crc ^ (b as u64)) & 0xFF) as usize;
            crc = CRC64_TABLE[idx] ^ (crc >> 8);
        }
        self.state = crc;
    }

    #[inline]
    pub const fn finalize(&self) -> u64 {
        self.state ^ u64::MAX
    }
}

/// Compute CRC-64/XZ over a byte slice in one call.
pub fn crc64_xz(bytes: &[u8]) -> u64 {
    let mut hasher = Crc64Hasher::new();
    hasher.update(bytes);
    hasher.finalize()
}

fn gf2_matrix_times(mat: &[u64; 64], mut vec: u64) -> u64 {
    let mut sum = 0u64;
    let mut idx = 0usize;
    while vec != 0 {
        if (vec & 1) != 0 {
            sum ^= mat[idx];
        }
        vec >>= 1;
        idx += 1;
    }
    sum
}

fn gf2_matrix_square(square: &mut [u64; 64], mat: &[u64; 64]) {
    for n in 0..64 {
        square[n] = gf2_matrix_times(mat, mat[n]);
    }
}

/// Combine `crc64_xz(a)` and `crc64_xz(b)` given `len2 = b.len()` into
/// `crc64_xz(a || b)`.
///
/// Because CRC-64/XZ satisfies `Init == XorOut == u64::MAX`, the initial and
/// final masks cancel out cleanly under GF(2) linearity.
pub fn crc64_combine(mut crc1: u64, crc2: u64, mut len2: u64) -> u64 {
    if len2 == 0 {
        return crc1;
    }

    let mut odd = [0u64; 64];
    let mut even = [0u64; 64];

    // Operator for advancing by 1 zero bit (reflected LSB-first).
    odd[0] = POLY;
    let mut row = 1u64;
    for slot in odd.iter_mut().skip(1) {
        *slot = row;
        row <<= 1;
    }

    // Advance operator: 1 bit -> 2 bits -> 4 bits -> 8 bits (1 zero byte).
    gf2_matrix_square(&mut even, &odd);
    gf2_matrix_square(&mut odd, &even);

    loop {
        // Apply zeros operator for current bit of len2.
        gf2_matrix_square(&mut even, &odd);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&even, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }

        gf2_matrix_square(&mut odd, &even);
        if (len2 & 1) != 0 {
            crc1 = gf2_matrix_times(&odd, crc1);
        }
        len2 >>= 1;
        if len2 == 0 {
            break;
        }
    }

    crc1 ^ crc2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_check_value_and_empty() {
        assert_eq!(crc64_xz(b""), 0);
        let check = crc64_xz(b"123456789");
        assert_eq!(check, 0x995D_C9BB_DF19_39FA);
        assert_eq!(check.to_string(), "11051210869376104954");
    }

    #[test]
    fn incremental_matches_one_shot() {
        let data = b"xerj-cos-crc64-ecma-verification-payload-0123456789";
        let expected = crc64_xz(data);
        let mut h = Crc64Hasher::new();
        for chunk in data.chunks(7) {
            h.update(chunk);
        }
        assert_eq!(h.finalize(), expected);
    }

    #[test]
    fn combine_matches_whole_payload_across_splits() {
        let mut payload = Vec::with_capacity(4096);
        for i in 0..4096u32 {
            payload.push(((i.wrapping_mul(31) ^ (i >> 3)) & 0xFF) as u8);
        }
        let whole = crc64_xz(&payload);

        // Edge case: combine with empty tail or empty head.
        assert_eq!(crc64_combine(whole, 0, 0), whole);
        assert_eq!(crc64_combine(0, whole, payload.len() as u64), whole);

        // Split into 1..=16 uneven parts and combine sequentially.
        for parts in 1..=16usize {
            let mut combined = 0u64;
            let mut pos = 0usize;
            for p in 0..parts {
                let remaining = payload.len() - pos;
                let left_parts = parts - p;
                let take = if left_parts == 1 {
                    remaining
                } else {
                    (remaining / left_parts)
                        .saturating_add((p * 17) % 13)
                        .min(remaining)
                };
                let slice = &payload[pos..pos + take];
                let part_crc = crc64_xz(slice);
                combined = crc64_combine(combined, part_crc, slice.len() as u64);
                pos += take;
            }
            assert_eq!(pos, payload.len());
            assert_eq!(combined, whole, "mismatch for {parts}-way split");
        }
    }
}
