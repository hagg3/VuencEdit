//! Eden game-server integration: world search, download, and upload.
use std::{fs, io::{Read, Write}};
use tauri::Emitter;

// ── Eden server configuration ────────────────────────────────────────────────

pub(crate) struct EdenServer {
    search_url: &'static str,
    download_base_url: &'static str,
    upload_url: &'static str,
}

pub(crate) const CURRENT_SERVER: EdenServer = EdenServer {
    search_url: "http://app2.edengame.net/list2.php",
    download_base_url: "http://files2.edengame.net",
    upload_url: "http://app2.edengame.net/upload2.php",
};

pub(crate) const LEGACY_SERVER: EdenServer = EdenServer {
    search_url: "http://app.edengame.net/list2.php",
    download_base_url: "http://files.edengame.net",
    upload_url: "http://app.edengame.net/upload2.php",
};

pub(crate) fn get_server(server: &str) -> Result<&'static EdenServer, String> {
    match server {
        "current" => Ok(&CURRENT_SERVER),
        "legacy"  => Ok(&LEGACY_SERVER),
        _         => Err(format!("Unknown server: {server}")),
    }
}

#[derive(serde::Serialize, Clone)]
pub(crate) struct WorldSearchResult {
    id: String,
    name: String,
    timestamp: i64,
}
// ── Network commands ─────────────────────────────────────────────────────────

/// Parse a `list2.php` response body: plain text, alternating `<id>.eden` / `<name>.name` lines,
/// no JSON (Part C6 of the 256z-format plan) — shared by both `search_worlds` (a `?search=`
/// query) and `list_worlds` (a `?start=&sort=` browse page). Scans for a `.eden` line immediately
/// followed by its `.name` line rather than trusting a fixed stride-2 layout — one stray blank
/// line in the response would otherwise desync every subsequent pair.
fn parse_world_list_response(text: &str) -> Vec<WorldSearchResult> {
    let lines: Vec<&str> = text.lines().map(str::trim).collect();
    let mut pairs: Vec<(String, String)> = Vec::new();
    let mut i = 0;
    while i + 1 < lines.len() {
        let id_line = lines[i];
        let name_line = lines[i + 1];
        if id_line.ends_with(".eden") && name_line.ends_with(".name") {
            let id = id_line.trim_end_matches(".eden").to_string();
            let name = name_line.trim_end_matches(".name").to_string();
            pairs.push((id, name));
            i += 2;
        } else {
            i += 1;
        }
    }

    pairs
        .into_iter()
        .map(|(id, name)| {
            let timestamp = id.parse::<i64>().unwrap_or(0);
            WorldSearchResult { id, name, timestamp }
        })
        .collect()
}

