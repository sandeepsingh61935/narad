//! Neural Silero VAD and speech-segment gating (`sherpa-onnx::VoiceActivityDetector`).
//!
//! Uses `silero_vad.onnx` under `$XDG_DATA_HOME/narad/models/vad/` when available,
//! and falls back seamlessly to `audio::trim_silence` + energy gating offline.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sherpa_onnx::{SileroVadModelConfig, VadModelConfig, VoiceActivityDetector};
use tracing::{debug, info, warn};

use crate::audio;

/// Default VAD turn silence boundary (`600-800 ms` range matching Cursor/Claude turn framing).
pub const TURN_PAUSE_THRESHOLD_MS: u64 = 700;

/// Official upstream Silero VAD ONNX artifact (~644 KB).
pub const SILERO_VAD_URL: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx";

const SILERO_MIN_BYTES: u64 = 100_000;
const SILERO_WINDOW_SAMPLES: usize = 512;
const SILERO_THRESHOLD: f32 = 0.42;
const SILERO_MIN_SILENCE_SECS: f32 = 0.70;
const SILERO_MIN_SPEECH_SECS: f32 = 0.25;
const SILERO_MAX_SPEECH_SECS: f32 = 20.0;
const SEGMENT_PAD_SAMPLES: usize = 2_400; // 150 ms @ 16 kHz

/// Resolve `$XDG_DATA_HOME/narad/models/vad/silero_vad.onnx` or `$HOME/.local/share/...`.
pub fn silero_vad_model_path() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(
                PathBuf::from(trimmed)
                    .join("narad")
                    .join("models")
                    .join("vad")
                    .join("silero_vad.onnx"),
            );
        }
    }
    std::env::var_os("HOME").map(|h| {
        PathBuf::from(h)
            .join(".local/share/narad/models/vad/silero_vad.onnx")
    })
}

