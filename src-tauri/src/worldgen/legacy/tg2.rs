//! The TG2 world generator, moved unchanged from worldgen.rs in 38.3b.
use super::classic_noise::*;
use super::*;
use crate::worldgen::{chunk_set, chunk_set_paint, gen_cancelled, PreviewImage};
use crate::colors::block_color;
use crate::Rng64;

// ── TG2 World Generator ───────────────────────────────────────────────────────
// Port of TerrainGen2.mm (Eden 2.0+ pre-generated world generator, ~2917 lines ObjC).
// Uses a flat blockz/colorz workspace (read-modify-write by multiple passes), then
// flushed into WorldGen chunks at the end — faithful to the original's architecture.

pub(crate) struct Tg2Config {
    pub(crate) seed: u32,
    pub(crate) terrain_type: u8,  // 0=Plains 1=Mars 2=RiverForest 3=Mtn+River 4=Desert
                       // 5=Ponies 6=Beach 7=Mix 8=Flat 9=CustomMix
    pub(crate) sky_islands: bool,
    pub(crate) struct_freq: u32,  // 0=sparse 1=normal 2=dense
    pub(crate) clouds: bool,
    pub(crate) amplitude: f64,    // relief multiplier (1.0 = native TG2 relief)
    pub(crate) sea_level_off: i32,// additive offset to water/sea levels (blocks, pre-vscale)
    pub(crate) blend: bool,       // soften biome zone boundaries (experimental)
    pub(crate) caves: bool,
    pub(crate) tall_caves: bool,
    pub(crate) custom_biomes: [u8; 4], // NW/NE/SW/SE biome for terrain_type=9
}

/// Flat voxel workspace.  Axes: x=EdenX, z=EdenY(south), y=EdenZ(height).
pub(crate) struct Tg2Grid {
    blockz: Vec<u8>,
    colorz: Vec<u8>,
    gsize:    usize,
    t_height: usize,
    // Vertical scale: 1.0 for 64z worlds, t_height/64 for taller (New Dawn 256z)
    // worlds so terrain proportionally fills the extra headroom (matches Classic).
    vs: f64,
    // User relief multiplier (Tg2Config.amplitude); folded into `relief`.
    amp: f64,
    // Additive sea/water-level offset in blocks (pre-vscale; see `sea_level`).
    sea_off: i32,
}

impl Tg2Grid {
    pub(crate) fn new(gsize: usize, t_height: usize, vs: f64, amp: f64, sea_off: i32) -> Self {
        let n = gsize * gsize * t_height;
        Self { blockz: vec![0u8; n], colorz: vec![0u8; n], gsize, t_height, vs, amp, sea_off }
    }
    /// Scale a vertical block offset / absolute z-band by the world's vertical scale.
    /// At vs=1.0 this is the identity, so 64z generation is byte-identical to before.
    #[inline] fn sv(&self, n: i32) -> i32 { (n as f64 * self.vs).round() as i32 }
    /// Scale a noise relief amplitude by both the vertical scale and the user
    /// amplitude knob. Pass the result as `a0` to `tg2_fbm2`.
    #[inline] fn relief(&self, a0: f64) -> f64 { a0 * self.vs * self.amp }
    /// Resolve a water/sea level: native band `n` plus the user offset, vscaled.
    #[inline] fn sea_level(&self, n: i32) -> i32 { self.sv(n + self.sea_off).max(2) }
    #[inline] fn ok(&self, x: i32, z: i32, y: i32) -> bool {
        x>=0&&z>=0&&y>=0
            &&(x as usize)<self.gsize&&(z as usize)<self.gsize&&(y as usize)<self.t_height
    }
    #[inline] fn idx(&self, x: usize, z: usize, y: usize) -> usize {
        x*(self.gsize*self.t_height)+z*self.t_height+y
    }
    pub(crate) fn get(&self, x: i32, z: i32, y: i32) -> u8 {
        if !self.ok(x,z,y) { return 0; }
        self.blockz[self.idx(x as usize, z as usize, y as usize)]
    }
    pub(crate) fn put(&mut self, x: i32, z: i32, y: i32, bt: u8, c: u8) {
        if !self.ok(x,z,y) { return; }
        let i = self.idx(x as usize, z as usize, y as usize);
        self.blockz[i]=bt; self.colorz[i]=c;
    }
    pub(crate) fn set_bt(&mut self, x: i32, z: i32, y: i32, bt: u8) {
        if !self.ok(x,z,y) { return; }
        let i = self.idx(x as usize, z as usize, y as usize);
        self.blockz[i]=bt;
    }
    pub(crate) fn clampy(&self, h: i32) -> i32 { h.max(1).min(self.t_height as i32 - 1) }
}

