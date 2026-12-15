//! REST endpoints for the playlist + scheduler state. Read-only endpoints
//! always use GET. Mutation endpoints (POST /api/playlist/item, etc.) all
//! require a valid bootstrap_token in the `X-Bootstrap-Token` header.
//!
//! The actual scheduler logic (advancing the timeline, switching OBS sources,
//! inserting bumpers) is filled in by `playlist-interrupt-probe`. This file
//! only owns the persistence shape so the admin UI can wire up its forms
//! against a stable contract.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::extract::Query;
use axum::{
    extract::State,
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

use crate::{app_status::AppStatus, AppState};

/// Mutation guard. The engine listens on loopback, but a browser page from
/// ANY origin could still drive it (the CORS layer used to allow every
/// origin), so writes require the bootstrap token the UI already knows.
///
/// If no token has been issued yet (fresh install, before the first
/// bootstrap) there is nothing to protect and the UI must be able to
/// initialise, so we let it through.
fn require_token(state: &AppState, headers: &HeaderMap) -> Result<(), (StatusCode, String)> {
    let expected = match state.config.read().bootstrap_token.clone() {
        Some(t) if !t.is_empty() => t,
        _ => return Ok(()),
    };
    let provided = headers
        .get("X-Bootstrap-Token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if provided != expected {
        return Err((
            StatusCode::UNAUTHORIZED,
            "missing or invalid X-Bootstrap-Token".to_string(),
        ));
    }
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct UpsertItem {
    pub id: String,
    pub name: String,
    pub file_path: String,
    pub start_at_ms: i64,
    pub declared_duration_ms: u64,
    #[serde(default)]
    pub detected_duration_ms: Option<u64>,
    pub kind: crate::config::ProgramKind,
    #[serde(default)]
    pub notes: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct DeleteItem {
    pub id: String,
}

#[derive(Debug, Deserialize)]
pub struct EnableScheduler {
    pub enabled: bool,
}

pub async fn status(State(state): State<Arc<AppState>>) -> Json<Value> {
    let cfg = state.config.read().clone();
    let st = state.status.read().clone();
    Json(snapshot_value(&cfg, &st))
}

/// One canonical status shape shared by `GET /api/status` and the `/ws`
/// snapshot. The admin UI reads `scheduler` as the **runtime** scheduler
/// state (AppStatus) — a plain `merge_into_value` used to put the scheduler
/// *config* there instead, so every dashboard value came back empty/undefined.
fn snapshot_value(cfg: &crate::config::Config, st: &AppStatus) -> Value {
    json!({
        "kind": "snapshot",
        // Runtime scheduler state (what the UI renders).
        "scheduler": st,
        // Scheduler settings (lead-in / clock offset / missing-file policy).
        "scheduler_cfg": cfg.scheduler,
        "obs_ws": cfg.obs_ws,
        "target_input": cfg.target_input,
        "bootstrap_token": cfg.bootstrap_token,
        "clock": cfg.clock,
        "time_sync": cfg.time_sync,
        "ntp": {
            "offset_ms": st.ntp_offset_ms,
            "server": st.ntp_server,
            "synced_at": st.ntp_synced_at,
            "error": st.ntp_error,
        },
        "playlist_size": cfg.playlist.items.len(),
        "bumpers_size": cfg.playlist.bumpers.len(),
    })
}

pub async fn get_playlist(State(state): State<Arc<AppState>>) -> Json<Value> {
    let cfg = state.config.read();
    Json(json!({
        "items": cfg.playlist.items,
        "bumpers": cfg.playlist.bumpers,
    }))
}

pub async fn upsert_item(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(item): Json<UpsertItem>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    let entry = crate::config::ProgramEntry {
        id: item.id.clone(),
        name: item.name,
        file_path: item.file_path,
        start_at_ms: item.start_at_ms,
        declared_duration_ms: item.declared_duration_ms,
        detected_duration_ms: item.detected_duration_ms,
        kind: item.kind,
        notes: item.notes,
    };
    {
        let mut cfg = state.config.write();
        if let Some(existing) = cfg.playlist.items.iter_mut().find(|p| p.id == entry.id) {
            *existing = entry.clone();
        } else {
            cfg.playlist.items.push(entry.clone());
        }
        cfg.playlist.items.sort_by_key(|p| p.start_at_ms);
    }
    let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
    persist(state.config.clone()).await?;
    Ok(Json(json!({"ok": true, "id": entry.id})))
}

pub async fn delete_item(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<DeleteItem>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    {
        let mut cfg = state.config.write();
        cfg.playlist.items.retain(|p| p.id != payload.id);
        cfg.playlist
            .bumpers
            .retain(|b| b.target_program_id != payload.id && b.content.id != payload.id);
    }
    let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
    persist(state.config.clone()).await?;
    maintain_media(&state).await;
    Ok(Json(json!({"ok": true})))
}

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    #[serde(default)]
    pub path: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct StatPayload {
    #[serde(default)]
    pub paths: Vec<String>,
}

#[derive(Debug, Deserialize)]
pub struct ReorderPayload {
    /// Program ids in the order they should air. Unknown ids keep their
    /// relative position at the end.
    pub ids: Vec<String>,
    /// Absolute start (epoch ms) for the first row. Omit to keep the current
    /// first row's start time.
    #[serde(default)]
    pub base_start_ms: Option<i64>,
    /// Re-base the whole list on "now" instead — this is what makes the
    /// schedule 顺延 / 提前 when the operator arms it earlier or later than
    /// the planned 开播时间.
    #[serde(default)]
    pub from_now: bool,
    /// Only re-lay the list from this row onward; everything before it keeps
    /// its existing start time. Drag-and-drop needs this: re-timing rows that
    /// already aired would rewrite the as-run log and confuse the scheduler.
    #[serde(default)]
    pub from_id: Option<String>,
}

/// Re-sequence the playlist: reorder rows and lay them back-to-back so there
/// are no gaps or overlaps (which is what made rows air out of order).
pub async fn reorder(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<ReorderPayload>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    let (items, ends_at) = {
        let mut cfg = state.config.write();
        let rank: std::collections::HashMap<String, usize> = payload
            .ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let max_rank = rank.len();
        cfg.playlist
            .items
            .sort_by_key(|p| rank.get(&p.id).copied().unwrap_or(max_rank));

        // Anything before `from_id` already aired (or is on air) and keeps its
        // slot; only the pending tail gets re-laid so no gap is left behind.
        let start_idx = payload
            .from_id
            .as_deref()
            .and_then(|id| cfg.playlist.items.iter().position(|p| p.id == id))
            .unwrap_or(0);

        let first_start = cfg
            .playlist
            .items
            .get(start_idx)
            .map(|p| p.start_at_ms)
            .or_else(|| cfg.playlist.items.first().map(|p| p.start_at_ms))
            .unwrap_or_else(chrono_now_ms);

        // Lay out back-to-back from the chosen base.
        let base = if payload.from_now {
            chrono_now_ms() + 1_000
        } else {
            payload.base_start_ms.unwrap_or(first_start)
        };
        crate::playlist::resequence_from(&mut cfg.playlist.items, start_idx, base);
        let ends_at = cfg
            .playlist
            .items
            .last()
            .map(|p| crate::playlist::end_at_ms(p))
            .unwrap_or(base);
        (cfg.playlist.items.len(), ends_at)
    };
    let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
    persist(state.config.clone()).await?;
    Ok(Json(
        json!({"ok": true, "items": items, "ends_at_ms": ends_at}),
    ))
}

/// Arm the scheduler AND re-base the list on the moment the operator actually
/// pressed the button (顺延 / 提前 vs. the planned 开播时间).
pub async fn start_scheduler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<ReorderPayload>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    {
        let mut cfg = state.config.write();
        let rank: std::collections::HashMap<String, usize> = payload
            .ids
            .iter()
            .enumerate()
            .map(|(i, id)| (id.clone(), i))
            .collect();
        let max_rank = rank.len();
        if !rank.is_empty() {
            cfg.playlist
                .items
                .sort_by_key(|p| rank.get(&p.id).copied().unwrap_or(max_rank));
        }
        let mut cursor = payload
            .base_start_ms
            .filter(|v| *v > 0)
            .unwrap_or_else(|| chrono_now_ms() + 1_000);
        for p in cfg.playlist.items.iter_mut() {
            p.start_at_ms = cursor;
            let dur = p
                .detected_duration_ms
                .filter(|d| *d > 0)
                .unwrap_or(p.declared_duration_ms);
            cursor = cursor.saturating_add(dur.max(1) as i64);
        }
        cfg.scheduler.enabled = true;
    }
    let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
    let _ = state.notify.send(crate::NotifyKind::SchedulerStateChanged);
    persist(state.config.clone()).await?;
    Ok(Json(json!({"ok": true, "enabled": true})))
}

/// Media / image extensions offered by the file browser.
const MEDIA_EXT: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "ts", "mxf", "mpg", "mpeg", "flv", "wmv", "webm", "m4v", "mp3",
    "wav", "aac", "flac",
];
const IMAGE_EXT: &[&str] = &["png", "jpg", "jpeg", "bmp", "gif", "webp"];

/// Browse the *engine machine's* filesystem for media files.
///
/// A browser file picker only ever yields a bare file name — it never exposes
/// the absolute path — so joining it with a hand-typed folder produced paths
/// the engine could not open, and every imported row showed up as 异常. This
/// lets the operator pick the file through the engine, which knows the real
/// path.
pub async fn browse(Query(q): Query<BrowseQuery>) -> Json<Value> {
    let raw = q.path.clone().unwrap_or_default();

    // No path yet -> offer the entry points (drive letters on Windows).
    if raw.trim().is_empty() {
        let mut roots: Vec<Value> = Vec::new();
        if cfg!(windows) {
            for c in 'C'..='Z' {
                let p = format!("{c}:\\");
                if std::path::Path::new(&p).exists() {
                    roots.push(json!({ "name": p, "path": p }));
                }
            }
        } else {
            roots.push(json!({ "name": "/", "path": "/" }));
            if let Some(home) = dirs::home_dir() {
                let s = home.display().to_string();
                roots.push(json!({ "name": s.clone(), "path": s }));
            }
        }
        return Json(json!({ "path": "", "parent": Value::Null, "dirs": roots, "files": [] }));
    }

    let dir = std::path::PathBuf::from(&raw);
    if !dir.is_dir() {
        return Json(json!({
            "path": raw, "parent": Value::Null, "dirs": [], "files": [],
            "error": "不是有效目录"
        }));
    }

    let mut dirs: Vec<Value> = Vec::new();
    let mut files: Vec<Value> = Vec::new();
    if let Ok(rd) = std::fs::read_dir(&dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let Ok(md) = entry.metadata() else { continue };
            if md.is_dir() {
                dirs.push(json!({ "name": name, "path": p.display().to_string() }));
                continue;
            }
            let ext = p
                .extension()
                .and_then(|s| s.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            if MEDIA_EXT.contains(&ext.as_str()) || IMAGE_EXT.contains(&ext.as_str()) {
                files.push(json!({
                    "name": name,
                    "path": p.display().to_string(),
                    "size": md.len()
                }));
            }
        }
    }
    let by_name = |a: &Value, b: &Value| {
        a["name"]
            .as_str()
            .unwrap_or("")
            .cmp(b["name"].as_str().unwrap_or(""))
    };
    dirs.sort_by(by_name);
    files.sort_by(by_name);

    Json(json!({
        "path": dir.display().to_string(),
        "parent": dir.parent().map(|p| p.display().to_string()),
        "dirs": dirs,
        "files": files,
    }))
}

/// Check whether a set of paths exists on the engine machine. Used before
/// importing browser-picked files so we never create rows that are 异常.
pub async fn stat_paths(Json(payload): Json<StatPayload>) -> Json<Value> {
    let mut existing: Vec<String> = Vec::new();
    let mut missing: Vec<String> = Vec::new();
    for p in payload.paths {
        if !p.trim().is_empty() && std::path::Path::new(&p).exists() {
            existing.push(p);
        } else {
            missing.push(p);
        }
    }
    Json(json!({ "existing": existing, "missing": missing }))
}

/// Accept a media file picked in the browser and store it next to the config.
///
/// A browser file picker never reveals an absolute path, and asking the
/// operator to type the containing folder produced paths the engine could not
/// open — rows showed up as 异常 and nothing played. Uploading gives us a path
/// we know exists, so "pick files" really is all the operator has to do.
pub async fn upload_media(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;

    let raw = headers
        .get("X-File-Name")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let decoded = percent_decode(&raw);
    // Never trust a client-supplied path: keep only the file name.
    let file_name = std::path::Path::new(&decoded)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    if file_name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "缺少文件名 (X-File-Name)".into()));
    }

    // Only media / image types: this folder is played back by OBS, so keep
    // stray files (and accidental uploads) out of it.
    let ext = std::path::Path::new(&file_name)
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if !(MEDIA_EXT.contains(&ext.as_str()) || IMAGE_EXT.contains(&ext.as_str())) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("不支持的文件类型：{ext}（仅支持视频/图片/音频）"),
        ));
    }

    // The whole body is buffered in memory, so cap it. 4 GiB is far beyond any
    // sane single programme file and still generous for long-form broadcast.
    const MAX_UPLOAD_BYTES: usize = 4 * 1024 * 1024 * 1024;
    if body.len() > MAX_UPLOAD_BYTES {
        return Err((StatusCode::PAYLOAD_TOO_LARGE, "文件过大（上限 4GB）".into()));
    }

    let dir = media_dir();
    let size = body.len();
    // The engine runs on two tokio worker threads. A synchronous write of a
    // multi-hundred-MB file used to occupy one of them for seconds, starving
    // both the 50ms scheduler tick and the obs-ws socket task — the broadcast
    // froze for as long as the upload took.
    let dir_for_write = dir.clone();
    let file_name_for_write = file_name.clone();
    let (target, reused) = tokio::task::spawn_blocking(move || {
        store_uploaded(&dir_for_write, &file_name_for_write, &body)
    })
    .await
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("写入文件任务失败: {e}"),
        )
    })?
    .map_err(|e| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("写入文件失败: {e}"),
        )
    })?;
    let path_str = target.display().to_string();

    if reused {
        info!("reused existing uploaded media at {}", path_str);
    } else {
        info!("stored uploaded media at {}", path_str);
    }
    Ok(Json(json!({
        "ok": true,
        "path": path_str,
        "name": file_name,
        "size": size,
        "reused": reused,
    })))
}

