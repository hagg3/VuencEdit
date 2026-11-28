//! `voxel-core` stays pure: no `tauri` dependency, and its binary payload types never derive
//! `Serialize` (the IPC newtype lives app-side; a stray derive reverts to base64-in-JSON).

use std::fs;
use std::path::Path;

#[test]
fn no_tauri_dependency() {
    let toml = fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/Cargo.toml")).unwrap();
    let names: Vec<&str> = toml
        .lines()
        .map(str::trim)
        .filter(|l| !l.starts_with('#') && !l.is_empty())
        .filter_map(|l| l.split(['=', ' ']).next())
        .collect();
    assert!(!names.iter().any(|n| n.starts_with("tauri")), "voxel-core must not depend on tauri");
}

fn rs_files(dir: &Path, out: &mut Vec<String>) {
    for e in fs::read_dir(dir).unwrap().flatten() {
        let p = e.path();
        if p.is_dir() { rs_files(&p, out); } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(fs::read_to_string(&p).unwrap());
        }
    }
}

#[test]
fn payload_types_are_not_serialize() {
    let mut files = Vec::new();
    rs_files(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut files);
    let all = files.join("\n");
    assert!(all.contains("pub struct Raster"), "scan is vacuous: Raster not found");
    for ty in ["Raster", "ObjGeometryResult"] {
        let lines: Vec<&str> = all.lines().collect();
        for (i, l) in lines.iter().enumerate() {
            if l.contains(&format!("struct {ty}")) && !l.contains(';') {
                // Walk back over the attribute block directly above the struct.
                let mut j = i;
                while j > 0 {
                    j -= 1;
                    let t = lines[j].trim();
                    if t.starts_with("#[") || t.starts_with("///") || t.is_empty() {
                        assert!(!(t.starts_with("#[derive") && t.contains("Serialize")), "{ty} must not derive Serialize");
                    } else { break; }
                }
            }
        }
    }
}