/// Largest plain-text body any listing/update endpoint may legitimately send.
const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Read a response body, refusing to buffer more than `cap` bytes. `Response::text()`/`bytes()`
/// buffer whatever the server sends, so a hostile or broken host could exhaust memory.
async fn read_capped(mut response: reqwest::Response, cap: usize) -> Result<Vec<u8>, String> {
    if response.content_length().is_some_and(|n| n > cap as u64) {
        return Err("Server response exceeds size limit".into());
    }
    let mut out: Vec<u8> = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if out.len() + chunk.len() > cap {
            return Err("Server response exceeds size limit".into());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// `GET url` and return the body as text, capped at `MAX_TEXT_BYTES`.
async fn get_text_capped(client: &reqwest::Client, url: &str, server: &str) -> Result<String, String> {
    let response = client.get(url).send().await
        .map_err(|e| format!("Failed to query {server} server: {e}"))?;
    let bytes = read_capped(response, MAX_TEXT_BYTES).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Search the Eden world server. Returns worlds ordered as received from server.
/// Response body is plain text, one filename per line — no file sizes are fetched.
#[tauri::command]
pub(crate) async fn search_worlds(query: String, server: String) -> Result<Vec<WorldSearchResult>, String> {
    let srv = get_server(&server)?;
    let url = format!("{}?search={}", srv.search_url, urlencoding_encode(&query));
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let text = get_text_capped(&client, &url, &server).await?;

    Ok(parse_world_list_response(&text))
}

/// Browse the Eden world server with no search term — `GET /list2.php?start=<start>&sort=<sort>`,
/// paginated via `start` (the real client sent 0 for its first page when captured; there is no
/// server-advertised page size, so the frontend re-requests with `start = results so far`).
/// `sort`'s exact value semantics beyond "distinguishes an ordering" are unconfirmed — `2` is the
/// value the real desktop client's own World Browser sent (Part C2/C6 of the 256z-format plan).
/// `search_worlds` was VuencEdit's only way to list *any* worlds before this — an empty query was
/// refused frontend-side, unlike the real client's browse mode this mirrors.
#[tauri::command]
pub(crate) async fn list_worlds(start: u32, sort: u32, server: String) -> Result<Vec<WorldSearchResult>, String> {
    let srv = get_server(&server)?;
    let url = format!("{}?start={}&sort={}", srv.search_url, start, sort);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let text = get_text_capped(&client, &url, &server).await?;

    Ok(parse_world_list_response(&text))
}

/// Fetch a world's preview thumbnail (`{download_base_url}/{id}.eden.png`) and hand the raw PNG
/// bytes back over IPC as an `ArrayBuffer`. The `WorldBrowserModal` can't load this URL directly:
/// the Eden file host is HTTP-only, and the release build's strict CSP (`img-src 'self' data:
/// blob:`) blocks a remote `<img src>` — it only worked in `tauri dev` because `devCsp` is null.
/// Proxying through Rust (like `download_world`) sidesteps both; the frontend wraps the bytes in a
/// `blob:` URL, which the CSP does allow.
const MAX_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;

#[tauri::command(async)]
pub(crate) async fn fetch_world_preview(id: String, server: String) -> Result<tauri::ipc::Response, String> {
    let srv = get_server(&server)?;
    let url = format!("{}/{}.eden.png", srv.download_base_url, id);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client.get(&url).send().await
        .map_err(|e| format!("Preview request failed: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("Server returned {}", response.status()));
    }
    if response.content_length().is_some_and(|n| n > MAX_PREVIEW_BYTES) {
        return Err("Preview image exceeds size limit".into());
    }
    let bytes = read_capped(response, MAX_PREVIEW_BYTES as usize).await
        .map_err(|e| format!("Preview download failed: {e}"))?;
    Ok(tauri::ipc::Response::new(bytes))
}

/// Fetch the server's live featured/popular world list — `GET {download_base_url}/popularlist.txt`,
/// same alternating `<id>.eden` / `<name>.name` plain-text format as `list2.php`, served from the
/// download host rather than the search host (confirmed by the user against the live URLs).
#[tauri::command]
pub(crate) async fn fetch_featured_worlds(server: String) -> Result<Vec<WorldSearchResult>, String> {
    let srv = get_server(&server)?;
    let url = format!("{}/popularlist.txt", srv.download_base_url);
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|e| e.to_string())?;
    let text = get_text_capped(&client, &url, &server).await?;

    Ok(parse_world_list_response(&text))
}

#[derive(serde::Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateInfo {
    latest_version: String,
    release_url: String,
}

#[derive(serde::Deserialize)]
struct GithubRelease {
    tag_name: String,
    html_url: String,
}

/// Check GitHub's "latest release" endpoint for the public mirror. GitHub requires a `User-Agent`
/// on API requests (rejects with 403 otherwise) — set to the app name, not a browser UA. Silent-fail
/// is the caller's job (frontend swallows any `Err` here without surfacing it); this command just
/// reports what it found or a plain error string.
#[tauri::command]
pub(crate) async fn check_for_update() -> Result<UpdateInfo, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get("https://api.github.com/repos/hagg3/VuencEdit/releases/latest")
        .header("User-Agent", "VuencEdit-UpdateCheck")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(|e| format!("Update check failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("Update check returned {}", response.status()));
    }

    let body = read_capped(response, 1024 * 1024)
        .await
        .map_err(|e| format!("Update check response was malformed: {e}"))?;
    let body = String::from_utf8_lossy(&body);
    let release: GithubRelease = serde_json::from_str(&body)
        .map_err(|e| format!("Update check response was malformed: {e}"))?;

    let latest_version = release.tag_name.trim_start_matches('v').to_string();
    Ok(UpdateInfo { latest_version, release_url: release.html_url })
}

pub(crate) fn urlencoding_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            _ => {
                out.push('%');
                out.push(char::from_digit((b >> 4) as u32, 16).unwrap().to_ascii_uppercase());
                out.push(char::from_digit((b & 0xf) as u32, 16).unwrap().to_ascii_uppercase());
            }
        }
    }
    out
}

// Server worlds can legitimately be 10 GiB when a large 256z map is densely populated. Keep a
// ceiling above that for forward headroom, but retain a finite bound against hostile responses
// and gzip bombs. The same limit applies to the downloaded response and its decompressed form.
const MAX_DOWNLOADED_WORLD_BYTES: u64 = 12 * 1024 * 1024 * 1024;
const MAX_DOWNLOADED_WORLD_GIB: u64 = MAX_DOWNLOADED_WORLD_BYTES / (1024 * 1024 * 1024);