/// Imported media lives in `<config dir>/media`.
fn media_dir() -> std::path::PathBuf {
    let base = crate::config_path();
    let parent = base
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    parent.join("media")
}

/// Avoid clobbering an existing file: `name.mp4` -> `name-1.mp4`.
fn unique_path(p: std::path::PathBuf) -> std::path::PathBuf {
    if !p.exists() {
        return p;
    }
    let parent = p.parent().map(|x| x.to_path_buf()).unwrap_or_default();
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    let ext = p
        .extension()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    for i in 1..999 {
        let name = if ext.is_empty() {
            format!("{stem}-{i}")
        } else {
            format!("{stem}-{i}.{ext}")
        };
        let cand = parent.join(name);
        if !cand.exists() {
            return cand;
        }
    }
    p
}

/// Store an uploaded file into `dir`, reusing an identical existing copy.
///
/// Repeated imports of the same source file (the same programme re-added, or
/// a browser upload retried) used to write a fresh full-size copy every time
/// (`clip.mp4`, `clip-1.mp4`, `clip-2.mp4`, …) into the media folder. The
/// folder is only a cache for browser uploads — if a byte-identical file is
/// already there, return its path instead of duplicating it on disk.
fn store_uploaded(dir: &Path, file_name: &str, body: &[u8]) -> std::io::Result<(PathBuf, bool)> {
    std::fs::create_dir_all(dir)?;
    let size = body.len() as u64;
    let mut same_size: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if meta.is_file() && meta.len() == size {
                same_size.push(path);
            }
        }
    }
    if !same_size.is_empty() {
        // Same length is cheap to filter; only then hash the candidates.
        let incoming = sha256_bytes(body);
        for candidate in same_size {
            if sha256_file(&candidate)
                .map(|hash| hash == incoming)
                .unwrap_or(false)
            {
                return Ok((candidate, true));
            }
        }
    }
    let target = unique_path(dir.join(file_name));
    std::fs::write(&target, body)?;
    Ok((target, false))
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn sha256_file(path: &Path) -> std::io::Result<[u8; 32]> {
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher.finalize().into())
}

