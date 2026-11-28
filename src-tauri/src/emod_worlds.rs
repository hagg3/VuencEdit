//! The "Emod Worlds" list (37.10): the worlds Eden Community Edition (Emod) keeps in its own data
//! folder, listed with a **header-only probe** per world — never `Store::open` (which reads and
//! CRC-checks every payload) and never a full load. Nothing here touches `AppState`.
//!
//! Layout (from Emod's app identity): `<data dir>/Worlds/<id>/world.emod` (+ `photo.png`), and
//! loose `*.emod` files are listed too. Data dir: macOS `~/Library/Application Support/Emod`,
//! Windows `%APPDATA%\Emod`, Linux `$XDG_DATA_HOME/emod` or `~/.local/share/emod`.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use eden_format::emod::container::{crc32, crc32_update};

const FILE_HEADER_LEN: u64 = 64;
const RECORD_HEADER_LEN: u64 = 32;
const TAG: [u8; 4] = *b"EmR1";
const REC_WORLD_HEADER: u8 = 2;
const EDEN_HEADER_LEN: usize = 192;
/// How much of the file's tail the probe scans for the newest `WORLD_HEADER` (Emod appends one
/// on every rename/save, so on a real world it is almost always in the last few KiB; azaz's
/// newest sits ~6k records from the end of 77k, all inside the last 1 MiB).
const PROBE_TAIL_BYTES: u64 = 1 << 20;
const MAX_PHOTO_BYTES: u64 = 4 << 20;
const PHOTO_NAME: &str = "photo.png";

#[derive(serde::Serialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct EmodWorldEntry {
    pub path: String,
    pub name: String,
    pub size_bytes: u64,
    pub modified_ms: u64,
    pub has_photo: bool,
    /// The header probe found no readable world header (the name is the folder id / file stem).
    pub unreadable: bool,
}

#[derive(serde::Serialize, Debug, Clone)]
#[serde(rename_all = "camelCase")]
pub struct EmodWorldList {
    /// The folder actually listed.
    pub dir: String,
    pub exists: bool,
    pub entries: Vec<EmodWorldEntry>,
}

fn env_dir(k: &str) -> Option<PathBuf> {
    std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from)
}

/// Emod's per-user data dir for this platform (not checked for existence).
pub(crate) fn default_data_dir() -> Option<PathBuf> {
    if cfg!(target_os = "macos") {
        env_dir("HOME").map(|h| h.join("Library/Application Support/Emod"))
    } else if cfg!(windows) {
        env_dir("APPDATA").map(|a| a.join("Emod"))
    } else {
        env_dir("XDG_DATA_HOME")
            .map(|x| x.join("emod"))
            .or_else(|| env_dir("HOME").map(|h| h.join(".local/share/emod")))
    }
}

/// The folder to list: the default `<data dir>/Worlds`, or the user's pick — which may be the Emod
/// data dir (we descend into its `Worlds/`) or the `Worlds/` dir itself.
pub(crate) fn resolve_dir(picked: Option<&str>) -> PathBuf {
    match picked.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => {
            let p = PathBuf::from(p);
            let w = p.join("Worlds");
            if w.is_dir() { w } else { p }
        }
        None => default_data_dir().unwrap_or_default().join("Worlds"),
    }
}

/// A valid raw `WORLD_HEADER` record (tag, type, codec 0, 192-byte payload, CRC) at `rec`, whose
/// first 32 + 192 bytes are given. Returns the 192-byte payload.
fn world_header_at(rec: &[u8]) -> Option<&[u8]> {
    let need = RECORD_HEADER_LEN as usize + EDEN_HEADER_LEN;
    if rec.len() < need || rec[0..4] != TAG || rec[4] != REC_WORLD_HEADER || rec[5] != 0 {
        return None;
    }
    if u32::from_le_bytes([rec[20], rec[21], rec[22], rec[23]]) as usize != EDEN_HEADER_LEN {
        return None;
    }
    let payload = &rec[RECORD_HEADER_LEN as usize..need];
    let want = u32::from_le_bytes([rec[28], rec[29], rec[30], rec[31]]);
    (crc32_update(crc32(&rec[..28]), payload) == want).then_some(payload)
}

