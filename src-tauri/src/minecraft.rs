use crate::auth;
use crate::java;
use crate::models::{
    AccountType, GameLogEvent, InstanceStatusEvent, LaunchProgressEvent, LoaderType, McVersionInfo,
};
use crate::storage;
use chrono::{Local, Utc};
use reqwest::Client;
use serde::Deserialize;
use serde_json::Value;
use sha1::{Digest, Sha1};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::Semaphore;

#[derive(Debug, Clone, Copy)]
pub struct RunningEntry {
    pub pid: u32,
    pub stopping: bool,
}

pub type RunningMap = Arc<Mutex<HashMap<String, RunningEntry>>>;

struct LaunchSlotGuard {
    running: RunningMap,
    app: AppHandle,
    instance_id: String,
    active: bool,
    emitted_launching: bool,
}

impl LaunchSlotGuard {
    fn acquire(running: RunningMap, app: AppHandle, instance_id: String) -> Result<Self, String> {
        {
            let mut map = running.lock().map_err(|_| "State lock poisoned")?;
            if map.contains_key(&instance_id) {
                return Err("Instance is already running".into());
            }
            map.insert(instance_id.clone(), RunningEntry { pid: 0, stopping: false });
        }
        Ok(Self {
            running,
            app,
            instance_id,
            active: true,
            emitted_launching: false,
        })
    }

    fn mark_launching(&mut self) {
        self.emitted_launching = true;
    }

    fn is_stopping(&self) -> bool {
        self.running
            .lock()
            .ok()
            .and_then(|m| m.get(&self.instance_id).copied())
            .is_some_and(|e| e.stopping)
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for LaunchSlotGuard {
    fn drop(&mut self) {
        if self.active {
            if let Ok(mut map) = self.running.lock() {
                map.remove(&self.instance_id);
            }
            if self.emitted_launching {
                emit_status(&self.app, &self.instance_id, "idle", None);
            }
        }
    }
}

pub(crate) fn http_client() -> Result<Client, String> {
    Client::builder()
        .user_agent("MonoLauncher/0.1.0")
        .build()
        .map_err(|e| e.to_string())
}

#[derive(Deserialize)]
pub(crate) struct VersionManifest {
    pub(crate) versions: Vec<ManifestVersion>,
}

#[derive(Deserialize)]
pub(crate) struct ManifestVersion {
    pub(crate) id: String,
    #[serde(rename = "type")]
    version_type: String,
    pub(crate) url: String,
    #[serde(rename = "releaseTime")]
    release_time: String,
}

pub(crate) async fn get_version_manifest() -> Result<VersionManifest, String> {
    let client = http_client()?;
    let resp = client
        .get("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json")
        .send()
        .await
        .map_err(|e| format!("Failed fetching Mojang manifest: {e}"))?;
    resp.json::<VersionManifest>()
        .await
        .map_err(|e| format!("Invalid Mojang manifest JSON: {e}"))
}

pub async fn fetch_mc_versions(include_snapshots: bool) -> Result<Vec<McVersionInfo>, String> {
    let manifest = get_version_manifest().await?;
    Ok(manifest
        .versions
        .into_iter()
        .filter(|v| include_snapshots || v.version_type == "release")
        .map(|v| McVersionInfo {
            id: v.id,
            version_type: v.version_type,
            release_time: v.release_time,
        })
        .collect())
}

#[derive(Deserialize)]
struct FabricLoaderEntry {
    loader: FabricLoaderMeta,
}

#[derive(Deserialize)]
struct FabricLoaderMeta {
    version: String,
}

pub async fn fetch_loader_versions(
    loader: LoaderType,
    mc_version: &str,
) -> Result<Vec<String>, String> {
    let client = http_client()?;
    match loader {
        LoaderType::Vanilla | LoaderType::Custom => Ok(Vec::new()),
        LoaderType::Quilt => {
            let url = format!("https://meta.quiltmc.org/v3/versions/loader/{mc_version}");
            let list: Vec<FabricLoaderEntry> = client
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("Quilt Meta error: {e}"))?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            Ok(list.into_iter().take(25).map(|e| e.loader.version).collect())
        }
        LoaderType::Fabric => {
            let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc_version}");
            let list: Vec<FabricLoaderEntry> = client
                .get(&url)
                .send()
                .await
                .map_err(|e| format!("Fabric Meta error: {e}"))?
                .json()
                .await
                .map_err(|e| e.to_string())?;
            Ok(list.into_iter().take(25).map(|e| e.loader.version).collect())
        }
        LoaderType::Neoforge => {
            // Primary: PrismLauncher meta API (reliable, includes exact MC version mapping for 1.20.1, 1.21.x, 26.x+)
            let prism_res = async {
                let val: Value = client
                    .get("https://meta.prismlauncher.org/v1/net.neoforged/index.json")
                    .timeout(std::time::Duration::from_secs(12))
                    .send()
                    .await
                    .map_err(|e| format!("Prism NeoForge meta error: {e}"))?
                    .json()
                    .await
                    .map_err(|e| e.to_string())?;

                let mut versions = Vec::new();
                if let Some(arr) = val.get("versions").and_then(|v| v.as_array()) {
                    for entry in arr {
                        let matches_mc = entry
                            .get("requires")
                            .and_then(|r| r.as_array())
                            .map(|reqs| {
                                reqs.iter().any(|r| {
                                    r.get("uid").and_then(|u| u.as_str()) == Some("net.minecraft")
                                        && r.get("equals").and_then(|eq| eq.as_str())
                                            == Some(mc_version)
                                })
                            })
                            .unwrap_or(false);
                        if matches_mc {
                            if let Some(ver) = entry.get("version").and_then(|v| v.as_str()) {
                                versions.push(ver.to_string());
                                if versions.len() >= 30 {
                                    break;
                                }
                            }
                        }
                    }
                }
                Ok::<Vec<String>, String>(versions)
            }
            .await;

            if let Ok(versions) = prism_res {
                if !versions.is_empty() {
                    return Ok(versions);
                }
            }

            // Fallback: NeoForged Maven metadata XML
            let is_legacy_1201 = mc_version == "1.20.1";
            let meta_url = if is_legacy_1201 {
                "https://maven.neoforged.net/releases/net/neoforged/forge/maven-metadata.xml"
            } else {
                "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml"
            };
            let resp = client
                .get(meta_url)
                .timeout(std::time::Duration::from_secs(12))
                .send()
                .await
                .map_err(|e| format!("NeoForge metadata error: {e}"))?;
            if !resp.status().is_success() {
                return Err(format!("NeoForge metadata HTTP {}", resp.status()));
            }
            let xml = resp.text().await.map_err(|e| e.to_string())?;

            // Old MC 1.x scheme: 1.21.4 -> "21.4.", 1.21 -> "21.0.", 1.20.1 -> "1.20.1-"
            // New MC YY.drop scheme (26.x+): 26.3 -> "26.3.0.", 26.1.2 -> "26.1.2."
            let parts: Vec<&str> = mc_version.split('.').collect();
            let prefix = if is_legacy_1201 {
                "1.20.1-".to_string()
            } else if parts.first().copied() == Some("1") {
                if parts.len() >= 3 {
                    format!("{}.{}.", parts[1], parts[2])
                } else if parts.len() == 2 {
                    format!("{}.0.", parts[1])
                } else {
                    String::new()
                }
            } else if parts.len() >= 3 {
                format!("{}.{}.{}.", parts[0], parts[1], parts[2])
            } else if parts.len() == 2 {
                format!("{}.{}.0.", parts[0], parts[1])
            } else {
                String::new()
            };

            if prefix.is_empty() {
                return Ok(Vec::new());
            }

            let mut versions = Vec::new();
            for line in xml.lines() {
                let t = line.trim();
                if let Some(rest) = t.strip_prefix("<version>") {
                    if let Some(ver) = rest.strip_suffix("</version>") {
                        if ver.starts_with(&prefix) {
                            let clean = if is_legacy_1201 {
                                ver.strip_prefix("1.20.1-").unwrap_or(ver)
                            } else {
                                ver
                            };
                            versions.push(clean.to_string());
                        }
                    }
                }
            }
            versions.reverse();
            Ok(versions.into_iter().take(30).collect())
        }
        LoaderType::Forge => {
            let val: Value = client
                .get("https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json")
                .send()
                .await
                .map_err(|e| format!("Forge promotions error: {e}"))?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            let mut versions = Vec::new();
            if let Some(promos) = val.get("promos").and_then(|p| p.as_object()) {
                for suffix in ["recommended", "latest"] {
                    let key = format!("{mc_version}-{suffix}");
                    if let Some(v) = promos.get(&key).and_then(|x| x.as_str()) {
                        let s = v.to_string();
                        if !versions.contains(&s) {
                            versions.push(s);
                        }
                    }
                }
            }
            Ok(versions)
        }
    }
}

