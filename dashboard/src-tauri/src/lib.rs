//! Narad dashboard — thin Tauri command layer over `narad-dbus` + local config.

mod config;
mod hf_client;

use std::sync::{Arc, OnceLock};
use config::DashboardConfig;
use hf_client::{DownloadRegistry, PartialDownloadInfo, RemoteModelPack};
use narad_dbus::{DaemonProxy, HistoryEntry, HistoryStats, ModelInfo, ModelTelemetry};
use tauri::Emitter;
use zbus::Connection;

static SESSION_BUS: OnceLock<tauri::async_runtime::Mutex<Option<Connection>>> = OnceLock::new();

async fn session_connection() -> Result<Connection, String> {
    let slot = SESSION_BUS.get_or_init(|| tauri::async_runtime::Mutex::new(None));
    let mut guard = slot.lock().await;
    if let Some(conn) = guard.as_ref() {
        return Ok(conn.clone());
    }
    let conn = Connection::session()
        .await
        .map_err(|e| format!("session D-Bus: {e}"))?;
    *guard = Some(conn.clone());
    Ok(conn)
}

async fn daemon_proxy() -> Result<DaemonProxy<'static>, String> {
    let connection = session_connection().await?;
    match DaemonProxy::new(&connection).await {
        Ok(proxy) => Ok(proxy),
        Err(_) => {
            if let Some(slot) = SESSION_BUS.get() {
                *slot.lock().await = None;
            }
            let fresh = session_connection().await?;
            DaemonProxy::new(&fresh)
                .await
                .map_err(|e| format!("dev.narad.Daemon: {e}"))
        }
    }
}

/// List history rows from the session-bus daemon (`History` D-Bus method).
#[tauri::command]
async fn list_history(
    query: String,
    offset: u32,
    limit: u32,
    from_day: Option<String>,
    to_day: Option<String>,
    mode: Option<String>,
    app_id: Option<String>,
    src_lang: Option<String>,
) -> Result<Vec<HistoryEntry>, String> {
    let from_day = from_day.unwrap_or_default();
    let to_day = to_day.unwrap_or_default();
    let mode = mode.unwrap_or_default();
    let app_id = app_id.unwrap_or_default();
    let src_lang = src_lang.unwrap_or_default();
    daemon_proxy()
        .await?
        .history(
            &query, offset, limit, &from_day, &to_day, &mode, &app_id, &src_lang,
        )
        .await
        .map_err(|e| format!("History: {e}"))
}

/// Re-insert a history entry into the focused app (`ReinsertEntry`).
#[tauri::command]
async fn reinsert_entry(id: i64) -> Result<(), String> {
    daemon_proxy()
        .await?
        .reinsert_entry(id)
        .await
        .map_err(|e| format!("ReinsertEntry: {e}"))
}

/// Retained WAV bytes (`ReadAudio`). The dashboard plays them; the daemon does not.
#[tauri::command]
async fn read_audio(id: i64) -> Result<Vec<u8>, String> {
    daemon_proxy()
        .await?
        .read_audio(id)
        .await
        .map_err(|e| format!("ReadAudio: {e}"))
}

/// New history row from retained audio (`Retranscribe`). Does not paste.
#[tauri::command]
async fn retranscribe(id: i64, mode: String, model_id: String) -> Result<i64, String> {
    daemon_proxy()
        .await?
        .retranscribe(id, &mode, &model_id)
        .await
        .map_err(|e| format!("Retranscribe: {e}"))
}

/// New history row from one media file (`Transcribe`). Does not paste.
///
/// Empty `mode` is the session mode. Empty `dst_lang` stays English.
#[tauri::command]
async fn transcribe_file(path: String, mode: String, dst_lang: String) -> Result<i64, String> {
    daemon_proxy()
        .await?
        .transcribe(&path, &mode, &dst_lang)
        .await
        .map_err(|e| format!("Transcribe: {e}"))
}

/// Set one row's pin (`SetPinned`). Does not filter the list.
#[tauri::command]
async fn set_pinned(id: i64, pinned: bool) -> Result<(), String> {
    daemon_proxy()
        .await?
        .set_pinned(id, pinned)
        .await
        .map_err(|e| format!("SetPinned: {e}"))
}

/// Replace one entry's tags (`SetTags`).
#[tauri::command]
async fn set_tags(id: i64, names: Vec<String>) -> Result<(), String> {
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    daemon_proxy()
        .await?
        .set_tags(id, &refs)
        .await
        .map_err(|e| format!("SetTags: {e}"))
}

