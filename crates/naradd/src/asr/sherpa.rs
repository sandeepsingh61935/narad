//! sherpa-onnx offline and streaming ASR backend adapters (quarantined FFI seam).

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{anyhow, bail, Result};
use sherpa_onnx::{
    OfflineMoonshineModelConfig, OfflineNemoEncDecCtcModelConfig, OfflineRecognizer,
    OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, OfflineTransducerModelConfig,
    OfflineWhisperModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig, OnlineZipformer2CtcModelConfig,
};
use tracing::{debug, info, warn};

use super::bias::ContextBiasingTrie;
use super::models::{
    detect_architecture, detect_pack_format, find_file_with_filter, find_weight_artifact,
    inference_threads, is_nemo_transducer, resolve_model_dir, validate_model_file,
    AsrArchitecture,
};
use super::prosody::{
    format_streaming_punctuation_with_prosody, ProsodicEvent, ProsodicPunctuationAction,
    ProsodicPunctuationTrigger,
};
use super::traits::{
    BackendCapabilities, ModelFormat, OfflineAsrBackend, StreamingAsrBackend, StreamingSession,
};

/// Warm-loaded English offline ASR backend powered by `sherpa-onnx`.
pub struct SherpaOfflineBackend {
    recognizer: OfflineRecognizer,
    pub model_id: String,
    #[allow(dead_code)]
    pub model_dir: PathBuf,
    pub format: ModelFormat,
}

/// Compatibility alias preserving the historic concrete struct name.
pub type AsrEngine = SherpaOfflineBackend;

fn format_from_artifact(path: &Path) -> ModelFormat {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("ort"))
        .unwrap_or(false)
    {
        ModelFormat::Ort
    } else {
        ModelFormat::Onnx
    }
}

fn reject_unsupported_sherpa_format(format: Option<ModelFormat>, model_id: &str) -> Result<()> {
    if format == Some(ModelFormat::Nnef) {
        bail!(
            "model {model_id} uses NNEF weights, which require a Tract runtime rather than sherpa-onnx"
        );
    }
    Ok(())
}