fn sha1_matches(path: &Path, expected: Option<&str>) -> bool {
    if !path.exists() {
        return false;
    }
    let Some(exp) = expected else {
        return true;
    };
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let hash = hex::encode(Sha1::digest(&bytes));
    hash.eq_ignore_ascii_case(exp)
}

pub(crate) async fn download_file(
    client: &Client,
    url: &str,
    dest: &Path,
    expected_sha1: Option<&str>,
) -> Result<(), String> {
    if sha1_matches(dest, expected_sha1) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download error ({url}): {e}"))?;
    if !resp.status().is_success() {
        return Err(format!("HTTP {} downloading {url}", resp.status()));
    }
    let bytes = resp.bytes().await.map_err(|e| e.to_string())?;
    if let Some(exp) = expected_sha1 {
        let got = hex::encode(Sha1::digest(&bytes));
        if !got.eq_ignore_ascii_case(exp) {
            return Err(format!(
                "SHA-1 checksum mismatch for {url} (expected {exp}, got {got})"
            ));
        }
    }
    let tmp_name = format!(
        ".{}.{}.part",
        dest.file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| "dl".to_string()),
        uuid::Uuid::new_v4()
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
    Ok(())
}

pub(crate) fn rule_allows_windows(rules: Option<&Value>) -> bool {
    let Some(arr) = rules.and_then(|r| r.as_array()) else {
        return true;
    };
    let current_arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else if cfg!(target_arch = "x86") {
        "x86"
    } else {
        "x86_64"
    };
    let mut allowed = false;
    for rule in arr {
        if rule.get("features").is_some() {
            continue;
        }
        let action = rule.get("action").and_then(|a| a.as_str()).unwrap_or("allow");
        let os_match = match rule.get("os").and_then(|o| o.get("name")).and_then(|n| n.as_str()) {
            Some("windows") => true,
            Some(_) => false,
            None => true,
        };
        let arch_match = match rule.get("os").and_then(|o| o.get("arch")).and_then(|a| a.as_str()) {
            Some(a) => a == current_arch || (current_arch == "x86_64" && a == "amd64"),
            None => true,
        };
        if os_match && arch_match {
            allowed = action == "allow";
        }
    }
    allowed
}

fn collect_json_args(arr: Option<&Vec<Value>>, mut push_fn: impl FnMut(&str)) {
    let Some(items) = arr else {
        return;
    };
    for item in items {
        if let Some(s) = item.as_str() {
            push_fn(s);
        } else if let Some(obj) = item.as_object() {
            if !rule_allows_windows(obj.get("rules")) {
                continue;
            }
            match obj.get("value") {
                Some(Value::String(s)) => push_fn(s),
                Some(Value::Array(vals)) => {
                    for v in vals {
                        if let Some(s) = v.as_str() {
                            push_fn(s);
                        }
                    }
                }
                _ => {}
            }
        }
    }
}

fn extract_legacy_extra_game_args(mc_args: &str, out: &mut Vec<String>) {
    const STANDARD_KEYS: &[&str] = &[
        "--username",
        "--version",
        "--gameDir",
        "--assetsDir",
        "--assetIndex",
        "--uuid",
        "--accessToken",
        "--userType",
        "--versionType",
        "--userProperties",
        "--clientId",
        "--xuid",
    ];
    let tokens: Vec<&str> = mc_args.split_whitespace().collect();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i];
        if STANDARD_KEYS.contains(&tok) {
            i += 2;
            continue;
        }
        out.push(tok.to_string());
        i += 1;
    }
}

fn maven_coords_to_path(coords: &str) -> Option<String> {
    let (base, ext) = match coords.rsplit_once('@') {
        Some((left, e)) if !e.is_empty() && !e.contains(':') => (left, e),
        _ => (coords, "jar"),
    };
    let parts: Vec<&str> = base.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let group = parts[0].replace('.', "/");
    let artifact = parts[1];
    let version = parts[2];
    let classifier = parts
        .get(3)
        .filter(|c| !c.is_empty())
        .map(|c| format!("-{c}"))
        .unwrap_or_default();
    Some(format!(
        "{group}/{artifact}/{version}/{artifact}-{version}{classifier}.{ext}"
    ))
}

