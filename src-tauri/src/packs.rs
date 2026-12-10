//! Shared machinery for installing and updating modpacks (Modrinth + CurseForge):
//! progress events, the per-instance pack record used for version switching, and
//! "pending downloads" for files whose authors forbid third-party distribution.

use crate::models::{ContentMetaEntry, Instance, LoaderType};
use crate::storage;
use chrono::Utc;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tauri::{AppHandle, Emitter};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Progress
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackProgressEvent {
    pub task_id: String,
    pub title: String,
    /// "prepare" | "download-pack" | "files" | "overrides" | "done" | "error"
    pub stage: String,
    pub current: u64,
    pub total: u64,
    pub message: String,
    pub instance_id: Option<String>,
}

pub struct Progress {
    app: Option<AppHandle>,
    task_id: Option<String>,
    title: Mutex<String>,
    instance_id: Mutex<Option<String>>,
}

impl Progress {
    pub fn new(app: Option<AppHandle>, task_id: Option<String>, title: &str) -> Self {
        Self {
            app,
            task_id,
            title: Mutex::new(title.to_string()),
            instance_id: Mutex::new(None),
        }
    }

    pub fn set_title(&self, title: &str) {
        if let Ok(mut t) = self.title.lock() {
            *t = title.to_string();
        }
    }

    pub fn set_instance(&self, id: &str) {
        if let Ok(mut i) = self.instance_id.lock() {
            *i = Some(id.to_string());
        }
    }

    pub fn emit(&self, stage: &str, current: u64, total: u64, message: &str) {
        let (Some(app), Some(task_id)) = (&self.app, &self.task_id) else {
            return;
        };
        let title = self.title.lock().map(|t| t.clone()).unwrap_or_default();
        let instance_id = self.instance_id.lock().ok().and_then(|i| i.clone());
        let _ = app.emit(
            "pack-progress",
            PackProgressEvent {
                task_id: task_id.clone(),
                title,
                stage: stage.to_string(),
                current,
                total,
                message: message.to_string(),
                instance_id,
            },
        );
    }

    pub fn fail(&self, err: &str) {
        self.emit("error", 0, 0, err);
    }
}

