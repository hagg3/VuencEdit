//! The seeded "Classic" generator: Eden 1.x's `generateColumn` as revived and pinned by Emod, ported
//! straight (38.1, plan `worldgen-rewrite-plan-2026-11-22.md` §4).
//!
//! **This file is a port and stays shaped like its source**, `~/emod/Classes/TerrainGenerator.cpp`
//! lines 754–897 (`noise2`/`noise3`, Eden's own Perlin code) and 950–1352 (Emod's Classic generator),
//! plus `fm_classicSpawn` from `~/emod/Classes/FileManager.cpp`. Function names, argument order and
//! the output layout are Emod's, so a diff against the C++ reads line for line and the pins below hash
//! the bytes Emod's `--classic-selftest` hashes. GPL-3.0-only (Eden source via Emod's `Classes/`):
//! listed in `NOTICE.md` §1a.
//!
//! **f32 discipline.** Every float expression keeps 1.x's order and promotions: int→float before the
//! multiply (`(float)FREQ*ax/NOISE_CONSTANT`), `s_curve` and `r1` in f64 (the C literals `3.`, `2.`,
//! `1.` are doubles), `roundf` = [`f32::round`] (both round half away from zero), `(int)` = `as i32`
//! (truncation). Rust never contracts `a*b+c` into a fused multiply-add unless asked (no `mul_add`
//! here), which matches Emod's `-ffp-contract=off`. Any "cleanup" of an expression is a pin failure,
//! by design.
//!
//! **Axes.** Emod's `(x, z)` are horizontal and `y` is height; VuencEdit's file has `(x, y)`
//! horizontal and `z` height. Windows here are Emod's `[(x*D+z)*H+y]`; the conversion to `.eden`
//! chunk bands is `layout.rs`'s job.
//!
//! **Pure and rayon-safe:** no globals, no `tauri`, no `LoadedWorld`. Emod's `g_classic_mutation`
//! global is the [`Mutation`] parameter, only ever non-`None` in tests.
// Not wired into a command until 38.2/38.3; the tests below exercise every item.
#![allow(dead_code)]

use super::classic1x_tables::{K_CLASSIC_G2_BITS, K_CLASSIC_G3_BITS, K_CLASSIC_P};

// ---- Constants.h -----------------------------------------------------------------------------
pub(crate) const CHUNK_SIZE: i32 = 16;
const NOISE_CONSTANT: f32 = ((128 / CHUNK_SIZE) * CHUNK_SIZE) as f32; // 128
pub(crate) const T_HEIGHT_DEFAULT: i32 = 64;
pub(crate) const T_HEIGHT_MAX: i32 = 256;

pub(crate) const TYPE_NONE: u8 = 0;
pub(crate) const TYPE_BEDROCK: u8 = 1;
pub(crate) const TYPE_STONE: u8 = 2;
pub(crate) const TYPE_DIRT: u8 = 3;
pub(crate) const TYPE_LEAVES: u8 = 5;
pub(crate) const TYPE_TREE: u8 = 6;
pub(crate) const TYPE_GRASS: u8 = 8;
pub(crate) const TYPE_DARK_STONE: u8 = 10;
pub(crate) const TYPE_GRASS2: u8 = 11;
pub(crate) const TYPE_GRASS3: u8 = 12;
pub(crate) const TYPE_CLOUD: u8 = 19;

// ---- TerrainGenerator.h ----------------------------------------------------------------------
// `ClassicGen`, its constructors (`classic_legacy_params` / `classic_default_params`) and the record
// codec live in `eden-format::generator` (38.2), so the generator and the file format share one type.
pub(crate) use eden_format::generator::{
    ClassicGen, CAVES_2011 as CLASSIC_CAVES_2011, CAVES_DEEP as CLASSIC_CAVES_DEEP, PROFILE_LEGACY as CLASSIC_PROFILE_LEGACY,
};

/// Emod's `classic_set_mutation` (`--classic-selftest` only), as a parameter instead of a global.
/// `Tables` is not ported: it needs `random()`, and `classic1x_tables_sha` covers the tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mutation {
    None,
    /// 2: truncate the heightmap instead of `roundf` (must fail the 1.x fixture).
    Trunc,
    /// 3: new-profile trees ignore roots across the column border (must fail the seam test).
    NoBorder,
}

// =============================================================================================
// Eden's Perlin noise (TerrainGenerator.cpp 747–897): the float noise2/noise3, not noiseFast.
// =============================================================================================
const B: i32 = 0x100;
const BM: i32 = 0xff;
const N: i32 = 0x1000;

#[inline]
fn p(i: usize) -> usize {
    K_CLASSIC_P[i] as usize
}
#[inline]
fn g2(i: usize, j: usize) -> f32 {
    f32::from_bits(K_CLASSIC_G2_BITS[i * 2 + j])
}
#[inline]
fn g3(i: usize, j: usize) -> f32 {
    f32::from_bits(K_CLASSIC_G3_BITS[i * 3 + j])
}

/// `#define s_curve(t) ( t * t * (3. - 2. * t) )`: `t*t` in float, the rest in double, stored to float.
#[inline]
fn s_curve(t: f32) -> f32 {
    ((t * t) as f64 * (3.0 - 2.0 * t as f64)) as f32
}

/// `#define lerp(q, w, y) ( w + q * (y - w) )`, all float.
#[inline]
fn lerp(q: f32, w: f32, y: f32) -> f32 {
    w + q * (y - w)
}

/// `setup(i,b0,b1,r0,r1)`: `t = vec[i] + N; b0 = ((int)t) & BM; b1 = (b0+1) & BM; r0 = t - (int)t;
/// r1 = r0 - 1.;` (`r1` through double, as the literal `1.` makes it).
#[inline]
fn setup(v: f32) -> (usize, usize, f32, f32) {
    let t = v + N as f32;
    let ti = t as i32;
    let b0 = ti & BM;
    let b1 = (b0 + 1) & BM;
    let r0 = t - ti as f32;
    let r1 = (r0 as f64 - 1.0) as f32;
    (b0 as usize, b1 as usize, r0, r1)
}

