//! Format-agnostic ASR pack resolution, architecture detection, and artifact validation.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use tracing::{info, warn};

use super::traits::ModelFormat;

/// Default pack id (REQUIREMENTS §8 decision #1).
pub const DEFAULT_ASR_ID: &str = "parakeet-ctc-110m-int8";

/// Default streaming online ASR pack id (Task 1 / Phase 5).
pub const DEFAULT_ONLINE_ASR_ID: &str = "sherpa-onnx-streaming-zipformer-en-2023-06-26-int8";

/// Default Tier-2 offline clausal ASR (ADR-0011 / FR-ASR-7).
pub const DEFAULT_TIER2_ASR_ID: &str = "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8";

/// Tier-1 streaming pump tick (FR-ASR-7).
pub const STREAMING_CHUNK_MS: u64 = 40;

/// Default clausal pause before Tier-2 commit (ADR-0011).
pub const DEFAULT_CLAUSAL_PAUSE_MS: u64 = 350;

/// Adaptive clausal pause floor when a voice profile is present (ADR-0012).
pub const CLAUSAL_PAUSE_MIN_MS: u64 = 280;

/// Adaptive clausal pause ceiling when a voice profile is present (ADR-0012).
pub const CLAUSAL_PAUSE_MAX_MS: u64 = 450;

/// Resolve pause threshold: default 350ms, or clamp profile value into 280–450ms.
pub fn resolve_clausal_pause_ms(voice_profile_pause_ms: Option<u64>) -> u64 {
    match voice_profile_pause_ms {
        Some(ms) => ms.clamp(CLAUSAL_PAUSE_MIN_MS, CLAUSAL_PAUSE_MAX_MS),
        None => DEFAULT_CLAUSAL_PAUSE_MS,
    }
}

/// PCM slice for one clause: `[start, end)` clamped to buffer length.
pub fn slice_clause_samples(buffer: &[f32], start: usize, end: usize) -> &[f32] {
    let start = start.min(buffer.len());
    let end = end.min(buffer.len()).max(start);
    &buffer[start..end]
}

/// Supported Phase 3+ ASR model architectures (FR-ASR-3, FR-MDL-8).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AsrArchitecture {
    Transducer,
    Moonshine,
    Whisper,
    SenseVoice,
    Ctc,
}

/// Ordered by load preference: ORT flatbuffer first, ONNX protobuf, then Tract NNEF.
pub(crate) const WEIGHT_EXTENSIONS: &[&str] = &[".ort", ".onnx", ".nnef.tgz", ".nnef"];

/// Return true when `name` is a finalized ASR weight artifact (`.ort`, `.onnx`, `.nnef`, `.nnef.tgz`).
pub fn is_weight_file_name(name: &str) -> bool {
    if name.ends_with(".part") {
        return false;
    }
    let lower = name.to_ascii_lowercase();
    WEIGHT_EXTENSIONS.iter().any(|ext| lower.ends_with(ext))
}

pub(crate) fn weight_extension_format(name: &str) -> Option<ModelFormat> {
    if name.ends_with(".part") {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".ort") {
        Some(ModelFormat::Ort)
    } else if lower.ends_with(".onnx") {
        Some(ModelFormat::Onnx)
    } else if lower.ends_with(".nnef.tgz") || lower.ends_with(".nnef") {
        Some(ModelFormat::Nnef)
    } else {
        None
    }
}

/// Resolve weight container format from a single file path or unpacked NNEF directory.
pub(crate) fn weight_format_from_path(path: &Path) -> Option<ModelFormat> {
    if is_nnef_dir(path) {
        return Some(ModelFormat::Nnef);
    }
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(weight_extension_format)
}

/// True when `path` is an unpacked Tract NNEF directory (`*.nnef/` or contains `graph.nnef`).
pub(crate) fn is_nnef_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let dir_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if dir_name.starts_with('.') || dir_name.ends_with(".part") {
        return false;
    }
    dir_name.to_ascii_lowercase().ends_with(".nnef") || path.join("graph.nnef").is_file()
}

/// Sum weight/tensor byte size inside an unpacked NNEF directory, returning `None` if `.part`
/// exists, `graph.nnef` is empty, or reading fails.
pub(crate) fn nnef_dir_valid_bytes(dir: &Path) -> Option<u64> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut total_bytes: u64 = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            return None;
        }
        if !p.is_file() {
            continue;
        }
        let len = entry.metadata().ok()?.len();
        if name.eq_ignore_ascii_case("graph.nnef") && len == 0 {
            return None;
        }
        total_bytes = total_bytes.saturating_add(len);
    }
    Some(total_bytes)
}

/// Detect primary weight container format inside `dir` (`.ort` preferred over `.onnx`, then `.nnef`).
pub fn detect_pack_format(dir: &Path) -> Option<ModelFormat> {
    let entries = std::fs::read_dir(dir).ok()?;
    let mut has_ort = false;
    let mut has_onnx = false;
    let mut has_nnef = false;
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(".part") {
            continue;
        }
        if path.is_file() {
            match weight_extension_format(&name) {
                Some(ModelFormat::Ort) => has_ort = true,
                Some(ModelFormat::Onnx) => has_onnx = true,
                Some(ModelFormat::Nnef) => has_nnef = true,
                None => {}
            }
        } else if is_nnef_dir(&path) {
            has_nnef = true;
        }
    }
    if has_ort {
        Some(ModelFormat::Ort)
    } else if has_onnx {
        Some(ModelFormat::Onnx)
    } else if has_nnef {
        Some(ModelFormat::Nnef)
    } else {
        None
    }
}