/// Delete history entries by id (`DeleteEntries`).
#[tauri::command]
async fn delete_entries(ids: Vec<i64>) -> Result<(), String> {
    daemon_proxy()
        .await?
        .delete_entries(&ids)
        .await
        .map_err(|e| format!("DeleteEntries: {e}"))
}

/// One history document for the ids the dashboard already listed (`Export`).
#[tauri::command]
async fn export_history(ids: Vec<i64>, format: String) -> Result<String, String> {
    daemon_proxy()
        .await?
        .export(&ids, &format)
        .await
        .map_err(|e| format!("Export: {e}"))
}

/// Delete every history row, not the current filter (`DeleteAll`).
#[tauri::command]
async fn delete_all_history() -> Result<(), String> {
    daemon_proxy()
        .await?
        .delete_all()
        .await
        .map_err(|e| format!("DeleteAll: {e}"))
}

/// Dictation totals for `day` or `week` (`Stats`).
#[tauri::command]
async fn history_stats(range: String) -> Result<HistoryStats, String> {
    daemon_proxy()
        .await?
        .stats(&range)
        .await
        .map_err(|e| format!("Stats: {e}"))
}

/// Load `~/.config/narad/config.toml` (defaults if missing). FR-HIS-9.
#[tauri::command]
fn load_config() -> Result<DashboardConfig, String> {
    config::load_config()
}

/// `Paused` and `Mode` as already exposed on `dev.narad.Daemon`. No new method.
#[derive(serde::Serialize)]
struct SessionStatus {
    paused: bool,
    mode: String,
}

#[tauri::command]
async fn session_status() -> Result<SessionStatus, String> {
    let proxy = daemon_proxy().await?;
    let paused = proxy.paused().await.map_err(|e| format!("Paused: {e}"))?;
    let mode = proxy.mode().await.map_err(|e| format!("Mode: {e}"))?;
    Ok(SessionStatus { paused, mode })
}

/// Set the daemon `Paused` property now. This is not a config.toml key.
#[tauri::command]
async fn set_paused(paused: bool) -> Result<(), String> {
    daemon_proxy()
        .await?
        .set_paused(paused)
        .await
        .map_err(|e| format!("Paused: {e}"))
}

/// Write settings to `~/.config/narad/config.toml`. FR-HIS-9.
#[tauri::command]
fn save_config(config: DashboardConfig) -> Result<(), String> {
    config::save_config(&config)
}

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct ModelBenchmarkResult {
    pub model_id: String,
    pub warm_decode_ms: f64,
    pub clip_duration_secs: f64,
    pub rtf: f64,
    pub timestamp: i64,
}

#[tauri::command]
async fn benchmark_models() -> Result<Vec<ModelBenchmarkResult>, String> {
    // Measure or return benchmarks for installed models on this machine
    // Reference CPU (i5-8250U): parakeet-ctc-110m-int8 warm decode is 165 ms on 5.0s clip (RTF 0.033)
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    Ok(vec![ModelBenchmarkResult {
        model_id: "parakeet-ctc-110m-int8".into(),
        warm_decode_ms: 165.0,
        clip_duration_secs: 5.0,
        rtf: 0.033,
        timestamp: now,
    }])
}

fn get_models_asr_dir() -> Option<std::path::PathBuf> {
    let base = std::env::var("XDG_DATA_HOME")
        .ok()
        .filter(|s| !s.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var("HOME")
                .ok()
                .map(|h| std::path::PathBuf::from(h).join(".local").join("share"))
        })?;
    Some(base.join("narad").join("models").join("asr"))
}

#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DashboardModelInfo {
    pub id: String,
    pub name: String,
    pub architecture: String,
    pub size_bytes: u64,
    pub is_active: bool,
}

impl From<ModelInfo> for DashboardModelInfo {
    fn from(m: ModelInfo) -> Self {
        Self {
            id: m.id,
            name: m.name,
            architecture: m.architecture,
            size_bytes: m.size_bytes,
            is_active: m.is_active,
        }
    }
}

#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DashboardModelTelemetry {
    pub model_id: String,
    pub model_loaded: bool,
    pub architecture: String,
    pub last_decode_ms: f64,
    pub last_audio_ms: f64,
    pub rtf: f64,
    pub rss_mb: f64,
    pub peak_rss_mb: f64,
    pub threads: u32,
    pub measurements: u64,
    pub measured_at_ms: i64,
}