pub(crate) fn noise2(vec: [f32; 2]) -> f32 {
    let (bx0, bx1, rx0, rx1) = setup(vec[0]);
    let (by0, by1, ry0, ry1) = setup(vec[1]);

    let i = p(bx0);
    let j = p(bx1);

    let b00 = p(i + by0);
    let b10 = p(j + by0);
    let b01 = p(i + by1);
    let b11 = p(j + by1);

    let sx = s_curve(rx0);
    let sy = s_curve(ry0);

    // #define at2(rx,ry) ( rx * q[0] + ry * q[1] )
    let at2 = |q: usize, rx: f32, ry: f32| rx * g2(q, 0) + ry * g2(q, 1);

    let u = at2(b00, rx0, ry0);
    let v = at2(b10, rx1, ry0);
    let a = lerp(sx, u, v);

    let u = at2(b01, rx0, ry1);
    let v = at2(b11, rx1, ry1);
    let b = lerp(sx, u, v);

    lerp(sy, a, b)
}

pub(crate) fn noise3(vec: [f32; 3]) -> f32 {
    let (bx0, bx1, rx0, rx1) = setup(vec[0]);
    let (by0, by1, ry0, ry1) = setup(vec[1]);
    let (bz0, bz1, rz0, rz1) = setup(vec[2]);

    let i = p(bx0);
    let j = p(bx1);

    let b00 = p(i + by0);
    let b10 = p(j + by0);
    let b01 = p(i + by1);
    let b11 = p(j + by1);

    let t = s_curve(rx0);
    let sy = s_curve(ry0);
    let sz = s_curve(rz0);

    // #define at3(rx,ry,rz) ( rx * q[0] + ry * q[1] + rz * q[2] )
    let at3 = |q: usize, rx: f32, ry: f32, rz: f32| rx * g3(q, 0) + ry * g3(q, 1) + rz * g3(q, 2);

    let u = at3(b00 + bz0, rx0, ry0, rz0);
    let v = at3(b10 + bz0, rx1, ry0, rz0);
    let a = lerp(t, u, v);

    let u = at3(b01 + bz0, rx0, ry1, rz0);
    let v = at3(b11 + bz0, rx1, ry1, rz0);
    let b = lerp(t, u, v);

    let c = lerp(sy, a, b);

    let u = at3(b00 + bz1, rx0, ry0, rz1);
    let v = at3(b10 + bz1, rx1, ry0, rz1);
    let a = lerp(t, u, v);

    let u = at3(b01 + bz1, rx0, ry1, rz1);
    let v = at3(b11 + bz1, rx1, ry1, rz1);
    let b = lerp(t, u, v);

    let d = lerp(sy, a, b);

    lerp(sz, c, d)
}

// =============================================================================================
// H.4: the Classic generator (TerrainGenerator.cpp 950–1352).
// =============================================================================================
const _: () = assert!(B == 256);

const K_CLASSIC_HILLINESS: [f32; 5] = [1.0, 2.0, 3.0, 4.5, 6.0]; // the editor's variance steps
const K_CLASSIC_TREE_SPACING: [i32; 4] = [0, 80, 50, 25]; // None / Sparse / Classic / Dense
const K_CLASSIC_LEAF_COLORS: [u8; 4] = [0, 19, 20, 21]; // placeTree's ct[]

// ---- decoration RNG: SplitMix64 over (seed, x, z, y, salt) ------------------------------------
const CS_GRASS: i32 = 1;
const CS_FLOWER: i32 = 2;
const CS_ROOT: i32 = 3;
const CS_TREE_H: i32 = 4;
const CS_LEAF: i32 = 5;
const CS_LEAF_COLOR: i32 = 6;
const CS_CLOUD: i32 = 7;
const CS_CAVE_LO: i32 = 8;

#[inline]
fn cg_mix(mut z: u64) -> u64 {
    z = z.wrapping_add(0x9E3779B97F4A7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D049BB133111EB);
    z ^ (z >> 31)
}
#[inline]
fn cg_rand(g: &ClassicGen, wx: i32, wz: i32, y: i32, salt: i32) -> u32 {
    let mut h = cg_mix(g.seed as u32 as u64);
    h = cg_mix(h ^ wx as u32 as u64);
    h = cg_mix(h ^ wz as u32 as u64);
    h = cg_mix(h ^ (((y as u32 as u64) << 32) | salt as u32 as u64));
    (h >> 32) as u32
}
#[inline]
fn cg_floordiv(a: i32, b: i32) -> i32 {
    if a >= 0 { a / b } else { -((-a + b - 1) / b) }
}

// ---- noise ----------------------------------------------------------------------------------
/// 3 octaves of noise3 at integer world coords, exactly as the 1.x skin/cave loops built `vec`.
fn cg_noise3sum(mut freq3: f32, mut amplitude3: f32, ax: i32, ay: i32, az: i32) -> f32 {
    let mut n3: f32 = 0.0;
    for _ in 0..3 {
        let vec = [
            freq3 * ax as f32 / NOISE_CONSTANT,
            freq3 * az as f32 / NOISE_CONSTANT,
            freq3 * ay as f32 / NOISE_CONSTANT,
        ];
        n3 += noise3(vec) * amplitude3;
        freq3 *= 2.0;
        amplitude3 /= 2.0;
    }
    n3
}

/// The heightmap (preview, spawn).
pub(crate) fn classic_height(g: &ClassicGen, wx: i32, wz: i32, height: i32) -> i32 {
    classic_height_m(g, wx, wz, height, Mutation::None)
}
fn classic_height_m(g: &ClassicGen, wx: i32, wz: i32, height: i32, m: Mutation) -> i32 {
    let var = K_CLASSIC_HILLINESS[g.hilliness as usize];
    let mut n = (8 * g.scale4 as i32) as f32; // offsety: 32*s (1.x: 32, never T_HEIGHT/2)
    let mut freq = 8.0f32 / g.scale4 as f32; // 2/s
    let mut amplitude = g.scale4 as f32; // 4*s
    let ax = wx.wrapping_add(g.seed);
    let az = wz.wrapping_add(g.seed);
    for _ in 0..10 {
        let vec = [freq * ax as f32 / NOISE_CONSTANT, freq * az as f32 / NOISE_CONSTANT];
        n += noise2(vec) * amplitude * var;
        freq *= 2.0;
        amplitude /= 2.0;
    }
    let mut h = if m == Mutation::Trunc { n as i32 } else { n.round() as i32 };
    if h < 3 {
        h = 3;
    }
    if h > height - 2 {
        h = height - 2;
    }
    h
}

