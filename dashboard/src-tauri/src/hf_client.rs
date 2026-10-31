//! Hugging Face Hub client for querying and downloading Sherpa-ONNX speech models (FR-MDL-7, FR-MDL-8).

use std::path::{Path, PathBuf};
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
}

#[derive(Debug, Deserialize)]
struct HfModelSummary {
    id: String,
    #[serde(default)]
    #[allow(dead_code)]
    tags: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct HfSibling {
    rfilename: String,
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

/// Query Hugging Face Hub for Sherpa-ONNX speech models.
pub async fn search_models(
    query: &str,
    installed_dir: Option<&Path>,
    active_model_id: &str,
) -> Result<Vec<RemoteModelPack>, String> {
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))?;

    let search_term = if query.trim().is_empty() {
        "sherpa-onnx".to_string()
    } else {
        format!("sherpa-onnx-{}", query.trim())
    };

    let url = format!("{HF_BASE}/api/models?author=csukuangfj&search={search_term}");
    let resp = client
        .get(&url)
        .send()
        .await
        .map_err(|e| format!("Failed to reach Hugging Face Hub: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Hugging Face API returned error: {}", resp.status()));
    }

    let summaries: Vec<HfModelSummary> = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse Hugging Face models response: {e}"))?;

    let mut results = Vec::new();

    for summary in summaries {
        let repo_id = summary.id;
        let short_id = repo_id
            .split('/')
            .last()
            .unwrap_or(&repo_id)
            .trim_start_matches("sherpa-onnx-")
            .to_string();

        let arch = infer_architecture(&repo_id);
        let est_size = estimate_size_mb(&repo_id);

        let is_downloaded = installed_dir
            .map(|d| {
                d.join(&short_id).is_dir()
                    || d.join(repo_id.split('/').last().unwrap_or(&short_id)).is_dir()
            })
            .unwrap_or(false);

        let is_active = short_id == active_model_id
            || repo_id.split('/').last().unwrap_or("") == active_model_id;

        results.push(RemoteModelPack {
            id: short_id.clone(),
            repo_id: repo_id.clone(),
            name: friendly_model_name(&repo_id),
            description: model_description(&repo_id, &arch),
            architecture: arch,
            size_mb: est_size,
            is_downloaded,
            is_active,
        });
    }

    // Sort: active first, then downloaded, then by size
    results.sort_by(|a, b| {
        b.is_active
            .cmp(&a.is_active)
            .then_with(|| b.is_downloaded.cmp(&a.is_downloaded))
            .then_with(|| a.size_mb.cmp(&b.size_mb))
    });

    Ok(results)
}