/// Copy a stream while limiting output without writing a byte beyond `max_bytes`.
/// Returns `Ok(false)` when there is more input after the permitted output.
fn copy_capped<R: Read, W: Write>(reader: &mut R, writer: &mut W, max_bytes: u64) -> std::io::Result<bool> {
    let mut buf = [0u8; 64 * 1024];
    let mut written = 0u64;
    loop {
        let remaining_plus_probe = max_bytes.saturating_sub(written).saturating_add(1);
        let read_len = remaining_plus_probe.min(buf.len() as u64) as usize;
        let read = reader.read(&mut buf[..read_len])?;
        if read == 0 { return Ok(true); }
        let remaining = max_bytes.saturating_sub(written);
        if read as u64 > remaining {
            if remaining > 0 { writer.write_all(&buf[..remaining as usize])?; }
            return Ok(false);
        }
        writer.write_all(&buf[..read])?;
        written += read as u64;
    }
}

/// Estimate a gzip file's decompressed size from its ISIZE trailer (last 4 bytes, little-endian,
/// size mod 2^32). Worlds can exceed 4 GiB, so lift the value by whole 4 GiB steps until it is at
/// least the compressed length. Capped at `MAX_DOWNLOADED_WORLD_BYTES`; a lying trailer only
/// weakens the pre-flight — `copy_capped` and the write error path still bound the damage.
fn gzip_isize_estimate(path: &std::path::Path) -> std::io::Result<u64> {
    use std::io::{Seek, SeekFrom};
    let mut f = fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len < 4 { return Ok(MAX_DOWNLOADED_WORLD_BYTES); }
    f.seek(SeekFrom::End(-4))?;
    let mut b = [0u8; 4];
    f.read_exact(&mut b)?;
    Ok(isize_to_estimate(u32::from_le_bytes(b), len))
}

fn isize_to_estimate(isize_mod: u32, compressed_len: u64) -> u64 {
    const STEP: u64 = 1 << 32;
    let mut est = isize_mod as u64;
    if est < compressed_len { est += (compressed_len - est).div_ceil(STEP) * STEP; }
    est.min(MAX_DOWNLOADED_WORLD_BYTES)
}

/// Reject a download that is evidently not a world (an HTML error page, an empty body) before it
/// is renamed over the destination. gzip, zip and `.emod` are recognised by magic; a raw `.eden`
/// has none (its first bytes are a small little-endian integer), so the test there is negative:
/// four printable-ASCII bytes mean text, not a world header.
fn check_download_magic(head: &[u8]) -> Result<(), String> {
    if head.len() < 4 { return Err("Downloaded file is empty or truncated".into()); }
    if head.starts_with(&[0x1f, 0x8b]) || head.starts_with(b"PK\x03\x04")
        || head.starts_with(&eden_format::emod::MAGIC[..4]) {
        return Ok(());
    }
    if head[..4].iter().all(|b| b.is_ascii_graphic() || b.is_ascii_whitespace()) {
        return Err("The server did not return a world file".into());
    }
    Ok(())
}

/// Download temps (`<dest>.download.tmp`) live beside a user-picked destination, so a crash leaves
/// them somewhere we can't search. Each is logged here (one path per line) when it is created and
/// swept at the next startup.
fn download_temp_log(app: &tauri::AppHandle) -> Option<std::path::PathBuf> {
    use tauri::Manager;
    app.path().app_data_dir().ok().map(|d| d.join("download-temps.txt"))
}

fn log_download_temp(app: &tauri::AppHandle, tmp: &str) {
    let Some(log) = download_temp_log(app) else { return };
    if let Some(dir) = log.parent() { let _ = fs::create_dir_all(dir); }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&log) {
        let _ = writeln!(f, "{tmp}");
    }
}

/// Delete every logged `*.download.tmp` at least `min_age` old, then clear the log. Only names
/// ending `.download.tmp` are ever removed, whatever the log says.
pub(crate) fn sweep_download_temps(log: &std::path::Path, min_age: std::time::Duration) {
    let Ok(text) = fs::read_to_string(log) else { return };
    let mut keep = String::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let p = std::path::Path::new(line);
        if !line.ends_with(".download.tmp") { continue; }
        let Ok(meta) = fs::metadata(p) else { continue };
        let age = meta.modified().ok().and_then(|t| t.elapsed().ok()).unwrap_or(std::time::Duration::MAX);
        if age >= min_age { let _ = fs::remove_file(p); } else { keep.push_str(line); keep.push('\n'); }
    }
    if keep.is_empty() { let _ = fs::remove_file(log); } else { let _ = fs::write(log, keep); }
}

