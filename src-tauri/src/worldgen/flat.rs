//! The flat-world chunk fill, shared by `create_world` and Materialize (`rebuild::materialize`).

/// Parameters shared by every flat-chunk fill, independent of world dimensions — used both by
/// `create_world` (whole new file) and Materialize (infill of arbitrary chunk
/// coords into an existing file), so the two can never drift out of sync on what "flat" means.
#[derive(Clone, Copy)]
pub(crate) struct FlatChunkParams {
    pub(crate) chunk_size: usize,
    pub(crate) stone_depth: u8,
    pub(crate) dirt_depth: u8,
    pub(crate) surface_z: u32,
}

/// Fill one flat-world chunk's block-type data. Flat terrain has no cross-chunk state (no noise,
/// no neighbour reads), so this is addressable for any `(cx, cy)` independent of every other
/// chunk — safe to call for non-contiguous coordinates, which Materialize relies on.
pub(crate) fn generate_flat_chunk(_cx: i32, _cy: i32, params: &FlatChunkParams) -> Vec<u8> {
    let mut data = vec![0u8; params.chunk_size];
    let set = |d: &mut Vec<u8>, z: u32, bt: u8| {
        let band = (z as usize) / 16;
        let z_in = (z as usize) % 16;
        for lx in 0..16usize {
            for ly in 0..16usize {
                let bi = band * 8192 + lx * 256 + ly * 16 + z_in;
                if bi < d.len() { d[bi] = bt; }
            }
        }
    };
    set(&mut data, 0, 1);
    for z in 1..=params.stone_depth as u32 { set(&mut data, z, 2); }
    for z in (1 + params.stone_depth as u32)..(1 + params.stone_depth as u32 + params.dirt_depth as u32) { set(&mut data, z, 3); }
    set(&mut data, params.surface_z, 8);
    data
}