// Skin and cave noise. At 1x/1.5x each cell is sampled (the 1.x path, never latticed); at
// 2x/3x/4x on a lattice of step L=floor(s) anchored to world coords, interpolated in x, z then y,
// so neighbouring columns share nodes. The node box memoises one window's nodes; a node outside it
// (a probe) is computed directly -- the same value either way.
struct CgField {
    f0: f32,
    a0: f32,
    l: i32,
    nx0: i32,
    nz0: i32,
    nx: i32,
    nz: i32,
    ny: i32, // the cached node box
    v: Vec<f32>,
    have: Vec<bool>,
}
#[allow(clippy::too_many_arguments)]
fn cg_field_init(g: &ClassicGen, f0: f32, a0: f32, wx0: i32, wz0: i32, w: i32, d: i32, height: i32) -> CgField {
    let mut f = CgField { f0, a0, l: g.scale4 as i32 / 4, nx0: 0, nz0: 0, nx: 0, nz: 0, ny: 0, v: Vec::new(), have: Vec::new() };
    if f.l <= 1 {
        return f;
    }
    f.nx0 = cg_floordiv(wx0, f.l);
    f.nz0 = cg_floordiv(wz0, f.l);
    f.nx = cg_floordiv(wx0 + w - 1, f.l) - f.nx0 + 2;
    f.nz = cg_floordiv(wz0 + d - 1, f.l) - f.nz0 + 2;
    f.ny = (height - 1) / f.l + 2;
    let n = f.nx as usize * f.nz as usize * f.ny as usize;
    f.v = vec![0.0; n];
    f.have = vec![false; n];
    f
}
/// Node (i,k) horizontal, j vertical.
fn cg_node(f: &mut CgField, g: &ClassicGen, i: i32, j: i32, k: i32) -> f32 {
    let ci = i - f.nx0;
    let ck = k - f.nz0;
    if f.nx != 0 && ci >= 0 && ci < f.nx && ck >= 0 && ck < f.nz && j >= 0 && j < f.ny {
        let idx = (ci as usize * f.nz as usize + ck as usize) * f.ny as usize + j as usize;
        if !f.have[idx] {
            f.v[idx] = cg_noise3sum(f.f0, f.a0, i * f.l + g.seed, j * f.l + g.seed, k * f.l + g.seed);
            f.have[idx] = true;
        }
        return f.v[idx];
    }
    cg_noise3sum(f.f0, f.a0, i * f.l + g.seed, j * f.l + g.seed, k * f.l + g.seed)
}
// One field along one (wx, wz) stack. With a lattice, the four node columns around the stack are
// interpolated in x then z once per node level j (lazily), and each cell only interpolates in y,
// so a stack costs a few node evaluations plus one lerp a cell. The probes (tree roots, the spawn
// search, cave detection) build the same CgCol, so they get the same bits as a window.
const CG_NODE_LEVELS: usize = (T_HEIGHT_MAX / 2 + 2) as usize;
#[derive(Clone)]
struct CgCol {
    i: i32,
    k: i32,
    tx: f32,
    tz: f32,
    v: [f32; CG_NODE_LEVELS],
    have: [bool; CG_NODE_LEVELS],
}
fn cg_col_init(f: &CgField, wx: i32, wz: i32) -> CgCol {
    let mut col = CgCol { i: 0, k: 0, tx: 0.0, tz: 0.0, v: [0.0; CG_NODE_LEVELS], have: [false; CG_NODE_LEVELS] };
    if f.l <= 1 {
        return col;
    }
    let l = f.l;
    col.i = cg_floordiv(wx, l);
    col.k = cg_floordiv(wz, l);
    col.tx = (wx - col.i * l) as f32 / l as f32;
    col.tz = (wz - col.k * l) as f32 / l as f32;
    col
}
fn cg_col_level(f: &mut CgField, g: &ClassicGen, col: &mut CgCol, j: i32) -> f32 {
    let ju = j as usize;
    if !col.have[ju] {
        let n00 = cg_node(f, g, col.i, j, col.k);
        let n10 = cg_node(f, g, col.i + 1, j, col.k);
        let n01 = cg_node(f, g, col.i, j, col.k + 1);
        let n11 = cg_node(f, g, col.i + 1, j, col.k + 1);
        let a = n00 + (n10 - n00) * col.tx;
        let b = n01 + (n11 - n01) * col.tx;
        col.v[ju] = a + (b - a) * col.tz;
        col.have[ju] = true;
    }
    col.v[ju]
}
fn cg_col_field(f: &mut CgField, g: &ClassicGen, col: &mut CgCol, wx: i32, y: i32, wz: i32) -> f32 {
    if f.l <= 1 {
        return cg_noise3sum(f.f0, f.a0, wx + g.seed, y + g.seed, wz + g.seed);
    }
    let l = f.l;
    let j = y / l; // y >= 0
    let ty = (y - j * l) as f32 / l as f32;
    let v0 = cg_col_level(f, g, col, j);
    let v1 = cg_col_level(f, g, col, j + 1);
    v0 + (v1 - v0) * ty
}

struct CgCtx {
    g: ClassicGen,
    height: i32,
    skin_depth: i32,
    deep_margin: i32,
    cave2011_top: i32, // round(6s), round(16s), round(9s)
    skin: CgField,
    cave: CgField,
    mutation: Mutation,
}
#[allow(clippy::too_many_arguments)]
fn cg_ctx_init(g: &ClassicGen, wx0: i32, wz0: i32, w: i32, d: i32, height: i32, mutation: Mutation) -> CgCtx {
    CgCtx {
        g: *g,
        height,
        skin_depth: (6.0f32 * g.scale4 as f32 / 4.0f32).round() as i32,
        deep_margin: (16.0f32 * g.scale4 as f32 / 4.0f32).round() as i32,
        cave2011_top: (9.0f32 * g.scale4 as f32 / 4.0f32).round() as i32,
        skin: cg_field_init(g, 12.0f32 / g.scale4 as f32, 0.5, wx0, wz0, w, d, height), // 1.x: FREQ3 3, AMPLITUDE3 0.5
        cave: cg_field_init(g, 16.0f32 / g.scale4 as f32, 0.25, wx0, wz0, w, d, height), // 1.x: FREQ3 4, AMPLITUDE3 0.25
        mutation,
    }
}