/// The world name from the **newest** `WORLD_HEADER`. Header-only work: first a CRC-checked scan
/// of the last [`PROBE_TAIL_BYTES`] (records are 8-aligned from the file start); only if none is
/// there, a forward walk over every record header, seeking over payloads (no cap: a capped walk
/// silently returned a *stale* name on large worlds). `None` when the file isn't a framed `.emod`
/// or holds no readable header. A blank name is `Some("")` (the caller falls back).
pub(crate) fn probe_world_name(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let mut fh = [0u8; FILE_HEADER_LEN as usize];
    f.read_exact(&mut fh).ok()?;
    if &fh[..8] != b"EMODWLD\0" {
        return None;
    }
    let name_of = |b: &[u8]| {
        let raw = &b[40..90];
        let end = raw.iter().position(|&c| c == 0).unwrap_or(raw.len());
        String::from_utf8_lossy(&raw[..end]).trim().to_string()
    };

    // 1. Tail scan, newest first.
    let tail_start = size.saturating_sub(PROBE_TAIL_BYTES).max(FILE_HEADER_LEN) & !7;
    f.seek(SeekFrom::Start(tail_start)).ok()?;
    let mut tail = Vec::with_capacity((size - tail_start) as usize);
    f.by_ref().take(size - tail_start).read_to_end(&mut tail).ok()?;
    let rec_len = RECORD_HEADER_LEN as usize + EDEN_HEADER_LEN;
    if tail.len() >= rec_len {
        let mut i = (tail.len() - rec_len) & !7;
        loop {
            if let Some(b) = world_header_at(&tail[i..]) {
                return Some(name_of(b));
            }
            if i == 0 {
                break;
            }
            i -= 8;
        }
    }
    if tail_start == FILE_HEADER_LEN {
        return None; // the tail was the whole file
    }

    // 2. Forward walk over record headers (rare: no header in the last MiB).
    let mut p = FILE_HEADER_LEN;
    let mut found: Option<String> = None;
    let mut buf = vec![0u8; rec_len];
    while p + RECORD_HEADER_LEN <= size {
        f.seek(SeekFrom::Start(p)).ok()?;
        f.read_exact(&mut buf[..RECORD_HEADER_LEN as usize]).ok()?;
        if buf[0..4] != TAG {
            break;
        }
        let plen = u32::from_le_bytes([buf[20], buf[21], buf[22], buf[23]]) as u64;
        let n = RECORD_HEADER_LEN + plen;
        let end = p + n + ((8 - n % 8) % 8);
        if end > size {
            break;
        }
        if buf[4] == REC_WORLD_HEADER && plen as usize == EDEN_HEADER_LEN
            && f.read_exact(&mut buf[RECORD_HEADER_LEN as usize..]).is_ok()
        {
            if let Some(b) = world_header_at(&buf) {
                found = Some(name_of(b));
            }
        }
        p = end;
    }
    found
}

fn entry_for(world: &Path, photo: Option<PathBuf>) -> Option<EmodWorldEntry> {
    let md = std::fs::metadata(world).ok().filter(|m| m.is_file())?;
    let probed = probe_world_name(world);
    let unreadable = probed.is_none();
    let name = match probed {
        Some(n) if !n.is_empty() => n,
        _ => crate::signs::fallback_name(world),
    };
    let modified_ms = md
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_millis() as u64);
    Some(EmodWorldEntry {
        path: world.to_string_lossy().into_owned(),
        name,
        size_bytes: md.len(),
        modified_ms,
        has_photo: photo.is_some_and(|p| p.is_file()),
        unreadable,
    })
}

fn is_emod_ext(p: &Path) -> bool {
    p.extension().is_some_and(|e| e.eq_ignore_ascii_case("emod"))
}

/// List `dir`, newest first. A damaged world still lists (flagged); a missing dir is `exists: false`.
pub(crate) fn list_dir(dir: &Path) -> EmodWorldList {
    let mut out = EmodWorldList { dir: dir.to_string_lossy().into_owned(), exists: dir.is_dir(), entries: Vec::new() };
    let Ok(rd) = std::fs::read_dir(dir) else { return out };
    for e in rd.flatten() {
        let p = e.path();
        let entry = if p.is_dir() {
            let world = p.join("world.emod");
            entry_for(&world, Some(p.join(PHOTO_NAME)))
        } else if is_emod_ext(&p) {
            entry_for(&p, None)
        } else {
            None
        };
        out.entries.extend(entry);
    }
    out.entries.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.name.cmp(&b.name)));
    out
}

/// Only a file literally named `photo.png` may be read through the photo command.
pub(crate) fn photo_path_ok(p: &Path) -> bool {
    p.file_name().is_some_and(|n| n == PHOTO_NAME)
}

pub(crate) fn read_photo(p: &Path) -> Result<Vec<u8>, String> {
    if !photo_path_ok(p) {
        return Err("not a world photo".into());
    }
    let md = std::fs::metadata(p).map_err(|e| e.to_string())?;
    if !md.is_file() || md.len() > MAX_PHOTO_BYTES {
        return Err("photo missing or too large".into());
    }
    std::fs::read(p).map_err(|e| e.to_string())
}

/// `dir`: the user's picked folder (None / blank = Emod's default). Returns the listing.
#[tauri::command(async)]
pub fn list_emod_worlds(dir: Option<String>) -> Result<EmodWorldList, String> {
    Ok(list_dir(&resolve_dir(dir.as_deref())))
}