/// Classify ASR architecture when known markers are present, or `None` for unrecognized folders.
pub(crate) fn classify_architecture(dir: &Path) -> Option<AsrArchitecture> {
    if has_joiner_files(dir) {
        Some(AsrArchitecture::Transducer)
    } else if find_weight_artifact(
        dir,
        &[
            "preprocess",
            "preprocessor",
            "encode.int8",
            "encode",
            "encoder_model",
            "decoder_model_merged",
        ],
        "",
    )
    .is_ok()
    {
        Some(AsrArchitecture::Moonshine)
    } else if has_whisper_files(dir) {
        Some(AsrArchitecture::Whisper)
    } else if has_sense_voice_files(dir) {
        Some(AsrArchitecture::SenseVoice)
    } else if has_ctc_files(dir) {
        Some(AsrArchitecture::Ctc)
    } else {
        None
    }
}

pub fn detect_architecture(dir: &Path) -> AsrArchitecture {
    classify_architecture(dir).unwrap_or(AsrArchitecture::Ctc)
}

fn has_ctc_files(dir: &Path) -> bool {
    let has_tokens =
        find_file_with_filter(dir, &["tokens.txt"], |s| s.ends_with("tokens.txt")).is_ok();
    let has_weight = has_weight_artifact(dir, &["model.int8", "model", "graph"], "")
        || matches!(detect_pack_format(dir), Some(ModelFormat::Nnef));
    has_tokens && has_weight
}

fn has_joiner_files(dir: &Path) -> bool {
    find_weight_artifact(dir, &["joiner.int8", "joiner"], "joiner").is_ok()
}

fn has_whisper_files(dir: &Path) -> bool {
    if dir.join("small.en-decoder").is_file()
        || find_weight_artifact(
            dir,
            &["small.en-decoder.int8", "small.en-decoder"],
            "small.en-decoder",
        )
        .is_ok()
    {
        return true;
    }
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut has_enc = false;
    let mut has_dec = false;
    let mut has_prefixed_dec = false;
    let mut has_whisper_weight = false;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.ends_with(".part") {
                continue;
            }
            let lower = s.to_ascii_lowercase();
            let is_weight = is_weight_file_name(&lower);
            if is_weight && (lower.contains("small.en-decoder") || lower.contains("whisper")) {
                has_whisper_weight = true;
            }
            if lower.contains("encoder") && is_weight {
                has_enc = true;
            }
            if lower.contains("decoder") && is_weight {
                has_dec = true;
                if lower.contains("-decoder") {
                    has_prefixed_dec = true;
                }
            }
        }
    }
    // Whisper packs carry actual weight files plus "-decoder", "whisper" weight names, or sit in a whisper* folder.
    has_whisper_weight || (has_enc && has_dec && (has_prefixed_dec || dir_name.contains("whisper")))
}

fn has_sense_voice_files(dir: &Path) -> bool {
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    let mut has_sense_marker = dir_name.contains("sense-voice")
        || dir_name.contains("sensevoice")
        || dir_name.contains("sense_voice");
    let mut has_bpe_model = false;
    let mut has_model_weight = false;
    let mut has_any_weight = false;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if lower.ends_with(".part") {
                continue;
            }
            if lower.contains("sensevoice") || lower.contains("sense-voice") || lower.contains("sense_voice") {
                has_sense_marker = true;
            }
            if lower == "bpe.model" || lower.ends_with(".bpe.model") || lower.ends_with("-bpe.model") {
                has_bpe_model = true;
            }
            if is_weight_file_name(&lower) {
                has_any_weight = true;
                if lower.starts_with("model") {
                    has_model_weight = true;
                }
            }
        }
    }
    (has_model_weight && has_bpe_model) || (has_any_weight && has_sense_marker)
}

/// Online Zipformer and offline TDT transducers accept `create_stream_with_hotwords`.
/// CTC packs stay post-correction only (FR-TXT-2). Encode still no-ops without `bpe.model`.
pub fn supports_vocabulary_bias(model_id: &str) -> bool {
    let id = model_id.to_ascii_lowercase();
    id.contains("streaming")
        || id.contains("zipformer")
        || id.contains("parakeet-tdt")
        || id.contains("parakeet_tdt")
        || id.contains("nemo-parakeet-tdt")
        || id.contains("nemo_transducer")
}

pub fn is_streaming_model_id(model_id: &str) -> bool {
    let lower = model_id.trim().to_ascii_lowercase();
    if lower.contains("streaming") {
        return true;
    }
    if let Ok(dir) = resolve_model_dir(model_id.trim()) {
        return dir.to_string_lossy().to_ascii_lowercase().contains("streaming");
    }
    false
}

pub(crate) fn is_nemo_transducer(model_id: &str, model_dir: &Path) -> bool {
    let id = model_id.to_ascii_lowercase();
    let dir = model_dir.to_string_lossy().to_ascii_lowercase();
    id.contains("nemo")
        || id.contains("parakeet-tdt")
        || id.contains("parakeet_tdt")
        || dir.contains("nemo")
        || dir.contains("parakeet-tdt")
        || dir.contains("parakeet_tdt")
}

