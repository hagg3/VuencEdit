//! `WorldBytes`: the seam between a `LoadedWorld` and the bytes of its `.eden`-layout image
//! (37.N1b; plan `TEST WORLDS/emod-native-plan-2026-11-18.md` §3.1).
//!
//! Two variants: `Mapped` (the staged temp copy, `MAP_SHARED` or `MAP_PRIVATE`; every `.eden` /
//! zip world) and `Arena` (the lazy column arena of a native `.emod` session, `world_arena.rs`,
//! 37.N2b; built in production by `emod_native::open_native`, 37.N2c, the default since 37.N6).
//!
//! **The region rule (`Arena` enforces it; `Mapped` accepts any range, as before):** an index
//! range must lie inside *one region* of the image: the header `[0, 192)`, one column slot, or the
//! tail `[tail_start, len)`. A range that crosses a region boundary is a programming error and
//! panics like an out-of-bounds slice. So fetch one chunk slice per chunk (via
//! `LoadedWorld::chunk_range`) and index inside it; never index per byte across chunks.
//!
//! **Mutable access to an arena slot pins it** (invariant E: it is never evicted until a spill,
//! 37.N3, makes the snapshot hold its bytes). So take `&mut` only for a real write.
//!
//! **There is deliberately no `Deref<Target = [u8]>`, `AsRef<[u8]>` or `Borrow<[u8]>`.** A whole-image
//! slice is meaningless for an arena, and an implicit one would turn every whole-image use into a
//! runtime arena panic instead of a compile error. Whole-image users (the `.eden` writers, the
//! temp clone/msync, zip, the Windows trim) say so explicitly via `as_mapped()`. Do not add a blanket conversion.

use crate::world_arena::ColumnArena;
use memmap2::MmapMut;
use std::ops::{Index, IndexMut, Range, RangeFrom, RangeTo};
#[cfg(test)]
use std::ops::RangeFull;

pub(crate) enum WorldBytes {
    /// `.eden` / zip: today's staged temp mapping, unchanged.
    Mapped(MmapMut),
    /// Native `.emod`: columns decoded on first touch (37.N2b). Boxed: the arena is much larger
    /// than a mapping handle and `LoadedWorld`s are moved around.
    Arena(Box<ColumnArena>),
}

impl WorldBytes {
    /// Length of the image (the file's length for `.eden`, the export layout's for an arena).
    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            WorldBytes::Mapped(m) => m.len(),
            WorldBytes::Arena(a) => a.len(),
        }
    }

    /// A checked sub-slice, `None` when `r` is out of bounds (or inverted). On an arena a range
    /// that is in bounds but crosses a region still panics: that is a bug, not a missing range.
    #[inline]
    pub(crate) fn get(&self, r: Range<usize>) -> Option<&[u8]> {
        match self {
            WorldBytes::Mapped(m) => m.get(r),
            WorldBytes::Arena(a) => (r.start <= r.end && r.end <= a.len()).then(|| a.slice(r)),
        }
    }

    /// A copy of the whole image (tests only: production code never needs one, see the module
    /// doc). On an arena this decodes every slot.
    #[cfg(test)]
    pub(crate) fn to_vec(&self) -> Vec<u8> {
        match self {
            WorldBytes::Mapped(m) => m.to_vec(),
            WorldBytes::Arena(a) => a.to_vec(),
        }
    }

    /// The staged mapping, for the `.eden`-only whole-image paths (writers, flush, trim, zip).
    /// `None` on an arena.
    #[inline]
    pub(crate) fn as_mapped(&self) -> Option<&MmapMut> {
        match self {
            WorldBytes::Mapped(m) => Some(m),
            WorldBytes::Arena(_) => None,
        }
    }

    /// The arena, for the `.emod`-only paths (the hint, eviction, the readout).
    #[inline]
    pub(crate) fn as_arena(&self) -> Option<&ColumnArena> {
        match self {
            WorldBytes::Mapped(_) => None,
            WorldBytes::Arena(a) => Some(a),
        }
    }

    #[cfg_attr(not(test), allow(dead_code))] // first production caller: 37.N3 / N5b safe points
    #[inline]
    pub(crate) fn as_arena_mut(&mut self) -> Option<&mut ColumnArena> {
        match self {
            WorldBytes::Mapped(_) => None,
            WorldBytes::Arena(a) => Some(a),
        }
    }
}

/// Every index form as a `Range<usize>` for the arena.
trait ToRange {
    fn to_range(self, len: usize) -> Range<usize>;
}
impl ToRange for Range<usize> {
    #[inline]
    fn to_range(self, _: usize) -> Range<usize> { self }
}
impl ToRange for RangeTo<usize> {
    #[inline]
    fn to_range(self, _: usize) -> Range<usize> { 0..self.end }
}
impl ToRange for RangeFrom<usize> {
    #[inline]
    fn to_range(self, len: usize) -> Range<usize> { self.start..len }
}

macro_rules! impl_index_range {
    ($($idx:ty),* $(,)?) => {$(
        impl Index<$idx> for WorldBytes {
            type Output = [u8];
            #[inline]
            fn index(&self, i: $idx) -> &[u8] {
                match self {
                    WorldBytes::Mapped(m) => &m[i],
                    WorldBytes::Arena(a) => a.slice(i.to_range(a.len())),
                }
            }
        }
        impl IndexMut<$idx> for WorldBytes {
            #[inline]
            fn index_mut(&mut self, i: $idx) -> &mut [u8] {
                match self {
                    WorldBytes::Mapped(m) => &mut m[i],
                    WorldBytes::Arena(a) => {
                        let r = i.to_range(a.len());
                        a.slice_mut(r)
                    }
                }
            }
        }
    )*};
}

impl_index_range!(Range<usize>, RangeTo<usize>, RangeFrom<usize>);

impl Index<usize> for WorldBytes {
    type Output = u8;
    #[inline]
    fn index(&self, i: usize) -> &u8 {
        match self {
            WorldBytes::Mapped(m) => &m[i],
            WorldBytes::Arena(a) => &a.slice(i..i + 1)[0],
        }
    }
}

impl IndexMut<usize> for WorldBytes {
    #[inline]
    fn index_mut(&mut self, i: usize) -> &mut u8 {
        match self {
            WorldBytes::Mapped(m) => &mut m[i],
            WorldBytes::Arena(a) => &mut a.slice_mut(i..i + 1)[0],
        }
    }
}

// Tests only: the existing `&w.bytes[..]` whole-image comparisons keep compiling on `Mapped`.
// **Decided in 37.N2b:** an arena has no contiguous image, so `[..]` on one panics; a test that
// runs on both backends compares `to_vec()` instead (37.N2c converts the ~16 sites when it turns
// the arena test leg on). Production code has no `RangeFull` access by design.
#[cfg(test)]
impl Index<RangeFull> for WorldBytes {
    type Output = [u8];
    fn index(&self, _: RangeFull) -> &[u8] {
        match self {
            WorldBytes::Mapped(m) => &m[..],
            WorldBytes::Arena(_) => panic!("`bytes[..]` on an arena: there is no contiguous image, use `to_vec()`"),
        }
    }
}
#[cfg(test)]
impl IndexMut<RangeFull> for WorldBytes {
    fn index_mut(&mut self, _: RangeFull) -> &mut [u8] {
        match self {
            WorldBytes::Mapped(m) => &mut m[..],
            WorldBytes::Arena(_) => panic!("`bytes[..]` on an arena: there is no contiguous image"),
        }
    }
}
