//! 48.5: one rename policy. Every production rename goes through `eden_format::emod`'s
//! `rename_with_retry*` / `replace_file` (or the app's `rename_logged` over them), so a transient
//! Windows AV/indexer lock is retried everywhere, never in some places only.

use std::path::{Path, PathBuf};

fn rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() {
            if p.file_name().is_some_and(|n| n == "tests") { continue; }
            rs_files(&p, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p);
        }
    }
}

#[test]
fn no_raw_fs_rename_outside_the_fsutil_helper() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    rs_files(&root.join("src"), &mut files);
    rs_files(&root.join("../../../packages/eden-format/src"), &mut files);
    assert!(files.len() > 20, "scan found only {} files; the paths moved", files.len());
    let mut hits = Vec::new();
    for f in files {
        if f.ends_with("emod/fsutil.rs") { continue; } // the helper itself
        let text = std::fs::read_to_string(&f).unwrap();
        // Test-only code (the tail `#[cfg(test)]` module) may rename freely.
        let prod = text.split("#[cfg(test)]").next().unwrap();
        for (n, line) in prod.lines().enumerate() {
            if line.trim_start().starts_with("//") { continue; }
            if line.contains("fs::rename(") { hits.push(format!("{}:{}", f.display(), n + 1)); }
        }
    }
    assert!(hits.is_empty(), "raw fs::rename( outside eden-format's fsutil (use rename_logged / rename_with_retry): {hits:?}");
}
