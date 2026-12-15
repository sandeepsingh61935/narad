//! Hugging Face Hub client with autocomplete ASR search and crash-resilient resumable downloads (FR-MDL-7, FR-MDL-8).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteModelPack {
    pub id: String,
    pub repo_id: String,
    pub name: String,
    pub description: String,
    pub architecture: String,
    pub size_mb: u64,
    pub is_downloaded: bool,
    pub is_active: bool,
    pub has_partial: bool,
    pub partial_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub model_id: String,
    pub repo_id: String,
    pub status: String,
    pub current_file: String,
    pub file_index: usize,
    pub total_files: usize,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub speed_bytes_per_sec: f64,
    pub eta_seconds: Option<u64>,
    pub pct: f64,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartialDownloadInfo {
    pub model_id: String,
    pub repo_id: String,
    pub bytes_downloaded: u64,
    pub total_bytes: u64,
    pub pct: f64,
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadFileSpec {
    filename: String,
    expected_size: u64,
    sha256: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DownloadStateFile {
    model_id: String,
    repo_id: String,
    total_bytes: u64,
    files: Vec<DownloadFileSpec>,
    updated_at: u64,
}

#[derive(Debug, Default)]
pub struct DownloadControl {
    pub paused: AtomicBool,
    pub cancelled: AtomicBool,
}

impl DownloadControl {
    pub fn request_pause(&self) {
        self.paused.store(true, Ordering::SeqCst);
    }

    pub fn request_cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }

    pub fn is_interrupted(&self) -> bool {
        self.paused.load(Ordering::SeqCst) || self.cancelled.load(Ordering::SeqCst)
    }
}

#[derive(Debug, Default)]
pub struct DownloadRegistry {
    active: Mutex<HashMap<String, Arc<DownloadControl>>>,
}

impl DownloadRegistry {
    pub fn register(&self, model_id: &str) -> Result<Arc<DownloadControl>, String> {
        let mut guard = self
            .active
            .lock()
            .map_err(|_| "download registry lock poisoned".to_string())?;
        if let Some(existing) = guard.get(model_id) {
            if !existing.is_interrupted() {
                return Err(format!("Download for '{model_id}' is already running"));
            }
        }
        let ctl = Arc::new(DownloadControl::default());
        guard.insert(model_id.to_string(), Arc::clone(&ctl));
        Ok(ctl)
    }

    pub fn pause(&self, model_id: &str) -> bool {
        if let Ok(guard) = self.active.lock() {
            if let Some(ctl) = guard.get(model_id) {
                ctl.request_pause();
                return true;
            }
        }
        false
    }

    pub fn cancel(&self, model_id: &str) -> bool {
        if let Ok(guard) = self.active.lock() {
            if let Some(ctl) = guard.get(model_id) {
                ctl.request_cancel();
                return true;
            }
        }
        false
    }

    pub fn finish(&self, model_id: &str) {
        if let Ok(mut guard) = self.active.lock() {
            guard.remove(model_id);
        }
    }
}

#[derive(Debug, Deserialize)]
struct HfModelSummary {
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HfLfsMeta {
    sha256: Option<String>,
    size: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct HfSibling {
    rfilename: String,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    lfs: Option<HfLfsMeta>,
}

#[derive(Debug, Deserialize)]
struct HfModelDetail {
    #[allow(dead_code)]
    id: String,
    #[serde(default)]
    siblings: Vec<HfSibling>,
}

const USER_AGENT: &str = "Narad-Desktop/0.1.0";
const HF_BASE: &str = "https://huggingface.co";
const STATE_FILENAME: &str = ".download_state.json";

#[derive(Clone)]
struct CachedCatalog {
    fetched_at: Instant,
    repos: Vec<String>,
}

static REPO_CACHE: OnceLock<Mutex<Option<CachedCatalog>>> = OnceLock::new();
static HTTP_CLIENT: OnceLock<Result<reqwest::Client, String>> = OnceLock::new();

fn repo_cache() -> &'static Mutex<Option<CachedCatalog>> {
    REPO_CACHE.get_or_init(|| Mutex::new(None))
}

fn shared_http_client() -> Result<&'static reqwest::Client, String> {
    match HTTP_CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(USER_AGENT)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .pool_max_idle_per_host(6)
            .build()
            .map_err(|e| format!("HTTP client init failed: {e}"))
    }) {
        Ok(client) => Ok(client),
        Err(err) => Err(err.clone()),
    }
}

fn curated_fallback_repos() -> Vec<&'static str> {
    vec![
        "csukuangfj/sherpa-onnx-whisper-tiny",
        "csukuangfj/sherpa-onnx-whisper-tiny.en",
        "csukuangfj/sherpa-onnx-whisper-base",
        "csukuangfj/sherpa-onnx-whisper-base.en",
        "csukuangfj/sherpa-onnx-whisper-small",
        "csukuangfj/sherpa-onnx-whisper-small.en",
        "csukuangfj/sherpa-onnx-whisper-medium",
        "csukuangfj/sherpa-onnx-whisper-medium.en",
        "csukuangfj/sherpa-onnx-whisper-large-v3",
        "csukuangfj/sherpa-onnx-whisper-turbo",
        "csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17",
        "csukuangfj/sherpa-onnx-moonshine-tiny-en-int8",
        "csukuangfj/sherpa-onnx-moonshine-base-en-int8",
        "csukuangfj/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8",
        "csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8",
        "csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26",
        "csukuangfj/sherpa-onnx-streaming-zipformer-en-20M-2023-02-17",
        "csukuangfj/sherpa-onnx-streaming-zipformer-bilingual-zh-en-2023-02-20",
    ]
}