/* ----------------------- uploaded-media housekeeping --------------------- */

/// Keep freshly-written files for this long before garbage collecting them:
/// an upload response reaches the browser a moment before the follow-up
/// `POST /api/playlist/item` references it, and cleanup must not race that.
const MEDIA_GC_GRACE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MediaCleanupStats {
    pub removed_files: usize,
    pub freed_bytes: u64,
    pub repointed_refs: usize,
    pub config_changed: bool,
}

struct MediaFile {
    path: PathBuf,
    /// Canonical path, used as the identity when matching playlist refs.
    key: PathBuf,
    size: u64,
    modified: Option<std::time::SystemTime>,
}

struct ScannedMedia {
    files: Vec<MediaFile>,
    /// Canonical key of a duplicate copy -> path string of the kept copy.
    replacements: HashMap<PathBuf, String>,
}

fn canonical_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// `clip-1.mp4` / `clip-2.mp4` were created by `unique_path`; prefer the
/// plain original name as the copy we keep when merging identical files.
fn looks_dedup_suffixed(path: &Path) -> bool {
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return false;
    };
    let Some(idx) = stem.rfind('-') else {
        return false;
    };
    let tail = &stem[idx + 1..];
    !tail.is_empty() && tail.chars().all(|c| c.is_ascii_digit())
}

