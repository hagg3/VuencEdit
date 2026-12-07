//! Noise helpers for the sculpt tools (`lib.rs`; the old generators that shared them are gone, 47.1). Moved verbatim from
//! `worldgen.rs` in 38.1 (plan `worldgen-rewrite-plan-2026-11-22.md` §3.4): the sculpt brushes'
//! output is a function of these bits, so `noise_values_pinned` hashes samples taken before the move.
//! Not the 1.x Classic noise: that is `classic1x.rs` (f32, baked tables).

// ── Perlin noise (ported from the Eden game's fixed permutation noiseFast) ──────
// Uses the same permutation table as TerrainGenerator.mm so generated terrain
// will match the old game's aesthetic if it ever re-enabled procedural generation.
pub(crate) const PERLIN_PERM: [u8; 256] = [
    151,160,137, 91, 90, 15,131, 13,201, 95, 96, 53,194,233,  7,225,
    140, 36,103, 30, 69,142,  8, 99, 37,240, 21, 10, 23,190,  6,148,
    247,120,234, 75,  0, 26,197, 62, 94,252,219,203,117, 35, 11, 32,
     57,177, 33, 88,237,149, 56, 87,174, 20,125,136,171,168, 68,175,
     74,165, 71,134,139, 48, 27,166, 77,146,158,231, 83,111,229,122,
     60,211,133,230,220,105, 92, 41, 55, 46,245, 40,244,102,143, 54,
     65, 25, 63,161,  1,216, 80, 73,209, 76,132,187,208, 89, 18,169,
    200,196,135,130,116,188,159, 86,164,100,109,198,173,186,  3, 64,
     52,217,226,250,124,123,  5,202, 38,147,118,126,255, 82, 85,212,
    207,206, 59,227, 47, 16, 58, 17,182,189, 28, 42,223,183,170,213,
    119,248,152,  2, 44,154,163, 70,221,153,101,155,167, 43,172,  9,
    129, 22, 39,253, 19, 98,108,110, 79,113,224,232,178,185,112,104,
    218,246, 97,228,251, 34,242,193,238,210,144, 12,191,179,162,241,
     81, 51,145,235,249, 14,239,107, 49,192,214, 31,181,199,106,157,
    184, 84,204,176,115,121, 50, 45,127,  4,150,254,138,236,205, 93,
    222,114, 67, 29, 24, 72,243,141,128,195, 78, 66,215, 61,156,180,
];

#[inline]
pub(crate) fn pnoise_fade(t: f64) -> f64 { t * t * t * (t * (t * 6.0 - 15.0) + 10.0) }
#[inline]
pub(crate) fn pnoise_lerp(t: f64, a: f64, b: f64) -> f64 { a + t * (b - a) }
#[inline]
pub(crate) fn pnoise_grad(hash: u8, x: f64, y: f64, z: f64) -> f64 {
    let h = hash & 15;
    let u = if h < 8 { x } else { y };
    let v = if h < 4 { y } else if h == 12 || h == 14 { x } else { z };
    (if h & 1 == 0 { u } else { -u }) + (if h & 2 == 0 { v } else { -v })
}
pub(crate) fn perlin3(x: f64, y: f64, z: f64) -> f64 {
    let p = |i: usize| PERLIN_PERM[i & 255];
    let xi = (x.floor() as i32 & 255) as usize;
    let yi = (y.floor() as i32 & 255) as usize;
    let zi = (z.floor() as i32 & 255) as usize;
    let (xf, yf, zf) = (x - x.floor(), y - y.floor(), z - z.floor());
    let (u, v, w) = (pnoise_fade(xf), pnoise_fade(yf), pnoise_fade(zf));
    let a  = p(xi)   as usize + yi;
    let aa = p(a)    as usize + zi;
    let ab = p(a+1)  as usize + zi;
    let b  = p(xi+1) as usize + yi;
    let ba = p(b)    as usize + zi;
    let bb = p(b+1)  as usize + zi;
    pnoise_lerp(w,
        pnoise_lerp(v,
            pnoise_lerp(u, pnoise_grad(p(aa),   xf,     yf,     zf  ),
                           pnoise_grad(p(ba),   xf-1.0, yf,     zf  )),
            pnoise_lerp(u, pnoise_grad(p(ab),   xf,     yf-1.0, zf  ),
                           pnoise_grad(p(bb),   xf-1.0, yf-1.0, zf  ))),
        pnoise_lerp(v,
            pnoise_lerp(u, pnoise_grad(p(aa+1), xf,     yf,     zf-1.0),
                           pnoise_grad(p(ba+1), xf-1.0, yf,     zf-1.0)),
            pnoise_lerp(u, pnoise_grad(p(ab+1), xf,     yf-1.0, zf-1.0),
                           pnoise_grad(p(bb+1), xf-1.0, yf-1.0, zf-1.0))))
}