impl SherpaOfflineBackend {
    /// Load `model_id` from the resolved pack directory and keep it resident (FR-ASR-2).
    pub fn load(model_id: &str) -> Result<Self> {
        let model_dir = resolve_model_dir(model_id)?;
        if model_id.contains("streaming") || model_dir.to_string_lossy().contains("streaming") {
            bail!("model {model_id} is an online streaming model, not an offline model; load via OnlineAsrEngine");
        }
        let detected_format = detect_pack_format(&model_dir);
        reject_unsupported_sherpa_format(detected_format, model_id)?;

        info!(
            model_id,
            dir = %model_dir.display(),
            "loading ASR model"
        );

        let arch = detect_architecture(&model_dir);
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.num_threads = inference_threads();
        config.model_config.provider = Some("cpu".into());
        let resolved_format;

        match arch {
            AsrArchitecture::Transducer => {
                let encoder =
                    find_weight_artifact(&model_dir, &["encoder.int8", "encoder"], "encoder")?;
                let decoder =
                    find_weight_artifact(&model_dir, &["decoder.int8", "decoder"], "decoder")?;
                let joiner =
                    find_weight_artifact(&model_dir, &["joiner.int8", "joiner"], "joiner")?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&joiner)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&encoder);
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.transducer = OfflineTransducerModelConfig {
                    encoder: Some(encoder.display().to_string()),
                    decoder: Some(decoder.display().to_string()),
                    joiner: Some(joiner.display().to_string()),
                };
                // Parakeet TDT / NeMo transducers need explicit model_type (sherpa-onnx).
                if is_nemo_transducer(model_id, &model_dir) {
                    config.model_config.model_type = Some("nemo_transducer".into());
                }
                // Hotword encode needs bpe_vocab; without it sherpa skips gracefully.
                apply_offline_bpe_vocab(&mut config, &model_dir);
                if config.model_config.bpe_vocab.is_some() {
                    config.decoding_method = Some("modified_beam_search".into());
                    config.max_active_paths = 4;
                    // 1.5 matches biased gate; 2.0+ with common unigrams loops the beam
                    // (RESULTS-two-tier.md: score 2.0 → 43.7% WER).
                    config.hotwords_score = 1.5;
                }
            }
            AsrArchitecture::Moonshine => {
                let tokens = super::models::find_file(&model_dir, &["tokens.txt"])?;
                validate_model_file(&tokens)?;
                config.model_config.tokens = Some(tokens.display().to_string());

                if let (Ok(encoder), Ok(merged)) = (
                    find_weight_artifact(&model_dir, &["encoder_model"], "encoder"),
                    find_weight_artifact(&model_dir, &["decoder_model_merged"], "decoder"),
                ) {
                    validate_model_file(&encoder)?;
                    validate_model_file(&merged)?;
                    resolved_format = format_from_artifact(&encoder);
                    config.model_config.moonshine = OfflineMoonshineModelConfig {
                        preprocessor: None,
                        encoder: Some(encoder.display().to_string()),
                        uncached_decoder: None,
                        cached_decoder: None,
                        merged_decoder: Some(merged.display().to_string()),
                    };
                } else {
                    let preprocessor =
                        find_weight_artifact(&model_dir, &["preprocess", "preprocessor"], "")?;
                    let encoder = find_weight_artifact(
                        &model_dir,
                        &["encode.int8", "encode", "encoder.int8", "encoder"],
                        "",
                    )?;
                    let uncached_decoder = find_weight_artifact(
                        &model_dir,
                        &[
                            "uncached_decode.int8",
                            "uncached_decode",
                            "uncached_decoder.int8",
                            "uncached_decoder",
                        ],
                        "",
                    )?;
                    let cached_decoder = find_weight_artifact(
                        &model_dir,
                        &[
                            "cached_decode.int8",
                            "cached_decode",
                            "cached_decoder.int8",
                            "cached_decoder",
                        ],
                        "",
                    )?;
                    validate_model_file(&preprocessor)?;
                    validate_model_file(&encoder)?;
                    validate_model_file(&uncached_decoder)?;
                    validate_model_file(&cached_decoder)?;
                    resolved_format = format_from_artifact(&encoder);
                    config.model_config.moonshine = OfflineMoonshineModelConfig {
                        preprocessor: Some(preprocessor.display().to_string()),
                        encoder: Some(encoder.display().to_string()),
                        uncached_decoder: Some(uncached_decoder.display().to_string()),
                        cached_decoder: Some(cached_decoder.display().to_string()),
                        merged_decoder: None,
                    };
                }
            }
            AsrArchitecture::Whisper => {
                let encoder = find_weight_artifact(
                    &model_dir,
                    &[
                        "small.en-encoder.int8",
                        "small.en-encoder",
                        "encoder.int8",
                        "encoder",
                    ],
                    "encoder",
                )?;
                let decoder = find_weight_artifact(
                    &model_dir,
                    &[
                        "small.en-decoder.int8",
                        "small.en-decoder",
                        "decoder.int8",
                        "decoder",
                    ],
                    "decoder",
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["small.en-tokens.txt", "tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&encoder);
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.whisper = OfflineWhisperModelConfig {
                    encoder: Some(encoder.display().to_string()),
                    decoder: Some(decoder.display().to_string()),
                    language: Some("en".into()),
                    task: Some("transcribe".into()),
                    tail_paddings: 0,
                    enable_token_timestamps: false,
                    enable_segment_timestamps: false,
                };
            }
            AsrArchitecture::SenseVoice => {
                let model = find_weight_artifact(&model_dir, &["model.int8", "model"], "model")?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&model)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&model);
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
                    model: Some(model.display().to_string()),
                    language: Some("en".into()),
                    use_itn: true,
                };
            }
            AsrArchitecture::Ctc => {
                let model = find_weight_artifact(&model_dir, &["model.int8", "model"], "model")?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&model)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&model);
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.nemo_ctc = OfflineNemoEncDecCtcModelConfig {
                    model: Some(model.display().to_string()),
                };
            }
        }

        let recognizer = OfflineRecognizer::create(&config)
            .ok_or_else(|| anyhow!("OfflineRecognizer::create failed for {model_id}"))?;

        info!(model_id, format = resolved_format.as_str(), "ASR model warm");
        Ok(Self {
            recognizer,
            model_id: model_id.to_string(),
            model_dir,
            format: resolved_format,
        })
    }

    /// Decode mono PCM; returns trimmed text (may be empty).
    pub fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String> {
        self.transcribe_with_hotwords(samples, sample_rate, None)
    }

    /// Decode mono PCM with optional Sherpa hotwords (Tier-2 Joiner bias).
    ///
    /// When `hotwords` is non-empty, uses `create_stream_with_hotwords`. Packs without
    /// `bpe.model` log encode-skip inside sherpa and still return a hypothesis.
    pub fn transcribe_with_hotwords(
        &self,
        samples: &[f32],
        sample_rate: i32,
        hotwords: Option<&str>,
    ) -> Result<String> {
        if samples.is_empty() || !crate::audio::contains_speech(samples, sample_rate) {
            return Ok(String::new());
        }
        let stream = match hotwords {
            Some(hw) if !hw.is_empty() => self.recognizer.create_stream_with_hotwords(hw),
            _ => self.recognizer.create_stream(),
        };
        stream.accept_waveform(sample_rate, samples);
        self.recognizer.decode(&stream);
        let text = stream
            .get_result()
            .map(|r| r.text)
            .unwrap_or_default()
            .trim()
            .to_string();
        debug!(len = text.len(), hotwords = hotwords.is_some(), "ASR raw text");
        Ok(text)
    }
}

