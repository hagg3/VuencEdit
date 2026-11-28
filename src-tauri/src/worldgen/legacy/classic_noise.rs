//! The old per-seed classic noise (`ClassicNoise`, `ClassicConfig`, heightmap, cave and skin
//! cells) that Natural's Classic+ biome and TG2 still use. Moved unchanged from worldgen.rs in
//! 38.3b; the rest of the old Classic generator (the retired Classic tab) was deleted in 38.3.
use crate::Rng64;

// ── Classic terrain (legacy Eden procedural generator) ─────────────────────────
// Faithful port of the old randomly-seeded generator from
// ~/EdenWorldBuilder/Classes/TerrainGenerator.mm (the procedural path at lines
// 347–545, dead code in the shipping game). Block IDs are identical between the
// legacy engine and this editor, so no remapping is needed.

pub(crate) struct ClassicConfig {
    pub(crate) seed: u32,
    pub(crate) variance: f64,      // legacy heightmap `var` (default 3 = how dramatic the relief is)
    pub(crate) base_height: usize, // legacy `offsety` (heightmap baseline; default t_height/2)
}

/// Seeded port of the classic Perlin gradient noise (`noise2`/`noise3` + `init`,
/// TerrainGenerator.mm 636–881). The gradient tables and permutation are filled
/// from a seeded `Rng64` (instead of libc `random()`) so output is deterministic
/// per world seed.
pub(crate) struct ClassicNoise {
    p:  [usize; 514],
    g2: [[f64; 2]; 514],
    g3: [[f64; 3]; 514],
}
impl ClassicNoise {
    #[inline] fn sc(t: f64) -> f64 { t * t * (3.0 - 2.0 * t) }      // s_curve
    #[inline] fn lp(t: f64, a: f64, b: f64) -> f64 { a + t * (b - a) } // lerp

    pub(crate) fn new(seed: u32) -> Self {
        let mut rng = Rng64::new(seed as u64 ^ 0x51ED_C0DE_1234_5678);
        let grad = |rng: &mut Rng64| ((rng.next() % 512) as f64 - 256.0) / 256.0; // [-1, 1)
        let mut p  = [0usize; 514];
        let mut g2 = [[0.0f64; 2]; 514];
        let mut g3 = [[0.0f64; 3]; 514];
        for i in 0..256usize {
            p[i] = i;
            let mut v2 = [grad(&mut rng), grad(&mut rng)];
            let s2 = (v2[0] * v2[0] + v2[1] * v2[1]).sqrt();
            if s2 > 0.0 { v2[0] /= s2; v2[1] /= s2; }
            g2[i] = v2;
            let mut v3 = [grad(&mut rng), grad(&mut rng), grad(&mut rng)];
            let s3 = (v3[0] * v3[0] + v3[1] * v3[1] + v3[2] * v3[2]).sqrt();
            if s3 > 0.0 { v3[0] /= s3; v3[1] /= s3; v3[2] /= s3; }
            g3[i] = v3;
        }
        // Shuffle the permutation (legacy `while(--i)` from 255 down to 1).
        let mut i = 255usize;
        while i >= 1 {
            let k = p[i];
            let j = (rng.next() % 256) as usize;
            p[i] = p[j];
            p[j] = k;
            i -= 1;
        }
        // Wrap-around duplicate so neighbour lookups never index out of range.
        for i in 0..258usize {
            p[256 + i]  = p[i];
            g2[256 + i] = g2[i];
            g3[256 + i] = g3[i];
        }
        ClassicNoise { p, g2, g3 }
    }

    #[inline]
    pub(crate) fn setup(v: f64) -> (usize, usize, f64, f64) {
        pub(crate) const N: f64 = 4096.0;       // bias keeps the truncation positive
        let t = v + N;
        let it = t as i64;           // v is always positive here, so trunc == floor
        let b0 = (it as usize) & 0xff;
        let b1 = (b0 + 1) & 0xff;
        let r0 = t - it as f64;
        (b0, b1, r0, r0 - 1.0)
    }

    pub(crate) fn noise2(&self, x: f64, y: f64) -> f64 {
        let (bx0, bx1, rx0, rx1) = Self::setup(x);
        let (by0, by1, ry0, ry1) = Self::setup(y);
        let i = self.p[bx0];
        let j = self.p[bx1];
        let b00 = self.p[i + by0];
        let b10 = self.p[j + by0];
        let b01 = self.p[i + by1];
        let b11 = self.p[j + by1];
        let sx = Self::sc(rx0);
        let sy = Self::sc(ry0);
        let at2 = |q: &[f64; 2], rx: f64, ry: f64| rx * q[0] + ry * q[1];
        let a = Self::lp(sx, at2(&self.g2[b00], rx0, ry0), at2(&self.g2[b10], rx1, ry0));
        let b = Self::lp(sx, at2(&self.g2[b01], rx0, ry1), at2(&self.g2[b11], rx1, ry1));
        Self::lp(sy, a, b)
    }

