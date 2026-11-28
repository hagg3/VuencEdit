//! Stage 39.3b: does a Classic world's saved land match the generator it resolved to, and, when the
//! header has lost its settings, which settings made it?
//!
//! The bug this fixes: a 256z Classic world made at 4× scale (VuencEdit's New World or Eden CE) and
//! then re-saved by the 2026 Eden app comes back with its seed but a zeroed `EMG1` mirror. `resolve`
//! (correctly, as Emod does) falls back to the 1.x legacy profile at 1×, so Materialize/Expand put
//! the new land about 100 blocks below the old, with a cliff at the join.
//!
//! [`check_saved_land`] regenerates a handful of the world's saved columns and compares them with
//! the saved bytes. When the resolved generator doesn't match and its settings are only the legacy
//! guess, it searches the Classic settings in two passes: the ones that shape the land (scale,
//! hilliness, profile), scored by how many columns' top block agrees, then the decorations (caves,
//! trees, flowers, clouds), scored by how many bytes agree. Mirror and record settings are never
//! second-guessed (they are what the world says it is); a mismatch there is only reported.
//!
//! This sits beside `resolve`, not inside it: `resolve` stays Emod's answer (what Eden CE will fill
//! the unsaved land with, which World Properties reports), while this is what VuencEdit fills it with.
//! Materialize/Expand write the detected settings into the new file's mirror, so Eden CE continues
//! the same land afterwards.

use eden_format::generator::{ClassicGen, Source, CAVES_2011, CAVES_DEEP, CAVES_OFF, PROFILE_LEGACY, PROFILE_NEW};
use rayon::prelude::*;
use serde::Serialize;

use super::layout::BAND;
use super::resolve::{keys_in_file_order, with_saved_column};
use super::writer::fill_classic_chunk;
use crate::LoadedWorld;

/// Saved columns compared (evenly spread over the file, as `legacy_cave_sample` spreads its).
const SAMPLES: usize = 12;

/// How a Classic world's saved land compares with the settings its new land is generated from.
#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Land {
    /// The saved land is the resolved generator's (or there's no saved column to compare).
    Matches,
    /// The header had no settings and the land isn't 1.x's; these settings were found from it.
    Detected,
    /// Nothing matches (another generator, or heavily edited): the resolved settings are used and
    /// the new land may not join the old.
    Mismatch,
}

/// The column tops (highest non-air `z`, −1 for none) of one chunk, `[x*16 + y]`.
pub(crate) fn tops(chunk: &[u8], height: usize) -> [i16; 256] {
    let mut t = [-1i16; 256];
    for (i, top) in t.iter_mut().enumerate() {
        let col = (i / 16) * 256 + (i % 16) * 16;
        if let Some(z) = (0..height).rev().find(|&z| chunk[(z / 16) * BAND + col + (z % 16)] != 0) {
            *top = z as i16;
        }
    }
    t
}

struct Sample {
    cx: i32,
    cy: i32,
    bytes: Vec<u8>,
    tops: [i16; 256],
}

/// Up to [`SAMPLES`] saved chunks of full length, spread evenly in file order.
fn samples(world: &LoadedWorld, height: i32) -> Vec<Sample> {
    let keys = keys_in_file_order(world);
    let full = height as usize / 16 * BAND;
    let step = (keys.len() / SAMPLES).max(1);
    let mut scratch = Vec::new();
    keys.iter()
        .step_by(step)
        .filter_map(|&(cx, cy)| {
            // A short span (its neighbour overlaps it) can't be compared column-for-column.
            let bytes = with_saved_column(world, cx, cy, &mut scratch, |c| (c.len() >= full).then(|| c[..full].to_vec()))??;
            let tops = tops(&bytes, height as usize);
            Some(Sample { cx, cy, bytes, tops })
        })
        .take(SAMPLES)
        .collect()
}

fn generate(g: &ClassicGen, height: i32, s: &Sample) -> Vec<u8> {
    let mut c = vec![0u8; height as usize / 16 * BAND];
    fill_classic_chunk(g, height, s.cx, s.cy, &mut c);
    c
}