/// Raw PNG bytes (an `ArrayBuffer` in JS, never base64) of a world's `photo.png`.
#[tauri::command(async)]
pub fn read_emod_photo(path: String) -> Result<tauri::ipc::Response, String> {
    read_photo(Path::new(&path)).map(tauri::ipc::Response::new)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A minimal framed `.emod`: file header + one WORLD_HEADER record carrying `name`.
    fn emod_bytes(name: &str) -> Vec<u8> {
        let mut v = vec![0u8; 64];
        v[..8].copy_from_slice(b"EMODWLD\0");
        let mut rec = vec![0u8; 32];
        rec[..4].copy_from_slice(b"EmR1");
        rec[4] = REC_WORLD_HEADER;
        rec[20..24].copy_from_slice(&(EDEN_HEADER_LEN as u32).to_le_bytes());
        let mut hdr = vec![0u8; EDEN_HEADER_LEN];
        hdr[40..40 + name.len()].copy_from_slice(name.as_bytes());
        let c = crc32_update(crc32(&rec[..28]), &hdr);
        rec[28..32].copy_from_slice(&c.to_le_bytes());
        v.extend(rec);
        v.extend(hdr);
        v
    }

    /// A filler record (type 1, `plen` bytes of payload, 8-aligned).
    fn filler(plen: usize) -> Vec<u8> {
        let mut r = vec![0u8; 32];
        r[..4].copy_from_slice(b"EmR1");
        r[4] = 1;
        r[20..24].copy_from_slice(&(plen as u32).to_le_bytes());
        r.resize(32 + plen, 0xAB);
        r.resize(r.len().div_ceil(8) * 8, 0);
        r
    }

    /// Emod appends a fresh WORLD_HEADER on rename: the probe must report the newest one, even past
    /// thousands of records and more than the tail window from the first one.
    #[test]
    fn probe_reads_newest_header_on_a_large_world() {
        let root = tmp("newest");
        let mut v = emod_bytes("Old Name");
        for _ in 0..6000 {
            v.extend(filler(200)); // ~1.4 MB, past the 1 MiB tail window
        }
        let mut renamed = emod_bytes("New Name");
        v.extend(renamed.split_off(64));
        let p = root.join("big.emod");
        std::fs::write(&p, &v).unwrap();
        assert_eq!(probe_world_name(&p).as_deref(), Some("New Name"));

        // Newest header outside the tail window → the forward walk still finds the newest.
        for _ in 0..6000 {
            v.extend(filler(200));
        }
        std::fs::write(&p, &v).unwrap();
        assert_eq!(probe_world_name(&p).as_deref(), Some("New Name"));

        // A header with a bad CRC is ignored.
        let mut bad = emod_bytes("Corrupt");
        let n = bad.len();
        bad[n - 1] ^= 1;
        v.extend(bad.split_off(64));
        std::fs::write(&p, &v).unwrap();
        assert_eq!(probe_world_name(&p).as_deref(), Some("New Name"));
        let _ = std::fs::remove_dir_all(&root);
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("emodworlds-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn lists_folder_and_loose_worlds() {
        let root = tmp("list");
        let worlds = root.join("Worlds");
        std::fs::create_dir_all(worlds.join("111-aaaa")).unwrap();
        std::fs::write(worlds.join("111-aaaa/world.emod"), emod_bytes("Named")).unwrap();
        std::fs::write(worlds.join("111-aaaa/photo.png"), b"x").unwrap();
        std::fs::create_dir_all(worlds.join("222-bbbb")).unwrap();
        std::fs::write(worlds.join("222-bbbb/world.emod"), emod_bytes("")).unwrap();
        std::fs::write(worlds.join("loose.emod"), emod_bytes("Loose One")).unwrap();
        std::fs::write(worlds.join("broken.emod"), b"junk").unwrap();
        std::fs::write(worlds.join("notes.txt"), b"hi").unwrap();
        std::fs::create_dir_all(worlds.join("empty-dir")).unwrap();

        // Picking the data dir descends into Worlds/.
        let l = list_dir(&resolve_dir(Some(root.to_str().unwrap())));
        assert!(l.exists);
        let by = |n: &str| l.entries.iter().find(|e| e.name == n).unwrap_or_else(|| panic!("{n} missing: {:?}", l.entries));
        assert_eq!(l.entries.len(), 4);
        assert!(by("Named").has_photo && !by("Named").unreadable);
        assert_eq!(by("222-bbbb").path, worlds.join("222-bbbb/world.emod").to_string_lossy());
        assert!(!by("222-bbbb").has_photo);
        assert!(!by("Loose One").has_photo);
        assert!(by("broken").unreadable);
        assert_eq!(by("Named").size_bytes, 64 + 32 + 192);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_dir_does_not_exist() {
        let l = list_dir(Path::new("/definitely/not/here/Worlds"));
        assert!(!l.exists && l.entries.is_empty());
    }

    #[test]
    fn photo_filename_is_validated() {
        assert!(photo_path_ok(Path::new("/a/b/photo.png")));
        assert!(!photo_path_ok(Path::new("/a/b/world.emod")));
        assert!(!photo_path_ok(Path::new("/a/b/photo.png.bak")));
        assert!(!photo_path_ok(Path::new("/a/b/Photo.PNG")));
        assert!(read_photo(Path::new("/etc/passwd")).is_err());
        let root = tmp("photo");
        std::fs::write(root.join("photo.png"), b"png").unwrap();
        assert_eq!(read_photo(&root.join("photo.png")).unwrap(), b"png");
        let _ = std::fs::remove_dir_all(&root);
    }
}