impl OfflineAsrBackend for SherpaOfflineBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            runtime_id: "sherpa-onnx",
            format: self.format,
            supports_hotwords: is_nemo_transducer(&self.model_id, &self.model_dir),
            streaming_native: false,
        }
    }

    fn transcribe_with_hotwords(
        &self,
        samples: &[f32],
        sample_rate: i32,
        hotwords: Option<&str>,
    ) -> Result<String> {
        SherpaOfflineBackend::transcribe_with_hotwords(self, samples, sample_rate, hotwords)
    }
}
/// Streaming online ASR stream wrapper with dynamic Context Biasing Trie and Prosodic Punctuation Trigger.
/// Streaming online ASR session wrapper owning an `Arc<OnlineRecognizer>`, Context Biasing Trie, and Prosodic Trigger.
pub struct SherpaStream {
    recognizer: Arc<OnlineRecognizer>,
    stream: OnlineStream,
    pub context_trie: Option<Arc<ContextBiasingTrie>>,
    pub prosody_trigger: ProsodicPunctuationTrigger,
    pub prosody_mark: Option<char>,
    pub trie_state: usize,
}

/// Compatibility alias preserving the historic streaming stream struct name.
pub type OnlineAsrStream = SherpaStream;

impl SherpaStream {
    pub(crate) fn new(recognizer: Arc<OnlineRecognizer>, stream: OnlineStream) -> Self {
        Self {
            recognizer,
            stream,
            context_trie: None,
            prosody_trigger: ProsodicPunctuationTrigger::new("plain"),
            prosody_mark: None,
            trie_state: 0,
        }
    }

    /// Create a new stream with a specific context trie.
    #[allow(dead_code)]
    pub(crate) fn new_with_trie(
        recognizer: Arc<OnlineRecognizer>,
        stream: OnlineStream,
        trie: Arc<ContextBiasingTrie>,
    ) -> Self {
        Self {
            recognizer,
            stream,
            context_trie: Some(trie),
            prosody_trigger: ProsodicPunctuationTrigger::new("plain"),
            prosody_mark: None,
            trie_state: 0,
        }
    }

    /// Set active context biasing trie.
    pub fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>) {
        self.context_trie = Some(trie);
    }

    /// Access active context biasing trie.
    #[allow(dead_code)]
    pub fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>> {
        self.context_trie.as_ref()
    }

    /// Set dictation mode (e.g. "plain", "code") on the prosody trigger.
    pub fn set_mode(&mut self, mode: &str) {
        self.prosody_trigger.set_mode(mode);
    }

    /// Feed a prosodic event to this stream's trigger.
    pub fn feed_prosodic_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
        let action = self.prosody_trigger.feed_event(event);
        if let Some(act) = action {
            self.prosody_mark = Some(act.mark);
        }
        action
    }

    /// Feed pause duration to this stream's trigger.
    pub fn feed_prosodic_pause(&mut self, duration: Duration) -> Option<ProsodicPunctuationAction> {
        let action = self.prosody_trigger.feed_pause(duration);
        if let Some(act) = action {
            self.prosody_mark = Some(act.mark);
        }
        action
    }

    /// Advance Prefix Trie state with token_id and return additive logit boost.
    #[allow(dead_code)]
    pub fn step_biasing(&mut self, token_id: i32) -> f32 {
        if let Some(trie) = &self.context_trie {
            let (next, boost) = trie.step(self.trie_state, token_id);
            self.trie_state = next;
            boost
        } else {
            0.0
        }
    }

    /// Ingest a mono PCM audio chunk.
    pub fn accept_waveform(&mut self, sample_rate: u32, samples: &[f32]) {
        self.stream.accept_waveform(sample_rate as i32, samples);
    }

    fn format_hypothesis(&self, text: &str) -> String {
        let action = self.prosody_mark.map(ProsodicPunctuationAction::new);
        format_streaming_punctuation_with_prosody(text, action)
    }

    /// Decode available audio frames and return the latest punctuation-mapped hypothesis,
    /// or None if no non-empty hypothesis is available yet.
    pub fn decode(&mut self) -> Option<String> {
        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }
        let res = self.recognizer.get_result(&self.stream)?;
        let trimmed = res.text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(self.format_hypothesis(trimmed))
        }
    }

    /// Finish input and return final punctuation-mapped hypothesis.
    pub fn finish(&mut self) -> String {
        self.stream.input_finished();
        while self.recognizer.is_ready(&self.stream) {
            self.recognizer.decode(&self.stream);
        }
        let result = self
            .recognizer
            .get_result(&self.stream)
            .map(|r| self.format_hypothesis(r.text.trim()))
            .unwrap_or_default();
        self.prosody_trigger.reset();
        self.prosody_mark = None;
        self.trie_state = 0;
        result
    }

    /// Reset stream state after clause or utterance boundary.
    pub fn reset(&mut self) {
        self.recognizer.reset(&self.stream);
        self.prosody_trigger.reset();
        self.prosody_mark = None;
        self.trie_state = 0;
    }

    /// Check if recognizer detected an endpoint.
    pub fn is_endpoint(&self) -> bool {
        self.recognizer.is_endpoint(&self.stream)
    }
}