/// Normalize catalog/alias ID into a Hugging Face repo ID.
pub fn resolve_repo_for_id(id: &str) -> String {
    let trimmed = id.trim();
    if trimmed.contains('/') {
        return trimmed.to_string();
    }
    match trimmed {
        "tiny" => "csukuangfj/sherpa-onnx-whisper-tiny".to_string(),
        "base" => "csukuangfj/sherpa-onnx-whisper-base".to_string(),
        "small" => "csukuangfj/sherpa-onnx-whisper-small".to_string(),
        "medium" => "csukuangfj/sherpa-onnx-whisper-medium".to_string(),
        "large-v3" => "csukuangfj/sherpa-onnx-whisper-large-v3".to_string(),
        "parakeet-ctc-110m-int8" => {
            "csukuangfj/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8".to_string()
        }
        "parakeet-tdt-0.6b-int8" => {
            "csukuangfj/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8".to_string()
        }
        other if other.starts_with("sherpa-onnx-") => format!("csukuangfj/{other}"),
        other => format!("csukuangfj/sherpa-onnx-{other}"),
    }
}

pub fn short_id_from_repo(repo_id: &str) -> String {
    repo_id
        .split('/')
        .last()
        .unwrap_or(repo_id)
        .trim_start_matches("sherpa-onnx-")
        .to_string()
}

/// Returns true for ASR model repos and rejects tooling/TTS/VAD/speaker repos.
pub fn is_asr_repo(repo_id: &str) -> bool {
    let lower = repo_id.to_ascii_lowercase();
    let excluded = [
        "cmake-deps",
        "wheels",
        "onnxruntime",
        "vits-",
        "-tts",
        "tts-",
        "kokoro",
        "matcha",
        "piper",
        "kitten",
        "silero",
        "-vad",
        "vad-",
        "speaker",
        "diarization",
        "punctuation",
        "punct-",
        "-kws",
        "kws-",
        "audio-tagging",
        "denoiser",
        "gtcrn",
        "dpdfnet",
        "spoken-language",
    ];
    if excluded.iter().any(|k| lower.contains(k)) {
        return false;
    }
    let asr_markers = [
        "whisper",
        "zipformer",
        "transducer",
        "parakeet",
        "moonshine",
        "sense-voice",
        "sensevoice",
        "ctc",
        "paraformer",
        "conformer",
        "nemo",
        "asr",
    ];
    asr_markers.iter().any(|m| lower.contains(m))
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Scan the local ASR models directory for interrupted/paused downloads with preserved `.part` bytes.
pub fn get_partial_downloads(asr_dir: &Path) -> Vec<PartialDownloadInfo> {
    let mut partials = Vec::new();
    let Ok(entries) = std::fs::read_dir(asr_dir) else {
        return partials;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let state_path = dir.join(STATE_FILENAME);
        if let Ok(raw) = std::fs::read_to_string(&state_path) {
            if let Ok(st) = serde_json::from_str::<DownloadStateFile>(&raw) {
                let bytes = compute_downloaded_bytes(&dir, &st.files);
                let pct = if st.total_bytes > 0 {
                    (bytes as f64 / st.total_bytes as f64 * 100.0).min(99.9)
                } else {
                    0.0
                };
                partials.push(PartialDownloadInfo {
                    model_id: st.model_id,
                    repo_id: st.repo_id,
                    bytes_downloaded: bytes,
                    total_bytes: st.total_bytes,
                    pct,
                    updated_at: st.updated_at,
                });
            }
        }
    }
    partials.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
    partials
}

/// Delete `.part` files and `.download_state.json` for a paused/failed download.
pub fn discard_partial_download(asr_dir: &Path, model_id: &str) -> Result<(), String> {
    let clean = short_id_from_repo(model_id);
    if clean.contains("..") || clean.contains('\\') || clean.contains('/') {
        return Err("Invalid model ID".into());
    }
    let dir = asr_dir.join(&clean);
    if !dir.exists() {
        return Ok(());
    }
    let state_path = dir.join(STATE_FILENAME);
    if state_path.exists() {
        let _ = std::fs::remove_file(&state_path);
    }
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.ends_with(".part"))
                .unwrap_or(false)
            {
                let _ = std::fs::remove_file(p);
            }
        }
    }
    // Remove directory if empty or contains no real weights
    let has_weights = std::fs::read_dir(&dir)
        .ok()
        .map(|it| {
            it.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.ends_with(".onnx"))
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    if !has_weights {
        let _ = std::fs::remove_dir_all(&dir);
    }
    Ok(())
}