pub fn validate_model_file(p: &Path) -> Result<()> {
    if p.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.ends_with(".part"))
        .unwrap_or(false)
    {
        bail!("model file is an incomplete .part download: {}", p.display());
    }
    let meta = std::fs::metadata(p).with_context(|| format!("reading metadata for {}", p.display()))?;
    if meta.len() == 0 {
        bail!("model file is empty: {}", p.display());
    }
    let is_weight = p
        .file_name()
        .and_then(|n| n.to_str())
        .map(is_weight_file_name)
        .unwrap_or(false);
    if is_weight && meta.len() < 4096 {
        bail!(
            "model file is too small ({} bytes) to be a valid ASR weight: {}",
            meta.len(),
            p.display()
        );
    }
    Ok(())
}


/// Known standalone ASR silence/noise phantom phrases (case-insensitive, stripped of outer punct).
const PHANTOMS: &[&str] = &[
    "thanks for watching",
    "thank you for watching",
    "thanks for watching!",
    "subscribe",
    "please subscribe",
    "thank you",
    "thank you very much",
    "thanks",
    "i'm sorry",
    "you're welcome",
    "goodbye",
    "bye",
    ".",
    "...",
];

fn normalize_phantom_candidate(text: &str) -> String {
    text.trim()
        .trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
        .to_ascii_lowercase()
}

/// Drop known phantom phrases and empty/noise-only outputs (FR-ASR-5).
pub fn is_hallucination(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let lower = t.to_ascii_lowercase();
    let stripped = normalize_phantom_candidate(t);
    for p in PHANTOMS {
        if lower == *p || stripped == *p {
            return true;
        }
    }
    // Very short non-lexical noise tokens
    if t.chars().count() <= 1 {
        return true;
    }
    false
}

/// Remove trailing standalone silence-hallucinated sentences (e.g., `"... Question mark. I'm sorry."`)
/// without altering mid-sentence phrases like `"I'm sorry I missed that."`.
pub fn strip_trailing_noise_phantoms(text: &str) -> String {
    let mut current = text.trim().to_string();
    loop {
        if current.is_empty() {
            return String::new();
        }
        if is_hallucination(&current) {
            return String::new();
        }
        // Look back to the previous sentence delimiter (`.` / `?` / `!`) followed by whitespace.
        let mut split_idx = None;
        let bytes = current.as_bytes();
        let mut i = bytes.len();
        while i > 0 {
            i -= 1;
            if matches!(bytes[i], b'.' | b'?' | b'!') && i + 1 < bytes.len() {
                if current[i + 1..].chars().next().is_some_and(|c| c.is_whitespace()) {
                    let tail = current[i + 1..].trim();
                    if !tail.is_empty() {
                        split_idx = Some(i + 1);
                        break;
                    }
                }
            }
        }
        let Some(idx) = split_idx else {
            break;
        };
        let tail = current[idx..].trim();
        if is_hallucination(tail) {
            current.truncate(idx);
            current = current.trim_end().to_string();
            continue;
        }
        break;
    }
    current
}

/// `~/.local/share/narad/models/asr/<id>/`, with spike fallback for local dev.
pub fn resolve_model_dir(model_id: &str) -> Result<PathBuf> {
    let candidates = candidate_dirs(model_id);
    for candidate in &candidates {
        if pack_weights_valid(candidate) {
            return Ok(candidate.clone());
        }
    }
    for candidate in candidates {
        if pack_looks_complete(&candidate) {
            return Ok(candidate);
        }
    }
    let xdg = xdg_asr_dir(model_id);
    bail!(
        "ASR model {:?} not found under {}\n  symlink from spike:\n  mkdir -p ~/.local/share/narad/models/asr && \\\n  ln -sfn <repo>/spikes/asr-bench/models/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8 \\\n    ~/.local/share/narad/models/asr/parakeet-ctc-110m-int8",
        model_id,
        xdg.display()
    )
}

fn candidate_dirs(model_id: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let p = PathBuf::from(model_id);
    if p.is_dir() {
        dirs.push(p);
    }
    let short = model_id.rsplit('/').next().unwrap_or(model_id);
    let trimmed = short.trim_start_matches("sherpa-onnx-");

    dirs.push(xdg_asr_dir(model_id));
    if short != model_id {
        dirs.push(xdg_asr_dir(short));
    }
    if trimmed != model_id && trimmed != short {
        dirs.push(xdg_asr_dir(trimmed));
    }
    if !trimmed.starts_with("sherpa-onnx-") {
        dirs.push(xdg_asr_dir(&format!("sherpa-onnx-{trimmed}")));
    }
    if matches!(trimmed, "tiny" | "base" | "small" | "medium" | "large-v3") {
        dirs.push(xdg_asr_dir(&format!("whisper-{trimmed}")));
        dirs.push(xdg_asr_dir(&format!("whisper-{trimmed}.en")));
        dirs.push(xdg_asr_dir(&format!("sherpa-onnx-whisper-{trimmed}")));
    }

    let known_spike_names = match trimmed {
        DEFAULT_ASR_ID => {
            vec!["sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8"]
        }
        "parakeet-tdt-0.6b-int8" | "parakeet-tdt-0.6b-v2-int8" | DEFAULT_TIER2_ASR_ID => {
            vec!["sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8"]
        }
        "moonshine-base-en-int8" => vec!["sherpa-onnx-moonshine-base-en-int8"],
        "whisper-small-en" | "whisper-small.en" => vec!["sherpa-onnx-whisper-small.en"],
        DEFAULT_ONLINE_ASR_ID
        | "streaming-zipformer-en-2023-06-26-int8"
        | "streaming-zipformer-en-int8"
        | "streaming-zipformer" => {
            vec![
                "sherpa-onnx-streaming-zipformer-en-2023-06-26-int8",
                "sherpa-onnx-streaming-zipformer-en-2023-06-26",
            ]
        }
        _ => vec![],
    };

    // Dev fallback: spike extract dir when running from the workspace.
    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = PathBuf::from(manifest)
            .join("../..")
            .join("spikes/asr-bench/models");
        for name in &known_spike_names {
            dirs.push(root.join(name));
        }
        dirs.push(root.join(format!("sherpa-onnx-{trimmed}")));
        dirs.push(root.join(trimmed));
    }

    // Relative to cwd (cargo run from repo root).
    for name in &known_spike_names {
        dirs.push(PathBuf::from(format!("spikes/asr-bench/models/{name}")));
    }
    dirs.push(PathBuf::from(format!(
        "spikes/asr-bench/models/sherpa-onnx-{trimmed}"
    )));
    dirs.push(PathBuf::from(format!(
        "spikes/asr-bench/models/{trimmed}"
    )));
    dirs
}