impl StreamingSession for SherpaStream {
    fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>) {
        SherpaStream::set_context_trie(self, trie);
    }

    fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>> {
        SherpaStream::context_trie(self)
    }

    fn set_mode(&mut self, mode: &str) {
        SherpaStream::set_mode(self, mode);
    }

    fn feed_prosodic_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
        SherpaStream::feed_prosodic_event(self, event)
    }

    fn feed_prosodic_pause(&mut self, duration: Duration) -> Option<ProsodicPunctuationAction> {
        SherpaStream::feed_prosodic_pause(self, duration)
    }

    fn accept_waveform(&mut self, sample_rate: u32, samples: &[f32]) {
        SherpaStream::accept_waveform(self, sample_rate, samples);
    }

    fn decode(&mut self) -> Option<String> {
        SherpaStream::decode(self)
    }

    fn finish(&mut self) -> String {
        SherpaStream::finish(self)
    }

    fn reset(&mut self) {
        SherpaStream::reset(self);
    }

    fn is_endpoint(&self) -> bool {
        SherpaStream::is_endpoint(self)
    }
}

/// Warm-loaded streaming online ASR backend powered by `sherpa-onnx`.
pub struct SherpaOnlineBackend {
    recognizer: Arc<OnlineRecognizer>,
    #[allow(dead_code)]
    pub model_id: String,
    #[allow(dead_code)]
    pub model_dir: PathBuf,
    pub format: ModelFormat,
    context_trie: RwLock<Option<Arc<ContextBiasingTrie>>>,
    /// True when pack has `bpe.vocab` and decoder is `modified_beam_search`.
    /// Sherpa aborts if `create_stream_with_hotwords` is used under greedy_search.
    pub hotwords_ready: bool,
}

/// Compatibility alias preserving the historic streaming engine struct name.
pub type OnlineAsrEngine = SherpaOnlineBackend;