fn scan_media(dir: &Path) -> ScannedMedia {
    let mut files: Vec<MediaFile> = Vec::new();
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            files.push(MediaFile {
                key: canonical_key(&path),
                path,
                size: meta.len(),
                modified: meta.modified().ok(),
            });
        }
    }

    let mut replacements: HashMap<PathBuf, String> = HashMap::new();
    // Identical copies always share a byte size, so only same-size groups
    // need hashing; a library with no duplicates costs just a read_dir.
    let mut by_size: HashMap<u64, Vec<usize>> = HashMap::new();
    for (i, file) in files.iter().enumerate() {
        by_size.entry(file.size).or_default().push(i);
    }
    for indices in by_size.values() {
        if indices.len() < 2 {
            continue;
        }
        let mut by_hash: HashMap<[u8; 32], Vec<usize>> = HashMap::new();
        for &i in indices {
            if let Ok(hash) = sha256_file(&files[i].path) {
                by_hash.entry(hash).or_default().push(i);
            }
        }
        for group in by_hash.values() {
            if group.len() < 2 {
                continue;
            }
            let mut ranked = group.clone();
            ranked.sort_by(|&a, &b| {
                let name_len = |i: usize| {
                    files[i]
                        .path
                        .file_name()
                        .map(|n| n.to_string_lossy().chars().count())
                        .unwrap_or(0)
                };
                looks_dedup_suffixed(&files[a].path)
                    .cmp(&looks_dedup_suffixed(&files[b].path))
                    .then_with(|| name_len(a).cmp(&name_len(b)))
                    .then_with(|| files[a].path.cmp(&files[b].path))
            });
            let keep = files[ranked[0]].path.to_string_lossy().to_string();
            for &i in &ranked[1..] {
                replacements.insert(files[i].key.clone(), keep.clone());
            }
        }
    }
    ScannedMedia {
        files,
        replacements,
    }
}