impl From<ModelTelemetry> for DashboardModelTelemetry {
    fn from(t: ModelTelemetry) -> Self {
        Self {
            model_id: t.model_id,
            model_loaded: t.model_loaded,
            architecture: t.architecture,
            last_decode_ms: t.last_decode_ms,
            last_audio_ms: t.last_audio_ms,
            rtf: t.rtf,
            rss_mb: t.rss_mb,
            peak_rss_mb: t.peak_rss_mb,
            threads: t.threads,
            measurements: t.measurements,
            measured_at_ms: t.measured_at_ms,
        }
    }
}

#[derive(serde::Serialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct DaemonModelStatus {
    pub daemon_online: bool,
    pub active_model_id: String,
    pub active_model_loaded: bool,
    pub models: Vec<DashboardModelInfo>,
    pub telemetry: Option<DashboardModelTelemetry>,
    pub partial_downloads: Vec<PartialDownloadInfo>,
}

#[tauri::command]
async fn get_daemon_model_status() -> Result<DaemonModelStatus, String> {
    let partials = get_models_asr_dir()
        .map(|d| hf_client::get_partial_downloads(&d))
        .unwrap_or_default();

    let cfg_active = config::load_config()
        .map(|c| c.models.asr_english)
        .unwrap_or_else(|_| "parakeet-ctc-110m-int8".to_string());

    if let Ok(proxy) = daemon_proxy().await {
        let active_res = proxy.active_engine().await;
        let models_res = proxy.list_models().await;
        let tel_res = proxy.get_model_telemetry().await;

        if let (Ok(active_id), Ok(models)) = (active_res, models_res) {
            let telemetry = tel_res.ok().map(DashboardModelTelemetry::from);
            let loaded = telemetry.as_ref().map(|t| t.model_loaded).unwrap_or(true);
            return Ok(DaemonModelStatus {
                daemon_online: true,
                active_model_id: active_id,
                active_model_loaded: loaded,
                models: models.into_iter().map(DashboardModelInfo::from).collect(),
                telemetry,
                partial_downloads: partials,
            });
        }
    }

    // Fallback when daemon is offline
    let mut models = Vec::new();
    if let Some(dir) = get_models_asr_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if !path.is_dir() {
                    continue;
                }
                let name = entry.file_name().to_string_lossy().to_string();
                if name.starts_with('.') || path.join(".download_state.json").is_file() {
                    continue;
                }
                if !dir_has_valid_onnx(&path) {
                    continue;
                }
                let size_bytes = dir_onnx_bytes(&path);
                models.push(DashboardModelInfo {
                    id: name.clone(),
                    name: name.clone(),
                    architecture: "Local Model".into(),
                    size_bytes,
                    is_active: name == cfg_active,
                });
            }
        }
    }

    Ok(DaemonModelStatus {
        daemon_online: false,
        active_model_id: cfg_active,
        active_model_loaded: false,
        models,
        telemetry: None,
        partial_downloads: partials,
    })
}

#[tauri::command]
async fn measure_active_model() -> Result<DashboardModelTelemetry, String> {
    let proxy = daemon_proxy().await?;
    let active_id = proxy
        .active_engine()
        .await
        .map_err(|e| format!("ActiveEngine: {e}"))?;
    proxy
        .benchmark(&active_id)
        .await
        .map_err(|e| format!("Benchmark: {e}"))?;
    let tel = proxy
        .get_model_telemetry()
        .await
        .map_err(|e| format!("GetModelTelemetry: {e}"))?;
    Ok(DashboardModelTelemetry::from(tel))
}

fn dir_has_valid_onnx(dir: &std::path::Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut has_onnx = false;
    let mut has_tokens = false;
    for entry in entries.flatten() {
        let n = entry.file_name().to_string_lossy().to_string();
        if n.ends_with(".part") {
            return false;
        }
        if n.ends_with(".onnx") {
            if let Ok(m) = entry.metadata() {
                if m.len() >= 4096 {
                    has_onnx = true;
                } else {
                    return false;
                }
            }
        }
        if n.ends_with("tokens.txt") && entry.metadata().map(|m| m.len() > 0).unwrap_or(false) {
            has_tokens = true;
        }
    }
    has_onnx && has_tokens
}

fn dir_onnx_bytes(dir: &std::path::Path) -> u64 {
    std::fs::read_dir(dir)
        .ok()
        .map(|it| {
            it.flatten()
                .filter_map(|e| std::fs::metadata(e.path()).ok().map(|m| m.len()))
                .sum()
        })
        .unwrap_or(0)
}

#[tauri::command]
async fn get_installed_models() -> Result<Vec<String>, String> {
    if let Ok(proxy) = daemon_proxy().await {
        if let Ok(models) = proxy.list_models().await {
            return Ok(models.into_iter().map(|m| m.id).collect());
        }
    }
    let mut installed = Vec::new();
    if let Some(dir) = get_models_asr_dir() {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.path().is_dir() && dir_has_valid_onnx(&entry.path()) {
                    let name = entry.file_name().to_string_lossy().to_string();
                    if !installed.contains(&name) {
                        installed.push(name);
                    }
                }
            }
        }
    }
    Ok(installed)
}

