//! Emod's window layout ↔ `.eden` chunk bands (38.1, plan `worldgen-rewrite-plan-2026-11-22.md` §3.1).
//!
//! `classic1x` writes windows shaped like Emod's, `[(x*D+z)*H+y]` with `y` the height. A `.eden`
//! chunk is `H/16` bands of 8,192 bytes: 4,096 type bytes at `x*256 + z*16 + y%16`, then the paint
//! bytes at +4,096. Emod's `(x, z)` horizontal is VuencEdit's file `(x, y)`, so the column offset is
//! the same formula in both and Emod's `z` *is* our `y`.
// Not wired into a writer until 38.2/39; the tests below exercise every item.
#![allow(dead_code)]

/// Bytes in one `.eden` band (16 layers of 16×16 types, then the same of paint).
pub(crate) const BAND: usize = 8192;
const PAINT: usize = 4096;

#[inline]
fn band_index(x: usize, z: usize, y: usize) -> usize {
    (y / 16) * BAND + x * 256 + z * 16 + (y % 16)
}

/// Copies the 16×16 column at window offset `(ox, oz)` of a `w × d × h` window into `chunk`
/// (`h/16` bands, so `chunk.len() >= h/16 * 8192`). `h` must be a multiple of 16.
#[allow(clippy::too_many_arguments)]
pub(crate) fn window_to_chunk(types: &[u8], colors: &[u8], w: usize, d: usize, h: usize, ox: usize, oz: usize, chunk: &mut [u8]) {
    debug_assert!(h % 16 == 0 && ox + 16 <= w && oz + 16 <= d);
    debug_assert!(chunk.len() >= h / 16 * BAND);
    for x in 0..16 {
        for z in 0..16 {
            let src = ((ox + x) * d + (oz + z)) * h;
            for y in 0..h {
                let bi = band_index(x, z, y);
                chunk[bi] = types[src + y];
                chunk[bi + PAINT] = colors[src + y];
            }
        }
    }
}

/// The reverse of [`window_to_chunk`]: one `.eden` chunk of `h/16` bands → a 16×16 window
/// `[(x*16+z)*h+y]` (types, colors).
pub(crate) fn chunk_to_window(chunk: &[u8], h: usize) -> (Vec<u8>, Vec<u8>) {
    let n = 256 * h;
    let (mut t, mut c) = (vec![0u8; n], vec![0u8; n]);
    for x in 0..16 {
        for z in 0..16 {
            let dst = (x * 16 + z) * h;
            for y in 0..h {
                let bi = band_index(x, z, y);
                t[dst + y] = chunk[bi];
                c[dst + y] = chunk[bi + PAINT];
            }
        }
    }
    (t, c)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::worldgen::classic1x::{classic_generate_window, ClassicGen};
    use crate::worldgen::{chunk_get, chunk_get_paint};

    #[test]
    fn layout_window_round_trips_through_a_chunk() {
        for h in [64usize, 256] {
            let (w, d) = (32usize, 48usize);
            let n = w * d * h;
            let types: Vec<u8> = (0..n).map(|i| (i * 7 % 251) as u8).collect();
            let colors: Vec<u8> = (0..n).map(|i| (i * 13 % 241) as u8).collect();
            let mut chunk = vec![0u8; h / 16 * BAND];
            window_to_chunk(&types, &colors, w, d, h, 16, 32, &mut chunk);
            let (t, c) = chunk_to_window(&chunk, h);
            for x in 0..16 {
                for z in 0..16 {
                    let a = ((16 + x) * d + (32 + z)) * h;
                    let b = (x * 16 + z) * h;
                    assert_eq!(t[b..b + h], types[a..a + h]);
                    assert_eq!(c[b..b + h], colors[a..a + h]);
                }
            }
        }
    }

    /// The axis map against the old code's own chunk accessors: Emod `(x, z, y)` = file `(x, y, z)`.
    #[test]
    fn layout_matches_the_eden_chunk_accessors() {
        let g = ClassicGen::default_new(1234567);
        let h = 64usize;
        let (mut t, mut c) = (vec![0u8; 256 * h], vec![0u8; 256 * h]);
        classic_generate_window(&g, 4096 * 16, 4096 * 16, 16, 16, h as i32, &mut t, &mut c, true);
        let mut chunk = vec![0u8; h / 16 * BAND];
        window_to_chunk(&t, &c, 16, 16, h, 0, 0, &mut chunk);
        for x in 0..16 {
            for z in 0..16 {
                for y in 0..h {
                    let i = (x * 16 + z) * h + y;
                    assert_eq!(chunk_get(&chunk, x, z, y), t[i]);
                    assert_eq!(chunk_get_paint(&chunk, x, z, y), c[i]);
                }
            }
        }
    }
}