fn xdg_asr_dir(model_id: &str) -> PathBuf {
    crate::paths::resolve_data_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("models")
        .join("asr")
        .join(model_id)
}

pub(crate) fn find_file(dir: &Path, names: &[&str]) -> Result<PathBuf> {
    for name in names {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    Err(anyhow!(
        "none of {:?} found in {}",
        names,
        dir.display()
    ))
}

fn default_threads() -> i32 {
    std::thread::available_parallelism()
        .map(|n| n.get() as i32)
        .unwrap_or(4)
        .min(8)
}

pub fn inference_threads() -> i32 {
    default_threads()
}

/// First-run install into XDG when the pack is missing (FR-MDL-6).
///
/// Symlinks (or copies) from the asr-bench spike extract when present; otherwise
/// logs a clear install hint and leaves the XDG path absent.
pub fn ensure_default_pack_installed(model_id: &str) {
    let xdg = xdg_asr_dir(model_id);
    if pack_weights_valid(&xdg) {
        info!(dir = %xdg.display(), model_id, "ASR pack present under XDG");
        return;
    }

    if let Some(parent) = xdg.parent() {
        if let Err(err) = std::fs::create_dir_all(parent) {
            warn!(
                error = %err,
                dir = %parent.display(),
                "could not create XDG ASR models directory"
            );
            return;
        }
    }

    let Some(source) = find_spike_pack(model_id) else {
        warn!(
            model_id,
            xdg = %xdg.display(),
            "ASR pack missing under XDG and no spike source found; install with:\n  \
             mkdir -p ~/.local/share/narad/models/asr && \\\n  \
             ln -sfn <repo>/spikes/asr-bench/models/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8 \\\n  \
             ~/.local/share/narad/models/asr/{model_id}\n  \
             (or run spikes/asr-bench/scripts/download-models.sh)"
        );
        return;
    };

    match install_pack_link(&source, &xdg) {
        Ok(()) => info!(
            model_id,
            from = %source.display(),
            to = %xdg.display(),
            "installed default ASR pack into XDG (FR-MDL-6)"
        ),
        Err(err) => warn!(
            error = %err,
            from = %source.display(),
            to = %xdg.display(),
            "failed to install ASR pack into XDG"
        ),
    }
}

pub(crate) fn find_file_with_filter<F>(dir: &Path, exact: &[&str], filter: F) -> Result<PathBuf>
where
    F: Fn(&str) -> bool,
{
    for name in exact {
        let p = dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut matches = Vec::new();
        for entry in entries.flatten() {
            if let Ok(ft) = entry.file_type() {
                if ft.is_file() {
                    let name = entry.file_name();
                    let s = name.to_string_lossy();
                    if !s.ends_with(".part") && filter(&s) {
                        matches.push(entry.path());
                    }
                }
            }
        }
        matches.sort();
        if let Some(first) = matches.into_iter().next() {
            return Ok(first);
        }
    }
    Err(anyhow!("no matching file found in {}", dir.display()))
}

/// Resolve an ASR weight file inside `dir`, checking `.ort` before `.onnx` before `.nnef.tgz`/`.nnef`.
pub(crate) fn find_weight_artifact(
    dir: &Path,
    exact_stems: &[&str],
    contains_token: &str,
) -> Result<PathBuf> {
    for ext in WEIGHT_EXTENSIONS {
        for stem in exact_stems {
            let p = dir.join(format!("{stem}{ext}"));
            if p.is_file() {
                return Ok(p);
            }
        }
        if !contains_token.is_empty() {
            if let Ok(found) = find_file_with_filter(dir, &[], |s| {
                let lower = s.to_ascii_lowercase();
                lower.contains(contains_token) && lower.ends_with(ext)
            }) {
                return Ok(found);
            }
        }
    }
    Err(anyhow!(
        "no matching weight artifact ({contains_token}) in {}",
        dir.display()
    ))
}

fn has_weight_artifact(dir: &Path, exact_stems: &[&str], contains_token: &str) -> bool {
    find_weight_artifact(dir, exact_stems, contains_token).is_ok()
}

pub fn pack_looks_complete(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    let has_tokens = find_file_with_filter(dir, &["tokens.txt"], |s| s.ends_with("tokens.txt")).is_ok();
    match detect_architecture(dir) {
        AsrArchitecture::Transducer => {
            has_joiner_files(dir)
                && has_weight_artifact(dir, &["encoder.int8", "encoder"], "encoder")
                && has_weight_artifact(dir, &["decoder.int8", "decoder"], "decoder")
                && has_tokens
        }
        AsrArchitecture::Moonshine => {
            let v1 = has_weight_artifact(dir, &["preprocess", "preprocessor"], "")
                && has_weight_artifact(dir, &["encode.int8", "encode", "encoder.int8", "encoder"], "")
                && has_weight_artifact(
                    dir,
                    &[
                        "uncached_decode.int8",
                        "uncached_decode",
                        "uncached_decoder.int8",
                        "uncached_decoder",
                    ],
                    "",
                )
                && has_weight_artifact(
                    dir,
                    &[
                        "cached_decode.int8",
                        "cached_decode",
                        "cached_decoder.int8",
                        "cached_decoder",
                    ],
                    "",
                );
            let v2 = has_weight_artifact(dir, &["encoder_model"], "encoder")
                && has_weight_artifact(dir, &["decoder_model_merged"], "decoder");
            (v1 || v2) && has_tokens
        }
        AsrArchitecture::Whisper => {
            has_weight_artifact(
                dir,
                &["small.en-encoder.int8", "small.en-encoder", "encoder.int8", "encoder"],
                "encoder",
            ) && has_weight_artifact(
                dir,
                &["small.en-decoder.int8", "small.en-decoder", "decoder.int8", "decoder"],
                "decoder",
            ) && find_file_with_filter(
                dir,
                &["small.en-tokens.txt", "tokens.txt"],
                |s| s.ends_with("tokens.txt"),
            )
            .is_ok()
        }
        AsrArchitecture::SenseVoice => {
            has_weight_artifact(dir, &["model.int8", "model"], "model") && has_tokens
        }
        AsrArchitecture::Ctc => {
            let has_ctc_weight = has_weight_artifact(dir, &["model.int8", "model", "graph"], "")
                || matches!(detect_pack_format(dir), Some(ModelFormat::Nnef));
            has_ctc_weight && has_tokens
        }
    }
}

/// Checks structural completeness AND ensures weight files (`.ort`, `.onnx`, `.nnef.tgz`, `.nnef`)
/// are non-stub and no `.part` incomplete downloads remain blocking final files.
pub fn pack_weights_valid(dir: &Path) -> bool {
    if !pack_looks_complete(dir) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut has_valid_weight = false;
    for entry in entries.flatten() {
        let p = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            return false;
        }
        if is_nnef_dir(&p) {
            match nnef_dir_valid_bytes(&p) {
                Some(bytes) if bytes >= 4096 => {
                    has_valid_weight = true;
                    continue;
                }
                _ => return false,
            }
        }
        if !p.is_file() {
            continue;
        }
        if is_weight_file_name(&name) {
            match entry.metadata() {
                Ok(m) if m.len() >= 4096 => has_valid_weight = true,
                _ => return false,
            }
        }
    }
    has_valid_weight
}