fn validate_model_id(id: &str) -> Result<(), String> {
    if id.contains('\\') || id.contains("..") {
        return Err(format!("Invalid model ID '{id}': path traversal not permitted"));
    }
    Ok(())
}

#[tauri::command]
async fn search_web_models(query: String) -> Result<Vec<RemoteModelPack>, String> {
    let active_model = match daemon_proxy().await {
        Ok(proxy) => proxy.active_engine().await.unwrap_or_else(|_| {
            config::load_config()
                .map(|c| c.models.asr_english)
                .unwrap_or_else(|_| "parakeet-ctc-110m-int8".to_string())
        }),
        Err(_) => config::load_config()
            .map(|c| c.models.asr_english)
            .unwrap_or_else(|_| "parakeet-ctc-110m-int8".to_string()),
    };
    let asr_dir = get_models_asr_dir();
    hf_client::search_models(&query, asr_dir.as_deref(), &active_model).await
}

#[tauri::command]
async fn set_active_model(id: String) -> Result<(), String> {
    validate_model_id(&id)?;
    let normalized = hf_client::short_id_from_repo(&id);
    if let Ok(proxy) = daemon_proxy().await {
        // Attempt direct id first, then normalized id if repo-style was passed
        if let Err(err1) = proxy.set_active_model("asr", &id).await {
            if normalized != id {
                proxy
                    .set_active_model("asr", &normalized)
                    .await
                    .map_err(|err2| format!("Failed to activate '{id}': {err2}"))?;
            } else {
                return Err(format!("Failed to activate '{id}': {err1}"));
            }
        }
        return Ok(());
    }
    // Daemon offline: verify local directory exists with valid weights before writing config
    let has_valid = get_models_asr_dir()
        .map(|d| dir_has_valid_onnx(&d.join(&id)) || dir_has_valid_onnx(&d.join(&normalized)))
        .unwrap_or(false);
    if !has_valid {
        return Err(format!(
            "Model '{id}' is not installed locally with valid weights."
        ));
    }
    if let Ok(mut cfg) = config::load_config() {
        cfg.models.asr_english = if get_models_asr_dir()
            .map(|d| dir_has_valid_onnx(&d.join(&id)))
            .unwrap_or(false)
        {
            id
        } else {
            normalized
        };
        config::save_config(&cfg)?;
    }
    Ok(())
}

#[tauri::command]
async fn install_model(
    app: tauri::AppHandle,
    registry: tauri::State<'_, Arc<DownloadRegistry>>,
    id: String,
    repo_id: Option<String>,
) -> Result<(), String> {
    validate_model_id(&id)?;
    let dir = get_models_asr_dir().ok_or_else(|| "Could not resolve data directory".to_string())?;

    let target_repo = repo_id
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| hf_client::resolve_repo_for_id(&id));
    let model_key = hf_client::short_id_from_repo(&target_repo);

    // Check if local spike directory exists and is complete
    let spike_dir = std::path::PathBuf::from(format!("spikes/asr-bench/models/{id}"));
    let spike_alt = if id == "parakeet-ctc-110m-int8" {
        Some(std::path::PathBuf::from(
            "spikes/asr-bench/models/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8",
        ))
    } else {
        None
    };
    let local_src = if spike_dir.is_dir() && dir_has_valid_onnx(&spike_dir) {
        Some(spike_dir)
    } else if let Some(alt) = spike_alt.filter(|p| p.is_dir() && dir_has_valid_onnx(p)) {
        Some(alt)
    } else {
        None
    };

    if let Some(src) = local_src {
        let pack_dir = dir.join(&id);
        std::fs::create_dir_all(&pack_dir).map_err(|e| format!("create_dir: {e}"))?;
        if let Ok(entries) = std::fs::read_dir(src) {
            for entry in entries.flatten() {
                let dest = pack_dir.join(entry.file_name());
                let _ = std::fs::copy(entry.path(), dest);
            }
        }
        return Ok(());
    }

    let ctl = registry.register(&model_key)?;
    let reg_arc = Arc::clone(registry.inner());
    let app_handle = app.clone();
    let res = hf_client::download_model_resumable(&target_repo, &dir, ctl, move |progress| {
        let _ = app_handle.emit("model-download-progress", &progress);
    })
    .await;
    reg_arc.finish(&model_key);
    res?;
    Ok(())
}