/// Query Hugging Face Hub for Sherpa-ONNX speech models with cached autocomplete support.
pub async fn search_models(
    query: &str,
    installed_dir: Option<&Path>,
    active_model_id: &str,
) -> Result<Vec<RemoteModelPack>, String> {
    let client = shared_http_client()?;

    let trimmed = query.trim();
    let mut repo_ids: Vec<String> = curated_fallback_repos()
        .into_iter()
        .map(|s| s.to_string())
        .collect();

    // Check 15-minute in-memory catalog cache first for fast autocomplete
    let mut cached_repos = None;
    if let Ok(guard) = repo_cache().lock() {
        if let Some(c) = guard.as_ref() {
            if c.fetched_at.elapsed() < Duration::from_secs(900) {
                cached_repos = Some(c.repos.clone());
            }
        }
    }

    if let Some(cached) = cached_repos {
        for r in cached {
            if !repo_ids.contains(&r) {
                repo_ids.push(r);
            }
        }
    } else {
        // Fetch broad csukuangfj ASR catalog + whisper models
        let url_all = format!("{HF_BASE}/api/models?author=csukuangfj&search=sherpa-onnx&limit=150");
        let url_whisper =
            format!("{HF_BASE}/api/models?author=csukuangfj&search=sherpa-onnx-whisper&limit=60");
        let res_all = client.get(&url_all).timeout(Duration::from_secs(12)).send().await;
        let res_whisper = client.get(&url_whisper).timeout(Duration::from_secs(12)).send().await;
        let mut fetched = Vec::new();
        for resp in [res_all, res_whisper].into_iter().flatten() {
            if resp.status().is_success() {
                if let Ok(summaries) = resp.json::<Vec<HfModelSummary>>().await {
                    for s in summaries {
                        if is_asr_repo(&s.id) && !fetched.contains(&s.id) {
                            fetched.push(s.id);
                        }
                    }
                }
            }
        }
        if !fetched.is_empty() {
            if let Ok(mut guard) = repo_cache().lock() {
                *guard = Some(CachedCatalog {
                    fetched_at: Instant::now(),
                    repos: fetched.clone(),
                });
            }
            for r in fetched {
                if !repo_ids.contains(&r) {
                    repo_ids.push(r);
                }
            }
        }
    }

    // If user typed a specific non-empty query, also query Hugging Face directly so custom/newer models appear
    if !trimmed.is_empty() {
        let slug = trimmed.replace(' ', "-");
        let url = format!("{HF_BASE}/api/models?author=csukuangfj&search={slug}&limit=50");
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                if let Ok(summaries) = resp.json::<Vec<HfModelSummary>>().await {
                    for s in summaries {
                        if is_asr_repo(&s.id) && !repo_ids.contains(&s.id) {
                            repo_ids.push(s.id);
                        }
                    }
                }
            }
        }
        // Allow explicit owner/model entry
        if trimmed.contains('/') && !repo_ids.iter().any(|r| r.eq_ignore_ascii_case(trimmed)) {
            repo_ids.insert(0, trimmed.to_string());
        }
    }

    // Filter and rank by autocomplete token match
    let tokens: Vec<String> = trimmed
        .to_ascii_lowercase()
        .split(|c: char| c.is_whitespace() || c == '-' || c == '_')
        .filter(|t| !t.is_empty())
        .map(|s| s.to_string())
        .collect();

    let partials_map: HashMap<String, PartialDownloadInfo> = installed_dir
        .map(get_partial_downloads)
        .unwrap_or_default()
        .into_iter()
        .map(|p| (p.model_id.clone(), p))
        .collect();

    let mut scored_results: Vec<(i32, RemoteModelPack)> = Vec::new();
    for repo_id in repo_ids {
        if !is_asr_repo(&repo_id) && !(trimmed.contains('/') && repo_id.eq_ignore_ascii_case(trimmed)) {
            continue;
        }
        let short_id = short_id_from_repo(&repo_id);
        let arch = infer_architecture(&repo_id);
        let friendly = friendly_model_name(&repo_id);
        let haystack = format!("{repo_id} {short_id} {friendly} {arch}").to_ascii_lowercase();

        if !tokens.is_empty() && !tokens.iter().all(|tok| haystack.contains(tok.as_str())) {
            continue;
        }

        let score = if tokens.is_empty() {
            0
        } else {
            let q_low = trimmed.to_ascii_lowercase();
            if short_id.to_ascii_lowercase().starts_with(&q_low) {
                100
            } else if friendly.to_ascii_lowercase().starts_with(&q_low) {
                80
            } else if short_id.to_ascii_lowercase().contains(&q_low) {
                50
            } else {
                20
            }
        };

        let est_size = estimate_size_mb(&repo_id);
        let partial = partials_map.get(&short_id);
        let is_downloaded = installed_dir
            .map(|d| dir_has_valid_weights(&d.join(&short_id)) || dir_has_valid_weights(&d.join(repo_id.split('/').last().unwrap_or(&short_id))))
            .unwrap_or(false);

        let is_active = short_id == active_model_id
            || repo_id.split('/').last().unwrap_or("") == active_model_id
            || repo_id == active_model_id;

        scored_results.push((
            score,
            RemoteModelPack {
                id: short_id,
                repo_id: repo_id.clone(),
                name: friendly,
                description: model_description(&repo_id, &arch),
                architecture: arch,
                size_mb: est_size,
                is_downloaded,
                is_active,
                has_partial: partial.is_some() && !is_downloaded,
                partial_bytes: partial.map(|p| p.bytes_downloaded).unwrap_or(0),
                total_bytes: partial.map(|p| p.total_bytes).unwrap_or(0),
            },
        ));
    }

    scored_results.sort_by(|(sa, a), (sb, b)| {
        sb.cmp(sa)
            .then_with(|| b.has_partial.cmp(&a.has_partial))
            .then_with(|| b.is_active.cmp(&a.is_active))
            .then_with(|| b.is_downloaded.cmp(&a.is_downloaded))
            .then_with(|| a.size_mb.cmp(&b.size_mb))
    });

    Ok(scored_results.into_iter().map(|(_, m)| m).take(60).collect())
}

fn dir_has_valid_weights(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    if dir.join(STATE_FILENAME).is_file() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut has_onnx = false;
    let mut has_tokens = false;
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            return false;
        }
        if name.ends_with(".onnx") {
            if let Ok(meta) = entry.metadata() {
                if meta.len() >= 4096 {
                    has_onnx = true;
                } else {
                    return false;
                }
            }
        }
        if name.ends_with("tokens.txt") {
            if let Ok(meta) = entry.metadata() {
                if meta.len() > 0 {
                    has_tokens = true;
                }
            }
        }
    }
    has_onnx && has_tokens
}

fn part_file_path(dest_file: &Path) -> PathBuf {
    let name = dest_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("file");
    dest_file.with_file_name(format!(".{name}.part"))
}