// ── Noise helpers (built on perlin3) ───────────────────────────────────────────

#[inline]
pub(crate) fn fbm2(x: f64, y: f64, octaves: u32) -> f64 {
    let (mut sum, mut freq, mut amp, mut norm) = (0.0f64, 1.0f64, 1.0f64, 0.0f64);
    for _ in 0..octaves {
        sum += perlin3(x * freq, y * freq, 0.5) * amp;
        norm += amp; freq *= 2.0; amp *= 0.5;
    }
    if norm > 0.0 { sum / norm } else { 0.0 }
}

#[inline]
pub(crate) fn fbm3(x: f64, y: f64, z: f64, octaves: u32) -> f64 {
    let (mut sum, mut freq, mut amp, mut norm) = (0.0f64, 1.0f64, 1.0f64, 0.0f64);
    for _ in 0..octaves {
        sum += perlin3(x * freq, y * freq, z * freq) * amp;
        norm += amp; freq *= 2.0; amp *= 0.5;
    }
    if norm > 0.0 { sum / norm } else { 0.0 }
}

#[inline]
pub(crate) fn ridged2(x: f64, y: f64, octaves: u32) -> f64 {
    let (mut sum, mut freq, mut amp, mut norm) = (0.0f64, 1.0f64, 1.0f64, 0.0f64);
    for _ in 0..octaves {
        let n = 1.0 - perlin3(x * freq, y * freq, 0.5).abs();
        sum += n * n * amp;
        norm += amp; freq *= 2.0; amp *= 0.5;
    }
    if norm > 0.0 { sum / norm } else { 0.0 }
}

#[inline]
pub(crate) fn hash3(x: i32, y: i32, z: i32, seed: u32) -> u64 {
    let mut h = (x as i64 as u64).wrapping_mul(0x9E3779B97F4A7C15)
        ^ (y as i64 as u64).wrapping_mul(0xC2B2AE3D27D4EB4F)
        ^ (z as i64 as u64).wrapping_mul(0x27D4EB2F165667C5)
        ^ (seed as u64).wrapping_mul(0x165667B19E3779F9);
    h ^= h >> 30; h = h.wrapping_mul(0xBF58476D1CE4E5B9);
    h ^= h >> 27; h = h.wrapping_mul(0x94D049BB133111EB);
    h ^= h >> 31; h
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hash recorded from the pre-move code (38.1). A change here changes every sculpt brush.
    #[test]
    fn noise_values_pinned() {
        use sha2::{Digest, Sha256};
        let mut h = Sha256::new();
        let coords: Vec<f64> = (-12..12).map(|i| i as f64 * 7.37 + 0.125).chain([0.0, 1.0, -1.0, 255.5, 256.0, 1.0e5 + 0.3, -3.3e4]).collect();
        for (i, &x) in coords.iter().enumerate() {
            for (j, &y) in coords.iter().enumerate().step_by(3) {
                let z = (i as f64 - j as f64) * 0.61;
                for v in [fbm2(x * 0.05, y * 0.05, 3), fbm3(x * 0.03, y * 0.07, z, 2), ridged2(x * 0.02, y * 0.04, 4),
                          perlin3(x * 0.11, y * 0.13, z * 0.17)] {
                    h.update(v.to_bits().to_le_bytes());
                }
                for o in [1u32, 2, 4] { h.update(fbm2(x * 0.01, y * 0.01, o).to_bits().to_le_bytes()); }
                h.update(hash3(x as i32, y as i32, z as i32, (i * 977 + j) as u32).to_le_bytes());
            }
        }
        let got: String = h.finalize().iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(got, "811a869a2c50cdfddad9288c54e18f4a51dba905b0cf77f70a9661e559fb3e87");
    }
}

/// Per-seed offset the sculpt's wavy-surface noise samples at (was Natural's; the value is pinned by the brush output).
#[inline]
pub(crate) fn natural_sf(seed: u32) -> f64 { (seed as f64) * 0.0013 + 17.0 }
