//! Windows half of the arena's address-space primitives (37.N2b; plan §3.2 "Platform code").
//!
//! `VirtualAlloc(MEM_RESERVE)` takes address space only; a slot is `MEM_COMMIT`ted before its
//! first write and `MEM_DECOMMIT`ted on eviction. Committed pages are zero-filled by the OS, which
//! is what the decode relies on. ⚠️ **Reading a reserved but uncommitted page is an access
//! violation**, which is why every arena access goes through `ColumnArena::ensure` and the arena
//! never hands out a whole-image slice.
//!
//! Hand-written `kernel32` externs rather than a `windows-sys` dependency, as in `working_set.rs`.

use std::ffi::c_void;
use std::ptr::NonNull;

const MEM_COMMIT: u32 = 0x0000_1000;
const MEM_RESERVE: u32 = 0x0000_2000;
const MEM_DECOMMIT: u32 = 0x0000_4000;
const MEM_RELEASE: u32 = 0x0000_8000;
const PAGE_READWRITE: u32 = 0x04;

// kernel32 is linked by the standard library on every MSVC target (see `working_set.rs`).
#[link(name = "kernel32")]
extern "system" {
    fn VirtualAlloc(lpAddress: *mut c_void, dwSize: usize, flAllocationType: u32, flProtect: u32) -> *mut c_void;
    fn VirtualFree(lpAddress: *mut c_void, dwSize: usize, dwFreeType: u32) -> i32;
}

/// Windows' page size is 4 KB on every architecture it ships on (x64, ARM64); the 64 KB
/// *allocation granularity* only constrains where a reservation starts, which `VirtualAlloc`
/// chooses.
pub(super) fn page_size() -> usize {
    4096
}

/// Reading a reserved page faults, so every slot is committed before it is touched.
pub(super) const EXPLICIT_COMMIT: bool = true;

/// Reserve `len` bytes of address space (no commit charge, no RAM).
pub(super) fn reserve(len: usize) -> Result<NonNull<u8>, String> {
    // SAFETY: a fresh reservation at a system-chosen address aliases nothing.
    let p = unsafe { VirtualAlloc(std::ptr::null_mut(), len, MEM_RESERVE, PAGE_READWRITE) };
    NonNull::new(p.cast::<u8>())
        .ok_or_else(|| format!("could not reserve {len} B of address space: {}", std::io::Error::last_os_error()))
}

/// Give the whole reservation back (commits included).
///
/// # Safety
/// `base` must be what `reserve` returned, and nothing may reference it afterwards.
pub(super) unsafe fn release(base: NonNull<u8>, _len: usize) {
    // MEM_RELEASE requires size 0 and the reservation's base address.
    VirtualFree(base.as_ptr().cast(), 0, MEM_RELEASE);
}

/// Commit `[p, p + len)`: it becomes readable, writable and zero-filled. Committing an already
/// committed page is a no-op that keeps its contents. `false` when the system is out of commit.
///
/// # Safety
/// The range must be page-aligned and inside the reservation.
pub(super) unsafe fn commit(p: *mut u8, len: usize) -> bool {
    !VirtualAlloc(p.cast(), len, MEM_COMMIT, PAGE_READWRITE).is_null()
}

/// Decommit `[p, p + len)`: RAM and commit charge go back; the next commit reads zeros.
///
/// # Safety
/// The range must be page-aligned, inside the reservation, and referenced by nothing.
pub(super) unsafe fn decommit(p: *mut u8, len: usize) -> bool {
    VirtualFree(p.cast(), len, MEM_DECOMMIT) != 0
}