pub(crate) fn sweep_download_temps_at_startup(app: &tauri::AppHandle) {
    if let Some(log) = download_temp_log(app) { sweep_download_temps(&log, std::time::Duration::from_secs(120)); }
}

fn size_limit_error(stage: &str) -> String {
    format!("Downloaded world {stage} exceeds the {MAX_DOWNLOADED_WORLD_GIB} GiB safety limit")
}

fn write_error(stage: &str, error: std::io::Error) -> String {
    format!("Failed to {stage}: {error}. Check available disk space and file permissions")
}

/// Cooperative cancel flag shared by `download_world` and `upload_world` (22.15) — the same shape
/// as `ExpandCancel`: its own managed state so polling it never touches the world lock. The two
/// transfers can't overlap (both dialogs lock the UI), so one flag is enough; each command clears
/// it on entry.
#[derive(Default, Clone)]
pub(crate) struct NetCancel(crate::CancelFlag);

impl std::ops::Deref for NetCancel {
    type Target = crate::CancelFlag;
    fn deref(&self) -> &crate::CancelFlag { &self.0 }
}

/// The error a cancelled transfer returns; the frontend closes quietly on it instead of toasting.
pub(crate) const NET_CANCELLED: &str = "Cancelled";

#[tauri::command]
pub(crate) fn cancel_net_transfer(flag: tauri::State<'_, NetCancel>) {
    flag.request();
}

/// Resolves once the cancel flag is set (polled — the flag is a plain atomic).
async fn wait_cancelled(flag: &NetCancel) {
    while !flag.cancelled() {
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

/// Runs `fut` to completion unless the cancel flag trips first (`None`).
async fn unless_cancelled<T>(fut: impl std::future::Future<Output = T>, flag: &NetCancel) -> Option<T> {
    use futures_util::future::{select, Either};
    futures_util::pin_mut!(fut);
    let cancelled = wait_cancelled(flag);
    futures_util::pin_mut!(cancelled);
    match select(fut, cancelled).await {
        Either::Left((v, _)) => Some(v),
        Either::Right(_) => None,
    }
}

/// `Read` adapter that fails with `Interrupted` once the flag is set, so the blocking gzip/gunzip
/// copies stop promptly.
struct CancelReader<'a, R> { inner: R, flag: &'a NetCancel }
impl<R: Read> Read for CancelReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.flag.cancelled() {
            return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, NET_CANCELLED));
        }
        self.inner.read(buf)
    }
}