// ---------------------------------------------------------------------------
// Pack record (modpack.json) and pending downloads
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ModpackRecord {
    pub source: String, // "modrinth" | "curseforge"
    pub project_id: String,
    pub version_id: String,
    pub version_name: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub website_url: Option<String>,
    /// Paths (relative to the game dir) of content files that came from the pack.
    /// They are removed before switching to another pack version.
    #[serde(default)]
    pub files: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingDownload {
    pub project_id: String,
    pub file_id: String,
    pub file_name: String,
    pub display_name: String,
    pub page_url: String,
    /// "mods" | "resourcepacks" | "shaderpacks"
    pub target_dir: String,
    pub sha1: Option<String>,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallResult {
    pub instance: Instance,
    pub pending: Vec<PendingDownload>,
}

fn record_path(instance_id: &str) -> PathBuf {
    storage::instance_dir(instance_id).join("modpack.json")
}

fn pending_path(instance_id: &str) -> PathBuf {
    storage::instance_dir(instance_id).join("pending_downloads.json")
}

pub fn load_record(instance_id: &str) -> Option<ModpackRecord> {
    let raw = fs::read_to_string(record_path(instance_id)).ok()?;
    serde_json::from_str(&raw).ok()
}

pub fn save_record(instance_id: &str, record: &ModpackRecord) -> Result<(), String> {
    let json = serde_json::to_string_pretty(record).map_err(|e| e.to_string())?;
    fs::write(record_path(instance_id), json).map_err(|e| e.to_string())
}

pub fn load_pending(instance_id: &str) -> Vec<PendingDownload> {
    fs::read_to_string(pending_path(instance_id))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

pub fn save_pending(instance_id: &str, list: &[PendingDownload]) -> Result<(), String> {
    let path = pending_path(instance_id);
    if list.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    let json = serde_json::to_string_pretty(list).map_err(|e| e.to_string())?;
    fs::write(path, json).map_err(|e| e.to_string())
}

/// Top-level folders whose files belong to the pack and must be cleaned on version change.
pub fn is_content_path(rel: &str) -> bool {
    let first = rel
        .split(['/', '\\'])
        .find(|s| !s.is_empty() && *s != ".")
        .unwrap_or("");
    matches!(first, "mods" | "resourcepacks" | "shaderpacks")
}

pub fn target_dir_for_class(class_id: Option<u32>) -> &'static str {
    match class_id {
        Some(12) => "resourcepacks",
        Some(6552) => "shaderpacks",
        _ => "mods",
    }
}

/// Prepared instance target for a modpack install or version switch.
/// For updates (`is_update == true`), old pack files and `instance.json` are NOT mutated
/// until `commit_instance_update` is called after downloads succeed, avoiding broken state on failure.
pub struct PreparedPackInstance {
    pub instance: Instance,
    pub is_update: bool,
    pub old_files: Vec<String>,
}

/// Creates a fresh instance, or — when `target` is set — prepares an update plan for an existing
/// instance without deleting old files or saving new versions until downloads succeed.
pub fn prepare_instance(
    target: Option<&str>,
    name: &str,
    mc_version: String,
    loader: LoaderType,
    loader_version: Option<String>,
    icon_url: Option<String>,
) -> Result<PreparedPackInstance, String> {
    if let Some(id) = target {
        let mut inst = storage::load_instances()
            .into_iter()
            .find(|i| i.id == id)
            .ok_or_else(|| "Instance not found".to_string())?;
        let old_files = load_record(id).map(|r| r.files).unwrap_or_default();
        inst.mc_version = mc_version;
        inst.loader = loader;
        inst.loader_version = loader_version;
        if inst.icon_url.is_none() && icon_url.is_some() {
            inst.icon_url = icon_url;
        }
        return Ok(PreparedPackInstance {
            instance: inst,
            is_update: true,
            old_files,
        });
    }

    let settings = storage::load_settings();
    let inst = Instance {
        id: Uuid::new_v4().to_string(),
        name: if name.trim().is_empty() { "Modpack".to_string() } else { name.trim().to_string() },
        mc_version,
        loader,
        loader_version,
        ram_mb: settings.default_ram_mb.max(4096),
        jvm_args: String::new(),
        java_path: None,
        java_major: None,
        window_width: settings.default_width,
        window_height: settings.default_height,
        fullscreen: settings.default_fullscreen,
        created_at: Utc::now().to_rfc3339(),
        last_played: None,
        play_time_sec: 0,
        favorite: false,
        sort_order: None,
        icon_url,
        edition: "java".to_string(),
    };
    storage::save_instance(&inst)?;
    Ok(PreparedPackInstance {
        instance: inst,
        is_update: false,
        old_files: Vec::new(),
    })
}

/// Commits an instance update after all pack downloads and overrides have succeeded:
/// removes files from the previous pack version that are no longer present in `new_files`,
/// clears stale pending downloads, and writes the updated `instance.json`.
pub fn commit_instance_update(
    prepared: &PreparedPackInstance,
    new_files: &[String],
) -> Result<(), String> {
    if !prepared.is_update {
        return Ok(());
    }
    let keep: std::collections::HashSet<String> = new_files
        .iter()
        .map(|f| f.replace('\\', "/").to_ascii_lowercase())
        .collect();
    let game_dir = storage::instance_game_dir(&prepared.instance.id);
    for rel in &prepared.old_files {
        let norm = rel.replace('\\', "/").to_ascii_lowercase();
        if keep.contains(&norm) {
            continue;
        }
        if let Ok(safe_rel) = storage::safe_rel_path(rel) {
            let p = game_dir.join(&safe_rel);
            let _ = fs::remove_file(&p);
            let _ = fs::remove_file(PathBuf::from(format!("{}.disabled", p.to_string_lossy())));
        }
    }
    save_pending(&prepared.instance.id, &[])?;
    storage::save_instance(&prepared.instance)?;
    Ok(())
}

/// Cleans up a freshly created instance directory if pack installation failed before completion.
pub fn rollback_failed_install(prepared: &PreparedPackInstance) {
    if !prepared.is_update {
        let _ = storage::delete_instance_dir(&prepared.instance.id);
    }
}

// ---------------------------------------------------------------------------
// File helpers
// ---------------------------------------------------------------------------

fn sha1_hex(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha1::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Some(hex::encode(hasher.finalize()))
}

/// Downloads `url` into `dest` (atomically via a temp file), verifying SHA-1 when known.
/// Skips the download if a file with the right hash/size already exists.
pub async fn download_verified(
    client: &Client,
    url: &str,
    dest: &Path,
    sha1: Option<&str>,
    size: u64,
) -> Result<(), String> {
    if dest.is_file() {
        let ok = match sha1 {
            Some(h) => sha1_hex(dest).map(|d| d.eq_ignore_ascii_case(h)).unwrap_or(false),
            None => size > 0 && fs::metadata(dest).map(|m| m.len() == size).unwrap_or(false),
        };
        if ok {
            return Ok(());
        }
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let mut last_err = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(600 * attempt)).await;
        }
        let resp = match client.get(url).send().await {
            Ok(r) if r.status().is_success() => r,
            Ok(r) => {
                last_err = format!("HTTP {}", r.status());
                continue;
            }
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        let bytes = match resp.bytes().await {
            Ok(b) => b,
            Err(e) => {
                last_err = e.to_string();
                continue;
            }
        };
        if let Some(h) = sha1 {
            let got = hex::encode(Sha1::digest(&bytes));
            if !got.eq_ignore_ascii_case(h) {
                last_err = "checksum mismatch".to_string();
                continue;
            }
        }
        let tmp_name = format!(
            ".{}.{}.part",
            dest.file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "pack".to_string()),
            Uuid::new_v4()
        );
        let tmp = dest.with_file_name(tmp_name);
        fs::write(&tmp, &bytes).map_err(|e| {
            let _ = fs::remove_file(&tmp);
            e.to_string()
        })?;
        if let Err(e) = fs::rename(&tmp, dest) {
            let _ = fs::remove_file(dest);
            if fs::rename(&tmp, dest).is_err() {
                let _ = fs::remove_file(&tmp);
                return Err(e.to_string());
            }
        }
        return Ok(());
    }
    let name = dest.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
    Err(format!("Failed to download {name}: {last_err}"))
}