    pub(crate) fn noise3(&self, x: f64, y: f64, z: f64) -> f64 {
        let (bx0, bx1, rx0, rx1) = Self::setup(x);
        let (by0, by1, ry0, ry1) = Self::setup(y);
        let (bz0, bz1, rz0, rz1) = Self::setup(z);
        let i = self.p[bx0];
        let j = self.p[bx1];
        let b00 = self.p[i + by0];
        let b10 = self.p[j + by0];
        let b01 = self.p[i + by1];
        let b11 = self.p[j + by1];
        let t  = Self::sc(rx0);
        let sy = Self::sc(ry0);
        let sz = Self::sc(rz0);
        let at3 = |q: &[f64; 3], rx: f64, ry: f64, rz: f64| rx * q[0] + ry * q[1] + rz * q[2];
        let a = Self::lp(t, at3(&self.g3[b00 + bz0], rx0, ry0, rz0), at3(&self.g3[b10 + bz0], rx1, ry0, rz0));
        let b = Self::lp(t, at3(&self.g3[b01 + bz0], rx0, ry1, rz0), at3(&self.g3[b11 + bz0], rx1, ry1, rz0));
        let c = Self::lp(sy, a, b);
        let a = Self::lp(t, at3(&self.g3[b00 + bz1], rx0, ry0, rz1), at3(&self.g3[b10 + bz1], rx1, ry0, rz1));
        let b = Self::lp(t, at3(&self.g3[b01 + bz1], rx0, ry1, rz1), at3(&self.g3[b11 + bz1], rx1, ry1, rz1));
        let d = Self::lp(sy, a, b);
        Self::lp(sz, c, d)
    }
}

/// Legacy 10-octave heightmap. `base_height`/`amplitude` are scaled by
/// `t_height/64` so the original 64z relief fills taller (256z) worlds too.
pub(crate) fn classic_height(noise: &ClassicNoise, wx: f64, wy: f64, cfg: &ClassicConfig, t_height: usize) -> usize {
    let s = t_height as f64 / 64.0;
    let seed = cfg.seed as f64;
    let mut n = cfg.base_height as f64;
    let mut freq = 2.0f64;
    let mut amp = 4.0 * s;
    for _ in 0..10 {
        n += noise.noise2(freq * (wx + seed) / 128.0, freq * (wy + seed) / 128.0) * amp * cfg.variance;
        freq *= 2.0;
        amp /= 2.0;
    }
    (n.round() as i64).clamp(3, t_height as i64 - 2) as usize
}

/// Classic deep-cave cell (legacy FREQ3=4, amp 0.25, 3 octaves). `y_scale` < 1
/// stretches chambers vertically (tall-cave style). Returns 0 = open air,
/// 10 = dark-stone vein lining (where the noise is barely positive), else 2 = stone.
#[inline]
pub(crate) fn classic_cave_block(noise: &ClassicNoise, wx: i32, wy: i32, y: i32, y_scale: f64, seed: f64) -> u8 {
    let mut n3 = 0.0f64;
    let mut f3 = 4.0f64;
    let mut a3 = 0.25f64;
    for _ in 0..3 {
        n3 += noise.noise3(
            f3 * (wx as f64 + seed) / 128.0,
            f3 * (wy as f64 + seed) / 128.0,
            f3 * (y  as f64 + seed) * y_scale / 128.0,
        ) * a3;
        f3 *= 2.0; a3 /= 2.0;
    }
    if n3 > 0.0 { if n3 <= 0.01 { 10 } else { 2 } } else { 0 }
}

/// Classic surface-skin cell (legacy FREQ3=3, amp 0.5, 3 octaves): dirt (3) where
/// the noise is below 0.07, else air — the bumpy, overhung dirt skin that leaves
/// exposed stone underneath.
#[inline]
pub(crate) fn classic_skin_block(noise: &ClassicNoise, wx: i32, wy: i32, y: i32, seed: f64) -> u8 {
    let mut n3 = 0.0f64;
    let mut f3 = 3.0f64;
    let mut a3 = 0.5f64;
    for _ in 0..3 {
        n3 += noise.noise3(
            f3 * (wx as f64 + seed) / 128.0,
            f3 * (wy as f64 + seed) / 128.0,
            f3 * (y  as f64 + seed) / 128.0,
        ) * a3;
        f3 *= 2.0; a3 /= 2.0;
    }
    if n3 < 0.07 { 3 } else { 0 }
}