/// One (wx, wz) stack of 1.x's body loop: its height and the bounds that depend on it, once.
struct CgStack {
    wx: i32,
    wz: i32,
    h: i32,
    f: i32,
    band_lo: i32,
    band_hi: i32,
    vein: f32,
    skin: CgCol,
    cave: CgCol,
}
fn cg_stack_init(c: &CgCtx, wx: i32, wz: i32, h: i32) -> CgStack {
    let g = &c.g;
    let f = h - c.skin_depth; // FORMATION_HEIGHT
    let (mut band_lo, mut band_hi, mut vein) = (1 << 30, 0, 0.01f32); // no band: caves off
    if g.caves == CLASSIC_CAVES_DEEP {
        band_lo = h % 2 + 1;
        band_hi = f - c.deep_margin;
    } else if g.caves == CLASSIC_CAVES_2011 {
        band_lo = 3 + (cg_rand(g, wx, wz, 0, CS_CAVE_LO) % 3) as i32; // 3..5 (soft, not a function of h)
        band_hi = h - c.cave2011_top;
        vein = 0.005;
    }
    CgStack {
        wx,
        wz,
        h,
        f,
        band_lo,
        band_hi,
        vein,
        skin: cg_col_init(&c.skin, wx, wz),
        cave: cg_col_init(&c.cave, wx, wz),
    }
}
/// One cell of terrain before decoration (1.x's per-y body).
fn cg_cell(c: &mut CgCtx, s: &mut CgStack, y: i32) -> u8 {
    if y >= s.h {
        return TYPE_NONE;
    }
    if y == 0 {
        return TYPE_BEDROCK;
    }
    if y < s.f {
        if !(y > s.band_lo && y < s.band_hi) {
            return TYPE_STONE;
        }
        let n3 = cg_col_field(&mut c.cave, &c.g, &mut s.cave, s.wx, y, s.wz);
        if n3 > 0.0 {
            return if n3 <= s.vein { TYPE_DARK_STONE } else { TYPE_STONE };
        }
        return TYPE_NONE;
    }
    let n3 = cg_col_field(&mut c.skin, &c.g, &mut s.skin, s.wx, y, s.wz);
    if n3 < 0.07f32 { TYPE_DIRT } else { TYPE_NONE }
}
fn cg_top(c: &mut CgCtx, s: &mut CgStack) -> i32 {
    let mut f = s.f;
    if f < 1 {
        f = 1;
    }
    let mut above = TYPE_NONE;
    let mut y = s.h - 1;
    while y >= f {
        let t = cg_cell(c, s, y);
        if t == TYPE_DIRT && above == TYPE_NONE {
            return y;
        }
        above = t;
        y -= 1;
    }
    -1
}
/// Highest dirt under air, -1 if none.
pub(crate) fn classic_surface_top(g: &ClassicGen, wx: i32, wz: i32, height: i32) -> i32 {
    let mut c = cg_ctx_init(g, wx, wz, 1, 1, height, Mutation::None);
    let mut st = cg_stack_init(&c, wx, wz, classic_height(g, wx, wz, height));
    cg_top(&mut c, &mut st)
}
/// 1.x's surface pass for one dirt-under-air cell (local coords make the flower patch grid).
fn cg_surface_kind(g: &ClassicGen, wx: i32, wz: i32, y: i32) -> u8 {
    let lx = wx & (CHUNK_SIZE - 1);
    let lz = wz & (CHUNK_SIZE - 1);
    if g.flowers != 0
        && cg_rand(g, wx, wz, y, CS_FLOWER) % 2 == 0
        && (lx + lx % 10) % 20 < 4
        && (lz + lz % 10) % 20 < 4
    {
        return TYPE_GRASS3;
    }
    if cg_rand(g, wx, wz, y, CS_GRASS) % 2 == 0 { TYPE_GRASS } else { TYPE_GRASS2 }
}

struct CgWin<'a> {
    wx0: i32,
    wz0: i32,
    w: i32,
    d: i32,
    h: i32,
    t: &'a mut [u8],
    c: &'a mut [u8],
}
impl CgWin<'_> {
    fn in_(&self, wx: i32, wz: i32, y: i32) -> bool {
        wx >= self.wx0 && wx < self.wx0 + self.w && wz >= self.wz0 && wz < self.wz0 + self.d && y >= 0 && y < self.h
    }
    fn at(&self, wx: i32, wz: i32, y: i32) -> usize {
        ((wx - self.wx0) as usize * self.d as usize + (wz - self.wz0) as usize) * self.h as usize + y as usize
    }
    fn get(&self, wx: i32, wz: i32, y: i32) -> u8 {
        if self.in_(wx, wz, y) { self.t[self.at(wx, wz, y)] } else { TYPE_NONE }
    }
    fn set(&mut self, wx: i32, wz: i32, y: i32, ty: u8, color: u8) {
        if self.in_(wx, wz, y) {
            let i = self.at(wx, wz, y);
            self.t[i] = ty;
            self.c[i] = color;
        }
    }
}

/// The 1.x crown over a trunk at (wx, base, wz), drawn wherever it falls inside the window. Leaves
/// never replace a trunk; the caller orders trees, so later trunks replace earlier leaves.
fn cg_draw_tree(g: &ClassicGen, w: &mut CgWin, wx: i32, wz: i32, base: i32, th: i32) {
    for i in 0..3 * th / 4 {
        w.set(wx, wz, base + i, TYPE_TREE, 0);
    }
    let color = K_CLASSIC_LEAF_COLORS[(cg_rand(g, wx, wz, base, CS_LEAF_COLOR) % 4) as usize];
    for i in wx - 2..=wx + 2 {
        for j in wz - 2..=wz + 2 {
            for k in base + 2 * th / 3..th + base {
                if !w.in_(i, j, k) || w.get(i, j, k) == TYPE_TREE {
                    continue;
                }
                if i == wx - 2 || i == wx + 2 || j == wz - 2 || j == wz + 2 {
                    if (i == wx - 2 || i == wx + 2) && (j == wz - 2 || j == wz + 2) && (k == base + 2 * th / 3 || k == base + th - 1) {
                    } else if cg_rand(g, i, j, k, CS_LEAF) % 2 == 0 {
                        w.set(i, j, k, TYPE_LEAVES, color);
                    }
                } else {
                    w.set(i, j, k, TYPE_LEAVES, color);
                }
            }
        }
    }
}