pub(crate) fn emit_progress(app: &AppHandle, iid: &str, stage: &str, current: u64, total: u64, msg: &str) {
    let _ = app.emit(
        "launch-progress",
        LaunchProgressEvent {
            instance_id: iid.to_string(),
            stage: stage.to_string(),
            current,
            total,
            message: msg.to_string(),
        },
    );
}

pub(crate) fn emit_status(app: &AppHandle, iid: &str, status: &str, exit_code: Option<i32>) {
    let _ = app.emit(
        "instance-status",
        InstanceStatusEvent {
            instance_id: iid.to_string(),
            status: status.to_string(),
            exit_code,
        },
    );
}

pub(crate) fn emit_log(app: &AppHandle, iid: &str, level: &str, text: String) {
    let _ = app.emit(
        "game-log",
        GameLogEvent {
            instance_id: iid.to_string(),
            level: level.to_string(),
            text,
            timestamp: Local::now().format("%H:%M:%S").to_string(),
        },
    );
}

pub fn supports_quick_play(mc_version: &str) -> bool {
    let trimmed = mc_version.trim();
    // Snapshots 23w14a+
    if let Some((yr, rest)) = trimmed.split_once('w') {
        if let Ok(y) = yr.parse::<u32>() {
            let wk: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let Ok(w) = wk.parse::<u32>() {
                return y > 23 || (y == 23 && w >= 14);
            }
        }
    }
    if !trimmed.chars().next().is_some_and(|c| c.is_ascii_digit()) {
        return false;
    }
    let parts: Vec<u32> = trimmed
        .split('.')
        .filter_map(|p| {
            let digits: String = p.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        })
        .collect();
    if let Some(&major) = parts.first() {
        if major >= 26 {
            return true; // 2026+ numbering (e.g. 26.3)
        }
        if major == 1 {
            return parts.get(1).copied().unwrap_or(0) >= 20;
        }
    }
    false
}