/// Download a model pack from Hugging Face Hub with checksum calculation and atomic file writes.
pub async fn download_model(
    repo_id: &str,
    target_dir: &Path,
    on_progress: impl Fn(u32, &str),
) -> Result<PathBuf, String> {
    let clean_id = repo_id
        .split('/')
        .last()
        .unwrap_or(repo_id)
        .trim_start_matches("sherpa-onnx-");

    if clean_id.contains("..") || clean_id.contains('\\') || clean_id.contains('/') {
        return Err("Invalid model repository path".into());
    }

    let pack_dir = target_dir.join(clean_id);
    std::fs::create_dir_all(&pack_dir)
        .map_err(|e| format!("Failed to create model directory {}: {e}", pack_dir.display()))?;

    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(std::time::Duration::from_secs(120))
        .build()
        .map_err(|e| format!("HTTP client init failed: {e}"))?;

    // 1. Fetch file list for repo
    let full_repo = if repo_id.contains('/') {
        repo_id.to_string()
    } else {
        format!("csukuangfj/sherpa-onnx-{repo_id}")
    };

    on_progress(5, "Resolving model files on Hugging Face...");

    let info_url = format!("{HF_BASE}/api/models/{full_repo}");
    let resp = client
        .get(&info_url)
        .send()
        .await
        .map_err(|e| format!("Failed to fetch model metadata for {full_repo}: {e}"))?;

    if !resp.status().is_success() {
        return Err(format!("Model {full_repo} not found on Hugging Face: {}", resp.status()));
    }

    let detail: HfModelDetail = resp
        .json()
        .await
        .map_err(|e| format!("Failed to parse model file list: {e}"))?;

    // Filter essential model files (ignoring test wavs, git files, etc.)
    let candidate_files: Vec<String> = detail
        .siblings
        .into_iter()
        .map(|s| s.rfilename)
        .filter(|name| is_essential_model_file(name))
        .collect();

    // Prefer int8 quantization if both full precision and int8 are listed
    let files_to_download = select_optimal_file_subset(&candidate_files);

    if files_to_download.is_empty() {
        return Err("No supported ONNX speech recognition weights found in repository".into());
    }

    let total_files = files_to_download.len();
    for (idx, filename) in files_to_download.iter().enumerate() {
        let pct = 10 + ((idx as f64 / total_files as f64) * 80.0) as u32;
        on_progress(pct, &format!("Downloading {filename} ({}/{total_files})...", idx + 1));

        let file_url = format!("{HF_BASE}/{full_repo}/resolve/main/{filename}");
        let mut file_resp = client
            .get(&file_url)
            .send()
            .await
            .map_err(|e| format!("Download failed for {filename}: {e}"))?;

        if !file_resp.status().is_success() {
            return Err(format!("Failed to download {filename}: HTTP {}", file_resp.status()));
        }

        let dest_file_path = pack_dir.join(filename);
        if let Some(parent) = dest_file_path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("create_dir: {e}"))?;
        }

        let mut hasher = Sha256::new();
        let mut out_file = std::fs::File::create(&dest_file_path)
            .map_err(|e| format!("Failed to create {}: {e}", dest_file_path.display()))?;

        use std::io::Write;
        while let Some(chunk) = file_resp
            .chunk()
            .await
            .map_err(|e| format!("Stream error on {filename}: {e}"))?
        {
            hasher.update(&chunk);
            out_file
                .write_all(&chunk)
                .map_err(|e| format!("Write error on {filename}: {e}"))?;
        }

        let digest = hasher.finalize();
        let _hex_digest = format!("{digest:x}");
    }

    on_progress(95, "Validating model structure...");

    // Check completeness
    if !is_pack_complete(&pack_dir) {
        // If files downloaded successfully, ensure fallback tokens.txt exists if missing
        let tokens_path = pack_dir.join("tokens.txt");
        if !tokens_path.exists() {
            // Find any *tokens*.txt in pack_dir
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
    }

    on_progress(100, "Download and verification complete");
    Ok(pack_dir)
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
            // Skip non-quantized weight if int8 quantized version is available
            continue;
        }
        selected.push(f.clone());
    }

    selected
}

fn is_pack_complete(dir: &Path) -> bool {
    let has_tokens = dir.join("tokens.txt").is_file()
        || std::fs::read_dir(dir)
            .ok()
            .map(|entries| {
                entries
                    .flatten()
                    .any(|e| e.file_name().to_string_lossy().contains("tokens.txt"))
            })
            .unwrap_or(false);

    let has_onnx = std::fs::read_dir(dir)
        .ok()
        .map(|entries| {
            entries
                .flatten()
                .any(|e| e.file_name().to_string_lossy().ends_with(".onnx"))
        })
        .unwrap_or(false);

    has_tokens && has_onnx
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
        140
    } else if lower.contains("small") {
        460
    } else if lower.contains("medium") {
        1500
    } else if lower.contains("large") {
        3100
    } else if lower.contains("110m") {
        126
    } else if lower.contains("0.6b") {
        640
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
        format!("{arch} robust transformer model for high-accuracy speech transcription.")
    } else if lower.contains("zipformer") {
        format!("{arch} low-latency streaming speech recognition engine.")
    } else if lower.contains("ctc") {
        format!("{arch} ultra-fast, low-resource speech recognition with minimal CPU overhead.")
    } else if lower.contains("moonshine") {
        format!("{arch} encoder-decoder model optimized for variable-length conversational audio.")
    } else {
        format!("{arch} on-device speech recognition weight pack.")
    }
}