impl SherpaOnlineBackend {
    /// Load `model_id` from the resolved pack directory.
    pub fn load(model_id: &str) -> Result<Self> {
        let model_dir = resolve_model_dir(model_id)?;
        let detected_format = detect_pack_format(&model_dir);
        reject_unsupported_sherpa_format(detected_format, model_id)?;

        info!(
            model_id,
            dir = %model_dir.display(),
            "loading streaming online ASR model"
        );

        let arch = detect_architecture(&model_dir);
        let mut config = OnlineRecognizerConfig::default();
        config.model_config.num_threads = inference_threads();
        config.model_config.provider = Some("cpu".into());
        config.decoding_method = Some("greedy_search".into());
        config.enable_endpoint = true;
        config.rule1_min_trailing_silence = 1.2;
        config.rule2_min_trailing_silence = 0.35;
        config.rule3_min_utterance_length = 12.0;
        let resolved_format;

        match arch {
            AsrArchitecture::Transducer => {
                let encoder =
                    find_weight_artifact(&model_dir, &["encoder.int8", "encoder"], "encoder")?;
                let decoder =
                    find_weight_artifact(&model_dir, &["decoder.int8", "decoder"], "decoder")?;
                let joiner =
                    find_weight_artifact(&model_dir, &["joiner.int8", "joiner"], "joiner")?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;

                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&joiner)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&encoder);

                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.transducer = OnlineTransducerModelConfig {
                    encoder: Some(encoder.display().to_string()),
                    decoder: Some(decoder.display().to_string()),
                    joiner: Some(joiner.display().to_string()),
                };
                apply_online_bpe_vocab(&mut config, &model_dir);
                enable_online_beam_hotwords(&mut config);
            }
            AsrArchitecture::Ctc => {
                if model_id.contains("parakeet") {
                    bail!("model {model_id} is an offline CTC model, not an online streaming model");
                }
                let model = find_weight_artifact(&model_dir, &["model.int8", "model"], "model")?;
                let tokens = super::models::find_file(&model_dir, &["tokens.txt"])?;
                validate_model_file(&model)?;
                validate_model_file(&tokens)?;
                resolved_format = format_from_artifact(&model);

                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.zipformer2_ctc = OnlineZipformer2CtcModelConfig {
                    model: Some(model.display().to_string()),
                };
                apply_online_bpe_vocab(&mut config, &model_dir);
                enable_online_beam_hotwords(&mut config);
            }
            _ => {
                bail!(
                    "unsupported online streaming ASR architecture {:?} for {model_id}",
                    arch
                );
            }
        }

        let hotwords_ready = online_hotwords_ready(&config);

        let recognizer = OnlineRecognizer::create(&config)
            .ok_or_else(|| anyhow!("OnlineRecognizer::create failed for {model_id}"))?;

        let tokens = find_file_with_filter(
            &model_dir,
            &["tokens.txt"],
            |s| s.ends_with("tokens.txt"),
        );
        let mut context_trie = None;
        if let Ok(tokens_path) = tokens {
            if let Ok(trie) = ContextBiasingTrie::from_tokens_file(&tokens_path) {
                context_trie = Some(Arc::new(trie));
            }
        }

        info!(
            model_id,
            hotwords_ready,
            format = resolved_format.as_str(),
            decoding = ?config.decoding_method,
            "streaming online ASR model warm"
        );
        Ok(Self {
            recognizer: Arc::new(recognizer),
            model_id: model_id.to_string(),
            model_dir,
            format: resolved_format,
            context_trie: RwLock::new(context_trie),
            hotwords_ready,
        })
    }

    /// Create a new online recognition stream, inheriting the active context biasing trie.
    pub fn create_stream(&self) -> Result<SherpaStream> {
        let active_trie = self.context_trie();
        let stream = if let Some(trie) = &active_trie {
            let hotwords = trie.to_sherpa_hotwords();
            if !hotwords.is_empty() && self.hotwords_ready {
                self.recognizer.create_stream_with_hotwords(&hotwords)
            } else {
                self.recognizer.create_stream()
            }
        } else {
            self.recognizer.create_stream()
        };
        let mut asr_stream = SherpaStream::new(Arc::clone(&self.recognizer), stream);
        if let Some(trie) = active_trie {
            asr_stream.set_context_trie(trie);
        }
        Ok(asr_stream)
    }

    /// Create a new online recognition stream with an explicit context biasing trie.
    #[allow(dead_code)]
    pub fn create_stream_with_trie(&self, trie: Arc<ContextBiasingTrie>) -> Result<SherpaStream> {
        let hotwords = trie.to_sherpa_hotwords();
        let stream = if !hotwords.is_empty() && self.hotwords_ready {
            self.recognizer.create_stream_with_hotwords(&hotwords)
        } else {
            self.recognizer.create_stream()
        };
        Ok(SherpaStream::new_with_trie(
            Arc::clone(&self.recognizer),
            stream,
            trie,
        ))
    }

    /// Set the active context biasing trie on the engine for subsequent streams.
    pub fn set_context_trie(&self, trie: Arc<ContextBiasingTrie>) {
        if let Ok(mut guard) = self.context_trie.write() {
            *guard = Some(trie);
        }
    }

    /// Access the active context biasing trie.
    pub fn context_trie(&self) -> Option<Arc<ContextBiasingTrie>> {
        self.context_trie.read().ok().and_then(|guard| guard.clone())
    }

    /// Transcribe a complete waveform buffer using this online recognizer.
    pub fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let mut stream = self.create_stream()?;
        stream.accept_waveform(sample_rate as u32, samples);
        Ok(stream.finish())
    }

    /// Best-effort load; logs and returns None if the pack is missing.
    pub fn try_load(model_id: &str) -> Option<Self> {
        match Self::load(model_id) {
            Ok(engine) => Some(engine),
            Err(err) => {
                warn!(error = %err, model_id, "Online ASR model not loaded; streaming will fail until installed");
                None
            }
        }
    }

    /// Convenience wrapper to decode a stream.
    #[allow(dead_code)]
    pub fn decode_stream(&self, stream: &mut SherpaStream) -> Option<String> {
        stream.decode()
    }

    /// Convenience wrapper to finish a stream.
    #[allow(dead_code)]
    pub fn finish_stream(&self, stream: &mut SherpaStream) -> String {
        stream.finish()
    }

    /// True when Sherpa-ONNX online endpoint detection flagged a phrase boundary.
    #[allow(dead_code)]
    pub fn is_endpoint(&self, stream: &SherpaStream) -> bool {
        stream.is_endpoint()
    }
}