fn replace_path(replacements: &HashMap<PathBuf, String>, raw: &str) -> Option<String> {
    let key = canonical_key(Path::new(raw));
    replacements.get(&key).cloned()
}

fn apply_replacements_to_items(
    replacements: &HashMap<PathBuf, String>,
    items: &mut [crate::config::ProgramEntry],
) -> usize {
    let mut repointed = 0usize;
    for item in items.iter_mut() {
        if let Some(new_path) = replace_path(replacements, &item.file_path) {
            if new_path != item.file_path {
                item.file_path = new_path;
                repointed += 1;
            }
        }
    }
    repointed
}

fn apply_replacements_to_cfg(
    replacements: &HashMap<PathBuf, String>,
    cfg: &mut crate::config::Config,
) -> usize {
    let mut repointed = apply_replacements_to_items(replacements, &mut cfg.playlist.items);
    for bumper in cfg.playlist.bumpers.iter_mut() {
        let content = &mut bumper.content;
        if let Some(new_path) = replace_path(replacements, &content.file_path) {
            if new_path != content.file_path {
                content.file_path = new_path;
                repointed += 1;
            }
        }
    }
    repointed
}

fn collect_cfg_refs(cfg: &crate::config::Config) -> Vec<String> {
    let mut refs: Vec<String> = Vec::with_capacity(cfg.playlist.items.len() * 2);
    refs.extend(cfg.playlist.items.iter().map(|p| p.file_path.clone()));
    refs.extend(
        cfg.playlist
            .bumpers
            .iter()
            .map(|b| b.content.file_path.clone()),
    );
    refs
}

/// Remove unreferenced files from `dir`, skipping anything modified within
/// `grace` of `now`. Returns (removed_count, freed_bytes).
fn prune_unreferenced(
    files: &[MediaFile],
    referenced: &HashSet<PathBuf>,
    now: std::time::SystemTime,
    grace: std::time::Duration,
) -> (usize, u64) {
    let mut removed = 0usize;
    let mut freed = 0u64;
    for file in files {
        if referenced.contains(&file.key) {
            continue;
        }
        if let Some(modified) = file.modified {
            if now
                .duration_since(modified)
                .map(|age| age < grace)
                .unwrap_or(false)
            {
                continue;
            }
        }
        match std::fs::remove_file(&file.path) {
            Ok(()) => {
                removed += 1;
                freed += file.size;
            }
            Err(e) => {
                warn!(
                    error = %e,
                    path = %file.path.display(),
                    "media cleanup: could not remove unused file"
                );
            }
        }
    }
    (removed, freed)
}

/// Remove duplicates and orphans from the plugin's media folder.
///
/// Uploaded files are copied into `media/` because a browser file picker
/// cannot reveal the source path. That folder is a cache, not an archive:
/// identical copies are merged onto one file (repointing playlist, bumpers
/// and saved presets) and files nothing references are deleted. Repeatedly
/// adding the same programme therefore stops multiplying full-size copies.
pub fn maintain_media_blocking(
    config: &Arc<parking_lot::RwLock<crate::config::Config>>,
) -> MediaCleanupStats {
    let dir = media_dir();
    let scanned = scan_media(&dir);
    let mut stats = MediaCleanupStats::default();
    if scanned.files.is_empty() {
        return stats;
    }

    // Saved presets carry their own references: rewrite them onto the kept
    // copy first, or their paths would dangle once the duplicate is removed.
    let mut preset_refs: Vec<String> = Vec::new();
    for (path, preset) in crate::presets::load_all_with_paths() {
        let mut updated = preset.clone();
        let mut repointed = apply_replacements_to_items(&scanned.replacements, &mut updated.items);
        for bumper in updated.bumpers.iter_mut() {
            if let Some(new_path) = replace_path(&scanned.replacements, &bumper.content.file_path) {
                if new_path != bumper.content.file_path {
                    bumper.content.file_path = new_path;
                    repointed += 1;
                }
            }
        }
        let effective = if repointed > 0 {
            match crate::presets::save_at(&path, &updated) {
                Ok(()) => {
                    stats.repointed_refs += repointed;
                    updated
                }
                Err(e) => {
                    warn!(
                        error = %e,
                        "media cleanup: could not update preset {}; keeping its file references",
                        path.display()
                    );
                    preset
                }
            }
        } else {
            preset
        };
        preset_refs.extend(effective.items.iter().map(|p| p.file_path.clone()));
        preset_refs.extend(
            effective
                .bumpers
                .iter()
                .map(|b| b.content.file_path.clone()),
        );
    }

    // Point the live playlist at the kept copies; persist only if changed.
    let mut live_refs: Vec<String>;
    {
        let mut cfg = config.write();
        let repointed = apply_replacements_to_cfg(&scanned.replacements, &mut cfg);
        live_refs = collect_cfg_refs(&cfg);
        if repointed > 0 {
            stats.repointed_refs += repointed;
            stats.config_changed = true;
            if let Err(e) = cfg.save_atomic(&crate::config_path()) {
                warn!(error = %e, "media cleanup: could not persist repointed playlist");
            }
        }
    }

    let mut referenced: HashSet<PathBuf> = HashSet::new();
    for raw in live_refs.drain(..).chain(preset_refs) {
        referenced.insert(canonical_key(Path::new(&raw)));
    }
    let (removed, freed) = prune_unreferenced(
        &scanned.files,
        &referenced,
        std::time::SystemTime::now(),
        MEDIA_GC_GRACE,
    );
    stats.removed_files = removed;
    stats.freed_bytes = freed;
    stats
}