// Paint cycle helpers — ports of colorCycle/2-7 (TerrainGen2.mm L39-212).
// NUM_COLORS=54; return value is a paint index 0-53.
pub(crate) const TG2_NUM_COLORS: i32 = 54;
pub(crate) fn tg2_cc (idx:i32,typ:i32)->u8{let c=if typ==1{8}else{(idx/12)%8};let mut h=idx%8;if h>=4{h=7-h;}h+=1;((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc2(idx:i32,c:i32  )->u8{let mut h=(idx/5)%8;if h>=4{h=7-h;}h+=1;((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc3(idx:i32,c:i32  )->u8{let mut h=(idx/5)%8;if h>=4{h=7-h;}h+=3;if h==6{h=5;}((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc4(idx:i32,c:i32  )->u8{let mut h=(idx/5)%8;if h>=4{h=7-h;}h+=2;if h==6{return 0;}((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc5(idx:i32,c:i32  )->u8{let mut h=(idx/5)%8;if h>=4{h=7-h;}if h==6{return 0;}((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc6(idx:i32,c:i32  )->u8{let mut h=idx%8;if h>=4{h=7-h;}if h==6{return 0;}((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}
pub(crate) fn tg2_cc7(idx:i32,c:i32  )->u8{let mut h=(idx/5)%8;if h>=5{h=8-h;}((h*9+c+1).rem_euclid(TG2_NUM_COLORS))as u8}

// Noise helpers
pub(crate) fn tg2_fbm2(n: &ClassicNoise, x: i32, z: i32, seed: f64, f0: f64, a0: f64, var: f64) -> f64 {
    let (mut f, mut a, mut acc) = (f0, a0, 0.0f64);
    for _ in 0..10 {
        acc += n.noise2(f*(x as f64+seed)/128.0, f*(z as f64+seed)/128.0)*a*var;
        f*=2.0; a/=2.0;
    }
    acc
}
pub(crate) fn tg2_fbm3(n: &ClassicNoise, x: i32, z: i32, y: i32, seed: f64, f0: f64, a0: f64) -> f64 {
    let (mut f, mut a, mut acc) = (f0, a0, 0.0f64);
    for _ in 0..3 {
        acc += n.noise3(f*(x as f64+seed)/128.0, f*(z as f64+seed)/128.0, f*(y as f64+seed)/128.0)*a;
        f*=2.0; a/=2.0;
    }
    acc
}

// Standard heightmap body: stone core with 3D-noise skin.
// FORMATION_HEIGHT is always overridden to T_HEIGHT-1 in the original, so `fh_cap`
// below = t_height-17 (the `FORMATION_HEIGHT-16` threshold).
pub(crate) fn tg2_fill_column(
    g: &mut Tg2Grid, noise: &ClassicNoise, x: i32, z: i32,
    h: i32, seed: f64, stone: u8, stone_paint: u8,
) {
    let fh_cap = (g.t_height as i32 - g.sv(17)).max(0);
    let bot = h % 2 + 1; // below this: skin (3D noise)
    for y in 0..h {
        if y > bot && y < fh_cap {
            g.put(x, z, y, stone, stone_paint);
        } else {
            let n3 = tg2_fbm3(noise, x, z, y, seed, 3.0, 0.5);
            if n3 < 0.07 { g.set_bt(x, z, y, 3); } // dirt
        }
    }
}

// Trees
pub(crate) fn tg2_make_tree(g: &mut Tg2Grid, x: i32, z: i32, y: i32, rng: &mut Rng64) {
    let th_i = (rng.next()%3+6) as i32;
    if y+th_i >= g.t_height as i32 { return; }
    for i in 0..(3*th_i/4) { g.put(x, z, y+i, 6, 0); }
    let ct=[0u8,19,20,21]; let lc=ct[(rng.next()%4) as usize];
    for dx in -2i32..=2 { for dz in -2i32..=2 { for dy in (2*th_i/3)..th_i {
        let (nx,nz,ny)=(x+dx,z+dz,y+dy);
        if g.get(nx,nz,ny)==6 { continue; }
        if dx.abs()==2&&dz.abs()==2&&(dy==2*th_i/3||dy==th_i-1) { continue; }
        if (dx.abs()==2||dz.abs()==2) && rng.next().is_multiple_of(2) { continue; }
        g.put(nx,nz,ny,5,lc);
    }}}
}
pub(crate) fn tg2_make_tree2(g: &mut Tg2Grid, x: i32, z: i32, y: i32, hh: i32, rng: &mut Rng64) {
    let th_i = (rng.next()%4+hh as u64) as i32;
    if y+th_i >= g.t_height as i32 { return; }
    for i in 0..(3*th_i/4) { g.put(x, z, y+i, 6, 0); }
    let ct=[0u8,31,40,40]; let lc=ct[(rng.next()%4) as usize];
    for dx in -2i32..=2 { for dz in -2i32..=2 { for dy in (2*th_i/3)..th_i {
        let (nx,nz,ny)=(x+dx,z+dz,y+dy);
        if g.get(nx,nz,ny)==6 { continue; }
        if dx.abs()==2&&dz.abs()==2&&(dy==2*th_i/3||dy==th_i-1) { continue; }
        if (dx.abs()==2||dz.abs()==2) && rng.next().is_multiple_of(2) { continue; }
        g.put(nx,nz,ny,5,lc);
    }}}
}
pub(crate) fn tg2_make_palm(g: &mut Tg2Grid, x: i32, z: i32, y: i32, hh: i32, rng: &mut Rng64) {
    let th_i = (rng.next()%4+hh as u64) as i32;
    if y+th_i >= g.t_height as i32 { return; }
    let colort=[2u8,0,29,38][(rng.next()%4) as usize];
    let lc=[0u8,31,22,40][(rng.next()%4) as usize];
    for i in 0..th_i { g.put(x,z,y+i,7,colort); }
    let dx=[0i32,-1,1,0,0]; let dz=[0i32,0,0,-1,1]; let yp=[0i32,1,1,1,1];
    let ty=y+th_i;
    for i in 0i32..4 { for d in 0usize..4 {
        g.put(x+dx[d]*i,z+dz[d]*i,ty+yp[i as usize],5,lc);
        if i==1 { g.put(x+dx[d]*i,z+dz[d]*i,ty+yp[1]-1,5,lc); }
    }}
}

// makeDirt: grass plains (offsety=T_HEIGHT/2, freq=2, amp=4)
pub(crate) fn tg2_make_dirt(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let amp=g.relief(4.0);
    for x in sx..ex { for z in sz..ez {
        let h=(th as f64/2.0+tg2_fbm2(noise,x,z,seed,2.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        tg2_fill_column(g,noise,x,z,h,seed,2,tg2_cc2(h,8));
        g.set_bt(x,z,0,4); // sand base
    }}
    // surface: dirt → grass
    for x in sx..ex { for z in sz..ez {
        for y in 1..th { if g.get(x,z,y)==0&&g.get(x,z,y-1)==3 { g.set_bt(x,z,y-1,8); } }
    }}
}

// makeMars: red/dark-stone low terrain with lava pools (offsety=T_HEIGHT/8)
pub(crate) fn tg2_make_mars(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let amp=g.relief(4.0); let lava_top=g.sv(5).max(2);
    for x in sx..ex { for z in sz..ez {
        let h=(th as f64/8.0+tg2_fbm2(noise,x,z,seed,2.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        tg2_fill_column(g,noise,x,z,h,seed,2,tg2_cc2(h,0));
        g.set_bt(x,z,0,4);
    }}
    for x in sx..ex { for z in sz..ez {
        for y in 0..lava_top { if g.get(x,z,y)==0 { g.put(x,z,y,23,0); } } // lava
    }}
}

// makeRiverTrees: rolling hills + river channel + dense trees (offsety=T_HEIGHT/2-10, amp=20)
pub(crate) fn tg2_make_river_trees(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, rng: &mut Rng64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32;
    let fh_cap=(th-g.sv(17)).max(0);
    let amp=g.relief(20.0); let base=th/2-g.sv(10);
    let (riv_lo,riv_hi,riv_d)=(g.sv(6),g.sv(15),g.sv(6).max(2));
    for x in sx..ex { for z in sz..ez {
        let h=(base as f64+tg2_fbm2(noise,x,z,seed,1.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        let bot=h%2+1;
        for y in 0..h {
            let c=if y>bot&&y<fh_cap {tg2_cc3(y+30,1)} else {tg2_cc3(h+30,1)};
            g.put(x,z,y,3,c); // dirt with green palette
        }
    }}
    // dirt → grass (top of column within y < th-dirtlevel)
    for x in sx..ex { for z in sz..ez {
        for y in 1..(th-g.sv(25)) { if g.get(x,z,y)==0&&g.get(x,z,y-1)==3 { g.put(x,z,y-1,8,tg2_cc4(y-1+30,3)); } }
    }}
    // river: fill if air in the river band
    for x in sx..ex { for z in sz..ez {
        for y in riv_lo..riv_hi {
            if g.get(x,z,y)==0 { for iy in 1..riv_d { g.put(x,z,y-iy,20,0); } }
        }
    }}
    // trees 1-in-70
    for x in (sx+4)..(ex-4) { for z in (sz+4)..(ez-4) {
        for y in 4..(th-g.sv(10)) {
            if g.get(x,z,y)==3&&g.get(x,z,y+1)==0 {
                if rng.next().is_multiple_of(70) { tg2_make_tree2(g,x,z,y,12,rng); }
                break;
            }
        }
    }}
}

// makeMountains: high peaks, snow (cloud) caps at y≥34, ice/water base
pub(crate) fn tg2_make_mountains(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, rng: &mut Rng64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let amp=g.relief(20.0); let base=th/2-g.sv(10);
    for x in sx..ex { for z in sz..ez {
        let h=(base as f64+tg2_fbm2(noise,x,z,seed,1.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        for y in 0..h { g.put(x,z,y,2,tg2_cc5(y+50,8)); }
    }}
    // snow caps (cloud blocks): denser the higher you go, above the snow line
    let snowlevel=g.sv(34); let (b4,b6)=(g.sv(4),g.sv(6));
    for x in sx..ex { for z in sz..ez {
        for y in snowlevel..th {
            let band=y-snowlevel;
            let skip = if band<b4 { rng.next().is_multiple_of(2) }
                       else if band<b6 { rng.next().is_multiple_of(2) && rng.next().is_multiple_of(2) }
                       else { false };
            if skip { continue; }
            if g.get(x,z,y)==0&&y>0&&g.get(x,z,y-1)==2 {
                g.put(x,z,y-1,19,0);
                if y>1&&g.get(x,z,y-2)==2 { g.put(x,z,y-2,19,0); }
            }
        }
    }}
    // base: ice/water in lower area, water elsewhere
    let xspan=ex-sx; let zspan=ez-sz;
    let (base_lo,base_hi,base_d)=(g.sv(3),g.sv(6),g.sv(3).max(2));
    for x in sx..ex { for z in sz..ez {
        for y in base_lo..base_hi {
            if g.get(x,z,y)==0 {
                let inner=(x-sx)<xspan*3/4&&(z-sz)<zspan*3/4;
                let on_edge=(x-sx)==xspan*3/4||(z-sz)==zspan*3/4;
                let bt=if inner&&!on_edge{15}else{20}; // ice or water
                for iy in 1..base_d { g.put(x,z,y-iy,bt,6); }
                break;
            }
        }
    }}
}

// makeTransition: blend terrain heights across a seam with a smoothstep ramp and
// a noise-warped boundary so the mountains↔river-forest border meanders instead
// of stepping along a straight grid line. Carries the source columns' paint too.
pub(crate) fn tg2_make_transition(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32;
    let span=(ex-sx).max(1) as f64;
    let surf=|g:&Tg2Grid,cx:i32,z:i32|->(i32,u8,u8){
        for i in (0..th).rev() {
            let bt=g.get(cx,z,i);
            if bt!=0&&bt!=19 { return (i+1, bt, g.colorz[g.idx(cx as usize,z as usize,i as usize)]); }
        }
        (0,0,0)
    };
    for z in sz..ez {
        let (lh,ltype,lpt)=surf(g,sx-1,z);
        let (rh,rtype,rpt)=surf(g,ex,z);
        let delta=(rh-lh) as f64;
        for x in sx..ex {
            // Warp the normalised seam position; smoothstep the height ramp.
            let w=tg2_fbm2(noise,x,z,seed+533.0,1.0,span*0.25,1.0);
            let fx=(((x-sx) as f64 + w)/span).clamp(0.0,1.0);
            let s=fx*fx*(3.0-2.0*fx);
            let h=(lh as f64+delta*s).round() as i32;
            let (bt,pt)=if s<0.5{(ltype,lpt)}else{(rtype,rpt)};
            for y in 1..h.max(1) { g.put(x,z,y,bt,pt); }
        }
    }
}

// makeGreenHills: rolling grass hills that fill most of the world with edge tapering
pub(crate) fn tg2_make_green_hills(g: &mut Tg2Grid, noise: &ClassicNoise, seed2: f64, height: i32) {
    let th=g.t_height as i32; let gs=g.gsize as i32;
    let fh_cap=(th-g.sv(17)).max(0); let amp=g.relief(8.0); let hcap=g.sv(10);
    for x in 0..gs {
        if x<gs/4-15 { continue; }
        for z in 0..(3*gs/4+15) {
            let mut oy=height;
            if x<gs/4+15&&z>gs/4    { oy=g.clampy(height+(gs/4+15-x).abs()); }
            if x<gs/4    &&z>gs/4   { oy=g.clampy(height-(gs/4-x).abs()+15); }
            if x<gs/4    &&z<=gs/4  { oy=g.clampy(height-(gs/4-x).abs()); }
            if x>3*gs/4             { oy=g.clampy(height-(x-3*gs/4)); }
            if z>gs/2&&x>=3*gs/4+35 { continue; }
            if z>3*gs/4-7&&x<3*gs/4 { oy=g.clampy(height+(3*gs/4-7-z).abs()); }
            if z>3*gs/4  &&x<3*gs/4 { oy=g.clampy(height-(3*gs/4-z).abs()+7); }
            let n=oy as f64+tg2_fbm2(noise,x,z,seed2,1.0,amp,3.0);
            let h=(n.round() as i32).min(height+hcap).max(1).min(th-1);
            let bot=h%2+1;
            for y in 0..h {
                let c=if y>bot&&y<fh_cap{tg2_cc3(y,1)}else{tg2_cc3(h,1)};
                g.put(x,z,y,3,c);
            }
        }
    }
    // dirt → grass
    for x in 0..gs { for z in 0..gs {
        for y in 1..th { if g.get(x,z,y)==0&&g.get(x,z,y-1)==3 { g.put(x,z,y-1,8,tg2_cc3(y+30,3)); } }
    }}
    // water lake in middle-left (x: gs/4..gs/2-60)
    let (lake_lo,lake_hi,lake_d,flood_y)=(g.sv(6),g.sv(19),g.sv(6).max(2),g.sv(17));
    for x in gs/4..(gs/2-60) {
        for z in 0..3*gs/4 {
            for y in lake_lo..lake_hi {
                if g.get(x,z,y)==0 {
                    for iy in 1..lake_d { g.put(x,z,y-iy,20,15); }
                    break;
                }
            }
        }
    }
    if gs/2-60 > gs/4 { // flood fill origin at (gs/2-60, z, flood_y)
        for z in 0..3*gs/4 {
            if g.get(gs/2-60,z,flood_y)==0 { g.put(gs/2-60,z,flood_y,20,15); }
        }
    }
}

// makeBeach: coastal sand with shallow ocean and palm trees
pub(crate) fn tg2_make_beach(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, rng: &mut Rng64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let sealevel=g.sea_level(19);
    let amp=g.relief(18.0); let grass_h=sealevel+g.sv(2);
    let xe=ex-sx; // x extent for relative calculations
    let mut oy=th/2-g.sv(14);
    for x in sx..ex {
        let xr=x-sx;
        if xr>=3*xe/4-35 { oy+=1; }
        if xr>=3*xe/4    { oy-=2; }
        for z in sz..ez {
            let raw=tg2_fbm2(noise,x,z,seed,1.0,amp,3.0);
            let n=if raw>0.0{raw/9.0+oy as f64}else{raw+oy as f64};
            let h=(n.round() as i32).max(2).min(grass_h);
            for y in 0..h {
                if h>=grass_h&&xr<3*xe/4-35 { g.put(x,z,y,8,0); }
                else                          { g.put(x,z,y,4,tg2_cc6(h-1+14,1)); }
            }
        }
    }
    // water fill
    for x in sx..ex { for z in sz..ez {
        for y in 1..sealevel { if g.get(x,z,y)==0 { g.put(x,z,y,20,23); } }
    }}
    // palm trees 1-in-90
    for x in (sx+4)..(ex-4) { for z in (sz+4)..(ez-4) {
        for y in sealevel..(th-g.sv(10)) {
            if g.get(x,z,y)==8&&g.get(x,z,y+1)==0 {
                if rng.next().is_multiple_of(90) { tg2_make_palm(g,x,z,y,4,rng); }
                break;
            }
        }
    }}
}

// makeDesert: flat sand with pyramid structures
pub(crate) fn tg2_make_desert(g: &mut Tg2Grid, _noise: &ClassicNoise, _seed: f64, rng: &mut Rng64, sx: i32, sz: i32, ex: i32, ez: i32, pyramid_freq: u32) {
    let th=g.t_height as i32;
    let h=th/2-g.sv(10); // flat (AMPLITUDE=0)
    let water_top=g.sea_level(17);
    for x in sx..ex { for z in sz..ez {
        for y in 0..h { g.put(x,z,y,4,tg2_cc6(y-1+14,1)); } // sand
    }}
    // water at base level
    for x in sx..ex { for z in sz..ez {
        for y in 1..water_top { if g.get(x,z,y)==0 { g.put(x,z,y,20,23); break; } }
    }}
    // pyramids
    let xs=ex-sx; let zs=ez-sz;
    for _ in 0..pyramid_freq {
        let rh=(rng.next()%30+15) as i32;
        let rx=sx+(rng.next()%(xs.max(rh*2+4) as u64)) as i32;
        let rz=sz+(rng.next()%(zs.max(rh*2+4) as u64)) as i32;
        tg2_make_pyramid2(g,rx,rz,rh,45,-1);
    }
}

// makePonies: colourful stone hills with cave + water pool
pub(crate) fn tg2_make_ponies(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let base=th/2-g.sv(10); let amp=g.relief(4.0);
    let xe=ex-sx;
    for x in sx..ex { for z in sz..ez {
        let xr=x-sx; let zr=z-sz;
        let mut oy=base;
        if xr>xe-10 { oy=base+(xe-10-xr).abs(); if xr>=xe { oy=base+(xe-10-xr).abs()-2*(xe-xr).abs(); } }
        if zr<10    { oy=base+(10-zr).abs(); }
        let h=(oy as f64+tg2_fbm2(noise,x,z,seed,2.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        for y in 0..h { g.put(x,z,y,2,tg2_cc2(h,6)); }
    }}
    // cave carve (3D noise) in lower portion
    let cave_top=th/2-g.sv(15);
    for x in sx..ex { for z in sz..ez {
        for y in 2..cave_top {
            let n3=tg2_fbm3(noise,x,z,y,seed,4.0,0.25);
            if n3>0.0 { let c=if y==cave_top-1{25}else{tg2_cc(z+x,0)};g.put(x,z,y,2,c); }
            else       { g.set_bt(x,z,y,0); }
        }
    }}
    // water at bottom
    let wt=th/5;
    for x in sx..ex { for z in sz..ez {
        for y in 1..wt { if g.get(x,z,y)==0 { g.put(x,z,y,20,6); } }
    }}
}

// makeClassicGen: legacy FBM terrain (dirt/stone + grass surface)
pub(crate) fn tg2_make_classic_gen(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, sx: i32, sz: i32, ex: i32, ez: i32) {
    let th=g.t_height as i32; let amp=g.relief(4.0); let base=th/2-g.sv(10);
    for x in sx..ex { for z in sz..ez {
        let h=(base as f64+tg2_fbm2(noise,x,z,seed,2.0,amp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        tg2_fill_column(g,noise,x,z,h,seed,2,0);
        g.set_bt(x,z,0,1); // bedrock
    }}
    for x in sx..ex { for z in sz..ez {
        for y in 1..th { if g.get(x,z,y)==0&&g.get(x,z,y-1)==3 { g.set_bt(x,z,y-1,8); } }
    }}
}

// Structures
pub(crate) fn tg2_make_pyramid2(g: &mut Tg2Grid, cx: i32, cz: i32, h: i32, _color: u8, sy: i32) {
    let th=g.t_height as i32;
    let starty=if sy==-1 {
        let mut sy2=th-1; let mut ok=false;
        while sy2>5 {
            let mut good=true;
            'c: for sx in (cx-h)..=cx+h { for sz in (cz-h)..=cz+h {
                if (sx-cx).abs()+(sz-cz).abs()<=h {
                    let bt=g.get(sx,sz,sy2);
                    if bt!=4{if bt!=0{return;}good=false;break 'c;}
                }
            }}
            if good{ok=true;break;}
            sy2-=1;
        }
        if !ok { return; } sy2
    } else { sy };
    let mut r=h;
    for y in starty..=starty+h {
        if y>th-4 { continue; }
        for sx in (cx-r)..=cx+r { for sz in (cz-r)..=cz+r {
            if (sx-cx).abs()+(sz-cz).abs()<=r { g.put(sx,sz,y,14,0); }
        }}
        r-=1;
    }
}
pub(crate) fn tg2_make_volcano(g: &mut Tg2Grid, cx: i32, cz: i32, base_y: i32, start_radius: i32, rng: &mut Rng64) {
    let _th=g.t_height as i32;
    let mut h=1i32;
    for radius in (1..=start_radius).rev() {
        h+=1; let w=5i32; let r2=radius+w;
        for i in -r2..=r2 { for j in -r2..=r2 {
            let ang=(i as f64).atan2(j as f64);
            let rh=r2 as f64+3.0*(12.0*ang).sin();
            if radius>2&&((i*i+j*j) as f64)<rh*rh { g.put(cx+i,cz+j,base_y+h,2,36); }
            else if i*i+j*j<r2*r2               { g.put(cx+i,cz+j,base_y+h,23,0); }
        }}
    }
    for iy in 0..h/2 {
        let r=iy+1;
        for i in -r..=r { for j in -r..=r {
            if i*i+j*j<r*r+(rng.next()%8) as i32 { g.put(cx+i,cz+j,base_y+h-iy,23,0); }
        }}
    }
}
pub(crate) fn tg2_make_sky_island(g: &mut Tg2Grid, cx: i32, cz: i32, r: i32, rng: &mut Rng64) {
    let th=g.t_height as i32;
    let cy=g.sv(18)+r-r/4-r/8;
    for x in -r..=r { for z in -r..=r { for y in -r..=-r/2 {
        if x*x+z*z+y*y<=r*r {
            let ny=cy+y; if ny<=1||ny>=th { continue; }
            if y==-r/2 {
                g.put(cx+x,cz+z,ny,8,0);
                if x*x+z*z+y*y<(r-1)*(r-1)&&rng.next().is_multiple_of(90) { tg2_make_palm(g,cx+x,cz+z,ny,4,rng); }
            } else { g.put(cx+x,cz+z,ny,4,tg2_cc3(ny,1)); }
        }
    }}}
}

// makeMix: the original composite biome layout (faithful quadrant layout)
pub(crate) fn tg2_make_mix(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, seed2: f64, rng: &mut Rng64, pyramid_freq: u32, volcano_freq: u32, report: &mut dyn FnMut(&str, f32)) {
    let gs=g.gsize as i32; let th=g.t_height as i32;
    let fh_cap=(th-g.sv(17)).max(0);
    let cbase=th/2-g.sv(10); let camp=g.relief(20.0);

    let rp=|r: &mut dyn FnMut(&str,f32), sub: f32| r("Generating terrain", 0.05+0.62*sub);
    // Green hills base
    rp(report, 0.0);
    tg2_make_green_hills(g,noise,seed2,th/3);

    // Central mix heightmap (stone) overwrites interior zone
    rp(report, 0.12);
    for z in 0..gs { for x in 0..gs {
        let mut oy=cbase;
        if x<gs/4+10&&z>=gs/4&&z<gs/2+10 {
            if z>gs/2-10 { oy-=20-(gs/2+10-z); }
            if x>gs/4-10 { oy-=20-(gs/4+10-x); }
        } else {
            if z>gs/4+10 { continue; }
            if z>gs/4-10 { oy-=20-(gs/4+10-z); }
            if x>3*gs/4-10 { let v=cbase-((3*gs/4-10-x).abs());oy=v.max(th/12); }
        }
        let h=(oy as f64+tg2_fbm2(noise,x,z,seed,1.0,camp,3.0)).round() as i32;
        let h=h.max(1).min(th-1);
        let bot=h%2+1;
        for y in 0..h {
            let c=if y>bot&&y<fh_cap{tg2_cc7(y+10,8)}else{tg2_cc7(y+10,8)};
            g.put(x,z,y,2,c);
        }
    }}
    // Beach (bottom-right zone)
    rp(report, 0.24);
    tg2_make_beach(g,noise,seed,rng,gs/4,3*gs/4,3*gs/4+64.min(gs-gs/4),gs);
    // Mars (right strip)
    rp(report, 0.32);
    tg2_make_mars(g,noise,seed,3*gs/4,0,gs,gs);
    // Water in right-strip lower area
    let (ws_lo,ws_hi,ws_d)=(g.sv(3),g.sv(6),g.sv(3).max(2));
    for x in 3*gs/4..gs { for z in 0..=3*gs/4 {
        for y in ws_lo..ws_hi {
            if g.get(x,z,y)==0||g.get(x,z,y)==23 {
                for iy in 1..ws_d { g.put(x,z,y-iy,20,0); }
                break;
            }
        }
    }}
    // Second beach pass
    tg2_make_beach(g,noise,seed,rng,gs/4,3*gs/4,3*gs/4+64.min(gs-gs/4),gs);
    // Ponies (bottom-left)
    rp(report, 0.42);
    tg2_make_ponies(g,noise,seed,0,3*gs/4-15,gs/4+15,gs);
    // Classic gen (left interior)
    rp(report, 0.52);
    tg2_make_classic_gen(g,noise,seed,0,gs/2,gs/4,3*gs/4);
    // Desert (left-center)
    rp(report, 0.60);
    tg2_make_desert(g,noise,seed,rng,0,gs/4,gs/4+20,3*gs/4,0);
    // Mountains (top-left corner)
    rp(report, 0.67);
    tg2_make_mountains(g,noise,seed,rng,0,0,gs/4,gs/4);
    // Pyramids in left interior zone
    rp(report, 0.74);
    for _ in 0..pyramid_freq {
        let rh=(rng.next()%30+15) as i32;
        let rx=(rng.next()%((gs/4-(rh+3)/2).max(2) as u64)) as i32+(rh+3);
        let rz=(rng.next()%((gs/2+gs/4-(rh+3)/2).max(2) as u64)) as i32+(rh+3);
        if rx<gs/4&&rz<3*gs/4&&rz>gs/4 { tg2_make_pyramid2(g,rx,rz,rh,45,-1); }
    }
    tg2_make_pyramid2(g,gs/4,3*gs/4,25,22,g.sv(17));
    // Trees in classic-gen area
    rp(report, 0.82);
    for x in 2..gs/4-2 { for z in gs/2+2..3*gs/4-2 {
        for y in 1..th-1 {
            if (g.get(x,z,y)==8||g.get(x,z,y)==11)&&g.get(x,z,y+1)==0 {
                if rng.next().is_multiple_of(50) { tg2_make_tree(g,x,z,y+1,rng); }
                break;
            }
        }
    }}
    // Sky islands in middle-upper zone
    rp(report, 0.89);
    for _ in 0..40i32 {
        let rs=(rng.next()%20+5) as i32;
        let rx=gs/4+rs+(rng.next()%((gs/2-rs*2).max(2) as u64)) as i32;
        let rz=3*gs/4+gs/8+rs+(rng.next()%((gs/8-rs).max(2) as u64)) as i32;
        tg2_make_sky_island(g,rx,rz,rs,rng);
    }
    // Volcanoes in right area — enforce minimum spacing so cones never overlap
    let mut placed_volcanoes: Vec<(i32,i32,i32)> = Vec::new(); // (rx,rz,rh)
    let mut attempts=0i32;
    let mut placed=0u32;
    while placed<volcano_freq && attempts<volcano_freq as i32*20 {
        attempts+=1;
        let rh=(rng.next()%10+25) as i32;
        let rx=3*gs/4+50+(rng.next()%((gs/4-rh*2-50).max(2) as u64)) as i32;
        let rz=gs/4+rh*2+(rng.next()%((3*gs/4-rh*2).max(2) as u64)) as i32;
        // min separation = sum of outer radii (rh+5 each) plus a 10-block gap
        let too_close=placed_volcanoes.iter().any(|&(ox,oz,oh)|{
            let min_sep=(rh+oh+20) as i64;
            let dx=(rx-ox) as i64; let dz=(rz-oz) as i64;
            dx*dx+dz*dz < min_sep*min_sep
        });
        if too_close { continue; }
        placed_volcanoes.push((rx,rz,rh));
        tg2_make_volcano(g,rx,rz,1,rh,rng);
        placed+=1;
    }
    // Bedrock floor
    for x in 0..gs { for z in 0..gs { g.set_bt(x,z,0,1); } }
    // Global trees
    for x in 4..gs-4 { for z in 4..gs-4 {
        for y in 4..th-10 {
            if g.get(x,z,y)==8&&g.get(x,z,y+1)==0 {
                if rng.next().is_multiple_of(300) { tg2_make_tree2(g,x,z,y,12,rng); }
                break;
            }
        }
    }}
}

// Flush TG2 flat grid → WorldGen chunk storage, emitting progress per x-slice.
pub(crate) fn tg2_flush(g: &Tg2Grid, gen: &mut WorldGen, report: &mut dyn FnMut(&str, f32)) {
    let gs=g.gsize;
    let (wc,hc)=(gen.wc,gen.hc);
    let th=g.t_height.min(gen.t_height);
    // Chunk rows (cy) are independent; each worker owns whole chunks, so the
    // writes are disjoint. Cancel/progress stay on the calling thread between rows.
    for (cy,row) in gen.chunks.chunks_mut(wc).enumerate().take(hc) {
        if gen_cancelled() { return; }
        report("Writing chunks", 0.84 + 0.12 * (cy * 16) as f32 / (hc * 16).max(1) as f32);
        row.par_iter_mut().enumerate().for_each(|(cx,chunk)| {
            for lx in 0..16usize { for ly in 0..16usize {
                let (x,z)=(cx*16+lx, cy*16+ly);
                if x>=gs || z>=gs { continue; }
                for y in 0..th {
                    let i=g.idx(x,z,y);
                    let bt=g.blockz[i]; if bt==0 { continue; }
                    chunk_set(chunk,lx,ly,y,bt);
                    chunk_set_paint(chunk,lx,ly,y,g.colorz[i]);
                }
            }}
        });
    }
}

// Cave carving pass on the TG2 grid using the same 3D-noise formula as the
// classic generator. Applied after terrain generation, before flush.
pub(crate) fn tg2_carve_caves(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, tall_caves: bool) {
    let gs=g.gsize as i32; let th=g.t_height as i32;
    let vs=g.vs;
    let skin=(6.0*vs).round() as i32;
    let cave_margin=if tall_caves{(4.0*vs).round() as i32}else{(16.0*vs).round() as i32};
    let y_scale=if tall_caves{0.5f64}else{1.0};
    for x in 0..gs { for z in 0..gs {
        // Find surface (first non-air scanning down)
        let mut surf=-1i32;
        for y in (1..th).rev() { if g.get(x,z,y)!=0 { surf=y; break; } }
        if surf<1 { continue; }
        let h=surf+1; // height above surface (like fill_classic_chunk)
        let formation=h-skin;
        for y in 1..formation {
            if y<=(h%2+1) || y>=formation-cave_margin { continue; }
            let bt=g.get(x,z,y);
            if bt!=2 && bt!=10 { continue; } // only carve stone/dark-stone
            if classic_cave_block(noise,x,z,y,y_scale,seed)==0 {
                g.set_bt(x,z,y,0);
            }
        }
    }}
}

// Dispatch a single biome to a rectangular region of the grid.
// Used by tg2_make_custom_mix for each quadrant.
pub(crate) fn tg2_dispatch_biome(
    g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, rng: &mut Rng64,
    biome: u8, sx: i32, sz: i32, ex: i32, ez: i32, pf: u32,
) {
    match biome {
        0 => tg2_make_dirt(g,noise,seed,sx,sz,ex,ez),
        1 => tg2_make_mars(g,noise,seed,sx,sz,ex,ez),
        2 => tg2_make_river_trees(g,noise,seed,rng,sx,sz,ex,ez),
        3 => { // Mtn+River: split quadrant east/west
            let mid=(sx+ex)/2;
            tg2_make_river_trees(g,noise,seed,rng,mid,sz,ex,ez);
            tg2_make_mountains(g,noise,seed,rng,sx,sz,(mid-16).max(sx),ez);
            tg2_make_transition(g,noise,seed,(mid-16).max(sx),sz,mid,ez);
        }
        4 => tg2_make_desert(g,noise,seed,rng,sx,sz,ex,ez,pf),
        5 => tg2_make_ponies(g,noise,seed,sx,sz,ex,ez),
        6 => tg2_make_beach(g,noise,seed,rng,sx,sz,ex,ez),
        _ => {} // unknown or flat: leave as bedrock
    }
}

// Custom biome mix: user-specified biome per quadrant (NW/NE/SW/SE).
pub(crate) fn tg2_make_custom_mix(
    g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, rng: &mut Rng64,
    biomes: &[u8; 4], pf: u32, report: &mut dyn FnMut(&str, f32),
) {
    let gs=g.gsize as i32; let mid=gs/2;
    let rp=|r: &mut dyn FnMut(&str,f32), sub: f32| r("Generating terrain", 0.05+0.62*sub);
    rp(report, 0.0);
    tg2_dispatch_biome(g,noise,seed,rng,biomes[0],0,0,mid,mid,pf);
    rp(report, 0.25);
    tg2_dispatch_biome(g,noise,seed,rng,biomes[1],mid,0,gs,mid,pf);
    rp(report, 0.50);
    tg2_dispatch_biome(g,noise,seed,rng,biomes[2],0,mid,mid,gs,pf);
    rp(report, 0.75);
    tg2_dispatch_biome(g,noise,seed,rng,biomes[3],mid,mid,gs,gs,pf);
    rp(report, 1.0);
}

// Experimental biome blend: soften hard surface-height discontinuities between
// adjacent zones by building a talus ramp up toward higher natural-terrain
// neighbours.  Only *adds* blocks (never carves), and only between natural
// surfaces (stone/dirt/sand/grass) — so water, structures (slate) and sky
// features are left untouched.  Each iteration raises a column by at most one
// block, so N iterations yields a ~1:N slope; scaled by `vs` for taller worlds.
// When raising, the block type from the highest natural neighbour is used so
// the slope transitions into the higher biome's material rather than dragging
// the lower biome's material upward (which created painted-sand staircases, etc.)
pub(crate) fn tg2_blend_seams(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, iters: i32) {
    let gs=g.gsize as i32; let th=g.t_height as i32;
    // "Natural" surfaces participate in the blend; water/lava/ice/cloud and
    // structures (slate) are skipped so they keep their crisp form.
    let natural=|bt:u8| matches!(bt,2|3|4|8);
    let sidx=|x:i32,z:i32| (x*gs+z) as usize;
    // Snapshot each column's surface (h, block, paint).
    let snapshot=|g:&Tg2Grid, surf:&mut Vec<(i32,u8,u8)>| {
        for x in 0..gs { for z in 0..gs {
            surf[sidx(x,z)]=(-1,0,0);
            for y in (1..th).rev() {
                let bt=g.get(x,z,y);
                if bt!=0 && bt!=19 && bt!=20 && bt!=23 && bt!=15 && bt!=14 {
                    let c=g.colorz[g.idx(x as usize,z as usize,y as usize)];
                    surf[sidx(x,z)]=(y,bt,c);
                    break;
                }
            }
        }}
    };
    let mut surf=vec![(-1i32,0u8,0u8); (gs*gs) as usize];
    snapshot(g, &mut surf);
    // Kernel radius scales with world height; warp magnitude follows it so the
    // smoothed band wanders organically instead of tracing the straight zone grid.
    let radius=((g.vs*2.0).round() as i32).clamp(2,5);
    let warp_amp=radius as f64*1.5;
    // The warp depends only on (x,z) — not on the iteration — so sample it once
    // (2 × 10-octave fbm per column) instead of once per iteration.
    let warp: Vec<(i32,i32)> = (0..gs*gs).into_par_iter().map(|i| {
        let (x,z)=(i/gs,i%gs);
        let wx=x+(tg2_fbm2(noise,x,z,seed+700.0,1.0,warp_amp,1.0).round() as i32).clamp(-radius*2,radius*2);
        let wz=z+(tg2_fbm2(noise,z,x,seed+811.0,1.0,warp_amp,1.0).round() as i32).clamp(-radius*2,radius*2);
        (wx,wz)
    }).collect();
    // Summed-area tables (stride gs+1) of height and count over natural columns.
    let stride=(gs+1) as usize;
    let mut sat_h=vec![0i64; stride*stride];
    let mut sat_c=vec![0i32; stride*stride];
    for _ in 0..iters.max(1) {
        // Rebuild the SATs from the current snapshot.
        for x in 0..gs as usize { for z in 0..gs as usize {
            let (h,bt,_)=surf[x*gs as usize+z];
            let (hv,cv)=if h>=1 && natural(bt) {(h as i64,1)} else {(0,0)};
            let i=(x+1)*stride+z+1;
            sat_h[i]=hv+sat_h[i-stride]+sat_h[i-1]-sat_h[i-stride-1];
            sat_c[i]=cv+sat_c[i-stride]+sat_c[i-1]-sat_c[i-stride-1];
        }}
        // Pass 1: compute the warped, box-blurred target height + a dithered
        // surface paint for every natural column from the current snapshot.
        // Reads only the snapshot/SATs → rows are independent (rayon).
        let surf_r=&surf; let sat_h_r=&sat_h; let sat_c_r=&sat_c; let warp_r=&warp;
        let plan: Vec<(i32,i32,i32,u8,u8)> = (0..gs).into_par_iter().flat_map_iter(|x| {
            (0..gs).filter_map(move |z| {
                let (h,bt,_)=surf_r[sidx(x,z)];
                if h<1 || !natural(bt) { return None; }
                let (wx,wz)=warp_r[sidx(x,z)];
                // Clip the kernel box to the grid, then query the SATs.
                let x0=(wx-radius).max(0); let x1=(wx+radius).min(gs-1);
                let z0=(wz-radius).max(0); let z1=(wz+radius).min(gs-1);
                if x0>x1 || z0>z1 { return None; }
                let q=|x0:i32,x1:i32,z0:i32,z1:i32| {
                    let (a,b,c,d)=((x1+1) as usize*stride+(z1+1) as usize,
                                   x0 as usize*stride+(z1+1) as usize,
                                   (x1+1) as usize*stride+z0 as usize,
                                   x0 as usize*stride+z0 as usize);
                    (sat_h_r[a]-sat_h_r[b]-sat_h_r[c]+sat_h_r[d],
                     sat_c_r[a]-sat_c_r[b]-sat_c_r[c]+sat_c_r[d])
                };
                let (hsum,hcnt)=q(x0,x1,z0,z1);
                if hcnt==0 { return None; }
                let avg=(hsum as f64/hcnt as f64).round() as i32;
                // Move halfway toward the blurred average (both up and down).
                let target=h+(((avg-h) as f64*0.5).round() as i32);
                // Dithered palette blend: pick one neighbour's paint by a stable hash,
                // so a seam between two palettes resolves to a speckled gradient rather
                // than averaging to a meaningless third hue. The pick is the k-th
                // natural column in (dx,dz) scan order, found without allocating.
                let hsh=((x as u32).wrapping_mul(73856093)^(z as u32).wrapping_mul(19349663)) as usize;
                let mut k=hsh%(hcnt as usize);
                let mut pt=0u8;
                'scan: for nx in x0..=x1 { for nz in z0..=z1 {
                    let (nh,nbt,npt)=surf_r[sidx(nx,nz)];
                    if nh<1 || !natural(nbt) { continue; }
                    if k==0 { pt=npt; break 'scan; }
                    k-=1;
                }}
                Some((x,z,target.clamp(1,th-1),bt,pt))
            })
        }).collect();
        if plan.is_empty() { break; }
        // Pass 2: apply. Raise by stacking the column's own material; lower by
        // carving to air. Always retint the resulting surface cell.
        for (x,z,target,bt,pt) in &plan {
            let (h,_,_)=surf[sidx(*x,*z)];
            if *target>h {
                for y in h+1..=*target { g.put(*x,*z,y,*bt,*pt); }
            } else if *target<h {
                for y in *target+1..=h { g.set_bt(*x,*z,y,0); }
            }
            g.put(*x,*z,*target,*bt,*pt);
            surf[sidx(*x,*z)]=(*target,*bt,*pt);
        }
    }
}

pub(crate) fn tg2_place_clouds(g: &mut Tg2Grid, rng: &mut Rng64) {
    let gs=g.gsize as i32; let th=g.t_height as i32;
    let cz=(th*4/5).min(th-4);
    let n=((gs*gs/500).max(2)) as u64;
    for _ in 0..n {
        let cx=(rng.next()%gs as u64) as i32; let czr=(rng.next()%gs as u64) as i32;
        let w=(rng.next()%12+6) as i32; let d=(rng.next()%12+6) as i32;
        // Vary the slab height a little so clouds don't all sit on one flat plane.
        let yj=(rng.next()%5) as i32-2;
        let cy=(cz+yj).clamp(th/2,th-2);
        for dx in 0..w { for dz in 0..d {
            let (px,pz)=(cx+dx,czr+dz);
            if px<0||pz<0||px>=gs||pz>=gs { continue; }
            // Skip cells where terrain already rises into the cloud layer, so a
            // cloud never buries a mountain top.
            if g.get(px,pz,cy)!=0 { continue; }
            g.put(px,pz,cy,19,0);
        }}
    }
}

pub(crate) fn generate_tg2_world(
    cfg: &Tg2Config,
    wc: usize, hc: usize, t_height: usize,
    chunks: &mut Vec<Vec<u8>>,
    mut report: &mut dyn FnMut(&str, f32),
) -> u32 {
    let gsize=wc*16;
    // Generate at the full world height. `vs` scales every amplitude & z-band so
    // 256z worlds proportionally fill the headroom (64z → vs=1.0, unchanged).
    let tg2_h=t_height;
    let vs=(tg2_h as f64/64.0).max(1.0);
    let noise=ClassicNoise::new(cfg.seed);
    let seed=cfg.seed as f64;
    let seed2=cfg.seed as f64+123.0;
    let mut rng=Rng64::new(cfg.seed as u64^0xDEAD_C0DE_B16B_00B5);
    report("Initialising",0.0);
    let mut g=Tg2Grid::new(gsize,tg2_h,vs,cfg.amplitude.max(0.1),cfg.sea_level_off);
    // bedrock floor (clear() equivalent)
    for x in 0..gsize as i32 { for z in 0..gsize as i32 { g.set_bt(x,z,0,1); g.set_bt(x,z,1,1); } }
    // scale structure counts proportionally to world area vs canonical 2880×2880
    let sf=(gsize as f64/2880.0).powi(2);
    let ff=match cfg.struct_freq{0=>0.3f64,1=>1.0,_=>2.0};
    let pf=((175.0*sf*ff).round() as u32).max(1).min(500);
    let vf=((20.0*sf*ff).round() as u32).max(1).min(20);
    report("Generating terrain",0.05);
    let gs=gsize as i32;
    match cfg.terrain_type {
        0 => { tg2_make_dirt(&mut g,&noise,seed,0,0,gs,gs); report("Generating terrain",0.67); }
        1 => { tg2_make_mars(&mut g,&noise,seed,0,0,gs,gs); report("Generating terrain",0.67); }
        2 => { tg2_make_river_trees(&mut g,&noise,seed,&mut rng,0,0,gs,gs); report("Generating terrain",0.67); }
        3 => {
            let mid=gs/2;
            tg2_make_river_trees(&mut g,&noise,seed,&mut rng,mid,0,gs,gs);
            report("Generating terrain",0.35);
            tg2_make_mountains(&mut g,&noise,seed,&mut rng,0,0,(mid-32).max(0),gs);
            report("Generating terrain",0.56);
            tg2_make_transition(&mut g,&noise,seed,(mid-32).max(0),0,mid,gs);
            report("Generating terrain",0.67);
        }
        4 => { tg2_make_desert(&mut g,&noise,seed,&mut rng,0,0,gs,gs,pf); report("Generating terrain",0.67); }
        5 => { tg2_make_ponies(&mut g,&noise,seed,0,0,gs,gs); report("Generating terrain",0.67); }
        6 => { tg2_make_beach(&mut g,&noise,seed,&mut rng,0,0,gs,gs); report("Generating terrain",0.67); }
        7 => tg2_make_mix(&mut g,&noise,seed,seed2,&mut rng,pf,vf,&mut report),
        9 => tg2_make_custom_mix(&mut g,&noise,seed,&mut rng,&cfg.custom_biomes,pf,&mut report),
        _ => {} // Flat / unknown: bedrock only
    }
    if gen_cancelled() { return 0; }
    if cfg.caves && cfg.terrain_type!=8 {
        report("Carving caves",0.70);
        tg2_carve_caves(&mut g,&noise,seed,cfg.tall_caves);
    }
    if cfg.blend && cfg.terrain_type!=8 {
        report("Blending biomes",0.74);
        // Fewer, wider-kernel passes now smooth in both directions, so the old
        // 24-iteration talus count is overkill; ~6·vs gives gentle seams.
        tg2_blend_seams(&mut g,&noise,seed,(6.0*vs).round() as i32);
    }
    if gen_cancelled() { return 0; }
    report("Placing features",0.79);
    if cfg.sky_islands && cfg.terrain_type!=7 && cfg.terrain_type!=9 {
        let ni=((gsize as f64/300.0*6.0) as i32).max(1);
        for _ in 0..ni {
            let rs=(rng.next()%20+5) as i32;
            let rx=rs+(rng.next()%((gsize as i64-rs as i64*2).max(2) as u64)) as i32;
            let rz=rs+(rng.next()%((gsize as i64-rs as i64*2).max(2) as u64)) as i32;
            tg2_make_sky_island(&mut g,rx,rz,rs,&mut rng);
        }
    }
    if cfg.clouds { tg2_place_clouds(&mut g,&mut rng); }
    // ensure bedrock floor
    for x in 0..gs { for z in 0..gs { g.set_bt(x,z,0,1); } }
    let water_mask=vec![false;gsize*gsize];
    let mut gen=WorldGen{chunks,wc,hc,t_height,water_mask:&water_mask};
    tg2_flush(&g,&mut gen,&mut report);
    // surface z at world centre
    let cx=gsize as i32/2; let cz=gsize as i32/2;
    let mut surf=tg2_h as i32/2;
    for y in (0..tg2_h as i32).rev() { if g.get(cx,cz,y)!=0{surf=y+1;break;} }
    surf as u32
}

/// `worldgen::create_world`'s TG2 arm.
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_tg2_world(
    report: &mut dyn FnMut(&str, f32),
    path: String, name: String,
    size_chunks: u32, extended_z: bool,
    seed: u32, terrain_type: u8,
    sky_islands: bool, struct_freq: u32, clouds: bool,
    amplitude: f64, sea_level_off: i32, blend: bool,
    caves: bool, tall_caves: bool,
    custom_biomes: Option<Vec<u8>>,
) -> Result<(),String> {
    if size_chunks==0 { return Err("Size must be ≥ 1 chunk".into()); }
    if size_chunks>180 { return Err("Maximum TG2 world size is 180×180 chunks (2880×2880 blocks)".into()); }
    let wc=size_chunks as usize; let hc=wc;
    let t_height=if extended_z{256}else{64};
    let chunk_size=if extended_z{131_072usize}else{32_768usize};
    // Include Tg2Grid's two full gsize×gsize×t_height workspace arrays (`blockz`+`colorz`), not
    // just the output chunks — that workspace is what pushes a full-size 256z Tg2 world to ~8.5 GB
    // total rather than the ~4.2 GB the chunk output alone suggests (audit E-2).
    let gsize = wc * 16;
    let tg2_workspace_bytes = 2u64 * (gsize as u64) * (gsize as u64) * (t_height as u64);
    let cb=custom_biomes.unwrap_or_default();
    let custom_biomes_arr=[
        cb.first().copied().unwrap_or(0),
        cb.get(1).copied().unwrap_or(6),
        cb.get(2).copied().unwrap_or(4),
        cb.get(3).copied().unwrap_or(2),
    ];
    let cfg=Tg2Config{seed,terrain_type,sky_islands,struct_freq,clouds,
        amplitude:amplitude.clamp(0.1,4.0),sea_level_off:sea_level_off.clamp(-16,32),blend,
        caves,tall_caves,custom_biomes:custom_biomes_arr};
    create_scaffold(&path,&name,wc as u32,hc as u32,chunk_size,tg2_workspace_bytes,report,|chunks,report|{
        generate_tg2_world(&cfg,wc,hc,t_height,chunks,report)
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn preview_tg2_world(
    size_chunks: u32, seed: u32, terrain_type: u8, max_px: u32,
    custom_biomes: Option<Vec<u8>>,
    extended_z: Option<bool>, amplitude: Option<f64>, sea_level_off: Option<i32>,
) -> Result<PreviewImage,String> {
    if size_chunks==0 { return Err("Size must be ≥ 1".into()); }
    let gsize=(size_chunks as usize*16).min(2880);
    let noise=ClassicNoise::new(seed);
    let sf=seed as f64; let sf2=seed as f64+123.0;
    let cap=max_px.clamp(32,512) as usize;
    let step=gsize.div_ceil(cap).max(1);
    let pw=gsize.div_ceil(step);
    let mut pixels=vec![0u8;pw*pw*4];
    let gs=gsize as i32;
    // Reflect the same vertical envelope the generator uses so the preview tracks
    // the height-format, amplitude and sea-level knobs (still a fast heightmap-only
    // approximation: no fill, caves, structures or blend).
    let th=if extended_z.unwrap_or(false){256i32}else{64i32};
    let vs=th as f64/64.0;
    let amp=amplitude.unwrap_or(1.0).clamp(0.1,4.0)*vs; // relief multiplier
    let sea=(sea_level_off.unwrap_or(0) as f64)*vs;     // additive water-level shift
    let bl=|n:f64| n*vs;                                // scale a baseline constant
    // helper: per-pixel colour for a single biome type
    let preview_biome=|biome:u8,wx:i32,wz:i32,gs:i32|->(i32,u8,u8){
        match biome {
            0 => {let h=(bl(32.0)+tg2_fbm2(&noise,wx,wz,sf,2.0,4.0*amp,3.0)).round()as i32;(h,8u8,0u8)}
            1 => {let h=(bl(8.0)+tg2_fbm2(&noise,wx,wz,sf,2.0,4.0*amp,3.0)).round()as i32;(h,2u8,tg2_cc2(h,0))}
            2 => {let n=bl(22.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,20.0*amp,3.0);let h=n.round()as i32;let bt=if (h as f64)<bl(15.0)+sea{20u8}else{8u8};(h,bt,0u8)}
            3 => {if wx<gs/2{let h=(bl(22.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,20.0*amp,3.0)).round()as i32;(h,2u8,tg2_cc5(h+50,8))}
                  else      {let n=bl(22.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,20.0*amp,3.0);let h=n.round()as i32;let bt=if (h as f64)<bl(15.0)+sea{20u8}else{8u8};(h,bt,0u8)}}
            4 => {let h=bl(22.0)as i32;(h,4u8,tg2_cc6(h+13,1))}
            5 => {let h=(bl(22.0)+tg2_fbm2(&noise,wx,wz,sf,2.0,4.0*amp,3.0)).round()as i32;(h,2u8,tg2_cc2(h,6))}
            6 => {let n=(bl(18.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,18.0*amp,3.0))/9.0+bl(18.0)+sea;let h=n.round()as i32;let bt=if (h as f64)<bl(19.0)+sea{20u8}else{4u8};(h,bt,tg2_cc6(h+13,1))}
            _ => (2i32,1u8,0u8) // flat/unknown
        }
    };
    let cb=custom_biomes.unwrap_or_default();
    let cba=[cb.first().copied().unwrap_or(0),cb.get(1).copied().unwrap_or(6),
              cb.get(2).copied().unwrap_or(4),cb.get(3).copied().unwrap_or(2)];
    let sample=|wx:i32,wz:i32|->(i32,u8,u8){
        let (h,bt,paint)=match terrain_type {
            9 => { // custom mix: 4 quadrants
                let q=if wx<gs/2{if wz<gs/2{0}else{2}}else{if wz<gs/2{1}else{3}};
                preview_biome(cba[q],wx,wz,gs)
            }
            7 => {
                if wx<gs/4&&wz<gs/4      {let h=(bl(22.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,20.0*amp,3.0)).round()as i32;(h,2u8,tg2_cc5(h+50,8))}
                else if wx>=3*gs/4        {(bl(8.0)as i32,2u8,tg2_cc2(8,0))}
                else if wz>=3*gs/4        {let h=((bl(18.0)+tg2_fbm2(&noise,wx,wz,sf,1.0,18.0*amp,3.0)/9.0) as i32).max(2).min(bl(21.0)as i32);(h,4u8,0u8)}
                else                      {let n=bl(21.0)+tg2_fbm2(&noise,wx,wz,sf2,1.0,8.0*amp,3.0);let h=(n.min(bl(31.0))).round()as i32;(h,8u8,tg2_cc3(h+30,3))}
            }
            t => preview_biome(t,wx,wz,gs)
        };
        (h.max(0).min(th-1),bt,paint)
    };
    // Height/block/paint grid with a one-cell margin (clamped into the world) so the shading
    // below can read each pixel's NW and SE neighbours. Computed once per sample, rows in parallel.
    let gw=pw+2;
    let mut grid=vec![(0i32,0u8,0u8);gw*gw];
    grid.par_chunks_mut(gw).enumerate().for_each(|(j,row)|{
        let wz=((j as i64-1)*step as i64).clamp(0,gs as i64-1) as i32;
        for (i,out) in row.iter_mut().enumerate(){
            let wx=((i as i64-1)*step as i64).clamp(0,gs as i64-1) as i32;
            *out=sample(wx,wz);
        }
    });
    // Directional hillshade from the north-west (the 2D map's light): a rise toward the NW
    // brightens, a drop darkens. Slope is per block (÷ step, ÷ vertical scale), so the look is
    // the same at every world size and height format; water stays flat.
    pixels.par_chunks_mut(pw*4).enumerate().for_each(|(py,row)|{
        for px in 0..pw {
            let (h,bt,paint)=grid[(py+1)*gw+px+1];
            let nw=grid[py*gw+px].0; let se=grid[(py+2)*gw+px+2].0;
            let slope=(nw-se) as f64/(2.0*step as f64*vs);
            let k=if bt==20{0.5}else{1.0};
            let shade=(1.0+slope*0.5*k+(h as f64/th as f64-0.4)*0.25).clamp(0.55,1.45);
            let [r,gr,b]=block_color(bt,paint,14);
            let c=|v:u8|((v as f64*shade).round() as u32).min(255) as u8;
            row[px*4]=c(r);row[px*4+1]=c(gr);row[px*4+2]=c(b);row[px*4+3]=255;
        }
    });
    Ok(PreviewImage{width:pw as u32,height:pw as u32,pixels})
}

#[cfg(test)]
mod tg2_blend_tests {
    use super::*;

    /// The pre-optimisation per-column kernel scan, kept as the reference for the SAT version.
    fn reference_blend(g: &mut Tg2Grid, noise: &ClassicNoise, seed: f64, iters: i32) {
        let gs=g.gsize as i32; let th=g.t_height as i32;
        let natural=|bt:u8| matches!(bt,2|3|4|8);
        let sidx=|x:i32,z:i32| (x*gs+z) as usize;
        let mut surf=vec![(-1i32,0u8,0u8); (gs*gs) as usize];
        for x in 0..gs { for z in 0..gs { for y in (1..th).rev() {
            let bt=g.get(x,z,y);
            if bt!=0 && bt!=19 && bt!=20 && bt!=23 && bt!=15 && bt!=14 {
                surf[sidx(x,z)]=(y,bt,g.colorz[g.idx(x as usize,z as usize,y as usize)]); break;
            }
        }}}
        let radius=((g.vs*2.0).round() as i32).clamp(2,5);
        let warp_amp=radius as f64*1.5;
        for _ in 0..iters.max(1) {
            let mut plan=Vec::new();
            for x in 0..gs { for z in 0..gs {
                let (h,bt,_)=surf[sidx(x,z)];
                if h<1 || !natural(bt) { continue; }
                let wx=x+(tg2_fbm2(noise,x,z,seed+700.0,1.0,warp_amp,1.0).round() as i32).clamp(-radius*2,radius*2);
                let wz=z+(tg2_fbm2(noise,z,x,seed+811.0,1.0,warp_amp,1.0).round() as i32).clamp(-radius*2,radius*2);
                let (mut hsum,mut hcnt)=(0i64,0i64);
                let mut paints=Vec::new();
                for dx in -radius..=radius { for dz in -radius..=radius {
                    let (nx,nz)=(wx+dx,wz+dz);
                    if nx<0||nz<0||nx>=gs||nz>=gs { continue; }
                    let (nh,nbt,npt)=surf[sidx(nx,nz)];
                    if nh<1 || !natural(nbt) { continue; }
                    hsum+=nh as i64; hcnt+=1; paints.push(npt);
                }}
                if hcnt==0 { continue; }
                let avg=(hsum as f64/hcnt as f64).round() as i32;
                let target=h+(((avg-h) as f64*0.5).round() as i32);
                let hsh=((x as u32).wrapping_mul(73856093)^(z as u32).wrapping_mul(19349663)) as usize;
                plan.push((x,z,target.clamp(1,th-1),bt,paints[hsh%paints.len()]));
            }}
            if plan.is_empty() { break; }
            for (x,z,target,bt,pt) in &plan {
                let (h,_,_)=surf[sidx(*x,*z)];
                if *target>h { for y in h+1..=*target { g.put(*x,*z,y,*bt,*pt); } }
                else if *target<h { for y in *target+1..=h { g.set_bt(*x,*z,y,0); } }
                g.put(*x,*z,*target,*bt,*pt);
                surf[sidx(*x,*z)]=(*target,*bt,*pt);
            }
        }
    }

    #[test]
    fn sat_blend_matches_reference() {
        let seed=1234.0;
        let noise=ClassicNoise::new(1234);
        let mut a=Tg2Grid::new(48,32,1.0,1.0,0);
        let mut r=Rng64::new(99);
        for x in 0..48i32 { for z in 0..48i32 {
            let h=6+((x*3+z*5)%9)+(r.next()%4) as i32;
            let bt=[2u8,3,4,8,19][(r.next()%5) as usize];
            for y in 1..=h { a.put(x,z,y,bt,(r.next()%6) as u8); }
        }}
        let mut b=Tg2Grid::new(48,32,1.0,1.0,0);
        b.blockz=a.blockz.clone(); b.colorz=a.colorz.clone();
        tg2_blend_seams(&mut a,&noise,seed,6);
        reference_blend(&mut b,&noise,seed,6);
        assert!(a.blockz==b.blockz && a.colorz==b.colorz);
    }
}

