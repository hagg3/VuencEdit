//! World generation: the chunk helpers and `VoxelSink` the sculpt tools share, the progress /
//! cancel plumbing and the preview image type; `spec` holds the two New World commands. The rewrite's
//! tree (plan `worldgen-rewrite-plan-2026-11-22.md` §3.1) sits in `classic1x`/`layout`/`noise`/
//! `resolve`/`writer`/`rebuild`/`landcheck`; the old whole-world generators (Natural, TG2, the retired Classic tab)
//! live in `legacy/`.
use crate::set_block_abs;
#[cfg(test)]
use crate::LoadedWorld;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::Emitter;

// ── Noise (moved verbatim to `worldgen/noise.rs`, 38.1): the sculpt tools call it too ──
pub(crate) mod noise;
pub(crate) use noise::*;

// The rewrite's tree (plan `worldgen-rewrite-plan-2026-11-22.md` §3.1).
pub(crate) mod classic1x;
mod classic1x_tables;
mod flat;
pub(crate) mod ghost;
pub(crate) mod landcheck;
pub(crate) mod layout;
pub(crate) mod legacy;
mod preview;
pub(crate) mod spec;
pub(crate) mod rebuild;
pub(crate) mod reset;
pub(crate) mod resolve;
pub(crate) mod write;
pub(crate) mod writer;

pub(crate) use flat::*;
pub(crate) use legacy::*;
pub(crate) use spec::{create_world, preview_world};
#[cfg(test)]
pub(crate) use spec::{create_world_inner, AreaArg, NewWorldSpec};

pub(crate) fn chunk_set(data: &mut [u8], lx: usize, ly: usize, z: usize, bt: u8) {
    let bi = (z / 16) * 8192 + lx * 256 + ly * 16 + (z % 16);
    if bi < data.len() { data[bi] = bt; }
}
pub(crate) fn chunk_get(data: &[u8], lx: usize, ly: usize, z: usize) -> u8 {
    let bi = (z / 16) * 8192 + lx * 256 + ly * 16 + (z % 16);
    if bi < data.len() { data[bi] } else { 0 }
}
pub(crate) fn chunk_set_paint(data: &mut [u8], lx: usize, ly: usize, z: usize, paint: u8) {
    let bi = (z / 16) * 8192 + lx * 256 + ly * 16 + (z % 16) + 4096;
    if bi < data.len() { data[bi] = paint; }
}
#[cfg(test)]
pub(crate) fn chunk_get_paint(data: &[u8], lx: usize, ly: usize, z: usize) -> u8 {
    let bi = (z / 16) * 8192 + lx * 256 + ly * 16 + (z % 16) + 4096;
    if bi < data.len() { data[bi] } else { 0 }
}

/// A voxel target that procedural feature builders (trees, etc.) can write into.
/// Implemented by `LoadedWorld` (live editor tools) and `WorldGen` (world creation),
/// so the same canopy/structure code serves both.
pub(crate) trait VoxelSink {
    fn put(&mut self, wx: i32, wy: i32, wz: i32, bt: u8, paint: u8);
}
// A-13: test-only (see `VoxelViewMut for LoadedWorld`).
#[cfg(test)]
impl VoxelSink for LoadedWorld {
    #[inline]
    fn put(&mut self, wx: i32, wy: i32, wz: i32, bt: u8, paint: u8) {
        set_block_abs(self, wx, wy, wz, bt, paint);
    }
}
impl VoxelSink for crate::EditView<'_> {
    #[inline]
    fn put(&mut self, wx: i32, wy: i32, wz: i32, bt: u8, paint: u8) {
        set_block_abs(self, wx, wy, wz, bt, paint);
    }
}
/// Build a throttled progress reporter that emits `world-gen-progress` events
/// (`{ phase, pct }`). Only fires when the rounded percentage advances, so big
/// worlds don't flood the IPC channel. Used by all three world-creation commands.
pub(crate) fn gen_progress_reporter(app: tauri::AppHandle) -> impl FnMut(&str, f32) {
    let mut last = -1i32;
    move |phase: &str, frac: f32| {
        let pct = (frac * 100.0).round().clamp(0.0, 100.0) as i32;
        if pct != last {
            last = pct;
            let _ = app.emit("world-gen-progress", serde_json::json!({ "phase": phase, "pct": pct }));
        }
    }
}

/// Set by `cancel_world_gen`, polled by every create path between row batches / phases / chunk
/// writes. Only one world is generated at a time (the New World dialog is modal and locks while
/// busy), so a process-wide flag is enough; `create_scaffold` clears it on entry.
#[cfg(not(test))]
static GEN_CANCEL: AtomicBool = AtomicBool::new(false);
// Tests run in parallel and several generate worlds, so under `cfg(test)` the flag is per-thread
// (every cancel check runs on the thread that called the generator, never on a rayon worker) —
// otherwise one test's cancel would abort its neighbours.
#[cfg(test)]
thread_local! { static GEN_CANCEL: AtomicBool = const { AtomicBool::new(false) }; }

/// The `Err` a cancelled create returns; the dialog treats it as "stopped", not as a failure.
pub(crate) const GEN_CANCELLED: &str = "Cancelled";

#[inline]
pub(crate) fn set_gen_cancel(v: bool) {
    #[cfg(not(test))] GEN_CANCEL.store(v, Ordering::Relaxed);
    #[cfg(test)] GEN_CANCEL.with(|c| c.store(v, Ordering::Relaxed));
}

#[inline]
pub(crate) fn gen_cancelled() -> bool {
    #[cfg(not(test))] { GEN_CANCEL.load(Ordering::Relaxed) }
    #[cfg(test)] { GEN_CANCEL.with(|c| c.load(Ordering::Relaxed)) }
}

/// Ask the running world generation (if any) to stop. Cheap and sync: it only flips the flag.
#[tauri::command]
pub(crate) fn cancel_world_gen() { set_gen_cancel(true); }

pub(crate) struct PreviewImage {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) pixels: Vec<u8>, // RGBA, row-major (alpha always 255)
}

#[derive(Serialize)]
pub(crate) struct PreviewImageHeader { width: u32, height: u32 }

impl tauri::ipc::IpcResponse for PreviewImage {
    fn body(self) -> tauri::Result<tauri::ipc::InvokeResponseBody> {
        crate::ipc_envelope(&PreviewImageHeader { width: self.width, height: self.height }, &[&self.pixels])
    }
}