fn find_spike_pack(model_id: &str) -> Option<PathBuf> {
    for candidate in spike_source_dirs(model_id) {
        if pack_looks_complete(&candidate) {
            return candidate.canonicalize().ok().or(Some(candidate));
        }
    }
    None
}

fn spike_source_dirs(model_id: &str) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let known_spike_names = match model_id {
        DEFAULT_ASR_ID => {
            vec!["sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8"]
        }
        "parakeet-tdt-0.6b-int8" | "parakeet-tdt-0.6b-v2-int8" | DEFAULT_TIER2_ASR_ID => {
            vec!["sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8"]
        }
        "moonshine-base-en-int8" => vec!["sherpa-onnx-moonshine-base-en-int8"],
        "whisper-small-en" | "whisper-small.en" => vec!["sherpa-onnx-whisper-small.en"],
        DEFAULT_ONLINE_ASR_ID
        | "streaming-zipformer-en-2023-06-26-int8"
        | "streaming-zipformer-en-int8"
        | "streaming-zipformer" => {
            vec![
                "sherpa-onnx-streaming-zipformer-en-2023-06-26-int8",
                "sherpa-onnx-streaming-zipformer-en-2023-06-26",
            ]
        }
        _ => vec![],
    };

    if let Ok(manifest) = std::env::var("CARGO_MANIFEST_DIR") {
        let root = PathBuf::from(manifest).join("../..").join("spikes/asr-bench/models");
        for name in &known_spike_names {
            dirs.push(root.join(name));
        }
        dirs.push(root.join(format!("sherpa-onnx-{model_id}")));
        dirs.push(root.join(model_id));
    }
    for name in &known_spike_names {
        dirs.push(PathBuf::from(format!("spikes/asr-bench/models/{name}")));
    }
    dirs.push(PathBuf::from(format!("spikes/asr-bench/models/sherpa-onnx-{model_id}")));
    dirs.push(PathBuf::from(format!("spikes/asr-bench/models/{model_id}")));
    dirs
}