/// Run the media folder housekeeping off the async workers. Best-effort:
/// failures are logged, never surfaced as a failed playlist mutation.
async fn maintain_media(state: &Arc<AppState>) {
    let config = state.config.clone();
    match tokio::task::spawn_blocking(move || maintain_media_blocking(&config)).await {
        Ok(stats) => {
            if stats.config_changed {
                let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
            }
            if stats.removed_files > 0 || stats.repointed_refs > 0 {
                info!(
                    "media cleanup: removed {} unused file(s), freed {:.1} MB, merged {} duplicate reference(s)",
                    stats.removed_files,
                    stats.freed_bytes as f64 / (1024.0 * 1024.0),
                    stats.repointed_refs
                );
            }
        }
        Err(e) => warn!(error = %e, "media cleanup task failed"),
    }
}

/// Minimal percent-decoding for the `X-File-Name` header (file names can be
/// non-ASCII and cannot be sent raw in a header).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex_val(b[i + 1]), hex_val(b[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// List OBS inputs so the admin can pick the real Media Source name.
pub async fn obs_inputs(State(state): State<Arc<AppState>>) -> Json<Value> {
    let handle = state.obs_client.lock().clone();
    let Some(h) = handle else {
        return Json(json!({"inputs": [], "error": "OBS 未连接"}));
    };
    let Some(client) = h.current() else {
        return Json(json!({"inputs": [], "error": "OBS 未连接"}));
    };
    match client.get_input_list().await {
        Ok(list) => Json(json!({"inputs": list})),
        Err(e) => Json(json!({"inputs": [], "error": e.to_string()})),
    }
}

/// Report rows whose media file is missing/blank so the admin can flag them
/// as 异常 before they are supposed to air.
pub async fn verify(State(state): State<Arc<AppState>>) -> Json<Value> {
    let cfg = state.config.read();
    let missing: Vec<String> = cfg
        .playlist
        .items
        .iter()
        .filter(|p| p.file_path.trim().is_empty() || !std::path::Path::new(&p.file_path).exists())
        .map(|p| p.id.clone())
        .collect();
    Json(json!({"missing": missing}))
}

fn chrono_now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[derive(Debug, Deserialize)]
pub struct PausePayload {
    pub paused: bool,
}

/// Pause / resume the transport. This handler only enqueues the command — the
/// scheduler loop owns the state machine and does the real work on its next
/// tick, which is why the button feels instant and can't race a switch.
pub async fn pause_scheduler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<PausePayload>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    if !state.config.read().scheduler.enabled {
        return Err((
            StatusCode::CONFLICT,
            "播出未启用：请先点「启用自动播出」".to_string(),
        ));
    }
    state.control.lock().push_back(if payload.paused {
        crate::ControlCommand::Pause
    } else {
        crate::ControlCommand::Resume
    });
    Ok(Json(json!({"ok": true, "paused": payload.paused})))
}

/// Cut to the next programme immediately, discarding the rest of this one.
pub async fn skip_to_next(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    if !state.config.read().scheduler.enabled {
        return Err((StatusCode::CONFLICT, "播出未启用：无法跳档".to_string()));
    }
    state.control.lock().push_back(crate::ControlCommand::Next);
    Ok(Json(json!({"ok": true})))
}

/// Re-read `config.json` from disk and re-anchor the timeline onto now. Unlike
/// a plain UI refresh this also picks up edits made outside the panel.
pub async fn reload_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    state
        .control
        .lock()
        .push_back(crate::ControlCommand::Reload);
    Ok(Json(json!({"ok": true})))
}

/* ------------------------------- presets -------------------------------- */

#[derive(Debug, Deserialize)]
pub struct PresetName {
    pub name: String,
}

#[derive(Debug, Deserialize)]
pub struct SavePresetPayload {
    pub name: String,
    /// Also store lead-in / clock / 报时器 settings with the playlist.
    #[serde(default)]
    pub include_settings: bool,
}

/// What presets exist (for the picker).
pub async fn list_presets(State(_state): State<Arc<AppState>>) -> Json<Value> {
    Json(json!({ "presets": crate::presets::list() }))
}