/// One window of terrain, a pure function of (g, coords): no engine state, no RNG state.
/// `types`/`colors` are `[(x*D+z)*height+y]`, each `W*D*height` long. A 16x16 window at a column's
/// corner is that column; the new profile's trees cross column borders, so a wider window agrees
/// with the columns it covers. The legacy profile draws trees only in a column-aligned 16x16
/// window. `decorate=false` stops after bedrock/stone/dirt/caves (the 1.x byte-equality gate).
#[allow(clippy::too_many_arguments)]
pub(crate) fn classic_generate_window(
    g: &ClassicGen, wx0: i32, wz0: i32, w: i32, d: i32, height: i32, types: &mut [u8], colors: &mut [u8], decorate: bool,
) {
    classic_generate_window_m(g, wx0, wz0, w, d, height, types, colors, decorate, Mutation::None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn classic_generate_window_m(
    g: &ClassicGen, wx0: i32, wz0: i32, ww: i32, dd: i32, height: i32, types: &mut [u8], colors: &mut [u8], decorate: bool,
    mutation: Mutation,
) {
    let n = ww as usize * dd as usize * height as usize;
    let types = &mut types[..n];
    let colors = &mut colors[..n];
    types.fill(0);
    colors.fill(0);
    let mut c = cg_ctx_init(g, wx0, wz0, ww, dd, height, mutation);
    let (wu, du, hu) = (ww as usize, dd as usize, height as usize);
    let mut hs = vec![0i32; wu * du];
    for x in 0..ww {
        // heightmap + body (1.x's first loop)
        for z in 0..dd {
            let wx = wx0 + x;
            let wz = wz0 + z;
            let h = classic_height_m(g, wx, wz, height, mutation);
            hs[x as usize * du + z as usize] = h;
            let base = (x as usize * du + z as usize) * hu;
            let mut st = cg_stack_init(&c, wx, wz, h);
            for y in 0..h {
                types[base + y as usize] = cg_cell(&mut c, &mut st, y);
            }
        }
    }
    if !decorate {
        return;
    }
    for x in 0..ww {
        // surface: grass kinds and flower patches
        for z in 0..dd {
            let base = (x as usize * du + z as usize) * hu;
            for y in 1..height {
                let (yu, yd) = (base + y as usize, base + y as usize - 1);
                if types[yu] == TYPE_NONE && types[yd] == TYPE_DIRT {
                    types[yd] = cg_surface_kind(g, wx0 + x, wz0 + z, y - 1);
                }
            }
        }
    }
    let mut w = CgWin { wx0, wz0, w: ww, d: dd, h: height, t: types, c: colors };
    let spacing = K_CLASSIC_TREE_SPACING[g.trees as usize];
    if spacing != 0 && g.profile == CLASSIC_PROFILE_LEGACY {
        // 1.x: roots only at local 2..13 of a column, scanned x, z, y, each seeing the trees before
        // it -- which leaves the tree-free lanes on the 16-block grid (Emod §1.5, decision 10).
        if ww == CHUNK_SIZE && dd == CHUNK_SIZE && (wx0 & (CHUNK_SIZE - 1)) == 0 && (wz0 & (CHUNK_SIZE - 1)) == 0 {
            for x in 2..CHUNK_SIZE - 2 {
                for z in 2..CHUNK_SIZE - 2 {
                    for y in 1..height - 1 {
                        let t = w.get(wx0 + x, wz0 + z, y);
                        if t != TYPE_GRASS && t != TYPE_GRASS2 {
                            continue;
                        }
                        let (wx, wz, base) = (wx0 + x, wz0 + z, y + 1); // placeTree(x,z,y+1)
                        if cg_rand(g, wx, wz, base, CS_ROOT) % spacing as u32 != 0 {
                            continue;
                        }
                        let th = (cg_rand(g, wx, wz, base, CS_TREE_H) % 3) as i32 + 6;
                        if base + th >= height {
                            continue;
                        }
                        let mut ok = true;
                        'probe: for i in wx - 1..=wx + 1 {
                            for j in wz - 1..=wz + 1 {
                                let below = w.get(i, j, base - 1);
                                if !(below == TYPE_GRASS || below == TYPE_GRASS2 || below == TYPE_DIRT) || w.get(i, j, base) != TYPE_NONE {
                                    ok = false;
                                    break 'probe;
                                }
                            }
                        }
                        if ok {
                            cg_draw_tree(g, &mut w, wx, wz, base, th);
                        }
                    }
                }
            }
        }
    } else if spacing != 0 {
        // New worlds: a root anywhere, decided by hash and by the undecorated terrain only, so every
        // column that a crown reaches draws the same tree (decision 10; gate 3).
        const M: i32 = 3; // roots within 2, their 3x3 within 3
        let ad = (dd + 2 * M) as usize;
        let aw = (ww + 2 * M) as usize;
        let mut hmemo = vec![-1i32; aw * ad];
        for x in 0..ww {
            for z in 0..dd {
                hmemo[(x + M) as usize * ad + (z + M) as usize] = hs[x as usize * du + z as usize];
            }
        }
        // #define CG_H(WX,WZ): the memoised height, computed on first use.
        let cg_h = |hmemo: &mut Vec<i32>, wx: i32, wz: i32| -> i32 {
            let i = (wx - wx0 + M) as usize * ad + (wz - wz0 + M) as usize;
            if hmemo[i] < 0 {
                hmemo[i] = classic_height_m(g, wx, wz, height, mutation);
            }
            hmemo[i]
        };
        let r = if mutation == Mutation::NoBorder { 0 } else { 2 }; // --classic-selftest's "noborder"
        for wx in wx0 - r..wx0 + ww + r {
            for wz in wz0 - r..wz0 + dd + r {
                if cg_rand(g, wx, wz, 0, CS_ROOT) % spacing as u32 != 0 {
                    continue;
                }
                let rh = cg_h(&mut hmemo, wx, wz);
                let mut rs = cg_stack_init(&c, wx, wz, rh);
                let top = cg_top(&mut c, &mut rs);
                if top < 1 || cg_surface_kind(g, wx, wz, top) == TYPE_GRASS3 {
                    continue;
                }
                let base = top + 1;
                let th = (cg_rand(g, wx, wz, 0, CS_TREE_H) % 3) as i32 + 6;
                if base + th >= height {
                    continue;
                }
                let mut ok = true;
                'probe: for i in wx - 1..=wx + 1 {
                    for j in wz - 1..=wz + 1 {
                        let nh = cg_h(&mut hmemo, i, j);
                        let mut ns = cg_stack_init(&c, i, j, nh);
                        if cg_cell(&mut c, &mut ns, top) != TYPE_DIRT || cg_cell(&mut c, &mut ns, base) != TYPE_NONE {
                            ok = false;
                            break 'probe;
                        }
                    }
                }
                if ok {
                    cg_draw_tree(g, &mut w, wx, wz, base, th);
                }
            }
        }
    }
    if g.clouds != 0 {
        // 1.x generateCloud(): one column in five gets 4..7 slabs, all inside that column, at y 61/62
        // at 1x (⌊64s⌋-2/-3 at scale s, decision 11), whatever the world height.
        let mut top = 16 * g.scale4 as i32;
        if top > height {
            top = height;
        }
        for cx in cg_floordiv(wx0, CHUNK_SIZE)..=cg_floordiv(wx0 + ww - 1, CHUNK_SIZE) {
            for cz in cg_floordiv(wz0, CHUNK_SIZE)..=cg_floordiv(wz0 + dd - 1, CHUNK_SIZE) {
                let (bx, bz) = (cx * CHUNK_SIZE, cz * CHUNK_SIZE);
                if cg_rand(g, bx, bz, 0, CS_CLOUD) % 5 != 0 {
                    continue;
                }
                let num = (cg_rand(g, bx, bz, 1, CS_CLOUD) % 4) as i32 + 4;
                for rep in 0..num {
                    let r = 8 + rep * 6;
                    let x = (cg_rand(g, bx, bz, r, CS_CLOUD) % 7) as i32;
                    let y = (cg_rand(g, bx, bz, r + 1, CS_CLOUD) % 7) as i32;
                    let mut cw = (cg_rand(g, bx, bz, r + 2, CS_CLOUD) % (CHUNK_SIZE - x) as u32) as i32;
                    let mut ch = (cg_rand(g, bx, bz, r + 3, CS_CLOUD) % (CHUNK_SIZE - y) as u32) as i32;
                    if cw < 4 {
                        cw = 4;
                    }
                    if ch < 4 {
                        ch = 4;
                    }
                    let d = (cg_rand(g, bx, bz, r + 4, CS_CLOUD) % 2) as i32 + 2;
                    for i in 0..cw {
                        for j in 0..ch {
                            w.set(bx + i + x, bz + j + y, top - d, TYPE_CLOUD, 0);
                        }
                    }
                }
            }
        }
    }
}