/// Downloads a pack archive with byte-level progress.
pub async fn download_archive(
    client: &Client,
    url: &str,
    dest: &Path,
    progress: &Progress,
    headers: &[(&str, &str)],
) -> Result<(), String> {
    let mut req = client.get(url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut resp = req.send().await.map_err(|e| format!("Pack download failed: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("Pack download failed: HTTP {}", resp.status()));
    }
    let total = resp.content_length().unwrap_or(0);
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut out = fs::File::create(dest).map_err(|e| e.to_string())?;
    let mut done: u64 = 0;
    let mut last_emit: u64 = 0;
    progress.emit("download-pack", 0, total, "");
    while let Some(chunk) = resp.chunk().await.map_err(|e| e.to_string())? {
        std::io::Write::write_all(&mut out, &chunk).map_err(|e| e.to_string())?;
        done += chunk.len() as u64;
        if done - last_emit > 256 * 1024 || (total > 0 && done >= total) {
            last_emit = done;
            progress.emit("download-pack", done, total, "");
        }
    }
    Ok(())
}

/// Extracts `<prefix>/...` entries of a pack archive into the game dir in prefix priority order
/// (e.g. `overrides` first, then `client-overrides` so client overrides win regardless of ZIP order).
/// Returns relative paths of extracted content files (mods/resourcepacks/shaderpacks).
pub fn extract_overrides(
    archive_path: &Path,
    prefixes: &[String],
    game_dir: &Path,
    progress: &Progress,
) -> Result<Vec<String>, String> {
    let file = fs::File::open(archive_path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| format!("Invalid archive: {e}"))?;
    let clean_prefixes: Vec<String> = prefixes
        .iter()
        .map(|p| p.trim().replace('\\', "/").trim_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}/"))
        .collect();
    if clean_prefixes.is_empty() {
        return Ok(Vec::new());
    }

    let total = archive.len() as u64;
    let mut content = Vec::new();
    let mut seen_content = std::collections::HashSet::new();
    progress.emit("overrides", 0, total, "");

    let mut processed: u64 = 0;
    for prefix in &clean_prefixes {
        for i in 0..archive.len() {
            let mut entry = archive.by_index(i).map_err(|e| e.to_string())?;
            let name = entry.name().replace('\\', "/");
            let Some(rel_raw) = name.strip_prefix(prefix) else {
                continue;
            };
            let Ok(safe_rel) = storage::safe_rel_path(rel_raw) else {
                continue;
            };
            let out_path = game_dir.join(&safe_rel);
            if entry.is_dir() {
                fs::create_dir_all(&out_path).map_err(|e| e.to_string())?;
                continue;
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent).map_err(|e| e.to_string())?;
            }
            let mut out = fs::File::create(&out_path).map_err(|e| e.to_string())?;
            std::io::copy(&mut entry, &mut out).map_err(|e| e.to_string())?;
            let rel_norm = safe_rel.to_string_lossy().replace('\\', "/");
            if is_content_path(&rel_norm) && seen_content.insert(rel_norm.clone()) {
                content.push(rel_norm);
            }
            processed += 1;
            if processed % 20 == 0 {
                progress.emit("overrides", processed.min(total), total, "");
            }
        }
    }
    progress.emit("overrides", total, total, "");
    Ok(content)
}

pub fn save_meta_bulk(instance_id: &str, entries: Vec<(String, ContentMetaEntry)>) {
    storage::save_content_meta_bulk(instance_id, entries);
}

// ---------------------------------------------------------------------------
// Manual downloads (authors that disallow third-party distribution)
// ---------------------------------------------------------------------------

/// "name (1).jar" -> "name.jar" (browsers add this suffix to duplicate downloads).
fn strip_dup_suffix(name: &str) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) => (&name[..i], &name[i..]),
        None => (name, ""),
    };
    if let Some(open) = stem.rfind(" (") {
        let inner = &stem[open + 2..];
        if inner.len() > 1
            && inner.ends_with(')')
            && inner[..inner.len() - 1].chars().all(|c| c.is_ascii_digit())
        {
            return format!("{}{}", &stem[..open], ext);
        }
    }
    name.to_string()
}