/// One preset, in full — this is what "导出文件" downloads.
pub async fn get_preset(
    State(_state): State<Arc<AppState>>,
    Query(q): Query<PresetName>,
) -> Result<Json<Value>, (StatusCode, String)> {
    match crate::presets::load(&q.name) {
        Ok(p) => serde_json::to_value(p)
            .map(Json)
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}"))),
        Err(e) => Err((StatusCode::NOT_FOUND, format!("{e:#}"))),
    }
}

/// Save the current playlist as a preset. Re-using a name overwrites it, which
/// is what "保存" means once you have edited a preset's schedule.
pub async fn save_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<SavePresetPayload>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    let name = payload.name.trim().to_string();
    if name.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "请给预设起个名字".to_string()));
    }
    let preset = {
        let cfg = state.config.read();
        crate::presets::from_config(&cfg, &name, payload.include_settings)
    };
    let items = preset.items.len();
    let path = crate::presets::save(&preset)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    info!(
        "preset saved: {} ({} items) -> {}",
        name,
        items,
        path.display()
    );
    Ok(Json(json!({ "ok": true, "name": name, "items": items })))
}

/// Load a preset over the current playlist. Replace, never merge.
pub async fn load_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<PresetName>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    let preset = crate::presets::load(&payload.name)
        .map_err(|e| (StatusCode::NOT_FOUND, format!("{e:#}")))?;
    let items = apply_preset(&state, preset);
    let _ = state.notify.send(crate::NotifyKind::PlaylistChanged);
    persist(state.config.clone()).await?;
    maintain_media(&state).await;
    info!("preset loaded: {} ({} items)", payload.name, items);
    Ok(Json(
        json!({ "ok": true, "name": payload.name, "items": items }),
    ))
}

/// Take a preset that was read from a file the operator picked.
pub async fn import_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(preset): Json<crate::presets::Preset>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    if preset.kind != crate::presets::KIND {
        return Err((
            StatusCode::BAD_REQUEST,
            "这不是本插件的预设文件（可以在「导出文件」里看看正确格式）".to_string(),
        ));
    }
    if preset.name.trim().is_empty() {
        return Err((StatusCode::BAD_REQUEST, "预设文件缺少名称".to_string()));
    }
    let items = preset.items.len();
    crate::presets::save(&preset)
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("{e:#}")))?;
    Ok(Json(
        json!({ "ok": true, "name": preset.name, "items": items }),
    ))
}

pub async fn delete_preset(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<PresetName>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    crate::presets::delete(&payload.name).map_err(|e| (StatusCode::NOT_FOUND, format!("{e:#}")))?;
    maintain_media(&state).await;
    Ok(Json(json!({ "ok": true })))
}

/// Swap the playlist for the preset's. Deliberately a replace: the whole point
/// of a preset is to reproduce a known schedule exactly, and the UI says the
/// current rows will be cleared first.
fn apply_preset(state: &AppState, preset: crate::presets::Preset) -> usize {
    let mut cfg = state.config.write();
    cfg.playlist.items = preset.items;
    cfg.playlist.bumpers = preset.bumpers;
    if let Some(s) = preset.scheduler {
        // Keep whatever arm state the channel is in: loading a schedule should
        // not silently start or stop the broadcast.
        let enabled = cfg.scheduler.enabled;
        cfg.scheduler = s;
        cfg.scheduler.enabled = enabled;
    }
    if let Some(c) = preset.clock {
        cfg.clock = c;
    }
    cfg.playlist.items.len()
}

/// Ask the time servers *now* instead of waiting for the next interval — the
/// button behind "立即授时" in the admin panel.
pub async fn sync_time(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    let servers = state.config.read().time_sync.servers.clone();
    match crate::ntp::sync(&servers).await {
        Ok((server, offset_ms)) => {
            crate::ntp::apply_offset(&state, &server, offset_ms);
            Ok(Json(json!({
                "ok": true,
                "server": server,
                "offset_ms": offset_ms,
            })))
        }
        // 502: we reached the internet-facing part and it said no.
        Err(e) => Err((StatusCode::BAD_GATEWAY, format!("授时失败：{e}"))),
    }
}

pub async fn enable_scheduler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(payload): Json<EnableScheduler>,
) -> Result<Json<Value>, (StatusCode, String)> {
    require_token(&state, &headers)?;
    {
        let mut cfg = state.config.write();
        cfg.scheduler.enabled = payload.enabled;
    }
    let _ = state.notify.send(crate::NotifyKind::SchedulerStateChanged);
    persist(state.config.clone()).await?;
    Ok(Json(json!({"ok": true, "enabled": payload.enabled})))
}

