//! Unix half of the arena's address-space primitives (37.N2b; plan §3.2 "Platform code").
//!
//! The reservation is one anonymous private mapping. Untouched pages cost no RAM, and a read of
//! one maps the shared zero page, so "commit" is implicit: a page becomes the process's own memory
//! the first time it is written. Decommit must give back pages that **read as zeros** afterwards
//! (the decode writes only set bands and relies on the rest being zero):
//! - Linux / Android: `madvise(MADV_DONTNEED)` on private anonymous memory guarantees exactly
//!   that, and it does not split the mapping.
//! - Everything else (macOS above all): `MADV_DONTNEED` makes no such promise there, so the range
//!   is replaced with a fresh anonymous mapping (`MAP_FIXED`), which does.

use std::ptr::NonNull;

/// The OS page size (16 KB on Apple Silicon, 4 KB on most others).
pub(super) fn page_size() -> usize {
    // SAFETY: sysconf has no preconditions.
    let p = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if p > 0 { p as usize } else { 4096 }
}

/// Reading a reserved page is fine here (it reads zero), so no explicit commit is needed.
pub(super) const EXPLICIT_COMMIT: bool = false;

/// Reserve `len` bytes of zeroed, readable and writable address space.
pub(super) fn reserve(len: usize) -> Result<NonNull<u8>, String> {
    // SAFETY: a fresh anonymous mapping at a kernel-chosen address aliases nothing.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        return Err(format!("could not reserve {len} B of address space: {}", std::io::Error::last_os_error()));
    }
    NonNull::new(p.cast::<u8>()).ok_or_else(|| "mmap returned null".to_string())
}

/// Give the whole reservation back.
///
/// # Safety
/// `base`/`len` must be exactly what `reserve` returned, and nothing may reference it afterwards.
pub(super) unsafe fn release(base: NonNull<u8>, len: usize) {
    libc::munmap(base.as_ptr().cast(), len);
}

/// No-op (see `EXPLICIT_COMMIT`).
///
/// # Safety
/// Trivially safe; `unsafe` only to match the Windows signature.
pub(super) unsafe fn commit(_p: *mut u8, _len: usize) -> bool {
    true
}

/// Return `[p, p + len)` to the OS; it reads as zeros afterwards. `false` if the OS refused
/// (the bytes are then unchanged, which is harmless: see `ColumnArena::evict_slot`).
///
/// # Safety
/// The range must be page-aligned, inside the reservation, and referenced by nothing.
pub(super) unsafe fn decommit(p: *mut u8, len: usize) -> bool {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        libc::madvise(p.cast(), len, libc::MADV_DONTNEED) == 0
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        let q = libc::mmap(
            p.cast(),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANON | libc::MAP_NORESERVE,
            -1,
            0,
        );
        q == p.cast()
    }
}

/// Which pages of `[p, p + len)` are resident, one bool per page (tests: proves air is never
/// committed). `None` if `mincore` fails.
#[cfg(test)]
pub(super) fn resident_pages(p: *const u8, len: usize) -> Option<Vec<bool>> {
    let page = page_size();
    let n = len.div_ceil(page);
    #[cfg(target_os = "macos")]
    let mut v = vec![0 as libc::c_char; n];
    #[cfg(not(target_os = "macos"))]
    let mut v = vec![0u8; n];
    // SAFETY: the range is inside a live mapping and `v` has one byte per page.
    let r = unsafe { libc::mincore(p as *mut _, len, v.as_mut_ptr().cast()) };
    (r == 0).then(|| v.iter().map(|&b| b & 1 != 0).collect())
}