fn compute_downloaded_bytes(pack_dir: &Path, files: &[DownloadFileSpec]) -> u64 {
    let mut total = 0u64;
    for f in files {
        let dest = pack_dir.join(&f.filename);
        let part = part_file_path(&dest);
        if dest.is_file() {
            if let Ok(m) = std::fs::metadata(&dest) {
                total = total.saturating_add(m.len());
                continue;
            }
        }
        if part.is_file() {
            if let Ok(m) = std::fs::metadata(&part) {
                total = total.saturating_add(m.len());
            }
        }
    }
    total
}

fn verify_sha256_file(path: &Path, expected_hex: &str) -> Result<(), String> {
    let mut file = std::fs::File::open(path)
        .map_err(|e| format!("Failed to open {} for SHA-256 verification: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = std::io::Read::read(&mut file, &mut buf)
            .map_err(|e| format!("Read error verifying {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let actual = format!("{:x}", hasher.finalize());
    if !actual.eq_ignore_ascii_case(expected_hex) {
        return Err(format!(
            "SHA-256 mismatch on {}: expected {expected_hex}, got {actual}",
            path.display()
        ));
    }
    Ok(())
}

/// Resumable, byte-range download of a Hugging Face model pack with retry & progress streaming.
pub async fn download_model_resumable(
    repo_id_or_alias: &str,
    target_dir: &Path,
    control: Arc<DownloadControl>,
    on_progress: impl Fn(DownloadProgress),
) -> Result<PathBuf, String> {
    let full_repo = resolve_repo_for_id(repo_id_or_alias);
    let clean_id = short_id_from_repo(&full_repo);

    if clean_id.is_empty()
        || clean_id.contains("..")
        || clean_id.contains('\\')
        || clean_id.contains('/')
    {
        return Err("Invalid model repository path".into());
    }

    let pack_dir = target_dir.join(&clean_id);
    std::fs::create_dir_all(&pack_dir)
        .map_err(|e| format!("Failed to create model directory {}: {e}", pack_dir.display()))?;

    let state_path = pack_dir.join(STATE_FILENAME);

    on_progress(DownloadProgress {
        model_id: clean_id.clone(),
        repo_id: full_repo.clone(),
        status: "resolving".into(),
        current_file: String::new(),
        file_index: 0,
        total_files: 0,
        bytes_downloaded: 0,
        total_bytes: 0,
        speed_bytes_per_sec: 0.0,
        eta_seconds: None,
        pct: 0.0,
        message: format!("Resolving {full_repo} metadata..."),
    });

    let client = shared_http_client()?;

    // Resolve file list (using ?blobs=true for exact byte sizes & sha256)
    let file_specs: Vec<DownloadFileSpec> = match fetch_repo_file_specs(client, &full_repo).await {
        Ok(specs) => specs,
        Err(fetch_err) => {
            // If offline right now but we have a saved .download_state.json, report preserved bytes
            if let Ok(raw) = std::fs::read_to_string(&state_path) {
                if let Ok(saved) = serde_json::from_str::<DownloadStateFile>(&raw) {
                    let preserved = compute_downloaded_bytes(&pack_dir, &saved.files);
                    let pct = if saved.total_bytes > 0 {
                        preserved as f64 / saved.total_bytes as f64 * 100.0
                    } else {
                        0.0
                    };
                    on_progress(DownloadProgress {
                        model_id: clean_id.clone(),
                        repo_id: full_repo.clone(),
                        status: "paused".into(),
                        current_file: String::new(),
                        file_index: 0,
                        total_files: saved.files.len(),
                        bytes_downloaded: preserved,
                        total_bytes: saved.total_bytes,
                        speed_bytes_per_sec: 0.0,
                        eta_seconds: None,
                        pct,
                        message: format!(
                            "Offline: {fetch_err}. Preserved {} on disk.",
                            format_bytes_human(preserved)
                        ),
                    });
                }
            }
            return Err(fetch_err);
        }
    };

    if file_specs.is_empty() {
        let _ = std::fs::remove_dir(&pack_dir);
        return Err("No supported ONNX speech recognition weights found in repository".into());
    }

    let total_bytes: u64 = file_specs.iter().map(|f| f.expected_size).sum();
    let total_files = file_specs.len();

    // Persist download state immediately so crashes/power-loss can resume accurately
    let state_data = DownloadStateFile {
        model_id: clean_id.clone(),
        repo_id: full_repo.clone(),
        total_bytes,
        files: file_specs.clone(),
        updated_at: unix_now_secs(),
    };
    if let Ok(json) = serde_json::to_string_pretty(&state_data) {
        let _ = std::fs::write(&state_path, json);
    }

    let mut completed_files_bytes: u64 = 0;

    for (idx, spec) in file_specs.iter().enumerate() {
        let dest_path = pack_dir.join(&spec.filename);
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create_dir: {e}"))?;
        }

        // Check if file already completed and verified on disk
        if dest_path.is_file() {
            if let Ok(meta) = std::fs::metadata(&dest_path) {
                let size_ok = spec.expected_size == 0 || meta.len() == spec.expected_size;
                let hash_ok = spec
                    .sha256
                    .as_deref()
                    .map(|h| verify_sha256_file(&dest_path, h).is_ok())
                    .unwrap_or(true);
                if size_ok && hash_ok && meta.len() > 0 {
                    completed_files_bytes = completed_files_bytes.saturating_add(meta.len());
                    let pct = if total_bytes > 0 {
                        (completed_files_bytes as f64 / total_bytes as f64) * 100.0
                    } else {
                        ((idx + 1) as f64 / total_files as f64) * 100.0
                    };
                    on_progress(DownloadProgress {
                        model_id: clean_id.clone(),
                        repo_id: full_repo.clone(),
                        status: "downloading".into(),
                        current_file: spec.filename.clone(),
                        file_index: idx + 1,
                        total_files,
                        bytes_downloaded: completed_files_bytes,
                        total_bytes,
                        speed_bytes_per_sec: 0.0,
                        eta_seconds: None,
                        pct,
                        message: format!("Verified {} ({}/{total_files})", spec.filename, idx + 1),
                    });
                    continue;
                }
            }
        }

        let part_path = part_file_path(&dest_path);
        let file_url = format!("{HF_BASE}/{full_repo}/resolve/main/{}", spec.filename);

        // Retry loop with Range resume for transient network drops
        let max_attempts = 6;
        let mut attempt = 0;

        loop {
            if control.is_interrupted() {
                let preserved = compute_downloaded_bytes(&pack_dir, &file_specs);
                let pct = if total_bytes > 0 {
                    preserved as f64 / total_bytes as f64 * 100.0
                } else {
                    0.0
                };
                let status = if control.cancelled.load(Ordering::SeqCst) {
                    "cancelled"
                } else {
                    "paused"
                };
                on_progress(DownloadProgress {
                    model_id: clean_id.clone(),
                    repo_id: full_repo.clone(),
                    status: status.into(),
                    current_file: spec.filename.clone(),
                    file_index: idx + 1,
                    total_files,
                    bytes_downloaded: preserved,
                    total_bytes,
                    speed_bytes_per_sec: 0.0,
                    eta_seconds: None,
                    pct,
                    message: format!(
                        "Paused at {} / {} — downloaded bytes preserved",
                        format_bytes_human(preserved),
                        format_bytes_human(total_bytes)
                    ),
                });
                return Err(format!("Download {status} (bytes preserved on disk)"));
            }

            let existing_len = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);

            // If .part already equals expected size, verify and promote without HTTP request
            if spec.expected_size > 0 && existing_len == spec.expected_size {
                break;
            }
            if spec.expected_size > 0 && existing_len > spec.expected_size {
                let _ = std::fs::remove_file(&part_path);
            }
            let resume_from = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);

            let mut req = client.get(&file_url);
            if resume_from > 0 {
                req = req.header(reqwest::header::RANGE, format!("bytes={resume_from}-"));
            }

            let resp_result = req.send().await;
            let mut resp = match resp_result {
                Ok(r) => r,
                Err(e) => {
                    attempt += 1;
                    if attempt >= max_attempts {
                        let preserved = compute_downloaded_bytes(&pack_dir, &file_specs);
                        on_progress(DownloadProgress {
                            model_id: clean_id.clone(),
                            repo_id: full_repo.clone(),
                            status: "paused".into(),
                            current_file: spec.filename.clone(),
                            file_index: idx + 1,
                            total_files,
                            bytes_downloaded: preserved,
                            total_bytes,
                            speed_bytes_per_sec: 0.0,
                            eta_seconds: None,
                            pct: if total_bytes > 0 {
                                preserved as f64 / total_bytes as f64 * 100.0
                            } else {
                                0.0
                            },
                            message: format!(
                                "Network error on {} ({e}). Preserved {} — click Resume when back online.",
                                spec.filename,
                                format_bytes_human(preserved)
                            ),
                        });
                        return Err(format!(
                            "Network interruption at {} (progress saved): {e}",
                            format_bytes_human(preserved)
                        ));
                    }
                    let wait_secs = (1u64 << attempt.min(4)).min(15);
                    let preserved = compute_downloaded_bytes(&pack_dir, &file_specs);
                    on_progress(DownloadProgress {
                        model_id: clean_id.clone(),
                        repo_id: full_repo.clone(),
                        status: "downloading".into(),
                        current_file: spec.filename.clone(),
                        file_index: idx + 1,
                        total_files,
                        bytes_downloaded: preserved,
                        total_bytes,
                        speed_bytes_per_sec: 0.0,
                        eta_seconds: None,
                        pct: if total_bytes > 0 {
                            preserved as f64 / total_bytes as f64 * 100.0
                        } else {
                            0.0
                        },
                        message: format!(
                            "Network drop — retrying {} in {wait_secs}s (attempt {attempt}/{max_attempts})...",
                            spec.filename
                        ),
                    });
                    let _ = tauri::async_runtime::spawn_blocking(move || {
                        std::thread::sleep(Duration::from_secs(wait_secs));
                    })
                    .await;
                    continue;
                }
            };

            let status_code = resp.status();
            if status_code == reqwest::StatusCode::RANGE_NOT_SATISFIABLE {
                // Verify whether part is complete or stale
                if spec.expected_size > 0 && resume_from >= spec.expected_size {
                    break;
                }
                let _ = std::fs::remove_file(&part_path);
                continue;
            }
            if !status_code.is_success() {
                return Err(format!(
                    "Failed to download {}: HTTP {status_code}",
                    spec.filename
                ));
            }

            let is_partial = status_code == reqwest::StatusCode::PARTIAL_CONTENT;
            let mut file_written: u64;
            let mut out_file = if is_partial && resume_from > 0 {
                file_written = resume_from;
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&part_path)
                    .map_err(|e| format!("Failed to open .part {}: {e}", part_path.display()))?
            } else {
                file_written = 0;
                std::fs::OpenOptions::new()
                    .create(true)
                    .write(true)
                    .truncate(true)
                    .open(&part_path)
                    .map_err(|e| format!("Failed to create .part {}: {e}", part_path.display()))?
            };

            // Determine exact expected size for this file if API didn't know it
            let file_expected_total = if spec.expected_size > 0 {
                spec.expected_size
            } else if is_partial {
                resp.content_length().map(|l| resume_from + l).unwrap_or(0)
            } else {
                resp.content_length().unwrap_or(0)
            };
            let effective_total_bytes = total_bytes.max(completed_files_bytes + file_expected_total);

            let mut last_emit = Instant::now();
            let mut speed_window_start = Instant::now();
            let mut speed_window_bytes: u64 = 0;
            let mut ema_speed: f64 = 0.0;
            let mut stream_err: Option<String> = None;

            loop {
                if control.is_interrupted() {
                    let _ = out_file.flush();
                    let preserved = completed_files_bytes + file_written;
                    let status = if control.cancelled.load(Ordering::SeqCst) {
                        "cancelled"
                    } else {
                        "paused"
                    };
                    on_progress(DownloadProgress {
                        model_id: clean_id.clone(),
                        repo_id: full_repo.clone(),
                        status: status.into(),
                        current_file: spec.filename.clone(),
                        file_index: idx + 1,
                        total_files,
                        bytes_downloaded: preserved,
                        total_bytes: effective_total_bytes,
                        speed_bytes_per_sec: 0.0,
                        eta_seconds: None,
                        pct: if effective_total_bytes > 0 {
                            preserved as f64 / effective_total_bytes as f64 * 100.0
                        } else {
                            0.0
                        },
                        message: format!(
                            "Paused at {} / {} — bytes preserved",
                            format_bytes_human(preserved),
                            format_bytes_human(effective_total_bytes)
                        ),
                    });
                    return Err(format!("Download {status} (bytes preserved on disk)"));
                }

                match resp.chunk().await {
                    Ok(Some(chunk)) => {
                        out_file
                            .write_all(&chunk)
                            .map_err(|e| format!("Disk write error on {}: {e}", spec.filename))?;
                        let chunk_len = chunk.len() as u64;
                        file_written = file_written.saturating_add(chunk_len);
                        speed_window_bytes = speed_window_bytes.saturating_add(chunk_len);

                        let win_dt = speed_window_start.elapsed().as_secs_f64();
                        if win_dt >= 0.4 {
                            let inst_speed = speed_window_bytes as f64 / win_dt;
                            ema_speed = if ema_speed <= 1.0 {
                                inst_speed
                            } else {
                                ema_speed * 0.65 + inst_speed * 0.35
                            };
                            speed_window_start = Instant::now();
                            speed_window_bytes = 0;
                        }

                        if last_emit.elapsed() >= Duration::from_millis(120) {
                            let _ = out_file.flush();
                            let bytes_now = completed_files_bytes + file_written;
                            let pct = if effective_total_bytes > 0 {
                                (bytes_now as f64 / effective_total_bytes as f64 * 100.0).min(99.9)
                            } else {
                                ((idx as f64) / total_files as f64) * 100.0
                            };
                            let eta_seconds = if ema_speed > 1024.0 && effective_total_bytes > bytes_now {
                                Some(((effective_total_bytes - bytes_now) as f64 / ema_speed).ceil() as u64)
                            } else {
                                None
                            };
                            on_progress(DownloadProgress {
                                model_id: clean_id.clone(),
                                repo_id: full_repo.clone(),
                                status: "downloading".into(),
                                current_file: spec.filename.clone(),
                                file_index: idx + 1,
                                total_files,
                                bytes_downloaded: bytes_now,
                                total_bytes: effective_total_bytes,
                                speed_bytes_per_sec: ema_speed,
                                eta_seconds,
                                pct,
                                message: format!(
                                    "Downloading {} ({}/{total_files})",
                                    spec.filename,
                                    idx + 1
                                ),
                            });
                            last_emit = Instant::now();
                        }
                    }
                    Ok(None) => {
                        out_file
                            .flush()
                            .map_err(|e| format!("Disk flush error on {}: {e}", spec.filename))?;
                        break;
                    }
                    Err(e) => {
                        let _ = out_file.flush();
                        stream_err = Some(e.to_string());
                        break;
                    }
                }
            }

            if let Some(err_msg) = stream_err {
                attempt += 1;
                if attempt >= max_attempts {
                    let preserved = completed_files_bytes + file_written;
                    on_progress(DownloadProgress {
                        model_id: clean_id.clone(),
                        repo_id: full_repo.clone(),
                        status: "paused".into(),
                        current_file: spec.filename.clone(),
                        file_index: idx + 1,
                        total_files,
                        bytes_downloaded: preserved,
                        total_bytes: effective_total_bytes,
                        speed_bytes_per_sec: 0.0,
                        eta_seconds: None,
                        pct: if effective_total_bytes > 0 {
                            preserved as f64 / effective_total_bytes as f64 * 100.0
                        } else {
                            0.0
                        },
                        message: format!(
                            "Connection lost on {} ({err_msg}). Preserved {} — click Resume.",
                            spec.filename,
                            format_bytes_human(preserved)
                        ),
                    });
                    return Err(format!(
                        "Stream error on {} at {} (bytes preserved): {err_msg}",
                        spec.filename,
                        format_bytes_human(preserved)
                    ));
                }
                let wait_secs = (1u64 << attempt.min(4)).min(15);
                let _ = tauri::async_runtime::spawn_blocking(move || {
                    std::thread::sleep(Duration::from_secs(wait_secs));
                })
                .await;
                continue;
            }

            // Stream finished without error
            if file_expected_total > 0 && file_written < file_expected_total {
                // Server closed early; retry Range resume from file_written
                attempt += 1;
                if attempt >= max_attempts {
                    return Err(format!(
                        "Incomplete download for {} ({file_written}/{file_expected_total} bytes preserved)",
                        spec.filename
                    ));
                }
                let _ = tauri::async_runtime::spawn_blocking(|| {
                    std::thread::sleep(Duration::from_secs(2));
                })
                .await;
                continue;
            }
            break;
        }

        // Verify SHA-256 checksum if provided by Hugging Face LFS metadata
        if let Some(expected_sha) = spec.sha256.as_deref() {
            on_progress(DownloadProgress {
                model_id: clean_id.clone(),
                repo_id: full_repo.clone(),
                status: "verifying".into(),
                current_file: spec.filename.clone(),
                file_index: idx + 1,
                total_files,
                bytes_downloaded: completed_files_bytes + spec.expected_size,
                total_bytes,
                speed_bytes_per_sec: 0.0,
                eta_seconds: None,
                pct: if total_bytes > 0 {
                    ((completed_files_bytes + spec.expected_size) as f64 / total_bytes as f64 * 100.0).min(99.9)
                } else {
                    99.0
                },
                message: format!("Verifying SHA-256 of {}...", spec.filename),
            });
            if let Err(hash_err) = verify_sha256_file(&part_path, expected_sha) {
                let _ = std::fs::remove_file(&part_path);
                return Err(hash_err);
            }
        }

        // Atomically promote .part -> final filename
        std::fs::rename(&part_path, &dest_path).map_err(|e| {
            format!(
                "Failed to finalize {} -> {}: {e}",
                part_path.display(),
                dest_path.display()
            )
        })?;
        let final_len = std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(spec.expected_size);
        completed_files_bytes = completed_files_bytes.saturating_add(final_len);
    }

    on_progress(DownloadProgress {
        model_id: clean_id.clone(),
        repo_id: full_repo.clone(),
        status: "verifying".into(),
        current_file: String::new(),
        file_index: total_files,
        total_files,
        bytes_downloaded: completed_files_bytes,
        total_bytes: total_bytes.max(completed_files_bytes),
        speed_bytes_per_sec: 0.0,
        eta_seconds: Some(0),
        pct: 99.5,
        message: "Validating model pack layout...".into(),
    });

    // Ensure fallback tokens.txt exists if repo uses prefixed tokens (e.g. tiny-tokens.txt)
    let tokens_path = pack_dir.join("tokens.txt");
    if !tokens_path.exists() {
        if let Ok(entries) = std::fs::read_dir(&pack_dir) {
            for entry in entries.flatten() {
                let n = entry.file_name().to_string_lossy().to_string();
                if n.contains("tokens") && n.ends_with(".txt") {
                    let _ = std::fs::copy(entry.path(), &tokens_path);
                    break;
                }
            }
        }
    }

    // Remove partial state marker now that all files are promoted before validating layout
    let _ = std::fs::remove_file(&state_path);

    if !dir_has_valid_weights(&pack_dir) {
        return Err(format!(
            "Downloaded repository {full_repo} did not contain complete ASR weights + tokens.txt"
        ));
    }

    let final_total = total_bytes.max(completed_files_bytes);
    on_progress(DownloadProgress {
        model_id: clean_id,
        repo_id: full_repo,
        status: "completed".into(),
        current_file: String::new(),
        file_index: total_files,
        total_files,
        bytes_downloaded: final_total,
        total_bytes: final_total,
        speed_bytes_per_sec: 0.0,
        eta_seconds: Some(0),
        pct: 100.0,
        message: "Download verified and ready".into(),
    });

    Ok(pack_dir)
}

