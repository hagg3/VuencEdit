//! The Classic preview (38.3), ported from Emod's New World screen (`~/emod/Classes/NewWorldMenu.cpp`
//! `NewWorldMenu::updatePreview`, generator-plan §5.3): the heightmap only, 128×128 samples one every
//! `scale4` blocks (4 blocks × s) around the middle of chunk 4096,4096, hillshaded in grass greens with
//! height bands. Emod draws a cross at the centre; VuencEdit instead returns where the saved area and
//! the real spawn fall ([`PreviewMarks`]) and the dialog draws them over the image.
//!
//! Image axes: column = Emod `x` (file x), row = Emod `z` (file y), as Emod's texture.

use rayon::prelude::*;

use super::classic1x::{classic_height, ClassicGen, CHUNK_SIZE};
use super::spec::PreviewMarks;
use super::writer::{classic_spawn_in, Area, CENTRE_CHUNK};
use super::PreviewImage;

/// Samples per side (Emod's `N`).
pub(crate) const PREVIEW_N: i32 = 128;

pub(crate) fn classic_preview(g: &ClassicGen, height: i32, area: &Area) -> (PreviewImage, PreviewMarks) {
    const N: i32 = PREVIEW_N;
    let step = g.scale4 as i32;
    let c0 = CENTRE_CHUNK * CHUNK_SIZE + CHUNK_SIZE / 2;
    // hgt[j][i]: row j (z), column i (x).
    let mut hgt = vec![0f32; (N * N) as usize];
    hgt.par_chunks_mut(N as usize).enumerate().for_each(|(j, row)| {
        for (i, h) in row.iter_mut().enumerate() {
            *h = classic_height(g, c0 + (i as i32 - N / 2) * step, c0 + (j as i32 - N / 2) * step, height) as f32;
        }
    });
    let at = |i: i32, j: i32| hgt[(j * N + i) as usize];
    let base = 8.0f32 * g.scale4 as f32; // 32*s, the heightmap's middle
    let mut px = vec![0u8; (N * N * 4) as usize];
    for j in 0..N {
        for i in 0..N {
            let h = at(i, j);
            let dx = at(if i > 0 { i - 1 } else { i }, j) - at(if i < N - 1 { i + 1 } else { i }, j);
            let dz = at(i, if j > 0 { j - 1 } else { j }) - at(i, if j < N - 1 { j + 1 } else { j });
            let shade = (1.0f32 + (dx + dz) * 0.9 / step as f32).clamp(0.55, 1.35);
            let t = ((h - base) / base).clamp(-1.0, 1.0); // -1 (low) .. +1 (high)
            let (r, gg, b) = if t < 0.0 {
                (70.0 + 25.0 * (1.0 + t), 125.0 + 40.0 * (1.0 + t), 45.0 + 20.0 * (1.0 + t)) // lowland greens
            } else if t < 0.6 {
                (95.0 + 80.0 * t, 165.0 - 10.0 * t, 65.0 + 60.0 * t) // uplands, paler
            } else {
                let u = (t - 0.6) / 0.4;
                (143.0 + 80.0 * u, 159.0 + 60.0 * u, 101.0 + 110.0 * u) // peaks
            };
            let p = ((j * N + i) * 4) as usize;
            px[p] = (r * shade).min(255.0) as u8;
            px[p + 1] = (gg * shade).min(255.0) as u8;
            px[p + 2] = (b * shade).min(255.0) as u8;
            px[p + 3] = 255;
        }
    }
    // Block → pixel: sample i sits at block c0 + (i − N/2)·step.
    let to_px = |b: i32| (b - c0) as f32 / step as f32 + (N / 2) as f32;
    let (sx, _, sz) = classic_spawn_in(g, height, area);
    let marks = PreviewMarks {
        area: [
            to_px(area.x0 * CHUNK_SIZE),
            to_px(area.y0 * CHUNK_SIZE),
            (area.w as i32 * CHUNK_SIZE) as f32 / step as f32,
            (area.h as i32 * CHUNK_SIZE) as f32 / step as f32,
        ],
        spawn: [to_px(sx), to_px(sz)],
        step,
    };
    (PreviewImage { width: N as u32, height: N as u32, pixels: px }, marks)
}