/// Columns (of `256 × samples`) whose top block is where `g` puts it.
fn score_tops(g: &ClassicGen, height: i32, ss: &[Sample]) -> usize {
    ss.iter().map(|s| tops(&generate(g, height, s), height as usize).iter().zip(&s.tops).filter(|(a, b)| a == b).count()).sum()
}

/// Bytes (types and paint) of the samples that `g` reproduces.
fn score_bytes(g: &ClassicGen, height: i32, ss: &[Sample]) -> usize {
    ss.iter().map(|s| generate(g, height, s).iter().zip(&s.bytes).filter(|(a, b)| a == b).count()).sum()
}

/// `own` first, then the rest of `all`: candidates are listed so the resolved settings' own value
/// (the Classic default for a legacy guess) wins a tie, e.g. clouds when no sample has a cloud.
fn own_first(own: u8, all: impl IntoIterator<Item = u8>) -> Vec<u8> {
    std::iter::once(own).chain(all.into_iter().filter(|&v| v != own)).collect()
}

/// The best-scoring candidate; ties go to the earliest.
fn best(cands: &[ClassicGen], score: impl Fn(&ClassicGen) -> usize + Sync) -> (ClassicGen, usize) {
    let scored: Vec<usize> = cands.par_iter().map(&score).collect();
    let i = (0..cands.len()).max_by_key(|&i| (scored[i], std::cmp::Reverse(i))).expect("candidates");
    (cands[i], scored[i])
}