/// Looks for manually downloaded files (in the user's Downloads folder and in
/// `extra_paths`), copies matches into the instance and returns what is still missing.
pub fn resolve_pending(instance_id: &str, extra_paths: &[String]) -> Result<Vec<PendingDownload>, String> {
    let pending = load_pending(instance_id);
    if pending.is_empty() {
        return Ok(pending);
    }

    let mut candidates: Vec<PathBuf> = extra_paths
        .iter()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .collect();
    if let Some(dl) = dirs::download_dir() {
        if let Ok(entries) = fs::read_dir(dl) {
            candidates.extend(entries.flatten().map(|e| e.path()).filter(|p| p.is_file()));
        }
    }

    let game_dir = storage::instance_game_dir(instance_id);
    let mut record = load_record(instance_id);
    let mut remaining = Vec::new();
    let mut resolved_metas: Vec<(String, ContentMetaEntry)> = Vec::new();

    for p in pending {
        let found = candidates.iter().find(|c| {
            let Some(fname) = c.file_name().map(|n| n.to_string_lossy().to_string()) else {
                return false;
            };
            let explicit = extra_paths.iter().any(|e| Path::new(e) == c.as_path());
            let name_ok = strip_dup_suffix(&fname).eq_ignore_ascii_case(&p.file_name);
            if !name_ok && !explicit {
                return false;
            }
            if p.size > 0 {
                match fs::metadata(c) {
                    Ok(m) if m.len() == p.size => {}
                    _ => return false,
                }
            }
            match &p.sha1 {
                Some(h) => sha1_hex(c).map(|d| d.eq_ignore_ascii_case(h)).unwrap_or(false),
                None => name_ok,
            }
        });

        match found {
            Some(src) => {
                if storage::safe_single_component(&p.target_dir).is_err()
                    || storage::safe_single_component(&p.file_name).is_err()
                {
                    continue;
                }
                let rel = format!("{}/{}", p.target_dir, p.file_name);
                let dest = game_dir.join(&p.target_dir).join(&p.file_name);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                fs::copy(src, &dest).map_err(|e| e.to_string())?;
                if let Some(r) = record.as_mut() {
                    if !r.files.contains(&rel) {
                        r.files.push(rel);
                    }
                }
                resolved_metas.push((
                    p.file_name.clone(),
                    ContentMetaEntry {
                        display_name: p.display_name.clone(),
                        version: None,
                        icon_url: None,
                        website_url: Some(p.page_url.clone()),
                        source: Some("curseforge".into()),
                        project_id: Some(p.project_id.clone()),
                    },
                ));
            }
            None => remaining.push(p),
        }
    }

    save_meta_bulk(instance_id, resolved_metas);
    if let Some(r) = &record {
        save_record(instance_id, r)?;
    }
    save_pending(instance_id, &remaining)?;
    Ok(remaining)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn is_content_path_handles_dot_slash_prefix() {
        assert!(is_content_path("mods/sodium.jar"));
        assert!(is_content_path("./mods/sodium.jar"));
        assert!(is_content_path("resourcepacks\\pack.zip"));
        assert!(is_content_path("shaderpacks/iris.zip"));
        assert!(!is_content_path("config/sodium.json"));
    }

    #[test]
    fn extract_overrides_respects_prefix_order_and_blocks_zip_slip() {
        let base = std::env::temp_dir().join(format!("mono-packs-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&base).unwrap();
        let zip_path = base.join("pack.mrpack");
        let game_dir = base.join("game");
        fs::create_dir_all(&game_dir).unwrap();

        // Write `client-overrides` BEFORE `overrides` in ZIP (alphabetical order) + Zip-Slip entries
        {
            let file = fs::File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(file);
            let opts = zip::write::SimpleFileOptions::default();
            zw.start_file("client-overrides/config/test.txt", opts).unwrap();
            zw.write_all(b"from-client").unwrap();
            zw.start_file("overrides/config/test.txt", opts).unwrap();
            zw.write_all(b"from-base").unwrap();
            zw.start_file("overrides/C:/evil.txt", opts).unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.start_file("overrides/../escape.txt", opts).unwrap();
            zw.write_all(b"pwned").unwrap();
            zw.finish().unwrap();
        }

        let progress = Progress::new(None, None, "test");
        let prefixes = vec!["overrides".to_string(), "client-overrides".to_string()];
        extract_overrides(&zip_path, &prefixes, &game_dir, &progress).unwrap();

        assert_eq!(
            fs::read_to_string(game_dir.join("config/test.txt")).unwrap(),
            "from-client"
        );
        assert!(!base.join("escape.txt").exists());

        let _ = fs::remove_dir_all(&base);
    }
}