pub async fn launch_instance(
    app: AppHandle,
    running: RunningMap,
    instance_id: String,
    quick_play_world: Option<String>,
) -> Result<(), String> {
    let mut launch_guard = LaunchSlotGuard::acquire(running.clone(), app.clone(), instance_id.clone())?;

    let instances = storage::load_instances();
    let mut inst = instances
        .into_iter()
        .find(|i| i.id == instance_id)
        .ok_or_else(|| "Instance not found".to_string())?;

    if inst.edition == crate::horizon::RUST_EDITION {
        let res = crate::horizon::launch(app, running, inst, quick_play_world).await;
        if res.is_ok() {
            launch_guard.disarm();
        }
        return res;
    }

    let accounts = storage::load_accounts();
    let raw_account = accounts
        .active_id
        .as_ref()
        .and_then(|aid| accounts.accounts.iter().find(|a| &a.id == aid))
        .or_else(|| accounts.accounts.first())
        .cloned()
        .ok_or_else(|| "No active account. Add an account first.".to_string())?;
    let account = if raw_account.account_type == AccountType::Microsoft {
        auth::refresh_msa_account(&raw_account).await?
    } else {
        raw_account
    };

    launch_guard.mark_launching();
    emit_status(&app, &instance_id, "launching", None);
    emit_log(
        &app,
        &instance_id,
        "info",
        format!("[Mono] Preparing {} ({} {:?})", inst.name, inst.mc_version, inst.loader),
    );

    let root = storage::data_root();
    let client = http_client()?;

    // 1. Fetch Vanilla Version JSON (before Java resolution so we can read Mojang's javaVersion)
    emit_progress(&app, &instance_id, "meta", 0, 1, &inst.mc_version);
    let version_meta_path = root.join("meta").join(format!("{}.json", inst.mc_version));
    let version_json: Value = if version_meta_path.exists() {
        let raw = fs::read_to_string(&version_meta_path).map_err(|e| e.to_string())?;
        match serde_json::from_str::<Value>(&raw) {
            Ok(v) => v,
            Err(_) => {
                let _ = fs::remove_file(&version_meta_path);
                let manifest = get_version_manifest().await?;
                let entry = manifest
                    .versions
                    .into_iter()
                    .find(|v| v.id == inst.mc_version)
                    .ok_or_else(|| format!("Minecraft version {} not found in Mojang manifest", inst.mc_version))?;
                let resp = client.get(&entry.url).send().await.map_err(|e| e.to_string())?;
                if !resp.status().is_success() {
                    return Err(format!("HTTP {} fetching version metadata", resp.status()));
                }
                let fresh = resp.text().await.map_err(|e| e.to_string())?;
                let parsed: Value = serde_json::from_str(&fresh).map_err(|e| e.to_string())?;
                fs::write(&version_meta_path, &fresh).map_err(|e| e.to_string())?;
                parsed
            }
        }
    } else {
        let manifest = get_version_manifest().await?;
        let entry = manifest
            .versions
            .into_iter()
            .find(|v| v.id == inst.mc_version)
            .ok_or_else(|| format!("Minecraft version {} not found in Mojang manifest", inst.mc_version))?;
        let resp = client
            .get(&entry.url)
            .send()
            .await
            .map_err(|e| e.to_string())?;
        if !resp.status().is_success() {
            return Err(format!("HTTP {} fetching version metadata", resp.status()));
        }
        let raw = resp.text().await.map_err(|e| e.to_string())?;
        let parsed: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
        fs::write(&version_meta_path, &raw).map_err(|e| e.to_string())?;
        parsed
    };

    // 2. Resolve Java (preferring Mojang's authoritative javaVersion.majorVersion when present)
    let manifest_java_major = version_json
        .pointer("/javaVersion/majorVersion")
        .and_then(|v| v.as_u64())
        .map(|v| v as u32);
    emit_progress(&app, &instance_id, "java", 0, 1, "Java");
    let java_exe = java::resolve_java_for_instance(
        &app,
        &inst.mc_version,
        inst.java_major.or(manifest_java_major),
        inst.java_path.as_deref(),
        &instance_id,
    )
    .await?;
    emit_log(&app, &instance_id, "info", format!("[Mono] Using Java: {java_exe}"));

    // 3. Download Client JAR
    let client_jar_path = root
        .join("meta")
        .join("clients")
        .join(format!("{}.jar", inst.mc_version));
    if let Some(dl) = version_json.pointer("/downloads/client") {
        let url = dl.get("url").and_then(|v| v.as_str()).unwrap_or_default();
        let sha1 = dl.get("sha1").and_then(|v| v.as_str());
        emit_progress(&app, &instance_id, "client", 0, 1, &inst.mc_version);
        download_file(&client, url, &client_jar_path, sha1).await?;
    }

    // 4. Collect Libraries & Natives
    let lib_root = root.join("libraries");
    let natives_dir = storage::instance_dir(&instance_id).join("natives");
    fs::create_dir_all(&natives_dir).map_err(|e| e.to_string())?;

    let mut classpath_entries: Vec<PathBuf> = Vec::new();
    let mut downloads_queue: Vec<(String, PathBuf, Option<String>, bool)> = Vec::new();

    if let Some(libs) = version_json.get("libraries").and_then(|l| l.as_array()) {
        for lib in libs {
            if !rule_allows_windows(lib.get("rules")) {
                continue;
            }
            if let Some(artifact) = lib.pointer("/downloads/artifact") {
                if let (Some(url), Some(rel)) = (
                    artifact.get("url").and_then(|v| v.as_str()),
                    artifact.get("path").and_then(|v| v.as_str()),
                ) {
                    let sha1 = artifact.get("sha1").and_then(|v| v.as_str()).map(String::from);
                    let dest = lib_root.join(rel);
                    classpath_entries.push(dest.clone());
                    downloads_queue.push((url.to_string(), dest, sha1, false));
                }
            }
            if let Some(classifiers) = lib.pointer("/downloads/classifiers").and_then(|c| c.as_object()) {
                let win_key = lib
                    .pointer("/natives/windows")
                    .and_then(|v| v.as_str())
                    .map(|k| k.replace("${arch}", "64"));
                let native_obj = win_key
                    .as_deref()
                    .and_then(|k| classifiers.get(k))
                    .or_else(|| classifiers.get("natives-windows"));
                if let Some(nat) = native_obj {
                    if let (Some(url), Some(rel)) = (
                        nat.get("url").and_then(|v| v.as_str()),
                        nat.get("path").and_then(|v| v.as_str()),
                    ) {
                        let sha1 = nat.get("sha1").and_then(|v| v.as_str()).map(String::from);
                        let dest = lib_root.join(rel);
                        downloads_queue.push((url.to_string(), dest, sha1, true));
                    }
                }
            }
        }
    }

    // 5. Handle Modloader (Fabric / Forge / NeoForge)
    let mut main_class = version_json
        .get("mainClass")
        .and_then(|v| v.as_str())
        .unwrap_or("net.minecraft.client.main.Main")
        .to_string();
    let mut extra_jvm_args: Vec<String> = Vec::new();
    let mut extra_game_args: Vec<String> = Vec::new();

    // Apply JVM arguments from the base Minecraft version JSON (e.g. --enable-native-access, --add-exports, StackShadowPages)
    for sub in ["jna", "lwjgl", "netty"] {
        let _ = fs::create_dir_all(natives_dir.join(sub));
    }
    if let Some(jvm_arr) = version_json.pointer("/arguments/jvm").and_then(|a| a.as_array()) {
        let natives_str = natives_dir.to_string_lossy().to_string();
        let lib_str = lib_root.to_string_lossy().to_string();
        collect_json_args(Some(jvm_arr), |raw| {
            let resolved = raw
                .replace("${natives_directory}", &natives_str)
                .replace("${library_directory}", &lib_str)
                .replace("${classpath_separator}", ";")
                .replace("${launcher_name}", "Mono")
                .replace("${launcher_version}", "0.1.0");
            if resolved == "-cp"
                || resolved == "${classpath}"
                || resolved.starts_with("-Djava.library.path=")
                || resolved.starts_with("-Dminecraft.launcher.brand=")
                || resolved.starts_with("-Dminecraft.launcher.version=")
            {
                return;
            }
            extra_jvm_args.push(resolved);
        });
    }

    match inst.loader {
        LoaderType::Vanilla => {}
        LoaderType::Fabric | LoaderType::Quilt => {
            let is_quilt = inst.loader == LoaderType::Quilt;
            let loader_name = if is_quilt { "Quilt" } else { "Fabric" };
            let loader_ver = match &inst.loader_version {
                Some(v) if !v.is_empty() => v.clone(),
                _ => {
                    let list = fetch_loader_versions(inst.loader.clone(), &inst.mc_version).await?;
                    list.into_iter()
                        .next()
                        .ok_or_else(|| format!("No {loader_name} loader found for this MC version"))?
                }
            };
            let profile_url = if is_quilt {
                format!(
                    "https://meta.quiltmc.org/v3/versions/loader/{}/{}/profile/json",
                    inst.mc_version, loader_ver
                )
            } else {
                format!(
                    "https://meta.fabricmc.net/v2/versions/loader/{}/{}/profile/json",
                    inst.mc_version, loader_ver
                )
            };
            let default_maven = if is_quilt {
                "https://maven.quiltmc.org/repository/release/"
            } else {
                "https://maven.fabricmc.net/"
            };
            let fjson: Value = client
                .get(&profile_url)
                .send()
                .await
                .map_err(|e| format!("{loader_name} profile fetch failed: {e}"))?
                .json()
                .await
                .map_err(|e| e.to_string())?;

            if let Some(mc) = fjson.get("mainClass").and_then(|v| v.as_str()) {
                main_class = mc.to_string();
            }
            if let Some(flibs) = fjson.get("libraries").and_then(|l| l.as_array()) {
                for flib in flibs {
                    if let Some(name) = flib.get("name").and_then(|n| n.as_str()) {
                        let base_url = flib
                            .get("url")
                            .and_then(|u| u.as_str())
                            .unwrap_or(default_maven);
                        if let Some(rel) = maven_coords_to_path(name) {
                            let url = format!("{}{}", base_url.trim_end_matches('/'), format!("/{rel}"));
                            let dest = lib_root.join(&rel);
                            classpath_entries.push(dest.clone());
                            downloads_queue.push((url, dest, None, false));
                        }
                    }
                }
            }
            collect_json_args(fjson.pointer("/arguments/jvm").and_then(|a| a.as_array()), |s| {
                extra_jvm_args.push(s.to_string());
            });
            collect_json_args(fjson.pointer("/arguments/game").and_then(|a| a.as_array()), |s| {
                extra_game_args.push(s.to_string());
            });
        }
        LoaderType::Custom => {
            let profile_path = storage::instance_dir(&instance_id).join("custom_loader.json");
            let raw = fs::read_to_string(&profile_path).map_err(|_| {
                "Custom loader profile is missing. Choose a loader JSON file in the instance settings."
                    .to_string()
            })?;
            let cjson: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("Custom loader JSON is invalid: {e}"))?;
            if let Some(mc) = cjson.get("mainClass").and_then(|v| v.as_str()) {
                main_class = mc.to_string();
            }
            if let Some(libs) = cjson.get("libraries").and_then(|l| l.as_array()) {
                for lib in libs {
                    if !rule_allows_windows(lib.get("rules")) {
                        continue;
                    }
                    let artifact = lib.pointer("/downloads/artifact");
                    let art_url = artifact.and_then(|a| a.get("url")).and_then(|v| v.as_str());
                    let art_path = artifact.and_then(|a| a.get("path")).and_then(|v| v.as_str());
                    if let (Some(url), Some(rel)) = (art_url, art_path) {
                        if !url.is_empty() {
                            let safe_rel = storage::safe_rel_path(rel)?;
                            let sha1 = artifact
                                .and_then(|a| a.get("sha1"))
                                .and_then(|v| v.as_str())
                                .map(String::from);
                            let dest = lib_root.join(safe_rel);
                            classpath_entries.push(dest.clone());
                            downloads_queue.push((url.to_string(), dest, sha1, false));
                            continue;
                        }
                    }
                    if let Some(name) = lib.get("name").and_then(|n| n.as_str()) {
                        if let Some(rel) = maven_coords_to_path(name) {
                            let safe_rel = storage::safe_rel_path(&rel)?;
                            let base = lib
                                .get("url")
                                .and_then(|u| u.as_str())
                                .unwrap_or("https://repo1.maven.org/maven2/");
                            let url = format!("{}/{rel}", base.trim_end_matches('/'));
                            let dest = lib_root.join(safe_rel);
                            classpath_entries.push(dest.clone());
                            downloads_queue.push((url, dest, None, false));
                        }
                    }
                }
            }
            let mut skip_next_jvm = false;
            collect_json_args(cjson.pointer("/arguments/jvm").and_then(|a| a.as_array()), |s| {
                if skip_next_jvm {
                    skip_next_jvm = false;
                    return;
                }
                if s == "-cp" || s == "-classpath" {
                    skip_next_jvm = true;
                    return;
                }
                if s == "${classpath}" || s.starts_with("-Djava.library.path=") {
                    return;
                }
                extra_jvm_args.push(
                    s.replace("${library_directory}", &lib_root.to_string_lossy())
                        .replace("${classpath_separator}", ";")
                        .replace("${natives_directory}", &natives_dir.to_string_lossy())
                        .replace("${version_name}", &inst.mc_version),
                );
            });
            let mut custom_game_tokens: Vec<String> = Vec::new();
            collect_json_args(cjson.pointer("/arguments/game").and_then(|a| a.as_array()), |s| {
                custom_game_tokens.push(s.to_string());
            });
            if !custom_game_tokens.is_empty() {
                extract_legacy_extra_game_args(&custom_game_tokens.join(" "), &mut extra_game_args);
            }
            if let Some(mc_args) = cjson.get("minecraftArguments").and_then(|v| v.as_str()) {
                extract_legacy_extra_game_args(mc_args, &mut extra_game_args);
            }
        }
        LoaderType::Forge | LoaderType::Neoforge => {
            let is_neo = inst.loader == LoaderType::Neoforge;
            let loader_ver = match &inst.loader_version {
                Some(v) if !v.is_empty() => v.clone(),
                _ => {
                    let list = fetch_loader_versions(inst.loader.clone(), &inst.mc_version).await?;
                    list.into_iter()
                        .next()
                        .ok_or_else(|| "No loader version found for this MC version".to_string())?
                }
            };
            let installer_url = if is_neo {
                if inst.mc_version == "1.20.1" {
                    format!(
                        "https://maven.neoforged.net/releases/net/neoforged/forge/1.20.1-{loader_ver}/forge-1.20.1-{loader_ver}-installer.jar"
                    )
                } else {
                    format!(
                        "https://maven.neoforged.net/releases/net/neoforged/neoforge/{loader_ver}/neoforge-{loader_ver}-installer.jar"
                    )
                }
            } else {
                format!(
                    "https://maven.minecraftforge.net/net/minecraftforge/forge/{mc}-{lv}/forge-{mc}-{lv}-installer.jar",
                    mc = inst.mc_version,
                    lv = loader_ver
                )
            };

            let candidate_tags: Vec<String> = if is_neo && inst.mc_version == "1.20.1" {
                vec![
                    format!("1.20.1-forge-{loader_ver}"),
                    format!("neoforge-{loader_ver}"),
                ]
            } else if is_neo {
                vec![format!("neoforge-{loader_ver}")]
            } else {
                vec![
                    format!("{}-forge-{loader_ver}", inst.mc_version),
                    format!("{}-forge{}-{loader_ver}", inst.mc_version, inst.mc_version),
                ]
            };

            let find_profile = |tags: &[String]| -> Option<(String, PathBuf)> {
                for tag in tags {
                    let p = root.join("versions").join(tag).join(format!("{tag}.json"));
                    if p.exists() {
                        return Some((tag.clone(), p));
                    }
                }
                None
            };

            let mut resolved_profile = find_profile(&candidate_tags);
            if resolved_profile.is_none() {
                let primary_tag = candidate_tags[0].clone();
                emit_log(
                    &app,
                    &instance_id,
                    "info",
                    format!("[Mono] Installing {primary_tag} via headless installer..."),
                );
                let installer_jar = root.join("meta").join(format!("{primary_tag}-installer.jar"));
                download_file(&client, &installer_url, &installer_jar, None).await?;

                let lp = root.join("launcher_profiles.json");
                if !lp.exists() {
                    let _ = fs::write(&lp, r#"{"profiles":{}}"#);
                }

                let java_c = java_exe.clone();
                let jar_c = installer_jar.clone();
                let root_c = root.clone();
                let out = tauri::async_runtime::spawn_blocking(move || {
                    let mut cmd = Command::new(&java_c);
                    cmd.args(["-jar", &jar_c.to_string_lossy(), "--installClient", &root_c.to_string_lossy()]);
                    #[cfg(windows)]
                    {
                        use std::os::windows::process::CommandExt;
                        cmd.creation_flags(0x08000000);
                    }
                    cmd.output()
                })
                .await
                .map_err(|e| e.to_string())?
                .map_err(|e| format!("Loader installer failed: {e}"))?;
                if !out.status.success() {
                    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
                    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
                    let detail = if !stderr.is_empty() { stderr } else { stdout };
                    return Err(format!("Modloader installation failed: {detail}"));
                }
                resolved_profile = find_profile(&candidate_tags);
            }

            let Some((loader_tag, loader_profile_path)) = resolved_profile else {
                return Err(format!(
                    "Modloader profile JSON not found after installing {}",
                    candidate_tags[0]
                ));
            };

            {
                let raw = fs::read_to_string(&loader_profile_path).map_err(|e| e.to_string())?;
                let ljson: Value = serde_json::from_str(&raw).map_err(|e| e.to_string())?;
                if let Some(mc) = ljson.get("mainClass").and_then(|v| v.as_str()) {
                    main_class = mc.to_string();
                }
                if let Some(libs) = ljson.get("libraries").and_then(|l| l.as_array()) {
                    for lib in libs {
                        if let Some(rel) = lib.pointer("/downloads/artifact/path").and_then(|v| v.as_str()) {
                            let dest = lib_root.join(rel);
                            if dest.exists() {
                                classpath_entries.push(dest);
                            }
                        } else if let Some(name) = lib.get("name").and_then(|n| n.as_str()) {
                            if let Some(rel) = maven_coords_to_path(name) {
                                let dest = lib_root.join(rel);
                                if dest.exists() {
                                    classpath_entries.push(dest);
                                }
                            }
                        }
                    }
                }
                collect_json_args(ljson.pointer("/arguments/jvm").and_then(|a| a.as_array()), |s| {
                    let mut resolved = s
                        .replace("${library_directory}", &lib_root.to_string_lossy())
                        .replace("${classpath_separator}", ";")
                        .replace("${version_name}", &loader_tag);
                    if resolved.starts_with("-DignoreList=") {
                        let mc_jar = format!("{}.jar", inst.mc_version);
                        if !resolved.split(',').any(|p| p == mc_jar) {
                            resolved.push(',');
                            resolved.push_str(&mc_jar);
                        }
                    }
                    extra_jvm_args.push(resolved);
                });
                collect_json_args(ljson.pointer("/arguments/game").and_then(|a| a.as_array()), |s| {
                    extra_game_args.push(s.to_string());
                });
                if let Some(mc_args) = ljson.get("minecraftArguments").and_then(|v| v.as_str()) {
                    extract_legacy_extra_game_args(mc_args, &mut extra_game_args);
                }
            }
        }
    }

    // Deduplicate downloads by destination path to avoid parallel write collisions on Windows
    let mut seen_dests = std::collections::HashSet::new();
    let mut unique_downloads = Vec::with_capacity(downloads_queue.len());
    let mut native_jars = Vec::new();
    for (url, dest, sha1, is_native) in downloads_queue {
        if is_native {
            native_jars.push(dest.clone());
        }
        if seen_dests.insert(dest.clone()) {
            unique_downloads.push((url, dest, sha1));
        }
    }

    // Download libraries in parallel (respecting max_concurrent_downloads)
    let settings = storage::load_settings();
    let max_dl = settings.max_concurrent_downloads.clamp(2, 32) as usize;
    let total_libs = unique_downloads.len() as u64;
    emit_progress(&app, &instance_id, "libraries", 0, total_libs, "Libraries");
    let sem = Arc::new(Semaphore::new(max_dl));
    let completed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let mut handles = Vec::new();

    for (url, dest, sha1) in unique_downloads {
        let permit_sem = sem.clone();
        let c = client.clone();
        let app_c = app.clone();
        let iid_c = instance_id.clone();
        let done_c = completed.clone();
        handles.push(tokio::spawn(async move {
            let _permit = permit_sem.acquire().await.map_err(|e| e.to_string())?;
            download_file(&c, &url, &dest, sha1.as_deref()).await?;
            let n = done_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
            if n % 4 == 0 || n == total_libs {
                emit_progress(&app_c, &iid_c, "libraries", n, total_libs, "Libraries");
            }
            Ok::<(), String>(())
        }));
    }
    let mut first_lib_err: Option<String> = None;
    for h in handles {
        match h.await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_lib_err.is_none() {
                    first_lib_err = Some(e);
                }
            }
            Err(e) => {
                if first_lib_err.is_none() {
                    first_lib_err = Some(e.to_string());
                }
            }
        }
    }
    if let Some(e) = first_lib_err {
        return Err(e);
    }

    // Extract native DLLs safely using enclosed_name() (prevents Zip-Slip via backslashes/..)
    for njar in native_jars {
        if let Ok(file) = fs::File::open(&njar) {
            if let Ok(mut archive) = zip::ZipArchive::new(file) {
                for i in 0..archive.len() {
                    if let Ok(mut entry) = archive.by_index(i) {
                        let Some(rel) = entry.enclosed_name() else {
                            continue;
                        };
                        if rel.components().count() != 1 {
                            continue;
                        }
                        let Some(fname) = rel.file_name().and_then(|s| s.to_str()) else {
                            continue;
                        };
                        if fname.ends_with(".dll") && storage::safe_single_component(fname).is_ok() {
                            let out = natives_dir.join(fname);
                            if let Ok(mut f) = fs::File::create(&out) {
                                let _ = std::io::copy(&mut entry, &mut f);
                            }
                        }
                    }
                }
            }
        }
    }

    // 6. Download Assets
    let game_dir = storage::instance_game_dir(&instance_id);
    fs::create_dir_all(&game_dir).map_err(|e| e.to_string())?;
    let assets_dir = root.join("assets");
    let mut effective_assets_dir = assets_dir.clone();
    let asset_index_id = version_json
        .pointer("/assetIndex/id")
        .and_then(|v| v.as_str())
        .unwrap_or("legacy")
        .to_string();
    if let Some(asset_index_url) = version_json.pointer("/assetIndex/url").and_then(|v| v.as_str()) {
        let asset_index_sha1 = version_json.pointer("/assetIndex/sha1").and_then(|v| v.as_str());
        let idx_path = assets_dir.join("indexes").join(format!("{asset_index_id}.json"));
        download_file(&client, asset_index_url, &idx_path, asset_index_sha1).await?;

        let raw_idx = fs::read_to_string(&idx_path).map_err(|e| e.to_string())?;
        let idx_val: Value = serde_json::from_str(&raw_idx).map_err(|e| e.to_string())?;
        if let Some(objects) = idx_val.get("objects").and_then(|o| o.as_object()) {
            let mut missing_assets = Vec::new();
            let mut seen_hashes = std::collections::HashSet::new();
            for (_name, obj) in objects {
                if let Some(hash) = obj.get("hash").and_then(|h| h.as_str()) {
                    if hash.len() >= 2 && hash.is_ascii() && seen_hashes.insert(hash.to_string()) {
                        let prefix = &hash[0..2];
                        let dest = assets_dir.join("objects").join(prefix).join(hash);
                        if !dest.exists() {
                            let url = format!("https://resources.download.minecraft.net/{prefix}/{hash}");
                            missing_assets.push((url, dest, hash.to_string()));
                        }
                    }
                }
            }
            let total_assets = missing_assets.len() as u64;
            if total_assets > 0 {
                emit_progress(&app, &instance_id, "assets", 0, total_assets, "Assets");
                let a_sem = Arc::new(Semaphore::new(16));
                let a_done = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let a_failed = Arc::new(std::sync::atomic::AtomicU64::new(0));
                let mut a_handles = Vec::new();
                for (url, dest, hash) in missing_assets {
                    let ps = a_sem.clone();
                    let c = client.clone();
                    let app_c = app.clone();
                    let iid_c = instance_id.clone();
                    let d_c = a_done.clone();
                    let f_c = a_failed.clone();
                    a_handles.push(tokio::spawn(async move {
                        let _p = ps.acquire().await.map_err(|e| e.to_string())?;
                        if download_file(&c, &url, &dest, Some(&hash)).await.is_err() {
                            f_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let n = d_c.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                        if n % 25 == 0 || n == total_assets {
                            emit_progress(&app_c, &iid_c, "assets", n, total_assets, "Assets");
                        }
                        Ok::<(), String>(())
                    }));
                }
                for h in a_handles {
                    let _ = h.await;
                }
                let failed_count = a_failed.load(std::sync::atomic::Ordering::Relaxed);
                if failed_count > 0 {
                    emit_log(
                        &app,
                        &instance_id,
                        "warn",
                        format!("[Mono] Warning: {failed_count} asset files failed to download."),
                    );
                }
            }
            let is_virtual = idx_val.get("virtual").and_then(|v| v.as_bool()) == Some(true);
            let map_resources = idx_val.get("map_to_resources").and_then(|v| v.as_bool()) == Some(true);
            if is_virtual || map_resources {
                let target_root = if map_resources {
                    game_dir.join("resources")
                } else {
                    let vdir = assets_dir.join("virtual").join(&asset_index_id);
                    effective_assets_dir = vdir.clone();
                    vdir
                };
                for (rel_name, obj) in objects {
                    if let Some(hash) = obj.get("hash").and_then(|h| h.as_str()) {
                        if hash.len() >= 2 {
                            let src = assets_dir.join("objects").join(&hash[0..2]).join(hash);
                            let dst = target_root.join(rel_name);
                            if src.exists() && !dst.exists() {
                                if let Some(parent) = dst.parent() {
                                    let _ = fs::create_dir_all(parent);
                                }
                                let _ = fs::copy(&src, &dst);
                            }
                        }
                    }
                }
            }
        }
    }

    // 7. Build Classpath & JVM Args
    classpath_entries.push(client_jar_path);
    let mut unique_cp = Vec::new();
    let mut seen_cp = std::collections::HashSet::new();
    for p in classpath_entries {
        let s = p.to_string_lossy().to_string();
        if seen_cp.insert(s.clone()) {
            unique_cp.push(s);
        }
    }
    let classpath = unique_cp.join(";");

    let xmx_mb = inst.ram_mb.max(128);
    let xms_mb = (xmx_mb / 2).max(512).min(xmx_mb);
    let mut jvm_args: Vec<String> = vec![
        format!("-Xmx{xmx_mb}M"),
        format!("-Xms{xms_mb}M"),
        format!("-Djava.library.path={}", natives_dir.to_string_lossy()),
        "-Dminecraft.launcher.brand=Mono".to_string(),
        format!("-Dminecraft.launcher.version={}", env!("CARGO_PKG_VERSION")),
    ];

    if account.account_type == AccountType::Elyby {
        emit_progress(&app, &instance_id, "auth", 0, 1, "Ely.by authlib-injector");
        let injector_path = auth::ensure_authlib_injector().await?;
        jvm_args.push(format!("-javaagent:{}=ely.by", injector_path.to_string_lossy()));
    }

    if !inst.jvm_args.trim().is_empty() {
        for part in inst.jvm_args.split_whitespace() {
            jvm_args.push(part.to_string());
        }
    }
    jvm_args.extend(extra_jvm_args);
    jvm_args.push("-cp".to_string());
    jvm_args.push(classpath);
    jvm_args.push(main_class);

    // Game args
    jvm_args.extend([
        "--username".to_string(),
        account.username.clone(),
        "--version".to_string(),
        inst.mc_version.clone(),
        "--gameDir".to_string(),
        game_dir.to_string_lossy().to_string(),
        "--assetsDir".to_string(),
        effective_assets_dir.to_string_lossy().to_string(),
        "--assetIndex".to_string(),
        asset_index_id,
        "--uuid".to_string(),
        account.uuid.replace('-', ""),
        "--accessToken".to_string(),
        account.access_token.unwrap_or_else(|| "0".to_string()),
        "--userType".to_string(),
        match account.account_type {
            AccountType::Microsoft => "msa".to_string(),
            AccountType::Elyby => "mojang".to_string(),
            AccountType::Offline => "legacy".to_string(),
        },
        "--versionType".to_string(),
        "Mono".to_string(),
    ]);
    if inst.fullscreen {
        jvm_args.push("--fullscreen".to_string());
    } else if inst.window_width > 0 && inst.window_height > 0 {
        jvm_args.extend([
            "--width".to_string(),
            inst.window_width.to_string(),
            "--height".to_string(),
            inst.window_height.to_string(),
        ]);
    }
    if let Some(world) = quick_play_world.filter(|w| !w.trim().is_empty()) {
        if supports_quick_play(&inst.mc_version) {
            jvm_args.push("--quickPlaySingleplayer".to_string());
            jvm_args.push(world);
        }
    }
    jvm_args.extend(extra_game_args);

    if launch_guard.is_stopping() {
        return Err("Launch cancelled by user".into());
    }

    emit_progress(&app, &instance_id, "done", 1, 1, "Launching");
    emit_log(&app, &instance_id, "info", "[Mono] Starting Minecraft process...".to_string());

    let mut cmd = Command::new(&java_exe);
    cmd.current_dir(&game_dir)
        .args(&jvm_args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000);
    }

    let mut child: Child = cmd
        .spawn()
        .map_err(|e| format!("Failed starting Java process: {e}"))?;
    let pid = child.id();

    {
        let mut map = running.lock().map_err(|_| "Lock error")?;
        map.insert(instance_id.clone(), RunningEntry { pid, stopping: false });
    }
    launch_guard.disarm();

    if let Some(mut fresh) = storage::load_instances().into_iter().find(|i| i.id == instance_id) {
        fresh.last_played = Some(Utc::now().to_rfc3339());
        let _ = storage::save_instance(&fresh);
    } else {
        inst.last_played = Some(Utc::now().to_rfc3339());
        let _ = storage::save_instance(&inst);
    }
    emit_status(&app, &instance_id, "running", None);

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let app_out = app.clone();
    let iid_out = instance_id.clone();

    if let Some(out) = stdout {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(out);
            let mut buf = Vec::new();
            while let Ok(n) = reader.read_until(b'\n', &mut buf) {
                if n == 0 {
                    break;
                }
                let line = String::from_utf8_lossy(&buf)
                    .trim_end_matches(&['\r', '\n'][..])
                    .to_string();
                buf.clear();
                let lvl = if line.contains("/ERROR]") || line.contains("Exception") || line.contains("FATAL") {
                    "error"
                } else if line.contains("/WARN]") {
                    "warn"
                } else {
                    "info"
                };
                emit_log(&app_out, &iid_out, lvl, line);
            }
        });
    }

    let app_err = app.clone();
    let iid_err = instance_id.clone();
    if let Some(err) = stderr {
        std::thread::spawn(move || {
            let mut reader = BufReader::new(err);
            let mut buf = Vec::new();
            while let Ok(n) = reader.read_until(b'\n', &mut buf) {
                if n == 0 {
                    break;
                }
                let line = String::from_utf8_lossy(&buf)
                    .trim_end_matches(&['\r', '\n'][..])
                    .to_string();
                buf.clear();
                emit_log(&app_err, &iid_err, "error", line);
            }
        });
    }

    let started = std::time::Instant::now();
    let running_c = running.clone();
    let app_exit = app.clone();
    let iid_exit = instance_id.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let was_stopped = running_c
            .lock()
            .ok()
            .and_then(|mut map| map.remove(&iid_exit))
            .is_some_and(|e| e.stopping);
        let elapsed = started.elapsed().as_secs();
        let all = storage::load_instances();
        if let Some(mut updated) = all.into_iter().find(|i| i.id == iid_exit) {
            updated.play_time_sec += elapsed;
            let _ = storage::save_instance(&updated);
        }
        match status {
            Ok(s) => {
                let code = s.code().unwrap_or(0);
                let clean_exit = code == 0 || was_stopped;
                let st = if clean_exit { "idle" } else { "crashed" };
                emit_log(
                    &app_exit,
                    &iid_exit,
                    if clean_exit { "info" } else { "error" },
                    if was_stopped {
                        "[Mono] Process stopped by user".to_string()
                    } else {
                        format!("[Mono] Process exited with code {code}")
                    },
                );
                emit_status(&app_exit, &iid_exit, st, Some(code));
            }
            Err(e) => {
                emit_log(&app_exit, &iid_exit, "error", format!("[Mono] Process wait error: {e}"));
                emit_status(&app_exit, &iid_exit, if was_stopped { "idle" } else { "crashed" }, Some(-1));
            }
        }
        // Restore launcher window if it was hidden on launch
        let cfg = storage::load_settings();
        if cfg.close_on_launch {
            if let Some(win) = app_exit.get_webview_window("main") {
                let _ = win.show();
                let _ = win.unminimize();
                let _ = win.set_focus();
            }
        }
    });

    Ok(())
}