/// Checks `g` (resolved from `source`) against `world`'s saved land; see the module doc. Returns
/// the settings to generate new land with and how they relate to the saved land.
pub(crate) fn check_saved_land(world: &LoadedWorld, g: ClassicGen, source: Source) -> (ClassicGen, Land) {
    let t0 = std::time::Instant::now();
    let height = super::rebuild::world_height(world);
    let ss = samples(world, height);
    if ss.is_empty() {
        return (g, Land::Matches);
    }
    // At least half the sampled columns' tops agree: builds and edits move some, a different
    // generator moves nearly all of them (a 4× world against 1×: 0 of 11,008 agree).
    let agrees = |score: usize| score * 2 >= ss.len() * 256;
    if agrees(score_tops(&g, height, &ss)) {
        return (g, Land::Matches);
    }
    if source != Source::Legacy {
        crate::timing_log!("[GEN] land check: {source:?} settings don't match the saved land  ms={}", t0.elapsed().as_millis());
        return (g, Land::Mismatch);
    }

    // Pass 1: what shapes the land. Scale above 1× needs a 256z world; the legacy profile is 1.x's, 1× only.
    let scales = if height == 256 { own_first(g.scale4, [4, 6, 8, 12, 16]) } else { vec![4] };
    let mut shape = Vec::new();
    for scale4 in scales {
        for hilliness in own_first(g.hilliness, 0..=4) {
            for profile in own_first(g.profile, [PROFILE_NEW, PROFILE_LEGACY]) {
                if profile == PROFILE_LEGACY && scale4 != 4 {
                    continue;
                }
                shape.push(ClassicGen { scale4, hilliness, profile, ..g });
            }
        }
    }
    let (shaped, score) = best(&shape, |c| score_tops(c, height, &ss));
    if !agrees(score) {
        crate::timing_log!("[GEN] land check: no Classic settings match the saved land  ms={}", t0.elapsed().as_millis());
        return (g, Land::Mismatch);
    }

    // Pass 2: the decorations, on the shape found.
    let mut deco = Vec::new();
    for caves in own_first(shaped.caves, [CAVES_OFF, CAVES_2011, CAVES_DEEP]) {
        for trees in own_first(shaped.trees, 0..=3) {
            for flowers in own_first(shaped.flowers, 0..=1) {
                for clouds in own_first(shaped.clouds, 0..=1) {
                    deco.push(ClassicGen { caves, trees, flowers, clouds, ..shaped });
                }
            }
        }
    }
    let (mut found, _) = best(&deco, |c| score_bytes(c, height, &ss));
    // `FLAG_CAVES_DETECTED` belongs to Emod's legacy cave vote; a new-profile world was never voted on.
    if found.profile == PROFILE_NEW {
        found.flags = 0;
    }
    crate::timing_log!("[GEN] land check: detected {found:?} from {} saved columns  ms={}", ss.len(), t0.elapsed().as_millis());
    (found, Land::Detected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::world_from;
    use crate::worldgen::classic1x::CLASSIC_CAVES_2011;
    use crate::worldgen::rebuild::tests::{classic_world_bytes, legacy_world_bytes};
    use crate::worldgen::resolve::resolve_world_generator;
    use eden_format::generator::{encode_mirror, Generator};

    /// Loads `bytes` and checks its land against what it resolves to.
    fn check(bytes: Vec<u8>) -> (ClassicGen, Source, (ClassicGen, Land)) {
        let mut w = world_from(bytes);
        resolve_world_generator(&mut w, None);
        let Generator::Classic { g, source } = w.generator else { panic!("{:?}", w.generator) };
        (g, source, check_saved_land(&w, g, source))
    }

    /// Chunk `i` of a `.eden` built by `eden_bytes` (chunks in order from byte 192).
    fn chunk_mut(b: &mut [u8], i: usize, clen: usize) -> &mut [u8] {
        &mut b[192 + i * clen..192 + (i + 1) * clen]
    }

    /// The tester's world (39.3b): a 256z 4× world whose mirror the 2026 app wiped resolves as
    /// legacy 1×, and the land check finds its real settings, decorations included.
    #[test]
    fn detects_a_wiped_4x_world() {
        let g = ClassicGen { scale4: 16, hilliness: 3, caves: CLASSIC_CAVES_2011, trees: 1, ..ClassicGen::default_new(12_345) };
        let mut b = classic_world_bytes(&g, 256, 3);
        b[152..192].fill(0);
        let (rg, source, got) = check(b);
        assert_eq!((source, rg.scale4, rg.profile), (Source::Legacy, 4, PROFILE_LEGACY), "resolves as 1.x");
        assert_eq!(got, (g, Land::Detected));
    }

    /// A world that does match (mirror, 1.x legacy) is left alone, and an edited chunk
    /// doesn't make it a mismatch.
    #[test]
    fn matching_worlds_are_left_alone() {
        let g = ClassicGen { scale4: 8, ..ClassicGen::default_new(99) };
        let (rg, _, got) = check(classic_world_bytes(&g, 256, 2));
        assert_eq!((rg, got), (g, (g, Land::Matches)));

        let mut b = legacy_world_bytes(295_449, 4);
        let (rg, _, got) = check(b.clone());
        assert_eq!(got, (rg, Land::Matches));
        // One chunk of four filled solid: 3/4 of the columns still agree.
        chunk_mut(&mut b, 0, 4 * BAND).fill(1);
        assert_eq!(check(b).2, (rg, Land::Matches));
    }

    /// Land no Classic setting makes is reported, not "detected"; and mirror settings that disagree
    /// with the land are reported, never replaced.
    #[test]
    fn foreign_land_is_a_mismatch() {
        // A legacy world whose two chunks are flat stone to z 40.
        let mut b = legacy_world_bytes(4242, 2);
        for i in 0..2 {
            let c = chunk_mut(&mut b, i, 4 * BAND);
            c.fill(0);
            for z in 0..40 {
                for xy in 0..256 {
                    c[(z / 16) * BAND + xy * 16 + z % 16] = 1;
                }
            }
        }
        let (rg, source, got) = check(b);
        assert_eq!(source, Source::Legacy);
        assert_eq!(got, (rg, Land::Mismatch));

        // A mirror saying 1× over 4× land: kept as the mirror says, flagged.
        let g4 = ClassicGen { scale4: 16, ..ClassicGen::default_new(7) };
        let g1 = ClassicGen::default_new(7);
        let mut b = classic_world_bytes(&g4, 256, 2);
        b[152..188].copy_from_slice(&encode_mirror(&g1));
        let (rg, source, got) = check(b);
        assert_eq!((rg, source), (g1, Source::Mirror));
        assert_eq!(got, (g1, Land::Mismatch));
    }
}