/// Legacy cave detection (Emod generator-plan §4.3): over one saved column (`.eden`/`.emod` bands,
/// 4,096 type bytes then 4,096 paint bytes each), counts the cells the 2011 model carves (n3 <= 0 in
/// the 2011 band, where the no-cave model says stone) and how many of them the save holds as air.
pub(crate) fn classic_cave_votes(seed: i32, cx: i32, cz: i32, col: &[u8], bands: i32, cells: &mut i64, air: &mut i64) {
    let mut g = ClassicGen::legacy(seed);
    g.caves = CLASSIC_CAVES_2011;
    let mut c = cg_ctx_init(&g, cx * CHUNK_SIZE, cz * CHUNK_SIZE, CHUNK_SIZE, CHUNK_SIZE, T_HEIGHT_DEFAULT, Mutation::None);
    for x in 0..CHUNK_SIZE {
        for z in 0..CHUNK_SIZE {
            let (wx, wz) = (cx * CHUNK_SIZE + x, cz * CHUNK_SIZE + z);
            let mut st = cg_stack_init(&c, wx, wz, classic_height(&g, wx, wz, T_HEIGHT_DEFAULT));
            // 6..h-10: inside the 2011 band whatever its soft lower edge (3..5) was in that column.
            let mut y = 6;
            while y < st.band_hi && y < bands * CHUNK_SIZE {
                if cg_col_field(&mut c.cave, &g, &mut st.cave, wx, y, wz) > 0.0 {
                    y += 1;
                    continue;
                }
                *cells += 1;
                let i = (y / CHUNK_SIZE) as usize * 8192
                    + x as usize * (CHUNK_SIZE * CHUNK_SIZE) as usize
                    + z as usize * CHUNK_SIZE as usize
                    + (y % CHUNK_SIZE) as usize;
                if col[i] == TYPE_NONE {
                    *air += 1;
                }
                y += 1;
            }
        }
    }
}

/// `fm_classicSpawn` (FileManager.cpp, Emod generator-plan §5.2): the first block column, spiralling
/// out from the middle of chunk 4096,4096, whose surface is open sky over dirt (the skin's top cell is
/// solid: not a cave mouth), from the heightmap and skin alone; then the first two air cells above
/// whatever the column grows (a tree, a cloud) so the player never spawns inside one. Returns Emod's
/// `(x, y, z)` in blocks (`y` is height). Clamping into a saved area is the writer's job (38.2).
pub(crate) fn classic_spawn(g: &ClassicGen, height: i32) -> (i32, i32, i32) {
    classic_spawn_where(g, height, |_, _| true)
}

