//! Rules as tests (audit D-3 / A-13): the command conventions CLAUDE.md states in prose.
//! Source scans, so each pins a known-good count to stay non-vacuous if code moves.

use std::fs;
use std::path::PathBuf;

const FILES: [&str; 9] = [
    "lib.rs", "geometry.rs", "network.rs", "emod_worlds.rs", "worldgen/mod.rs",
    "worldgen/spec.rs", "worldgen/reset.rs", "worldgen/rebuild.rs", "worldgen/ghost.rs",
];

fn src(rel: &str) -> String {
    let p: PathBuf = [env!("CARGO_MANIFEST_DIR"), "src", rel].iter().collect();
    fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// Every `#[tauri::command...]` attribute line, with the fn signature that follows it.
fn commands(text: &str) -> Vec<(String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        let t = l.trim_start();
        if !t.starts_with("#[tauri::command") { continue; }
        let mut sig = String::new();
        for next in &lines[i + 1..] {
            sig.push_str(next);
            sig.push('\n');
            if next.contains('{') { break; }
        }
        out.push((t.to_string(), sig));
    }
    out
}

#[test]
fn appstate_commands_are_async() {
    let mut total = 0;
    for f in FILES {
        for (attr, sig) in commands(&src(f)) {
            total += 1;
            if sig.contains("State<") && sig.contains("AppState") {
                assert!(attr.contains("(async)"), "{f}: AppState command must be #[tauri::command(async)]:\n{sig}");
            }
        }
    }
    // Floor, not equality: new commands are fine, a scan that stops matching is not.
    assert!(total >= 118, "only {total} commands found across the 9 files (floor 118): did the scan break?");
}

#[test]
fn world_lock_only_through_read_ws_write_ws() {
    // The two `state.read()/.write()` calls inside `read_ws`/`write_ws` themselves are the only ones.
    let lib = src("lib.rs");
    let raw = |t: &str| t.matches("state.read()").count() + t.matches("state.write()").count();
    assert_eq!(raw(&lib), 2, "lib.rs: raw state.read()/write() outside read_ws/write_ws");
    for f in FILES.iter().filter(|f| **f != "lib.rs") {
        assert_eq!(raw(&src(f)), 0, "{f}: use read_ws/write_ws, never state.read()/write()");
    }
}

/// The body of `fn <name>` in `text` (from its first `{` to the matching `}`).
fn fn_body<'a>(text: &'a str, name: &str) -> &'a str {
    let start = text.find(&format!("fn {name}(")).unwrap_or_else(|| panic!("fn {name} not found"));
    let open = start + text[start..].find('{').unwrap();
    let mut depth = 0;
    for (i, c) in text[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => { depth -= 1; if depth == 0 { return &text[open..=open + i]; } }
            _ => {}
        }
    }
    panic!("fn {name}: unbalanced braces");
}

#[test]
fn world_identity_has_one_home() {
    // 45.1: `world_epoch` changes, and a world is swapped in, only inside `install_world`; the
    // installs call it rather than resetting per-world state by hand (A-2's bug class).
    let lib = src("lib.rs");
    let install = fn_body(&lib, "install_world");
    assert_eq!(install.matches("self.world_epoch += 1").count(), 1, "install_world bumps world_epoch once");
    for f in FILES {
        let text = src(f);
        let rest = if f == "lib.rs" { text.replacen(install, "", 1) } else { text };
        for pat in ["world_epoch +=", "world_epoch = ", "world.replace("] {
            let n = rest.lines().filter(|l| l.contains(pat) && !l.contains("meta.world_epoch = ")).count();
            assert_eq!(n, 0, "{f}: `{pat}` outside install_world (only `meta.world_epoch = swapped.epoch` may copy it)");
        }
    }
    for name in ["load_world_dir", "close_world", "install_recovered", "load_autosave_journal"] {
        let body = fn_body(&lib, name);
        assert!(body.contains("install_world(") || body.contains("install_recovered("), "{name} must swap through install_world");
        for hand in ["ws.clear_undo()", "ws.lamp_index.clear()", "ws.lineage_gen += 1", "ws.zip_identity = ", "ws.dirty.clear_all()"] {
            assert!(!body.contains(hand), "{name}: hand reset `{hand}`; use install_world");
        }
    }
    // Non-vacuous: three meta paths (load, the two session recoveries, the journal recovery) copy the epoch.
    assert_eq!(lib.matches("meta.world_epoch = swapped.epoch;").count(), 4);
}