async fn persist(
    config: Arc<parking_lot::RwLock<crate::config::Config>>,
) -> Result<(), (StatusCode, String)> {
    let cfg_clone = config.read().clone();
    let path = crate::config_path();
    tokio::task::spawn_blocking(move || cfg_clone.save_atomic(&path))
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("join: {e}")))?
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, format!("save: {e}")))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "tvbs-media-test-{}-{}-{}",
                std::process::id(),
                tag,
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&path).unwrap();
            TempDir(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn program(id: &str, path: &Path) -> crate::config::ProgramEntry {
        crate::config::ProgramEntry {
            id: id.to_string(),
            name: id.to_string(),
            file_path: path.to_string_lossy().to_string(),
            start_at_ms: 0,
            declared_duration_ms: 1_000,
            detected_duration_ms: None,
            kind: crate::config::ProgramKind::Primary,
            notes: None,
        }
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().to_string())
            .collect();
        names.sort();
        names
    }

    #[test]
    fn duplicate_upload_reuses_existing_copy() {
        let dir = TempDir::new("dedupe");
        let (first, reused) = store_uploaded(dir.path(), "clip.mp4", b"same-bytes").unwrap();
        assert!(!reused);
        assert_eq!(first, dir.path().join("clip.mp4"));

        let (again, reused) = store_uploaded(dir.path(), "clip.mp4", b"same-bytes").unwrap();
        assert!(reused);
        assert_eq!(again, first);
        assert_eq!(file_names(dir.path()), vec!["clip.mp4"]);

        // Same bytes under another name is still the same programme file.
        let (renamed, reused) =
            store_uploaded(dir.path(), "other-name.mp4", b"same-bytes").unwrap();
        assert!(reused);
        assert_eq!(renamed, first);
        assert_eq!(file_names(dir.path()), vec!["clip.mp4"]);
    }

    #[test]
    fn same_name_different_content_keeps_separate_copy() {
        let dir = TempDir::new("unique");
        // Same byte length on purpose: dedupe must compare content, not size.
        let (first, _) = store_uploaded(dir.path(), "clip.mp4", b"one").unwrap();
        let (second, reused) = store_uploaded(dir.path(), "clip.mp4", b"two").unwrap();
        assert!(!reused);
        assert_ne!(first, second);
        assert!(second.ends_with("clip-1.mp4"));
        assert_eq!(std::fs::read(&first).unwrap(), b"one");
        assert_eq!(std::fs::read(&second).unwrap(), b"two");

        let (third, reused) = store_uploaded(dir.path(), "clip.mp4", b"six").unwrap();
        assert!(!reused);
        assert!(third.ends_with("clip-2.mp4"));
    }

    #[test]
    fn cleanup_merges_duplicates_and_removes_unreferenced() {
        let dir = TempDir::new("cleanup");
        let keep = dir.path().join("episode.mp4");
        let dup = dir.path().join("episode-1.mp4");
        let other = dir.path().join("other.mp4");
        let orphan = dir.path().join("orphan.mp4");
        std::fs::write(&keep, b"episode-bytes").unwrap();
        std::fs::write(&dup, b"episode-bytes").unwrap();
        std::fs::write(&other, b"other").unwrap();
        std::fs::write(&orphan, b"orphan").unwrap();

        let scanned = scan_media(dir.path());
        assert_eq!(
            scanned.replacements.get(&canonical_key(&dup)),
            Some(&keep.to_string_lossy().to_string())
        );

        let mut cfg = crate::config::Config::default();
        cfg.playlist.items.push(program("a", &dup));
        cfg.playlist.items.push(program("b", &other));
        cfg.playlist.bumpers.push(crate::config::BumperEntry {
            id: "b1".to_string(),
            target_program_id: "a".to_string(),
            at_into_program_ms: 0,
            content: program("bumper", &dup),
        });
        let repointed = apply_replacements_to_cfg(&scanned.replacements, &mut cfg);
        assert_eq!(repointed, 2);
        assert_eq!(cfg.playlist.items[0].file_path, keep.to_string_lossy());
        assert_eq!(cfg.playlist.items[1].file_path, other.to_string_lossy());
        assert_eq!(
            cfg.playlist.bumpers[0].content.file_path,
            keep.to_string_lossy()
        );

        let referenced: HashSet<PathBuf> = collect_cfg_refs(&cfg)
            .iter()
            .map(|p| canonical_key(Path::new(p)))
            .collect();
        let future = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        let (removed, freed) = prune_unreferenced(
            &scanned.files,
            &referenced,
            future,
            std::time::Duration::ZERO,
        );
        // Both the now-duplicate copy and the unreferenced orphan go away.
        assert_eq!(removed, 2);
        assert_eq!(freed, (b"episode-bytes".len() + b"orphan".len()) as u64);
        assert_eq!(file_names(dir.path()), vec!["episode.mp4", "other.mp4"]);
    }

    #[test]
    fn cleanup_keeps_recent_uploads_during_grace_period() {
        let dir = TempDir::new("grace");
        let fresh = dir.path().join("upload.mp4");
        std::fs::write(&fresh, b"fresh").unwrap();
        let scanned = scan_media(dir.path());
        let (removed, _) = prune_unreferenced(
            &scanned.files,
            &HashSet::new(),
            std::time::SystemTime::now(),
            std::time::Duration::from_secs(600),
        );
        assert_eq!(removed, 0);
        assert!(fresh.exists());
    }
}