async fn fetch_repo_file_specs(
    client: &reqwest::Client,
    full_repo: &str,
) -> Result<Vec<DownloadFileSpec>, String> {
    let info_url = format!("{HF_BASE}/api/models/{full_repo}?blobs=true");
    let resp = client
        .get(&info_url)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Hugging Face for {full_repo}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Model {full_repo} not found on Hugging Face: HTTP {}",
            resp.status()
        ));
    }

    let detail: HfModelDetail = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Hugging Face file list: {e}"))?;

    let mut siblings_map: HashMap<String, (u64, Option<String>)> = HashMap::new();
    let mut candidate_names = Vec::new();
    for s in detail.siblings {
        if is_essential_model_file(&s.rfilename) {
            let sz = s
                .lfs
                .as_ref()
                .and_then(|l| l.size)
                .or(s.size)
                .unwrap_or(0);
            let sha = s.lfs.and_then(|l| l.sha256);
            siblings_map.insert(s.rfilename.clone(), (sz, sha));
            candidate_names.push(s.rfilename);
        }
    }

    let selected = select_optimal_file_subset(&candidate_names);
    Ok(selected
        .into_iter()
        .map(|name| {
            let (expected_size, sha256) = siblings_map.remove(&name).unwrap_or((0, None));
            DownloadFileSpec {
                filename: name,
                expected_size,
                sha256,
            }
        })
        .collect())
}