/// Best-effort non-blocking download of `silero_vad.onnx` at daemon startup.
pub async fn ensure_silero_vad_model_async() {
    let Some(target) = silero_vad_model_path() else {
        return;
    };
    if is_valid_onnx(&target) {
        return;
    }
    if let Some(parent) = target.parent() {
        if let Err(err) = tokio::fs::create_dir_all(parent).await {
            debug!(error = %err, "create VAD model directory failed");
            return;
        }
    }
    let part = target.with_extension("onnx.part");
    let status = tokio::process::Command::new("curl")
        .args([
            "-fsSL",
            "--retry",
            "2",
            "--max-time",
            "30",
            "-o",
            part.to_string_lossy().as_ref(),
            SILERO_VAD_URL,
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .await;

    match status {
        Ok(s) if s.success() && is_valid_onnx(&part) => {
            if let Err(err) = tokio::fs::rename(&part, &target).await {
                warn!(error = %err, "atomic rename for silero_vad.onnx failed");
                let _ = tokio::fs::remove_file(&part).await;
            } else {
                info!(path = %target.display(), "Silero VAD model downloaded and ready");
            }
        }
        Ok(s) => {
            debug!(code = ?s.code(), "silero_vad.onnx download skipped; using energy fallback");
            let _ = tokio::fs::remove_file(&part).await;
        }
        Err(err) => {
            debug!(error = %err, "curl unavailable for silero_vad.onnx; using energy fallback");
            let _ = tokio::fs::remove_file(&part).await;
        }
    }
}

fn is_valid_onnx(path: &Path) -> bool {
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.len() >= SILERO_MIN_BYTES)
        .unwrap_or(false)
}

fn build_silero_detector(model_path: &Path) -> Option<VoiceActivityDetector> {
    let cfg = VadModelConfig {
        silero_vad: SileroVadModelConfig {
            model: Some(model_path.to_string_lossy().to_string()),
            threshold: SILERO_THRESHOLD,
            min_silence_duration: SILERO_MIN_SILENCE_SECS,
            min_speech_duration: SILERO_MIN_SPEECH_SECS,
            window_size: SILERO_WINDOW_SAMPLES as i32,
            max_speech_duration: SILERO_MAX_SPEECH_SECS,
        },
        sample_rate: audio::TARGET_SAMPLE_RATE,
        num_threads: 1,
        provider: Some("cpu".to_string()),
        debug: false,
        ..Default::default()
    };
    VoiceActivityDetector::create(&cfg, 30.0)
}

/// Thread-safe speech gate backed by Silero VAD when available, else `audio::trim_silence`.
pub struct VadGate {
    model_path: Option<PathBuf>,
    use_neural: bool,
    detector: Mutex<Option<VoiceActivityDetector>>,
}

impl Default for VadGate {
    fn default() -> Self {
        Self::new()
    }
}

impl VadGate {
    /// Create a runtime `VadGate` resolving `~/.local/share/narad/models/vad/silero_vad.onnx`.
    pub fn new() -> Self {
        let model_path = silero_vad_model_path();
        let detector = model_path
            .as_deref()
            .filter(|p| is_valid_onnx(p))
            .and_then(build_silero_detector);
        if detector.is_some() {
            info!("Silero VAD loaded and active");
        }
        Self {
            model_path,
            use_neural: true,
            detector: Mutex::new(detector),
        }
    }

    /// Explicit energy-gate-only mode for synthetic constant-amplitude test stubs.
    pub fn energy_only() -> Self {
        Self {
            model_path: None,
            use_neural: false,
            detector: Mutex::new(None),
        }
    }

    /// Create a `VadGate` pinned to a specific `silero_vad.onnx` path (tests).
    pub fn with_model_path(path: PathBuf) -> Self {
        let detector = is_valid_onnx(&path)
            .then(|| build_silero_detector(&path))
            .flatten();
        Self {
            model_path: Some(path),
            use_neural: true,
            detector: Mutex::new(detector),
        }
    }

    /// True if neural Silero VAD is loaded (attempting lazy load once the model file appears).
    pub fn is_silero_active(&self) -> bool {
        if !self.use_neural {
            return false;
        }
        let Ok(mut guard) = self.detector.lock() else {
            return false;
        };
        if guard.is_some() {
            return true;
        }
        if let Some(ref p) = self.model_path {
            if is_valid_onnx(p) {
                *guard = build_silero_detector(p);
                if guard.is_some() {
                    info!(path = %p.display(), "Silero VAD lazily loaded");
                }
            }
        }
        guard.is_some()
    }

    /// Extract voiced speech samples from 16 kHz mono PCM.
    ///
    /// Returns `None` when the buffer contains silence, clicks, or low-energy noise only.
    pub fn extract_speech_pcm(&self, samples_16k: &[f32]) -> Option<Vec<f32>> {
        if samples_16k.len() < (audio::TARGET_SAMPLE_RATE as usize / 10) {
            return None;
        }
        if !audio::contains_speech(samples_16k, audio::TARGET_SAMPLE_RATE) {
            return None;
        }

        if self.use_neural {
            if let Ok(mut guard) = self.detector.lock() {
                if guard.is_none() {
                    if let Some(ref p) = self.model_path {
                        if is_valid_onnx(p) {
                            *guard = build_silero_detector(p);
                            if guard.is_some() {
                                info!(path = %p.display(), "Silero VAD lazily loaded");
                            }
                        }
                    }
                }
                if let Some(det) = guard.as_ref() {
                    return extract_via_silero(det, samples_16k);
                }
            }
        }

        audio::trim_silence(samples_16k, audio::TARGET_SAMPLE_RATE)
    }
}

/// Compatibility alias highlighting that [`VadGate`] owns the quarantined `sherpa-onnx` VAD dependency.
#[allow(dead_code)]
pub type SherpaVadBackend = VadGate;

impl crate::asr::traits::VadBackend for VadGate {
    fn is_neural(&self) -> bool {
        self.is_silero_active()
    }

    fn extract_speech_pcm(&self, samples_16k: &[f32]) -> Option<Vec<f32>> {
        VadGate::extract_speech_pcm(self, samples_16k)
    }
}

fn extract_via_silero(det: &VoiceActivityDetector, samples_16k: &[f32]) -> Option<Vec<f32>> {
    det.reset();
    det.clear();

    for chunk in samples_16k.chunks(SILERO_WINDOW_SAMPLES) {
        if chunk.len() == SILERO_WINDOW_SAMPLES {
            det.accept_waveform(chunk);
        } else {
            let mut padded = [0.0f32; SILERO_WINDOW_SAMPLES];
            padded[..chunk.len()].copy_from_slice(chunk);
            det.accept_waveform(&padded);
        }
    }
    det.flush();

    let mut out = Vec::new();
    while let Some(seg) = det.front() {
        let slice = seg.samples();
        if !slice.is_empty() && audio::contains_speech(slice, audio::TARGET_SAMPLE_RATE) {
            if !out.is_empty() {
                out.resize(out.len() + SEGMENT_PAD_SAMPLES, 0.0);
            }
            out.extend_from_slice(slice);
        }
        det.pop();
    }
    det.clear();

    if out.is_empty() {
        return None;
    }
    audio::trim_silence(&out, audio::TARGET_SAMPLE_RATE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn energy_only_gate_rejects_silence_and_keeps_speech_burst() {
        let gate = VadGate::energy_only();
        assert!(!gate.is_silero_active());

        let silence = vec![0.0005f32; 16_000];
        assert!(gate.extract_speech_pcm(&silence).is_none());

        let speech: Vec<f32> = (0..16_000)
            .map(|i| (i as f32 * 0.09).sin() * 0.08)
            .collect();
        let extracted = gate.extract_speech_pcm(&speech).expect("speech");
        assert!(!extracted.is_empty());
    }

    #[test]
    fn turn_pause_threshold_matches_600_800ms_band() {
        assert!((600..=800).contains(&TURN_PAUSE_THRESHOLD_MS));
    }
}