fn install_pack_link(source: &Path, dest: &Path) -> Result<()> {
    if dest.exists() || dest.symlink_metadata().is_ok() {
        // Broken or incomplete prior install — replace.
        if dest.is_dir() && !dest.is_symlink() {
            bail!(
                "incomplete pack at {} (not a symlink); remove it and retry",
                dest.display()
            );
        }
        std::fs::remove_file(dest).or_else(|_| std::fs::remove_dir_all(dest))?;
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(source, dest).with_context(|| {
            format!("symlink {} → {}", source.display(), dest.display())
        })?;
        return Ok(());
    }
    #[cfg(not(unix))]
    {
        // Best-effort directory copy when symlinks are unavailable.
        copy_dir_all(source, dest)?;
        Ok(())
    }
}

#[cfg(not(unix))]
fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let to = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &to)?;
        } else {
            std::fs::copy(entry.path(), to)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parakeet_ctc_has_no_vocabulary_bias() {
        assert!(!supports_vocabulary_bias(DEFAULT_ASR_ID));
        assert!(!supports_vocabulary_bias("parakeet-ctc-110m-int8"));
    }

    #[test]
    fn hallucination_filter_catches_phantoms() {
        assert!(is_hallucination(""));
        assert!(is_hallucination("   "));
        assert!(is_hallucination("Thanks for watching"));
        assert!(is_hallucination("thank you"));
        assert!(is_hallucination("I'm sorry."));
        assert!(is_hallucination("."));
        assert!(!is_hallucination("Hello world"));
        assert!(!is_hallucination("Narad is a voice stack"));
        assert_eq!(
            strip_trailing_noise_phantoms("How does this work? I'm sorry. Thank you."),
            "How does this work?"
        );
        assert_eq!(
            strip_trailing_noise_phantoms("I'm sorry I missed your call."),
            "I'm sorry I missed your call."
        );
    }

    #[test]
    fn resolve_finds_spike_or_xdg() {
        // Symlink or spike extract should satisfy at least one candidate in this workspace.
        let result = resolve_model_dir(DEFAULT_ASR_ID);
        if let Err(e) = &result {
            // Allow failure only when neither path exists (CI without models).
            let xdg = xdg_asr_dir(DEFAULT_ASR_ID);
            let spike = PathBuf::from(
                "spikes/asr-bench/models/sherpa-onnx-nemo-parakeet_tdt_ctc_110m-en-36000-int8",
            );
            if !xdg.is_dir() && !spike.is_dir() {
                return;
            }
            panic!("expected model dir, got {e}");
        }
        let dir = result.unwrap();
        assert!(dir.join("tokens.txt").is_file());
    }

    #[test]
    fn detect_architecture_and_pack_completeness() {
        use tempfile::TempDir;
        let dir = TempDir::new().expect("tempdir");

        // Transducer
        let td_dir = dir.path().join("td");
        std::fs::create_dir_all(&td_dir).unwrap();
        std::fs::write(td_dir.join("joiner.int8.onnx"), b"").unwrap();
        std::fs::write(td_dir.join("encoder.int8.onnx"), b"").unwrap();
        std::fs::write(td_dir.join("decoder.int8.onnx"), b"").unwrap();
        std::fs::write(td_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&td_dir), AsrArchitecture::Transducer);
        assert!(pack_looks_complete(&td_dir));

        // Moonshine
        let ms_dir = dir.path().join("ms");
        std::fs::create_dir_all(&ms_dir).unwrap();
        std::fs::write(ms_dir.join("preprocess.onnx"), b"").unwrap();
        std::fs::write(ms_dir.join("encode.int8.onnx"), b"").unwrap();
        std::fs::write(ms_dir.join("uncached_decode.int8.onnx"), b"").unwrap();
        std::fs::write(ms_dir.join("cached_decode.int8.onnx"), b"").unwrap();
        std::fs::write(ms_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&ms_dir), AsrArchitecture::Moonshine);
        assert!(pack_looks_complete(&ms_dir));

        // Moonshine with preprocessor.onnx
        let ms2_dir = dir.path().join("ms2");
        std::fs::create_dir_all(&ms2_dir).unwrap();
        std::fs::write(ms2_dir.join("preprocessor.onnx"), b"").unwrap();
        std::fs::write(ms2_dir.join("encode.int8.onnx"), b"").unwrap();
        std::fs::write(ms2_dir.join("uncached_decode.int8.onnx"), b"").unwrap();
        std::fs::write(ms2_dir.join("cached_decode.int8.onnx"), b"").unwrap();
        std::fs::write(ms2_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&ms2_dir), AsrArchitecture::Moonshine);
        assert!(pack_looks_complete(&ms2_dir));

        // Whisper (small.en)
        let wh_dir = dir.path().join("wh");
        std::fs::create_dir_all(&wh_dir).unwrap();
        std::fs::write(wh_dir.join("small.en-decoder.int8.onnx"), b"").unwrap();
        std::fs::write(wh_dir.join("small.en-encoder.int8.onnx"), b"").unwrap();
        std::fs::write(wh_dir.join("small.en-tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&wh_dir), AsrArchitecture::Whisper);
        assert!(pack_looks_complete(&wh_dir));

        // Whisper (tiny multilingual layout from Hugging Face)
        let wt_dir = dir.path().join("whisper-tiny");
        std::fs::create_dir_all(&wt_dir).unwrap();
        std::fs::write(wt_dir.join("tiny-decoder.int8.onnx"), vec![0u8; 8192]).unwrap();
        std::fs::write(wt_dir.join("tiny-encoder.int8.onnx"), vec![0u8; 8192]).unwrap();
        std::fs::write(wt_dir.join("tiny-tokens.txt"), b"hello 1\n").unwrap();
        assert_eq!(detect_architecture(&wt_dir), AsrArchitecture::Whisper);
        assert!(pack_looks_complete(&wt_dir));
        assert!(pack_weights_valid(&wt_dir));

        // SenseVoice
        let sv_dir = dir.path().join("sense-voice-zh-en");
        std::fs::create_dir_all(&sv_dir).unwrap();
        std::fs::write(sv_dir.join("model.int8.onnx"), vec![0u8; 8192]).unwrap();
        std::fs::write(sv_dir.join("tokens.txt"), b"a 1\n").unwrap();
        assert_eq!(detect_architecture(&sv_dir), AsrArchitecture::SenseVoice);
        assert!(pack_looks_complete(&sv_dir));
        assert!(pack_weights_valid(&sv_dir));

        // Stub ONNX rejected by pack_weights_valid and validate_model_file
        let stub_dir = dir.path().join("stub-ctc");
        std::fs::create_dir_all(&stub_dir).unwrap();
        std::fs::write(stub_dir.join("model.int8.onnx"), b"narad-asr-pack").unwrap();
        std::fs::write(stub_dir.join("tokens.txt"), b"tokens").unwrap();
        assert!(!pack_weights_valid(&stub_dir));
        assert!(validate_model_file(&stub_dir.join("model.int8.onnx")).is_err());

        // CTC
        let ctc_dir = dir.path().join("ctc");
        std::fs::create_dir_all(&ctc_dir).unwrap();
        std::fs::write(ctc_dir.join("model.int8.onnx"), b"").unwrap();
        std::fs::write(ctc_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&ctc_dir), AsrArchitecture::Ctc);
        assert!(pack_looks_complete(&ctc_dir));
    }

    #[test]
    fn online_streaming_zipformer_architecture_and_completeness() {
        use tempfile::TempDir;
        let dir = TempDir::new().expect("tempdir");

        // Standard Zipformer transducer files
        let zip_dir = dir.path().join("zipformer-std");
        std::fs::create_dir_all(&zip_dir).unwrap();
        std::fs::write(zip_dir.join("encoder.int8.onnx"), b"").unwrap();
        std::fs::write(zip_dir.join("decoder.int8.onnx"), b"").unwrap();
        std::fs::write(zip_dir.join("joiner.int8.onnx"), b"").unwrap();
        std::fs::write(zip_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&zip_dir), AsrArchitecture::Transducer);
        assert!(pack_looks_complete(&zip_dir));

        // Epoch/avg naming as commonly downloaded from sherpa-onnx releases
        let zip_avg_dir = dir.path().join("zipformer-avg");
        std::fs::create_dir_all(&zip_avg_dir).unwrap();
        std::fs::write(zip_avg_dir.join("encoder-epoch-99-avg-1.int8.onnx"), b"").unwrap();
        std::fs::write(zip_avg_dir.join("decoder-epoch-99-avg-1.onnx"), b"").unwrap();
        std::fs::write(zip_avg_dir.join("joiner-epoch-99-avg-1.int8.onnx"), b"").unwrap();
        std::fs::write(zip_avg_dir.join("tokens.txt"), b"").unwrap();
        assert_eq!(detect_architecture(&zip_avg_dir), AsrArchitecture::Transducer);
        assert!(pack_looks_complete(&zip_avg_dir));

        // Incomplete pack (missing joiner)
        let inc_dir = dir.path().join("incomplete");
        std::fs::create_dir_all(&inc_dir).unwrap();
        std::fs::write(inc_dir.join("encoder.int8.onnx"), b"").unwrap();
        std::fs::write(inc_dir.join("decoder.int8.onnx"), b"").unwrap();
        std::fs::write(inc_dir.join("tokens.txt"), b"").unwrap();
        assert_ne!(detect_architecture(&inc_dir), AsrArchitecture::Transducer);
        assert!(!pack_looks_complete(&inc_dir));
    }

    #[test]
    fn streaming_chunk_and_clausal_pause_constants() {
        assert_eq!(STREAMING_CHUNK_MS, 40);
        assert_eq!(DEFAULT_CLAUSAL_PAUSE_MS, 350);
        assert_eq!(resolve_clausal_pause_ms(None), 350);
        assert_eq!(resolve_clausal_pause_ms(Some(200)), 280);
        assert_eq!(resolve_clausal_pause_ms(Some(400)), 400);
        assert_eq!(resolve_clausal_pause_ms(Some(900)), 450);
    }

    #[test]
    fn slice_clause_samples_clamps_and_advances() {
        let buf: Vec<f32> = (0..100).map(|i| i as f32).collect();
        assert_eq!(slice_clause_samples(&buf, 10, 25).len(), 15);
        assert_eq!(slice_clause_samples(&buf, 90, 200).len(), 10);
        assert!(slice_clause_samples(&buf, 50, 50).is_empty());
        assert_eq!(slice_clause_samples(&buf, 0, 100)[0], 0.0);
    }

    #[test]
    fn is_nemo_transducer_detects_parakeet_tdt() {
        assert!(is_nemo_transducer(
            DEFAULT_TIER2_ASR_ID,
            Path::new("/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8")
        ));
        assert!(is_nemo_transducer("parakeet-tdt-0.6b-v2-int8", Path::new("/tmp")));
        assert!(!is_nemo_transducer(
            DEFAULT_ONLINE_ASR_ID,
            Path::new("/models/sherpa-onnx-streaming-zipformer-en-2023-06-26-int8")
        ));
    }

    #[test]
    fn is_streaming_model_id_detects_streaming_packs() {
        assert!(is_streaming_model_id(DEFAULT_ONLINE_ASR_ID));
        assert!(is_streaming_model_id("sherpa-onnx-streaming-zipformer-small"));
        assert!(!is_streaming_model_id(DEFAULT_TIER2_ASR_ID));
        assert!(!is_streaming_model_id(DEFAULT_ASR_ID));
    }

    #[test]
    fn format_agnostic_ort_preferred_over_onnx_and_nnef_detected() {
        let dir = tempfile::tempdir().unwrap();
        let ort_and_onnx = dir.path().join("dual-format");
        std::fs::create_dir_all(&ort_and_onnx).unwrap();
        std::fs::write(ort_and_onnx.join("model.int8.onnx"), vec![1u8; 8192]).unwrap();
        std::fs::write(ort_and_onnx.join("model.int8.ort"), vec![2u8; 8192]).unwrap();
        std::fs::write(ort_and_onnx.join("tokens.txt"), b"<blk> 0\n").unwrap();

        assert_eq!(detect_pack_format(&ort_and_onnx), Some(ModelFormat::Ort));
        let picked = find_weight_artifact(&ort_and_onnx, &["model.int8", "model"], "model")
            .expect("resolve weight artifact");
        assert_eq!(
            picked.file_name().and_then(|n| n.to_str()),
            Some("model.int8.ort")
        );
        assert!(pack_weights_valid(&ort_and_onnx));

        // Moonshine v2 .ort pack detection + completeness
        let ms_v2 = dir.path().join("moonshine-v2-ort");
        std::fs::create_dir_all(&ms_v2).unwrap();
        std::fs::write(ms_v2.join("encoder_model.ort"), vec![1u8; 8192]).unwrap();
        std::fs::write(ms_v2.join("decoder_model_merged.ort"), vec![1u8; 8192]).unwrap();
        std::fs::write(ms_v2.join("tokens.txt"), b"a 0\n").unwrap();
        assert_eq!(detect_architecture(&ms_v2), AsrArchitecture::Moonshine);
        assert_eq!(detect_pack_format(&ms_v2), Some(ModelFormat::Ort));
        assert!(pack_weights_valid(&ms_v2));
    }

    #[test]
    fn nnef_tgz_pack_completeness_and_weight_validation() {
        let dir = tempfile::tempdir().unwrap();
        let nnef_dir = dir.path().join("parakeet-ctc-110m-nnef");
        std::fs::create_dir_all(&nnef_dir).unwrap();
        std::fs::write(nnef_dir.join("parakeet.nnef.tgz"), vec![3u8; 8192]).unwrap();
        std::fs::write(nnef_dir.join("tokens.txt"), b"<blk> 0\n").unwrap();

        assert_eq!(detect_architecture(&nnef_dir), AsrArchitecture::Ctc);
        assert_eq!(detect_pack_format(&nnef_dir), Some(ModelFormat::Nnef));
        assert!(pack_looks_complete(&nnef_dir));
        assert!(pack_weights_valid(&nnef_dir));

        // Stub .nnef.tgz and stub .nnef (< 4096 bytes) fail validation
        let stub_nnef = dir.path().join("stub-nnef");
        std::fs::create_dir_all(&stub_nnef).unwrap();
        std::fs::write(stub_nnef.join("model.nnef.tgz"), b"tiny-stub").unwrap();
        std::fs::write(stub_nnef.join("tokens.txt"), b"<blk> 0\n").unwrap();
        assert!(!pack_weights_valid(&stub_nnef));
        assert!(validate_model_file(&stub_nnef.join("model.nnef.tgz")).is_err());

        let stub_flat_nnef = dir.path().join("stub-flat-nnef");
        std::fs::create_dir_all(&stub_flat_nnef).unwrap();
        std::fs::write(stub_flat_nnef.join("model.nnef"), b"tiny").unwrap();
        std::fs::write(stub_flat_nnef.join("tokens.txt"), b"<blk> 0\n").unwrap();
        assert!(!pack_weights_valid(&stub_flat_nnef));

        // Unpacked .nnef directory: valid only when graph.nnef and >= 4096 tensor bytes exist
        let unpacked_nnef = dir.path().join("unpacked-nnef");
        let graph_dir = unpacked_nnef.join("model.nnef");
        std::fs::create_dir_all(&graph_dir).unwrap();
        std::fs::write(graph_dir.join("graph.nnef"), b"version 1.0;\n").unwrap();
        std::fs::write(unpacked_nnef.join("tokens.txt"), b"<blk> 0\n").unwrap();
        assert!(!pack_weights_valid(&unpacked_nnef));
        std::fs::write(graph_dir.join("weights.dat"), vec![7u8; 8192]).unwrap();
        assert_eq!(detect_pack_format(&unpacked_nnef), Some(ModelFormat::Nnef));
        assert!(pack_weights_valid(&unpacked_nnef));

        // Dangling .part file invalidates pack
        std::fs::write(nnef_dir.join("parakeet.nnef.tgz.part"), b"partial").unwrap();
        assert!(!pack_weights_valid(&nnef_dir));
    }
}