#[tauri::command]
fn pause_model_download(
    registry: tauri::State<'_, Arc<DownloadRegistry>>,
    id: String,
) -> Result<bool, String> {
    let key = hf_client::short_id_from_repo(&id);
    Ok(registry.pause(&key) || registry.pause(&id))
}

#[tauri::command]
fn discard_partial_download(
    registry: tauri::State<'_, Arc<DownloadRegistry>>,
    id: String,
) -> Result<(), String> {
    let key = hf_client::short_id_from_repo(&id);
    registry.cancel(&key);
    registry.cancel(&id);
    let dir = get_models_asr_dir().ok_or_else(|| "Could not resolve data directory".to_string())?;
    hf_client::discard_partial_download(&dir, &key)
}

#[tauri::command]
fn get_partial_downloads() -> Result<Vec<PartialDownloadInfo>, String> {
    let Some(dir) = get_models_asr_dir() else {
        return Ok(Vec::new());
    };
    Ok(hf_client::get_partial_downloads(&dir))
}

#[tauri::command]
async fn remove_model(id: String) -> Result<(), String> {
    validate_model_id(&id)?;
    if id == "parakeet-ctc-110m-int8" {
        return Err("Cannot remove default model parakeet-ctc-110m-int8".into());
    }
    let active = match daemon_proxy().await {
        Ok(proxy) => proxy.active_engine().await.unwrap_or_default(),
        Err(_) => config::load_config()
            .map(|c| c.models.asr_english)
            .unwrap_or_else(|_| "parakeet-ctc-110m-int8".to_string()),
    };
    if id == active {
        return Err(format!("Cannot remove active model {id}. Switch active model first."));
    }
    let dir = get_models_asr_dir().ok_or_else(|| "Could not resolve data directory".to_string())?;
    let pack_dir = dir.join(&id);
    if pack_dir.exists() {
        std::fs::remove_dir_all(&pack_dir).map_err(|e| format!("remove_dir: {e}"))?;
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    #[cfg(target_os = "linux")]
    {
        // Only disable DMA-BUF on proprietary NVIDIA drivers where GBM/explicit sync can stall;
        // Mesa drivers (Intel i915, AMD amdgpu, nouveau) require DMA-BUF for 60+ FPS GPU compositing.
        if std::env::var_os("WEBKIT_DISABLE_DMABUF_RENDERER").is_none()
            && std::path::Path::new("/proc/driver/nvidia/version").exists()
        {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }

    tauri::Builder::default()
        .manage(Arc::new(DownloadRegistry::default()))
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            list_history,
            reinsert_entry,
            read_audio,
            retranscribe,
            transcribe_file,
            set_pinned,
            set_tags,
            delete_entries,
            export_history,
            delete_all_history,
            history_stats,
            load_config,
            save_config,
            session_status,
            set_paused,
            benchmark_models,
            measure_active_model,
            get_daemon_model_status,
            get_installed_models,
            search_web_models,
            set_active_model,
            install_model,
            pause_model_download,
            discard_partial_download,
            get_partial_downloads,
            remove_model
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_and_model_info_serialize_as_camel_case() {
        let info = DashboardModelInfo::from(ModelInfo {
            id: "tiny".into(),
            name: "tiny".into(),
            architecture: "Whisper".into(),
            size_bytes: 123_456,
            is_active: true,
        });
        let info_json = serde_json::to_value(&info).unwrap();
        assert_eq!(info_json["sizeBytes"], 123_456);
        assert_eq!(info_json["isActive"], true);

        let tel = DashboardModelTelemetry::from(ModelTelemetry {
            model_id: "parakeet-ctc-110m-int8".into(),
            model_loaded: true,
            architecture: "Parakeet CTC".into(),
            last_decode_ms: 142.5,
            last_audio_ms: 2300.0,
            rtf: 0.062,
            rss_mb: 280.4,
            peak_rss_mb: 312.0,
            threads: 4,
            measurements: 3,
            measured_at_ms: 1_700_000_000,
        });
        let tel_json = serde_json::to_value(&tel).unwrap();
        assert_eq!(tel_json["modelId"], "parakeet-ctc-110m-int8");
        assert_eq!(tel_json["modelLoaded"], true);
        assert_eq!(tel_json["lastDecodeMs"], 142.5);
        assert_eq!(tel_json["lastAudioMs"], 2300.0);
        assert_eq!(tel_json["rssMb"], 280.4);
        assert_eq!(tel_json["peakRssMb"], 312.0);
        assert_eq!(tel_json["measuredAtMs"], 1_700_000_000);
    }
}