/// [`classic_spawn`] considering only the columns `allow(wx, wz)` accepts (38.2: a new world's saved
/// area). Not in Emod: with `allow` always true it *is* `fm_classicSpawn`, and the writer only calls
/// this when that answer lands outside the area. The fallback column (the middle of chunk 4096) must
/// be allowed.
pub(crate) fn classic_spawn_where(g: &ClassicGen, height: i32, allow: impl Fn(i32, i32) -> bool) -> (i32, i32, i32) {
    let hh = height;
    let cx0 = 4096 * CHUNK_SIZE + CHUNK_SIZE / 2;
    let cz0 = cx0;
    let (mut sx, mut sz, mut top) = (cx0, cz0, -1);
    'search: for r in 0..256 {
        for dx in -r..=r {
            for dz in -r..=r {
                if dx != -r && dx != r && dz != -r && dz != r {
                    continue; // the ring only
                }
                if !allow(cx0 + dx, cz0 + dz) {
                    continue;
                }
                let t = classic_surface_top(g, cx0 + dx, cz0 + dz, hh);
                if t > 0 && t == classic_height(g, cx0 + dx, cz0 + dz, hh) - 1 {
                    sx = cx0 + dx;
                    sz = cz0 + dz;
                    top = t;
                    break 'search;
                }
            }
        }
    }
    if top < 0 {
        top = classic_height(g, sx, sz, hh) - 1;
    }
    let n = (CHUNK_SIZE * CHUNK_SIZE * hh) as usize;
    let (mut types, mut colors) = (vec![0u8; n], vec![0u8; n]);
    let bx = sx - (sx & (CHUNK_SIZE - 1));
    let bz = sz - (sz & (CHUNK_SIZE - 1));
    classic_generate_window(g, bx, bz, CHUNK_SIZE, CHUNK_SIZE, hh, &mut types, &mut colors, true);
    let col = &types[((sx - bx) * CHUNK_SIZE + (sz - bz)) as usize * hh as usize..];
    let mut y = top + 1;
    while y < hh - 2 && (col[y as usize] != TYPE_NONE || col[y as usize + 1] != TYPE_NONE) {
        y += 1;
    }
    (sx, y, sz)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use rayon::prelude::*;
    use sha2::{Digest, Sha256};

    fn hex(d: &[u8]) -> String {
        d.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn classic1x_tables_sha() {
        // Emod's layout: p[514] as int, then g2[514][2], then g3[514][3] as float bits, LE.
        let mut h = Sha256::new();
        for &v in K_CLASSIC_P.iter() {
            h.update((v as i32).to_le_bytes());
        }
        for &v in K_CLASSIC_G2_BITS.iter().chain(K_CLASSIC_G3_BITS.iter()) {
            h.update(v.to_le_bytes());
        }
        let d = h.finalize();
        assert_eq!(hex(&d), "88e430377a494f5f391b57170ba7a32a7cb04b88853a8d9b3524629c11a12783");
        // init()'s wrap: entries 256..513 repeat 0..257.
        for i in 0..258 {
            assert_eq!(K_CLASSIC_P[256 + i], K_CLASSIC_P[i]);
            assert_eq!(K_CLASSIC_G2_BITS[(256 + i) * 2..(257 + i) * 2], K_CLASSIC_G2_BITS[i * 2..(i + 1) * 2]);
            assert_eq!(K_CLASSIC_G3_BITS[(256 + i) * 3..(257 + i) * 3], K_CLASSIC_G3_BITS[i * 3..(i + 1) * 3]);
        }
    }

    // ---- profiles() and kPins (~/emod/port/src/harness/mode_world.cpp 510–563) -----------------
    struct Profile {
        name: &'static str,
        g: ClassicGen,
        height: i32,
        pin: &'static str,
    }
    fn profiles() -> Vec<Profile> {
        let legacy = ClassicGen::legacy(80866);
        let new1x = ClassicGen { caves: CLASSIC_CAVES_2011, trees: 3, ..ClassicGen::default_new(1234567) };
        let x4 = ClassicGen { scale4: 16, caves: CLASSIC_CAVES_2011, ..ClassicGen::default_new(777) };
        let x2 = ClassicGen { scale4: 8, hilliness: 4, caves: CLASSIC_CAVES_DEEP, trees: 1, ..ClassicGen::default_new(4242) };
        vec![
            Profile { name: "legacy", g: legacy, height: 64, pin: "b822c5c1cece9f0b" },
            Profile { name: "new1x", g: new1x, height: 64, pin: "63ba029b591b0787" },
            Profile { name: "4x-2011", g: x4, height: 256, pin: "b189472315ffee9d" },
            Profile { name: "2x-deep-wild", g: x2, height: 256, pin: "b43e84546435f737" },
        ]
    }

    /// The 16×16 decorated window of chunk (cx, cz): (types, colors).
    fn column(g: &ClassicGen, cx: i32, cz: i32, height: i32, m: Mutation) -> (Vec<u8>, Vec<u8>) {
        let n = 256 * height as usize;
        let (mut t, mut c) = (vec![0u8; n], vec![0u8; n]);
        classic_generate_window_m(g, cx * 16, cz * 16, 16, 16, height, &mut t, &mut c, true, m);
        (t, c)
    }

    /// SHA-256 (first 16 hex) over chunks cx 4088..4103 × cz 4088..4103, cx outer, types then colors
    /// per column, as `mode_world.cpp:705–723`. Columns are generated in parallel and hashed in order
    /// (`classic1x_parallel_equals_serial` proves that changes nothing).
    fn profile_hash(p: &Profile) -> String {
        let keys: Vec<(i32, i32)> = (4088..4104).flat_map(|cx| (4088..4104).map(move |cz| (cx, cz))).collect();
        let cols: Vec<(Vec<u8>, Vec<u8>)> = keys.par_iter().map(|&(cx, cz)| column(&p.g, cx, cz, p.height, Mutation::None)).collect();
        let mut h = Sha256::new();
        for (t, c) in &cols {
            h.update(t);
            h.update(c);
        }
        hex(&h.finalize()[..8])
    }

    fn check_pin(i: usize) {
        let p = &profiles()[i];
        assert_eq!(profile_hash(p), p.pin, "profile {} hash", p.name);
    }
    #[test]
    fn classic1x_pin_legacy_80866() {
        check_pin(0);
    }
    #[test]
    fn classic1x_pin_new1x_1234567() {
        check_pin(1);
    }
    #[test]
    fn classic1x_pin_4x_2011_777() {
        check_pin(2);
    }
    #[test]
    fn classic1x_pin_2x_deep_wild_4242() {
        check_pin(3);
    }

    // ---- the 1.x fixture (copied from ~/emod/port/tools/fixtures/classic/) ----------------------
    pub(crate) struct Fixture {
        pub(crate) seed: i32,
        pub(crate) keys: Vec<(i32, i32)>,
        pub(crate) types: Vec<u8>, // per column, [(x*16+z)*64+y]
    }
    pub(crate) fn load_fixture() -> Fixture {
        use std::io::Read;
        let gz: &[u8] = include_bytes!("../../tests/fixtures/classic/legacy-1315365413.bin.gz");
        let mut b = Vec::new();
        flate2::read::GzDecoder::new(gz).read_to_end(&mut b).expect("gunzip fixture");
        assert_eq!(&b[..8], b"EMCLFX1\0", "not a classic fixture");
        let rd = |o: usize| i32::from_le_bytes(b[o..o + 4].try_into().unwrap());
        let (seed, height, count) = (rd(8), rd(12), rd(16) as usize);
        let col = 256 * height as usize;
        assert!(height == 64 && b.len() == 20 + count * (8 + col), "fixture size mismatch");
        let mut fx = Fixture { seed, keys: Vec::new(), types: Vec::new() };
        for i in 0..count {
            let o = 20 + i * (8 + col);
            fx.keys.push((rd(o), rd(o + 4)));
            fx.types.extend_from_slice(&b[o + 8..o + 8 + col]);
        }
        fx
    }
    /// `mode_world.cpp`'s leg 1 (h3-tools/cmp.py's wildcards): (exact columns, cells compared, cells wrong).
    fn fixture_compare(fx: &Fixture, m: Mutation) -> (usize, i64, i64) {
        let g = ClassicGen::legacy(fx.seed);
        let (mut t, mut c) = (vec![0u8; 256 * 64], vec![0u8; 256 * 64]);
        let (mut exact, mut cells, mut wrong) = (0usize, 0i64, 0i64);
        for (i, &(kx, kz)) in fx.keys.iter().enumerate() {
            classic_generate_window_m(&g, kx * 16, kz * 16, 16, 16, 64, &mut t, &mut c, false, m);
            let a = &fx.types[i * 256 * 64..(i + 1) * 256 * 64];
            let mut w = 0i64;
            for k in 0..256 * 64 {
                let mut av = a[k] as i8 as i32;
                let ev = t[k] as i32;
                if av == 8 || av == 11 || av == 12 {
                    av = 3;
                }
                if ev == 0 && (av == 0 || av == 5 || av == 6 || av == 19 || av == 73) {
                    continue;
                }
                cells += 1;
                w += (av != ev) as i64;
            }
            wrong += w;
            exact += (w == 0) as usize;
        }
        (exact, cells, wrong)
    }

    #[test]
    fn classic1x_legacy_fixture_159_columns() {
        let fx = load_fixture();
        assert_eq!(fx.seed, 295449); // the file name is the world's timestamp (Sept 2011), not its seed
        assert_eq!(fx.keys.len(), 159);
        let (exact, cells, wrong) = fixture_compare(&fx, Mutation::None);
        assert!(exact == fx.keys.len() && cells > 0, "{exact} of {} columns exact, {wrong} of {cells} cells differ", fx.keys.len());
    }

    /// Emod's gate 3: one 64x64 window equals the 16 columns it covers, generated one at a time.
    /// Returns (cells that differ, trunk cells seen).
    fn seam(p: &Profile, m: Mutation) -> (i64, i64) {
        let hh = p.height;
        let (x0, z0) = (4096 * 16, 4097 * 16);
        let n = 64 * 64 * hh as usize;
        let (mut wt, mut wc) = (vec![0u8; n], vec![0u8; n]);
        classic_generate_window_m(&p.g, x0, z0, 64, 64, hh, &mut wt, &mut wc, true, m);
        let (mut bad, mut trees) = (0i64, 0i64);
        let hu = hh as usize;
        for i in 0..4 {
            for j in 0..4 {
                let n1 = 256 * hu;
                let (mut t, mut c) = (vec![0u8; n1], vec![0u8; n1]);
                classic_generate_window_m(&p.g, x0 + i * 16, z0 + j * 16, 16, 16, hh, &mut t, &mut c, true, m);
                for x in 0..16usize {
                    for z in 0..16usize {
                        for y in 0..hu {
                            let a = ((i as usize * 16 + x) * 64 + (j as usize * 16 + z)) * hu + y;
                            let b = (x * 16 + z) * hu + y;
                            bad += (wt[a] != t[b] || wc[a] != c[b]) as i64;
                            trees += (t[b] == TYPE_TREE) as i64;
                        }
                    }
                }
            }
        }
        (bad, trees)
    }

    #[test]
    fn classic1x_window_equals_its_columns() {
        // new1x (1x), 4x-2011 (4x lattice), 2x-deep-wild (2x lattice): Emod's profiles 1..3.
        let ps = profiles();
        ps[1..].par_iter().for_each(|p| {
            let (bad, trees) = seam(p, Mutation::None);
            assert!(bad == 0 && trees > 0, "{}: {bad} cells differ ({trees} trunk cells)", p.name);
        });
    }

    #[test]
    fn classic1x_mutations_fail() {
        // trunc: the heightmap truncates instead of roundf -> the 1.x fixture must not regenerate.
        let fx = load_fixture();
        let (exact, _, wrong) = fixture_compare(&fx, Mutation::Trunc);
        assert!(exact < fx.keys.len() && wrong > 0, "trunc mutation still passes the fixture");
        // noborder: new-profile trees ignore roots over the column border -> some seam must break.
        let ps = profiles();
        let broken: i64 = ps[1..].par_iter().map(|p| seam(p, Mutation::NoBorder).0).sum();
        assert!(broken > 0, "noborder mutation still passes the seam test");
    }

    #[test]
    fn classic1x_parallel_equals_serial() {
        for p in profiles().iter().skip(1) {
            let keys: Vec<(i32, i32)> = (4090..4096).flat_map(|cx| (4090..4096).map(move |cz| (cx, cz))).collect();
            let serial: Vec<_> = keys.iter().map(|&(cx, cz)| column(&p.g, cx, cz, p.height, Mutation::None)).collect();
            let parallel: Vec<_> = keys.par_iter().map(|&(cx, cz)| column(&p.g, cx, cz, p.height, Mutation::None)).collect();
            assert!(serial == parallel, "{}: rayon output differs from serial", p.name);
        }
    }

    #[test]
    fn classic1x_spawn_is_open_sky_over_dirt() {
        for p in profiles() {
            let (sx, y, sz) = classic_spawn(&p.g, p.height);
            let top = classic_surface_top(&p.g, sx, sz, p.height);
            assert!(top > 0 && top == classic_height(&p.g, sx, sz, p.height) - 1, "{}: spawn column not open sky", p.name);
            assert!(y > top && y < p.height - 1, "{}: spawn y {y} vs top {top}", p.name);
            // the two cells at the spawn are air in the decorated column
            let (cx, cz) = (sx.div_euclid(16), sz.div_euclid(16));
            let (t, _) = column(&p.g, cx, cz, p.height, Mutation::None);
            let col = ((sx - cx * 16) * 16 + (sz - cz * 16)) as usize * p.height as usize;
            if y < p.height - 2 {
                assert_eq!((t[col + y as usize], t[col + y as usize + 1]), (TYPE_NONE, TYPE_NONE), "{}", p.name);
            }
        }
    }
}