/// Download a world from the Eden server, streaming to disk with progress events.
///
/// The compressed response body is streamed straight into a temp file as it arrives (never
/// buffered whole in RAM), then decompressed file→file through a size-capped reader so a
/// malicious/misbehaving server can't OOM the process either during download or decompression.
#[tauri::command]
pub(crate) async fn download_world(
    app: tauri::AppHandle,
    id: String,
    server: String,
    dest_path: String,
    cancel: tauri::State<'_, NetCancel>,
) -> Result<(), String> {
    cancel.reset();
    let srv = get_server(&server)?;
    let url = format!("{}/{}.eden", srv.download_base_url, id);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;

    let mut response = unless_cancelled(client.get(&url).send(), &cancel).await
        .ok_or_else(|| NET_CANCELLED.to_string())?
        .map_err(|e| format!("Download failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("Server returned {}", response.status()));
    }

    let total = response.content_length();
    if total.is_some_and(|bytes| bytes > MAX_DOWNLOADED_WORLD_BYTES) {
        return Err(size_limit_error("response"));
    }
    let mut downloaded: u64 = 0;
    let mut last_emit: u64 = 0;
    let raw_tmp_path = format!("{}.download.tmp", dest_path);
    // audit P-4: `total` is the server-declared compressed size when present. Unknown: pre-flight a
    // token amount and let a full disk surface as the clean `write_error` message mid-stream
    // (reserving the 12 GiB cap here failed every download to a drive with less free than that).
    crate::ensure_room_for(std::path::Path::new(&raw_tmp_path), total.unwrap_or(64 * 1024 * 1024))
        .map_err(|e| e.to_string())?;
    log_download_temp(&app, &raw_tmp_path);
    let mut raw_file = fs::File::create(&raw_tmp_path)
        .map_err(|e| write_error("create temporary download file", e))?;
    // First bytes only, to sniff the format (gzip / zip / raw) after the stream completes.
    let mut head: Vec<u8> = Vec::new();

    while let Some(chunk) = match unless_cancelled(response.chunk(), &cancel).await {
        None => {
            drop(raw_file);
            let _ = fs::remove_file(&raw_tmp_path);
            return Err(NET_CANCELLED.into());
        }
        Some(Ok(chunk)) => chunk,
        Some(Err(e)) => {
            drop(raw_file);
            let _ = fs::remove_file(&raw_tmp_path);
            return Err(format!("Download failed: {e}"));
        }
    } {
        downloaded = downloaded.saturating_add(chunk.len() as u64);
        if downloaded > MAX_DOWNLOADED_WORLD_BYTES {
            drop(raw_file);
            let _ = fs::remove_file(&raw_tmp_path);
            return Err(size_limit_error("response"));
        }
        if head.len() < 4 { head.extend(chunk.iter().take(4 - head.len())); }
        if let Err(e) = raw_file.write_all(&chunk) {
            drop(raw_file);
            let _ = fs::remove_file(&raw_tmp_path);
            return Err(write_error("write temporary download file", e));
        }
        // Throttled to one emit per UPLOAD_PROGRESS_STEP (audit I-2) — reqwest yields chunks at
        // TCP/HTTP framing granularity (8-64 KB), so an unthrottled emit here is ~10^5 IPC events
        // on a 2 GB download. Same idiom `upload_body_with_progress` already uses below.
        if downloaded - last_emit >= UPLOAD_PROGRESS_STEP {
            last_emit = downloaded;
            let _ = app.emit("download-progress", serde_json::json!({
                "downloaded": downloaded,
                "total": total
            }));
        }
    }
    drop(raw_file);
    let _ = app.emit("download-progress", serde_json::json!({
        "downloaded": downloaded,
        "total": total
    }));

    let tmp_path = format!("{}.tmp", dest_path);
    let cleanup = |paths: &[&str]| { for p in paths { let _ = fs::remove_file(p); } };

    if let Err(e) = check_download_magic(&head) {
        let _ = fs::remove_file(&raw_tmp_path);
        return Err(e);
    }

    // Server delivers worlds gzip-compressed; decompress to raw .eden before saving
    // so load_world can mmap it directly (it only handles zip-PK or raw).
    if head.starts_with(&[0x1f, 0x8b]) {
        use flate2::read::GzDecoder;
        let src = fs::File::open(&raw_tmp_path).map_err(|e| format!("Failed to read temporary download file: {e}"))?;
        let mut dec = GzDecoder::new(CancelReader { inner: std::io::BufReader::new(src), flag: &cancel });
        // audit P-4: estimate the decompressed size from the gzip ISIZE trailer (21.7); `copy_capped`
        // still bounds it if the trailer lies.
        let est = gzip_isize_estimate(std::path::Path::new(&raw_tmp_path)).unwrap_or(MAX_DOWNLOADED_WORLD_BYTES);
        if let Err(e) = crate::ensure_room_for(std::path::Path::new(&tmp_path), est) {
            cleanup(&[&raw_tmp_path]);
            return Err(e.to_string());
        }
        let mut out = fs::File::create(&tmp_path).map_err(|e| write_error("create decompressed world file", e))?;
        let copy_result = copy_capped(&mut dec, &mut out, MAX_DOWNLOADED_WORLD_BYTES);
        drop(out);
        match copy_result {
            Ok(true) => cleanup(&[&raw_tmp_path]),
            Ok(false) => {
                cleanup(&[&raw_tmp_path, &tmp_path]);
                return Err(size_limit_error("after decompression"));
            }
            Err(e) => {
                cleanup(&[&raw_tmp_path, &tmp_path]);
                if cancel.cancelled() { return Err(NET_CANCELLED.into()); }
                return Err(write_error("decompress downloaded world", e));
            }
        }
    } else {
        if let Err(e) = crate::rename_logged(std::path::Path::new(&raw_tmp_path), std::path::Path::new(&tmp_path)) {
            cleanup(&[&raw_tmp_path, &tmp_path]);
            return Err(format!("Rename failed: {e}"));
        }
    }

    if let Err(e) = crate::rename_logged(std::path::Path::new(&tmp_path), std::path::Path::new(&dest_path)) {
        cleanup(&[&tmp_path]);
        return Err(format!("Rename failed: {e}"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{check_download_magic, copy_capped, parse_world_list_response, sweep_download_temps};
    use std::io::Cursor;

    #[test]
    fn download_magic_accepts_worlds_and_rejects_text() {
        assert!(check_download_magic(&[0x1f, 0x8b, 8, 0]).is_ok());
        assert!(check_download_magic(b"PK\x03\x04").is_ok());
        assert!(check_download_magic(&[5, 0, 0, 0]).is_ok(), "raw eden header");
        assert!(check_download_magic(b"<!DO").is_err(), "html error page");
        assert!(check_download_magic(&[1, 2]).is_err(), "truncated");
    }

    #[test]
    fn sweep_download_temps_removes_only_download_tmp_files() {
        let dir = std::env::temp_dir().join(format!("vx_sweep_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let tmp = dir.join("w.eden.download.tmp");
        let other = dir.join("precious.eden");
        std::fs::write(&tmp, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        let log = dir.join("log.txt");
        std::fs::write(&log, format!("{}\n{}\n", tmp.display(), other.display())).unwrap();
        sweep_download_temps(&log, std::time::Duration::ZERO);
        assert!(!tmp.exists());
        assert!(other.exists(), "non-.download.tmp paths are never removed");
        assert!(!log.exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_world_list_response_pairs_eden_and_name_lines() {
        let text = "1690000001.eden\nFirst World.name\n1690000002.eden\nSecond World.name\n";
        let results = parse_world_list_response(text);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, "1690000001");
        assert_eq!(results[0].name, "First World");
        assert_eq!(results[0].timestamp, 1690000001);
        assert_eq!(results[1].id, "1690000002");
        assert_eq!(results[1].name, "Second World");
    }

    #[test]
    fn parse_world_list_response_resyncs_past_a_stray_blank_line() {
        let text = "1690000001.eden\n\nFirst World.name\n1690000002.eden\nSecond World.name\n";
        let results = parse_world_list_response(text);
        // The blank line desyncs the first pair (id line no longer immediately precedes its name
        // line), but the scan must still find the second, well-formed pair.
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].id, "1690000002");
    }

    #[test]
    fn parse_world_list_response_empty_body_yields_no_results() {
        assert!(parse_world_list_response("").is_empty());
    }

    #[test]
    fn isize_estimate_lifts_wrapped_trailer_past_compressed_len() {
        use super::isize_to_estimate;
        assert_eq!(isize_to_estimate(1000, 10), 1000);
        // 6 GiB world stored as 6 GiB mod 2^32 = 2 GiB, compressed to 5 GiB → lifts to 6 GiB.
        assert_eq!(isize_to_estimate(2 << 30, 5 << 30), 6 << 30);
        assert_eq!(isize_to_estimate(0, 100 << 30), 12 << 30);
    }

    #[test]
    fn copy_capped_accepts_input_at_the_limit() {
        let mut input = Cursor::new(vec![1, 2, 3, 4]);
        let mut output = Vec::new();
        assert!(copy_capped(&mut input, &mut output, 4).unwrap());
        assert_eq!(output, vec![1, 2, 3, 4]);
    }

    #[test]
    fn copy_capped_rejects_input_past_the_limit_without_writing_the_extra_byte() {
        let mut input = Cursor::new(vec![1, 2, 3, 4, 5]);
        let mut output = Vec::new();
        assert!(!copy_capped(&mut input, &mut output, 4).unwrap());
        assert_eq!(output, vec![1, 2, 3, 4]);
    }
}

/// Upload a world file + PNG preview to the Eden server. Generates a client-side UUID (matching
/// the format the iOS client's `UIDevice.identifierForVendor` produces) and POSTs the multipart
/// form to `?uuid=<uuid>` directly — no GET round-trip first. Confirmed against the real desktop
/// client's own traffic 2026-08-18: it also generates its own
/// UUID client-side rather than fetching one, and sends exactly two parts, `uploaded`/`uploaded2`
/// (field *names*, not filenames), no third `submit` field.
/// Progress events are emitted at most once per this many bytes, so a multi-GB upload doesn't
/// flood the IPC channel with tens of thousands of events (the bar can't show more than this).
const UPLOAD_PROGRESS_STEP: u64 = 1024 * 1024;

/// A temp file that deletes itself when dropped — used for the gzip staging file below, so an
/// aborted or failed upload doesn't leak a world-sized file into `$TMPDIR`.
struct TempFile(std::path::PathBuf);
impl Drop for TempFile {
    fn drop(&mut self) { let _ = fs::remove_file(&self.0); }
}

/// Gzip `src` into a fresh temp file, streaming through a fixed buffer (audit C4).
///
/// The server stores and delivers worlds as gzip. This used to be `fs::read` → (unzip into a
/// second `Vec`) → `GzEncoder::new(Vec::new(), Compression::best())` → `Part::bytes`, i.e. two to
/// three whole copies of the world resident before the first byte went out — 4–6 GB for a 2 GB
/// world. Compressing to a file instead costs a 64 KB buffer, and it is also what makes a *real*
/// `Content-Length` possible: a gzip stream's length isn't known until it's finished, and without
/// one the upload would have to fall back to chunked transfer encoding against a PHP endpoint that
/// has never been observed accepting it.
///
/// Returns `None` when the source is already gzip — that file is streamed directly, no temp.
/// `Compression::new(6)` rather than `best()`: about 1 % larger on voxel data and several times
/// faster (audit C4).
fn gzip_world_to_temp(src: &std::path::Path, cancel: &NetCancel) -> Result<Option<(TempFile, u64)>, String> {
    use flate2::{write::GzEncoder, Compression};

    let mut probe = [0u8; 4];
    {
        let mut f = fs::File::open(src).map_err(|e| format!("Cannot read world: {e}"))?;
        let mut read = 0usize;
        while read < 4 {
            match f.read(&mut probe[read..]) {
                Ok(0) => break,
                Ok(n) => read += n,
                Err(e) => return Err(format!("Cannot read world: {e}")),
            }
        }
        if probe[..2] == [0x1f, 0x8b] { return Ok(None); }
    }

    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp = TempFile(std::env::temp_dir().join(format!("vuencedit_upload_{}_{ts}.gz", std::process::id())));
    let out = fs::File::create(&temp.0).map_err(|e| format!("Cannot stage upload: {e}"))?;
    let mut enc = GzEncoder::new(std::io::BufWriter::new(out), Compression::new(6));

    if probe == [0x50, 0x4B, 0x03, 0x04] {
        // Zip container: stream the first entry straight into the encoder.
        let f = fs::File::open(src).map_err(|e| format!("Cannot read world: {e}"))?;
        let mut archive = zip::ZipArchive::new(std::io::BufReader::new(f))
            .map_err(|e| format!("Invalid zip: {e}"))?;
        let mut entry = archive.by_index(0).map_err(|e| format!("Zip entry: {e}"))?;
        std::io::copy(&mut CancelReader { inner: &mut entry, flag: cancel }, &mut enc)
            .map_err(|e| if cancel.cancelled() { NET_CANCELLED.to_string() } else { format!("Decompress zip: {e}") })?;
    } else {
        let f = fs::File::open(src).map_err(|e| format!("Cannot read world: {e}"))?;
        let mut r = CancelReader { inner: std::io::BufReader::with_capacity(256 * 1024, f), flag: cancel };
        std::io::copy(&mut r, &mut enc)
            .map_err(|e| if cancel.cancelled() { NET_CANCELLED.to_string() } else { format!("Gzip write: {e}") })?;
    }
    let mut w = enc.finish().map_err(|e| format!("Gzip finish: {e}"))?;
    w.flush().map_err(|e| format!("Gzip flush: {e}"))?;
    drop(w);

    let len = fs::metadata(&temp.0).map_err(|e| format!("Cannot stat upload: {e}"))?.len();
    Ok(Some((temp, len)))
}

/// Wrap `path` in a reqwest body that streams it from disk and emits truthful `upload-progress`
/// events as bytes leave (audit C4). Progress used to be a lie: exactly two events fired, 0 % at
/// the start and 100 % at the end, so a ten-minute upload showed a bar pinned at zero.
async fn upload_body_with_progress(
    app: tauri::AppHandle,
    path: std::path::PathBuf,
    total: u64,
) -> Result<reqwest::Body, String> {
    use futures_util::StreamExt;

    let file = tokio::fs::File::open(&path).await
        .map_err(|e| format!("Cannot read staged upload: {e}"))?;
    let reader = tokio_util::io::ReaderStream::with_capacity(file, 256 * 1024);
    let mut sent: u64 = 0;
    let mut last_emit: u64 = 0;
    let stream = reader.map(move |chunk| {
        if let Ok(b) = &chunk {
            sent += b.len() as u64;
            if sent - last_emit >= UPLOAD_PROGRESS_STEP {
                last_emit = sent;
                let _ = app.emit("upload-progress",
                    serde_json::json!({ "bytes_sent": sent.min(total), "total": total }));
            }
        }
        chunk
    });
    Ok(reqwest::Body::wrap_stream(stream))
}

#[tauri::command]
pub(crate) async fn upload_world(
    app: tauri::AppHandle,
    world_path: String,
    image_path: String,
    server: String,
    cancel: tauri::State<'_, NetCancel>,
) -> Result<String, String> {
    cancel.reset();
    let srv = get_server(&server)?;
    // The servers take `.eden` only; `.emod` upload (through an exporter) is the deferred 26.9.
    if crate::emod::is_emod_path(std::path::Path::new(&world_path)) {
        return Err("The world servers only accept .eden files. Use Save As to save a .eden copy and upload that \
                    (Emod can upload .emod worlds itself).".into());
    }
    let image_bytes = fs::read(&image_path).map_err(|e| format!("Cannot read image: {e}"))?;
    const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;
    if image_bytes.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "Preview image is {:.1} MB. The limit is 2 MB.",
            image_bytes.len() as f64 / 1_048_576.0
        ));
    }

    // Compress off the async runtime — this is minutes of CPU on a large world.
    let src = std::path::PathBuf::from(&world_path);
    let flag = NetCancel::clone(&cancel);
    let staged = tokio::task::spawn_blocking(move || gzip_world_to_temp(&src, &flag))
        .await
        .map_err(|e| format!("Compression task failed: {e}"))??;

    // `_keep` holds the temp alive (and deletes it) for the rest of this function.
    let (body_path, world_len, _keep) = match staged {
        Some((temp, len)) => (temp.0.clone(), len, Some(temp)),
        None => {
            // Already gzip — stream the user's file itself, no staging copy.
            let len = fs::metadata(&world_path)
                .map_err(|e| format!("Cannot read world: {e}"))?.len();
            (std::path::PathBuf::from(&world_path), len, None)
        }
    };

    let total = world_len + image_bytes.len() as u64;
    let _ = app.emit("upload-progress", serde_json::json!({ "bytes_sent": 0u64, "total": total }));

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(15))
        .read_timeout(std::time::Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?;

    // Generate a UUID-format identifier matching what the iOS Eden client sends
    // (UIDevice.identifierForVendor — format XXXXXXXX-XXXX-4XXX-8XXX-XXXXXXXXXXXX).
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as u64;
    let uuid = format!("{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}",
        ts as u32,
        (ts >> 32) as u16,
        (ts >> 16) as u16 & 0xFFF,
        0x8000u16 | ((ts >> 48) as u16 & 0x3FFF),
        ts & 0x0000_FFFF_FFFF_FFFF_u64);
    let post_url = format!("{}?uuid={}", srv.upload_url, uuid);

    // Field *names* must be "uploaded"/"uploaded2" — confirmed 2026-08-18 by capturing the real
    // desktop client's own upload traffic. The PHP endpoint keys
    // off the form field name (`$_FILES['uploaded']`), not the filename — the previous
    // "file.bin"/"image.bin" field names meant every VuencEdit-originated upload was silently going
    // to an empty $_FILES slot server-side despite the 200 OK response, since the server's success
    // reply doesn't depend on the file actually being found under the field it expected. Filenames
    // are literally "file.bin"/"image.bin" (not the source path's own name) to match the observed
    // request byte-for-byte; the server does not appear to use them for anything.
    //
    // ⚠️ `stream_with_length` (not `stream`) — with a length the part is sent with a real
    // `Content-Length` exactly as the byte-buffer version was; without one reqwest switches the
    // whole request to chunked transfer encoding, which this endpoint has never been observed
    // accepting.
    let world_body = upload_body_with_progress(app.clone(), body_path, total).await?;
    let form = reqwest::multipart::Form::new()
        .part("uploaded", reqwest::multipart::Part::stream_with_length(world_body, world_len)
            .file_name("file.bin")
            .mime_str("application/octet-stream").unwrap())
        .part("uploaded2", reqwest::multipart::Part::bytes(image_bytes)
            .file_name("image.bin")
            .mime_str("image/png").unwrap());

    let response = unless_cancelled(client.post(&post_url).multipart(form).send(), &cancel).await
        .ok_or_else(|| NET_CANCELLED.to_string())?
        .map_err(|e| format!("Upload failed: {e}"))?;

    let status = response.status();
    let body = String::from_utf8_lossy(&read_capped(response, 64 * 1024).await.unwrap_or_default()).into_owned();

    let _ = app.emit("upload-progress", serde_json::json!({ "bytes_sent": total, "total": total }));

    if !status.is_success() {
        return Err(format!("Server returned {status}: {body}"));
    }

    Ok(body)
}