impl StreamingAsrBackend for SherpaOnlineBackend {
    fn model_id(&self) -> &str {
        &self.model_id
    }

    fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities {
            runtime_id: "sherpa-onnx",
            format: self.format,
            supports_hotwords: self.hotwords_ready,
            streaming_native: true,
        }
    }

    fn create_session(&self) -> Result<Box<dyn StreamingSession>> {
        Ok(Box::new(self.create_stream()?))
    }

    fn create_session_with_trie(
        &self,
        trie: Arc<ContextBiasingTrie>,
    ) -> Result<Box<dyn StreamingSession>> {
        Ok(Box::new(self.create_stream_with_trie(trie)?))
    }

    fn set_context_trie(&self, trie: Arc<ContextBiasingTrie>) {
        SherpaOnlineBackend::set_context_trie(self, trie);
    }

    fn context_trie(&self) -> Option<Arc<ContextBiasingTrie>> {
        SherpaOnlineBackend::context_trie(self)
    }

    fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String> {
        SherpaOnlineBackend::transcribe(self, samples, sample_rate)
    }
}

/// Best-effort online load function.
#[allow(dead_code)]
pub fn try_load_online(model_id: &str) -> Option<SherpaOnlineBackend> {
    SherpaOnlineBackend::try_load(model_id)
}

/// Load a trait-object offline ASR backend for `model_id`.
pub fn load_offline_backend(model_id: &str) -> Result<Arc<dyn OfflineAsrBackend>> {
    Ok(Arc::new(SherpaOfflineBackend::load(model_id)?))
}

/// Best-effort trait-object offline ASR backend loader.
pub fn try_load_offline_backend(model_id: &str) -> Option<Arc<dyn OfflineAsrBackend>> {
    try_load(model_id).map(|engine| Arc::new(engine) as Arc<dyn OfflineAsrBackend>)
}

/// Load a trait-object streaming ASR backend for `model_id`.
pub fn load_streaming_backend(model_id: &str) -> Result<Arc<dyn StreamingAsrBackend>> {
    Ok(Arc::new(SherpaOnlineBackend::load(model_id)?))
}

/// Best-effort trait-object streaming ASR backend loader.
pub fn try_load_streaming_backend(model_id: &str) -> Option<Arc<dyn StreamingAsrBackend>> {
    try_load_online(model_id).map(|engine| Arc::new(engine) as Arc<dyn StreamingAsrBackend>)
}

/// Set `bpe_vocab` / `modeling_unit=bpe` when `bpe.vocab` exists (hotword encoding).
///
/// `bpe.model` (SentencePiece binary) is **not** a substitute — sherpa wants the
/// text `piece\\tscore` vocab file. Do not point `bpe_vocab` at `.model`.
pub fn apply_online_bpe_vocab(config: &mut OnlineRecognizerConfig, model_dir: &Path) {
    let vocab = model_dir.join("bpe.vocab");
    if vocab.is_file() {
        config.model_config.bpe_vocab = Some(vocab.display().to_string());
        config.model_config.modeling_unit = Some("bpe".into());
    }
}

/// When `bpe.vocab` is wired, switch online decode to beam search so
/// `create_stream_with_hotwords` is safe (mirrors offline Tier-2 at load).
///
/// Score **1.5** — empirical biased gate on `87.wav`; 2.0+ with short UI
/// unigrams (HUD/mic/Desk) loops the beam into repetitions.
pub fn enable_online_beam_hotwords(config: &mut OnlineRecognizerConfig) {
    if config.model_config.bpe_vocab.is_none() {
        return;
    }
    config.decoding_method = Some("modified_beam_search".into());
    config.max_active_paths = 4;
    config.hotwords_score = 1.5;
}

fn online_hotwords_ready(config: &OnlineRecognizerConfig) -> bool {
    config.model_config.bpe_vocab.is_some()
        && config.decoding_method.as_deref() == Some("modified_beam_search")
}

/// Offline equivalent of [`apply_online_bpe_vocab`] for Tier-2 hotword encoding.
pub fn apply_offline_bpe_vocab(config: &mut OfflineRecognizerConfig, model_dir: &Path) {
    let vocab = model_dir.join("bpe.vocab");
    if vocab.is_file() {
        config.model_config.bpe_vocab = Some(vocab.display().to_string());
        config.model_config.modeling_unit = Some("bpe".into());
    }
}