fn format_bytes_human(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn is_essential_model_file(name: &str) -> bool {
    if name.starts_with('.') || name.starts_with("test_wavs/") || name.starts_with("test_wavs\\") {
        return false;
    }
    let lower = name.to_lowercase();
    lower.ends_with(".onnx")
        || lower.ends_with("tokens.txt")
        || lower.ends_with("bpe.vocab")
        || lower.ends_with("bpe.model")
        || lower.ends_with("manifest.toml")
}

fn select_optimal_file_subset(files: &[String]) -> Vec<String> {
    let has_int8 = files.iter().any(|f| f.contains(".int8.onnx"));
    let mut selected = Vec::new();

    for f in files {
        let is_onnx = f.ends_with(".onnx");
        if is_onnx && has_int8 && !f.contains(".int8.onnx") {
            continue;
        }
        selected.push(f.clone());
    }

    selected
}

fn infer_architecture(name: &str) -> String {
    let lower = name.to_lowercase();
    if lower.contains("whisper") {
        "Whisper".into()
    } else if lower.contains("zipformer") || lower.contains("transducer") || lower.contains("tdt") {
        "Zipformer Transducer".into()
    } else if lower.contains("moonshine") {
        "Moonshine".into()
    } else if lower.contains("ctc") || lower.contains("parakeet") {
        "Parakeet CTC".into()
    } else if lower.contains("sense-voice") || lower.contains("sensevoice") {
        "SenseVoice".into()
    } else {
        "ASR Model".into()
    }
}

fn estimate_size_mb(name: &str) -> u64 {
    let lower = name.to_lowercase();
    if lower.contains("tiny") {
        75
    } else if lower.contains("base") {
        142
    } else if lower.contains("small") {
        466
    } else if lower.contains("medium") {
        1500
    } else if lower.contains("large") {
        3100
    } else if lower.contains("110m") {
        126
    } else if lower.contains("0.6b") {
        640
    } else if lower.contains("sense-voice") || lower.contains("sensevoice") {
        230
    } else {
        250
    }
}

fn friendly_model_name(repo_id: &str) -> String {
    let base = repo_id
        .split('/')
        .last()
        .unwrap_or(repo_id)
        .trim_start_matches("sherpa-onnx-");

    base.replace('-', " ")
        .replace('_', " ")
        .split_whitespace()
        .map(|word| {
            let mut c = word.chars();
            match c.next() {
                None => String::new(),
                Some(f) => f.to_uppercase().chain(c).collect(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn model_description(repo_id: &str, arch: &str) -> String {
    let lower = repo_id.to_lowercase();
    if lower.contains("whisper") {
        format!("{arch} transformer model for high-accuracy transcription.")
    } else if lower.contains("zipformer") {
        format!("{arch} low-latency streaming recognition engine.")
    } else if lower.contains("ctc") {
        format!("{arch} ultra-fast, low-CPU speech recognition.")
    } else if lower.contains("moonshine") {
        format!("{arch} compact edge encoder-decoder model.")
    } else if lower.contains("sense-voice") || lower.contains("sensevoice") {
        format!("{arch} ultra-fast multilingual ASR with automatic punctuation.")
    } else {
        format!("{arch} on-device speech recognition pack.")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn asr_repo_filter_excludes_non_asr_packages() {
        assert!(is_asr_repo("csukuangfj/sherpa-onnx-whisper-tiny"));
        assert!(is_asr_repo("csukuangfj/sherpa-onnx-sense-voice-zh-en-ja-ko-yue-2024-07-17"));
        assert!(is_asr_repo("csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26"));
        assert!(!is_asr_repo("csukuangfj/sherpa-onnx-cmake-deps"));
        assert!(!is_asr_repo("csukuangfj/sherpa-onnx-wheels"));
        assert!(!is_asr_repo("csukuangfj/vits-piper-en_US-lessac-medium"));
        assert!(!is_asr_repo("csukuangfj/kokoro-en-v0_19"));
        assert!(!is_asr_repo("csukuangfj/silero-vad"));
    }

    #[test]
    fn resolves_short_whisper_catalog_aliases() {
        assert_eq!(resolve_repo_for_id("tiny"), "csukuangfj/sherpa-onnx-whisper-tiny");
        assert_eq!(resolve_repo_for_id("large-v3"), "csukuangfj/sherpa-onnx-whisper-large-v3");
        assert_eq!(
            resolve_repo_for_id("csukuangfj/sherpa-onnx-moonshine-tiny-en-int8"),
            "csukuangfj/sherpa-onnx-moonshine-tiny-en-int8"
        );
    }

    #[test]
    fn partial_download_state_and_discard_preserve_and_cleanup_bytes() {
        let tmp = std::env::temp_dir().join(format!("narad-hf-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let pack_dir = tmp.join("whisper-tiny");
        std::fs::create_dir_all(&pack_dir).unwrap();

        let state = DownloadStateFile {
            model_id: "whisper-tiny".into(),
            repo_id: "csukuangfj/sherpa-onnx-whisper-tiny".into(),
            total_bytes: 1000,
            files: vec![DownloadFileSpec {
                filename: "tiny-decoder.int8.onnx".into(),
                expected_size: 1000,
                sha256: None,
            }],
            updated_at: 1700000000,
        };
        std::fs::write(
            pack_dir.join(STATE_FILENAME),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
        let part = part_file_path(&pack_dir.join("tiny-decoder.int8.onnx"));
        std::fs::write(&part, vec![1u8; 450]).unwrap();

        let partials = get_partial_downloads(&tmp);
        assert_eq!(partials.len(), 1);
        assert_eq!(partials[0].bytes_downloaded, 450);
        assert_eq!(partials[0].total_bytes, 1000);
        assert!((partials[0].pct - 45.0).abs() < 0.01);

        discard_partial_download(&tmp, "whisper-tiny").unwrap();
        assert!(get_partial_downloads(&tmp).is_empty());
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn completed_pack_validates_after_state_file_removal() {
        let tmp = std::env::temp_dir().join(format!("narad-hf-complete-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();

        std::fs::write(tmp.join("turbo-encoder.int8.onnx"), vec![0u8; 8192]).unwrap();
        std::fs::write(tmp.join("tokens.txt"), b"<|endoftext|> 0\n").unwrap();
        let state_path = tmp.join(STATE_FILENAME);
        std::fs::write(&state_path, "{}").unwrap();

        assert!(!dir_has_valid_weights(&tmp));
        std::fs::remove_file(&state_path).unwrap();
        assert!(dir_has_valid_weights(&tmp));

        let _ = std::fs::remove_dir_all(&tmp);
    }
}
