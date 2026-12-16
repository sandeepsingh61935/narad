//! Runtime-agnostic ASR and VAD traits plus shared artifact format descriptors.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;

use super::bias::ContextBiasingTrie;
use super::prosody::{ProsodicEvent, ProsodicPunctuationAction};

/// Callback signature for offline Tier-2 clause decode overrides in tests.
pub type Tier2ClauseFn = Arc<dyn Fn(&[f32]) -> Result<String> + Send + Sync>;

/// Disk artifact container format detected for an ASR model pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelFormat {
    /// ORT flatbuffer graph (`.ort`), preferred when targeting ONNX Runtime builds.
    Ort,
    /// Standard ONNX protobuf graph (`.onnx`, currently loaded via `sherpa-onnx`).
    Onnx,
    /// Tract NNEF graph directory or tarball (`.nnef` / `.nnef.tgz`).
    Nnef,
}

impl ModelFormat {
    /// Canonical lowercase format identifier.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ort => "ort",
            Self::Onnx => "onnx",
            Self::Nnef => "nnef",
        }
    }

    /// Default runtime label emitted into auto-generated `manifest.toml`.
    pub fn runtime_name(&self) -> &'static str {
        match self {
            Self::Ort => "onnxruntime",
            Self::Onnx => "sherpa-onnx",
            Self::Nnef => "tract",
        }
    }
}

/// Static capability declaration for a loaded ASR backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub runtime_id: &'static str,
    pub format: ModelFormat,
    pub supports_hotwords: bool,
    pub streaming_native: bool,
}

/// Offline / clausal refinement ASR backend.
pub trait OfflineAsrBackend: Send + Sync {
    fn model_id(&self) -> &str;
    fn model_dir(&self) -> &Path;
    fn capabilities(&self) -> BackendCapabilities;

    fn transcribe_with_hotwords(
        &self,
        samples: &[f32],
        sample_rate: i32,
        hotwords: Option<&str>,
    ) -> Result<String>;

    fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String> {
        self.transcribe_with_hotwords(samples, sample_rate, None)
    }
}

/// Stateful per-utterance streaming decode session owned by a streaming backend.
pub trait StreamingSession: Send {
    fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>);
    fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>>;
    fn set_mode(&mut self, mode: &str);
    fn feed_prosodic_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction>;
    fn feed_prosodic_pause(&mut self, duration: Duration) -> Option<ProsodicPunctuationAction>;
    fn accept_waveform(&mut self, sample_rate: u32, samples: &[f32]);
    fn decode(&mut self) -> Option<String>;
    fn finish(&mut self) -> String;
    fn reset(&mut self);
    fn is_endpoint(&self) -> bool;
}

/// Resident streaming ASR backend factory.
pub trait StreamingAsrBackend: Send + Sync {
    fn model_id(&self) -> &str;
    fn model_dir(&self) -> &Path;
    fn capabilities(&self) -> BackendCapabilities;

    fn create_session(&self) -> Result<Box<dyn StreamingSession>>;
    fn create_session_with_trie(
        &self,
        trie: Arc<ContextBiasingTrie>,
    ) -> Result<Box<dyn StreamingSession>>;

    fn set_context_trie(&self, trie: Arc<ContextBiasingTrie>);
    fn context_trie(&self) -> Option<Arc<ContextBiasingTrie>>;
    fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String>;
}

/// Speech/pause gating backend used before Tier-2 decode.
pub trait VadBackend: Send + Sync {
    fn is_neural(&self) -> bool;
    fn extract_speech_pcm(&self, samples_16k: &[f32]) -> Option<Vec<f32>>;
}

impl<T: StreamingSession + ?Sized> StreamingSession for Box<T> {
    fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>) {
        (**self).set_context_trie(trie);
    }

    fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>> {
        (**self).context_trie()
    }

    fn set_mode(&mut self, mode: &str) {
        (**self).set_mode(mode);
    }

    fn feed_prosodic_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
        (**self).feed_prosodic_event(event)
    }

    fn feed_prosodic_pause(&mut self, duration: Duration) -> Option<ProsodicPunctuationAction> {
        (**self).feed_prosodic_pause(duration)
    }

    fn accept_waveform(&mut self, sample_rate: u32, samples: &[f32]) {
        (**self).accept_waveform(sample_rate, samples);
    }

    fn decode(&mut self) -> Option<String> {
        (**self).decode()
    }

    fn finish(&mut self) -> String {
        (**self).finish()
    }

    fn reset(&mut self) {
        (**self).reset();
    }

    fn is_endpoint(&self) -> bool {
        (**self).is_endpoint()
    }
}