/// Best-effort load; logs and returns None if the pack is missing.
pub fn try_load(model_id: &str) -> Option<SherpaOfflineBackend> {
    match SherpaOfflineBackend::load(model_id) {
        Ok(engine) => Some(engine),
        Err(err) => {
            warn!(error = %err, model_id, "ASR model not loaded; dictation will fail until installed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::models::{pack_looks_complete, pack_weights_valid, DEFAULT_ONLINE_ASR_ID};

    #[test]
    fn online_asr_engine_mock_and_missing_error_handling() {
        use tempfile::TempDir;

        // Missing model path
        let err = OnlineAsrEngine::load("missing-model-definitely-does-not-exist");
        assert!(err.is_err());
        assert!(OnlineAsrEngine::try_load("missing-model-definitely-does-not-exist").is_none());

        // Mock model directory with empty files:
        // Directory resolution and architecture detection succeed, but ONNX loading fails cleanly.
        let dir = TempDir::new().expect("tempdir");
        let mock_dir = dir.path().join("mock-streaming-zipformer");
        std::fs::create_dir_all(&mock_dir).unwrap();
        std::fs::write(mock_dir.join("encoder.int8.onnx"), b"").unwrap();
        std::fs::write(mock_dir.join("decoder.int8.onnx"), b"").unwrap();
        std::fs::write(mock_dir.join("joiner.int8.onnx"), b"").unwrap();
        std::fs::write(mock_dir.join("tokens.txt"), b"dummy 0\n").unwrap();

        assert_eq!(detect_architecture(&mock_dir), AsrArchitecture::Transducer);
        assert!(pack_looks_complete(&mock_dir));

        let load_res = OnlineAsrEngine::load(mock_dir.to_str().unwrap());
        assert!(
            load_res.is_err(),
            "empty mock ONNX files should fail to initialize OnlineRecognizer"
        );
    }

    #[test]
    fn online_streaming_with_real_model_if_present() {
        if let Ok(dir) = resolve_model_dir(DEFAULT_ONLINE_ASR_ID) {
            if pack_looks_complete(&dir) {
                let engine = OnlineAsrEngine::load(DEFAULT_ONLINE_ASR_ID).expect("load online engine");
                let mut stream = engine.create_stream().expect("create online stream");

                // 100ms synthetic mono f32 chunk (1600 samples at 16kHz)
                let samples = vec![0.0f32; 1600];
                let start = std::time::Instant::now();
                stream.accept_waveform(16000, &samples);
                let _partial = stream.decode();
                let elapsed = start.elapsed();

                // Latency requirement: sub-50ms token emission step
                assert!(elapsed.as_millis() < 50, "step latency should be <50ms, took {:?}", elapsed);

                let final_text = stream.finish();
                let _ = final_text;

                // Live WAV audio streaming verification if test_wavs/0.wav is present
                let test_wav = dir.join("test_wavs").join("0.wav");
                if test_wav.is_file() {
                    let wave = sherpa_onnx::Wave::read(test_wav.to_str().unwrap())
                        .expect("read test wav");
                    let mut stream = engine.create_stream().expect("create online stream");
                    let chunk_size = (wave.sample_rate() as usize) / 10; // 100ms chunks
                    let all_samples = wave.samples();
                    let mut partials = Vec::new();

                    for chunk in all_samples.chunks(chunk_size) {
                        stream.accept_waveform(wave.sample_rate() as u32, chunk);
                        if let Some(partial) = stream.decode() {
                            if !partial.trim().is_empty() {
                                partials.push(partial);
                            }
                        }
                    }
                    let final_result = stream.finish();
                    println!("Live streaming decoded partials count: {}", partials.len());
                    println!("Live streaming final decoded: '{}'", final_result);

                    assert!(!partials.is_empty(), "expected streaming partial emissions");
                    assert!(
                        final_result.to_uppercase().contains("NIGHTFALL")
                            || final_result.to_uppercase().contains("YELLOW")
                            || final_result.to_uppercase().contains("LAMPS"),
                        "expected ground-truth keywords in decoded text: '{}'",
                        final_result
                    );

                    let whole_transcribe = engine
                        .transcribe(wave.samples(), wave.sample_rate())
                        .expect("transcribe whole waveform");
                    assert!(
                        whole_transcribe.to_uppercase().contains("NIGHTFALL")
                            || whole_transcribe.to_uppercase().contains("YELLOW")
                            || whole_transcribe.to_uppercase().contains("LAMPS"),
                        "expected ground-truth in whole transcribe: '{}'",
                        whole_transcribe
                    );
                    for name in &["test_hello_16k.wav", "test_welcome_16k.wav", "test_ultimate_16k.wav"] {
                        let p = std::path::Path::new("/tmp").join(name);
                        if p.is_file() {
                            let w = sherpa_onnx::Wave::read(p.to_str().unwrap()).unwrap();
                            let decoded = engine.transcribe(w.samples(), w.sample_rate()).unwrap();
                            println!("DIAGNOSTIC TEST: {} -> '{}'", name, decoded);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn apply_online_bpe_vocab_sets_fields_when_bpe_model_present() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("bpe.vocab"), "▁the\t-1.0\n").unwrap();
        let mut config = OnlineRecognizerConfig::default();
        apply_online_bpe_vocab(&mut config, dir.path());
        assert!(config
            .model_config
            .bpe_vocab
            .as_deref()
            .unwrap()
            .ends_with("bpe.vocab"));
        assert_eq!(config.model_config.modeling_unit.as_deref(), Some("bpe"));

        let empty = tempfile::TempDir::new().expect("tempdir");
        let mut config2 = OnlineRecognizerConfig::default();
        apply_online_bpe_vocab(&mut config2, empty.path());
        assert!(config2.model_config.bpe_vocab.is_none());
    }

    #[test]
    fn enable_online_beam_hotwords_requires_bpe_vocab() {
        let mut greedy = OnlineRecognizerConfig::default();
        greedy.decoding_method = Some("greedy_search".into());
        enable_online_beam_hotwords(&mut greedy);
        assert_eq!(greedy.decoding_method.as_deref(), Some("greedy_search"));
        assert!(!online_hotwords_ready(&greedy));

        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("bpe.vocab"), "▁the\t-1.0\n").unwrap();
        let mut with_vocab = OnlineRecognizerConfig::default();
        with_vocab.decoding_method = Some("greedy_search".into());
        apply_online_bpe_vocab(&mut with_vocab, dir.path());
        enable_online_beam_hotwords(&mut with_vocab);
        assert_eq!(
            with_vocab.decoding_method.as_deref(),
            Some("modified_beam_search")
        );
        assert_eq!(with_vocab.max_active_paths, 4);
        assert!((with_vocab.hotwords_score - 1.5).abs() < f32::EPSILON);
        assert!(online_hotwords_ready(&with_vocab));
    }

    #[test]
    fn apply_online_bpe_vocab_ignores_bpe_model_binary() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("bpe.model"), b"sentencepiece-binary").unwrap();
        let mut config = OnlineRecognizerConfig::default();
        apply_online_bpe_vocab(&mut config, dir.path());
        assert!(
            config.model_config.bpe_vocab.is_none(),
            "bpe.model must not be used as bpe_vocab"
        );
    }

    #[test]
    fn apply_offline_bpe_vocab_prefers_bpe_vocab_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bpe.model"), b"not-used-as-vocab").unwrap();
        std::fs::write(dir.path().join("bpe.vocab"), "▁the\t-1.0\n").unwrap();
        let mut config = OfflineRecognizerConfig::default();
        apply_offline_bpe_vocab(&mut config, dir.path());
        let path = config.model_config.bpe_vocab.expect("bpe_vocab set");
        assert!(path.ends_with("bpe.vocab"), "got {path}");
        assert_eq!(config.model_config.modeling_unit.as_deref(), Some("bpe"));
    }

    #[test]
    fn apply_offline_bpe_vocab_noop_without_vocab() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("bpe.model"), b"orphan-model").unwrap();
        let mut config = OfflineRecognizerConfig::default();
        apply_offline_bpe_vocab(&mut config, dir.path());
        assert!(config.model_config.bpe_vocab.is_none());
    }

    #[test]
    fn apply_offline_bpe_vocab_sets_fields_when_bpe_model_present() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        std::fs::write(dir.path().join("bpe.vocab"), "▁the\t-1.0\n").unwrap();
        let mut config = OfflineRecognizerConfig::default();
        apply_offline_bpe_vocab(&mut config, dir.path());
        assert!(config
            .model_config
            .bpe_vocab
            .as_deref()
            .unwrap()
            .ends_with("bpe.vocab"));
        assert_eq!(config.model_config.modeling_unit.as_deref(), Some("bpe"));

        let empty = tempfile::TempDir::new().expect("tempdir");
        let mut config2 = OfflineRecognizerConfig::default();
        apply_offline_bpe_vocab(&mut config2, empty.path());
        assert!(config2.model_config.bpe_vocab.is_none());
    }

    #[test]
    fn whisper_tiny_loads_and_decodes_if_present() {
        let Ok(dir) = resolve_model_dir("whisper-tiny") else {
            return;
        };
        if !pack_weights_valid(&dir) {
            return;
        }
        let engine = AsrEngine::load("whisper-tiny").expect("whisper-tiny should load cleanly");
        let pcm = vec![0.0f32; 16_000];
        let _ = engine.transcribe(&pcm, 16_000).expect("whisper-tiny decode");
    }

}