pub fn stop_instance(running: &RunningMap, instance_id: &str) -> Result<(), String> {
    let entry = {
        let mut map = running.lock().map_err(|_| "Lock error")?;
        if let Some(e) = map.get_mut(instance_id) {
            e.stopping = true;
            Some(*e)
        } else {
            None
        }
    };
    let Some(entry) = entry else {
        return Err("Instance is not running".into());
    };
    if entry.pid == 0 {
        return Ok(());
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let out = Command::new("taskkill")
            .args(["/PID", &entry.pid.to_string(), "/T", "/F"])
            .creation_flags(0x08000000)
            .output()
            .map_err(|e| format!("Failed stopping process: {e}"))?;
        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            if !err.is_empty() {
                return Err(format!("Failed stopping process: {err}"));
            }
        }
    }
    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &entry.pid.to_string()])
            .output();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maven_coords_handles_extension_and_classifier() {
        assert_eq!(
            maven_coords_to_path("org.ow2.asm:asm:9.7").as_deref(),
            Some("org/ow2/asm/asm/9.7/asm-9.7.jar")
        );
        assert_eq!(
            maven_coords_to_path("org.lwjgl:lwjgl:3.3.3:natives-windows").as_deref(),
            Some("org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3-natives-windows.jar")
        );
        assert_eq!(
            maven_coords_to_path("net.neoforged:srgutils:1.0.0@jar").as_deref(),
            Some("net/neoforged/srgutils/1.0.0/srgutils-1.0.0.jar")
        );
        assert_eq!(
            maven_coords_to_path("net.example:pack:2.0:extra@zip").as_deref(),
            Some("net/example/pack/2.0/pack-2.0-extra.zip")
        );
    }

    #[test]
    fn supports_quick_play_handles_snapshots_and_classic() {
        assert!(!supports_quick_play("1.19.4"));
        assert!(!supports_quick_play("23w13a"));
        assert!(!supports_quick_play("c0.30_01c"));
        assert!(!supports_quick_play("b1.7.3"));
        assert!(supports_quick_play("23w14a"));
        assert!(supports_quick_play("1.20"));
        assert!(supports_quick_play("1.21.4"));
        assert!(supports_quick_play("26.3"));
    }
}
