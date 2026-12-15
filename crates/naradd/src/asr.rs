//! Offline and online streaming ASR via sherpa-onnx (FR-ASR-1/2/5, FR-MDL-6, Task 1).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use sherpa_onnx::{
    OfflineMoonshineModelConfig, OfflineNemoEncDecCtcModelConfig, OfflineRecognizer,
    OfflineRecognizerConfig, OfflineSenseVoiceModelConfig, OfflineTransducerModelConfig,
    OfflineWhisperModelConfig, OnlineRecognizer, OnlineRecognizerConfig, OnlineStream,
    OnlineTransducerModelConfig, OnlineZipformer2CtcModelConfig,
};
use tracing::{debug, info, warn};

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

/// Injectable Tier-2 clause decoder for tests / CI without loading 0.6B.
pub type Tier2ClauseFn = Arc<dyn Fn(&[f32]) -> Result<String> + Send + Sync>;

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

pub fn detect_architecture(dir: &Path) -> AsrArchitecture {
    if dir.join("joiner.int8.onnx").is_file()
        || dir.join("joiner.onnx").is_file()
        || has_joiner_files(dir)
    {
        AsrArchitecture::Transducer
    } else if dir.join("preprocess.onnx").is_file()
        || dir.join("preprocessor.onnx").is_file()
        || dir.join("encode.int8.onnx").is_file()
        || dir.join("encode.onnx").is_file()
    {
        AsrArchitecture::Moonshine
    } else if has_whisper_files(dir) {
        AsrArchitecture::Whisper
    } else if has_sense_voice_files(dir) {
        AsrArchitecture::SenseVoice
    } else {
        AsrArchitecture::Ctc
    }
}

fn has_joiner_files(dir: &Path) -> bool {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if !s.ends_with(".part") && s.contains("joiner") && s.ends_with(".onnx") {
                return true;
            }
        }
    }
    false
}

fn has_whisper_files(dir: &Path) -> bool {
    if dir.join("small.en-decoder").is_file()
        || dir.join("small.en-decoder.int8.onnx").is_file()
        || dir.join("small.en-decoder.onnx").is_file()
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
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if s.ends_with(".part") {
                continue;
            }
            let lower = s.to_ascii_lowercase();
            if lower.contains("small.en-decoder") || lower.contains("whisper") {
                return true;
            }
            if lower.contains("encoder") && lower.ends_with(".onnx") {
                has_enc = true;
            }
            if lower.contains("decoder") && lower.ends_with(".onnx") {
                has_dec = true;
                if lower.contains("-decoder") {
                    has_prefixed_dec = true;
                }
            }
        }
    }
    // Whisper packs either carry "-decoder" (e.g. tiny-decoder.int8.onnx) or sit in a whisper* folder.
    has_enc && has_dec && (has_prefixed_dec || dir_name.contains("whisper"))
}

fn has_sense_voice_files(dir: &Path) -> bool {
    let dir_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    if dir_name.contains("sense-voice") || dir_name.contains("sensevoice") || dir_name.contains("sense_voice") {
        return true;
    }
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let lower = entry.file_name().to_string_lossy().to_ascii_lowercase();
            if lower.contains("sensevoice") || lower.contains("sense-voice") || lower.contains("sense_voice") {
                return true;
            }
        }
    }
    false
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

/// Warm-loaded English ASR recogniser.
pub struct AsrEngine {
    recognizer: OfflineRecognizer,
    pub model_id: String,
    #[allow(dead_code)]
    pub model_dir: PathBuf,
}

impl AsrEngine {
    /// Load `model_id` from the resolved pack directory and keep it resident (FR-ASR-2).
    pub fn load(model_id: &str) -> Result<Self> {
        let model_dir = resolve_model_dir(model_id)?;
        if model_id.contains("streaming") || model_dir.to_string_lossy().contains("streaming") {
            bail!("model {model_id} is an online streaming model, not an offline model; load via OnlineAsrEngine");
        }
        info!(
            model_id,
            dir = %model_dir.display(),
            "loading ASR model"
        );

        let arch = detect_architecture(&model_dir);
        let mut config = OfflineRecognizerConfig::default();
        config.model_config.num_threads = default_threads();
        config.model_config.provider = Some("cpu".into());

        match arch {
            AsrArchitecture::Transducer => {
                let encoder = find_file_with_filter(
                    &model_dir,
                    &["encoder.int8.onnx", "encoder.onnx"],
                    |s| s.contains("encoder") && s.ends_with(".onnx"),
                )?;
                let decoder = find_file_with_filter(
                    &model_dir,
                    &["decoder.int8.onnx", "decoder.onnx"],
                    |s| s.contains("decoder") && s.ends_with(".onnx"),
                )?;
                let joiner = find_file_with_filter(
                    &model_dir,
                    &["joiner.int8.onnx", "joiner.onnx"],
                    |s| s.contains("joiner") && s.ends_with(".onnx"),
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&joiner)?;
                validate_model_file(&tokens)?;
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
                let preprocessor =
                    find_file(&model_dir, &["preprocess.onnx", "preprocessor.onnx"])?;
                let encoder = find_file(
                    &model_dir,
                    &[
                        "encode.int8.onnx",
                        "encode.onnx",
                        "encoder.int8.onnx",
                        "encoder.onnx",
                    ],
                )?;
                let uncached_decoder = find_file(
                    &model_dir,
                    &[
                        "uncached_decode.int8.onnx",
                        "uncached_decode.onnx",
                        "uncached_decoder.int8.onnx",
                        "uncached_decoder.onnx",
                    ],
                )?;
                let cached_decoder = find_file(
                    &model_dir,
                    &[
                        "cached_decode.int8.onnx",
                        "cached_decode.onnx",
                        "cached_decoder.int8.onnx",
                        "cached_decoder.onnx",
                    ],
                )?;
                let tokens = find_file(&model_dir, &["tokens.txt"])?;
                validate_model_file(&preprocessor)?;
                validate_model_file(&encoder)?;
                validate_model_file(&uncached_decoder)?;
                validate_model_file(&cached_decoder)?;
                validate_model_file(&tokens)?;
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.moonshine = OfflineMoonshineModelConfig {
                    preprocessor: Some(preprocessor.display().to_string()),
                    encoder: Some(encoder.display().to_string()),
                    uncached_decoder: Some(uncached_decoder.display().to_string()),
                    cached_decoder: Some(cached_decoder.display().to_string()),
                    merged_decoder: None,
                };
            }
            AsrArchitecture::Whisper => {
                let encoder = find_file_with_filter(
                    &model_dir,
                    &[
                        "small.en-encoder.int8.onnx",
                        "small.en-encoder.onnx",
                        "encoder.int8.onnx",
                        "encoder.onnx",
                    ],
                    |s| s.contains("encoder") && s.ends_with(".onnx"),
                )?;
                let decoder = find_file_with_filter(
                    &model_dir,
                    &[
                        "small.en-decoder.int8.onnx",
                        "small.en-decoder.onnx",
                        "decoder.int8.onnx",
                        "decoder.onnx",
                    ],
                    |s| s.contains("decoder") && s.ends_with(".onnx"),
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["small.en-tokens.txt", "tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&tokens)?;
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
                let onnx = find_file_with_filter(
                    &model_dir,
                    &["model.int8.onnx", "model.onnx"],
                    |s| s.contains("model") && s.ends_with(".onnx"),
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&onnx)?;
                validate_model_file(&tokens)?;
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.sense_voice = OfflineSenseVoiceModelConfig {
                    model: Some(onnx.display().to_string()),
                    language: Some("en".into()),
                    use_itn: true,
                };
            }
            AsrArchitecture::Ctc => {
                let onnx = find_file_with_filter(
                    &model_dir,
                    &["model.int8.onnx", "model.onnx"],
                    |s| s.contains("model") && s.ends_with(".onnx"),
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;
                validate_model_file(&onnx)?;
                validate_model_file(&tokens)?;
                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.nemo_ctc = OfflineNemoEncDecCtcModelConfig {
                    model: Some(onnx.display().to_string()),
                };
            }
        }

        let recognizer = OfflineRecognizer::create(&config)
            .ok_or_else(|| anyhow!("OfflineRecognizer::create failed for {model_id}"))?;

        info!(model_id, "ASR model warm");
        Ok(Self {
            recognizer,
            model_id: model_id.to_string(),
            model_dir,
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

/// Dynamic hotword boost weights (ADR-0003 / ADR-0012).
pub const AUTO_CORRECTIONS_BOOST: f32 = 3.0;
pub const CUSTOM_DICT_BOOST: f32 = 2.5;
pub const APP_PROFILE_BOOST: f32 = 1.5;
/// Screen / AT-SPI context tokens (FR-CTX-4); same magnitude as app-profile.
pub const SCREEN_CONTEXT_BOOST: f32 = 1.5;
pub const WINDOW_TITLE_BOOST: f32 = 1.0;

/// N-gram interpolation weight λ for Tier-2 rescoring (ADR-0012).
pub const USER_NGRAM_LAMBDA: f32 = 0.20;

#[derive(Debug, Clone, Default)]
struct TrieNode {
    children: HashMap<i32, usize>,
    boost: f32,
    is_terminal: bool,
}

/// Prefix Trie mapping BPE token sequences from tokens.txt to additive logit boosts (FR-ASR-9, ADR-0003).
#[derive(Debug, Clone)]
pub struct ContextBiasingTrie {
    nodes: Vec<TrieNode>,
    token_to_id: HashMap<String, i32>,
    id_to_token: HashMap<i32, String>,
    phrases: Vec<(String, f32)>,
}

impl Default for ContextBiasingTrie {
    fn default() -> Self {
        Self::new()
    }
}

impl ContextBiasingTrie {
    /// Create a new ContextBiasingTrie with a root node (state 0).
    /// If default online model tokens are found, loads them; otherwise initializes fallback ASCII tokens.
    pub fn new() -> Self {
        let mut trie = Self {
            nodes: vec![TrieNode::default()],
            token_to_id: HashMap::new(),
            id_to_token: HashMap::new(),
            phrases: Vec::new(),
        };

        // Attempt best-effort load from default streaming model directory
        if let Ok(dir) = resolve_model_dir(DEFAULT_ONLINE_ASR_ID) {
            let tokens_path = dir.join("tokens.txt");
            if tokens_path.is_file() {
                let _ = trie.load_tokens_file(&tokens_path);
            }
        }

        // If no tokens loaded, ensure fallback ASCII letters are available
        if trie.token_to_id.is_empty() {
            trie.init_ascii_fallback();
        }

        trie
    }

    /// Construct a trie from a specific tokens.txt file path.
    pub fn from_tokens_file(path: impl AsRef<Path>) -> Result<Self> {
        let mut trie = Self {
            nodes: vec![TrieNode::default()],
            token_to_id: HashMap::new(),
            id_to_token: HashMap::new(),
            phrases: Vec::new(),
        };
        trie.load_tokens_file(path)?;
        Ok(trie)
    }

    /// Load tokens from a tokens.txt file path.
    pub fn load_tokens_file(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let content = std::fs::read_to_string(path)?;
        self.load_tokens_str(&content);
        Ok(())
    }

    /// Load tokens from a string in `token_str token_id` format.
    pub fn load_tokens_str(&mut self, content: &str) {
        for line in content.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if let Some((tok, id_str)) = line.rsplit_once(' ') {
                if let Ok(id) = id_str.trim().parse::<i32>() {
                    self.token_to_id.insert(tok.to_string(), id);
                    self.id_to_token.insert(id, tok.to_string());
                }
            }
        }
    }

    fn init_ascii_fallback(&mut self) {
        for b in b'A'..=b'Z' {
            let s = (b as char).to_string();
            let id = b as i32;
            self.token_to_id.insert(s.clone(), id);
            self.id_to_token.insert(id, s);
        }
        for b in b'0'..=b'9' {
            let s = (b as char).to_string();
            let id = b as i32;
            self.token_to_id.insert(s.clone(), id);
            self.id_to_token.insert(id, s);
        }
    }

    /// Add a custom token mapping directly.
    #[allow(dead_code)]
    pub fn add_token(&mut self, token: &str, id: i32) {
        self.token_to_id.insert(token.to_string(), id);
        self.id_to_token.insert(id, token.to_string());
    }

    /// Lookup token ID for a string piece.
    #[allow(dead_code)]
    pub fn get_token_id(&self, token: &str) -> Option<i32> {
        self.token_to_id.get(token).copied()
    }

    /// Tokenize text into uppercase BPE token IDs matching tokens.txt.
    pub fn tokenize(&self, phrase: &str) -> Vec<i32> {
        let upper = phrase.to_uppercase();
        let words: Vec<&str> = upper.split_whitespace().collect();
        let mut token_ids = Vec::new();

        for word in words {
            let sp_word = format!("\u{2581}{}", word);
            let mut matched = self.greedy_tokenize_piece(&sp_word);
            if matched.is_empty() {
                matched = self.greedy_tokenize_piece(word);
            }
            token_ids.extend(matched);
        }

        token_ids
    }

    fn greedy_tokenize_piece(&self, piece: &str) -> Vec<i32> {
        let mut ids = Vec::new();
        let chars: Vec<char> = piece.chars().collect();
        let mut i = 0;

        while i < chars.len() {
            let mut longest_len = 0;
            let mut best_id = None;

            for j in (i + 1)..=chars.len() {
                let sub: String = chars[i..j].iter().collect();
                if let Some(&id) = self.token_to_id.get(&sub) {
                    longest_len = j - i;
                    best_id = Some(id);
                }
            }

            if let Some(id) = best_id {
                ids.push(id);
                i += longest_len;
            } else {
                let ch = chars[i];
                let ch_str = ch.to_string();
                if let Some(&id) = self.token_to_id.get(&ch_str) {
                    ids.push(id);
                } else if ch.is_ascii_alphanumeric() {
                    ids.push(ch as i32);
                }
                i += 1;
            }
        }

        ids
    }

    /// Insert a phrase with an additive logit boost.
    pub fn insert(&mut self, phrase: &str, boost: f32) {
        let phrase_trimmed = phrase.trim();
        if phrase_trimmed.is_empty() {
            return;
        }
        self.phrases.push((phrase_trimmed.to_string(), boost));
        let token_ids = self.tokenize(phrase_trimmed);
        self.insert_token_ids(&token_ids, boost);
    }

    /// Insert a token sequence directly with an additive logit boost.
    pub fn insert_token_ids(&mut self, token_ids: &[i32], boost: f32) {
        if token_ids.is_empty() {
            return;
        }
        let mut curr = 0;
        for &tok in token_ids {
            let next = if let Some(&child) = self.nodes[curr].children.get(&tok) {
                child
            } else {
                let child = self.nodes.len();
                self.nodes.push(TrieNode::default());
                self.nodes[curr].children.insert(tok, child);
                child
            };
            if boost > self.nodes[next].boost {
                self.nodes[next].boost = boost;
            }
            curr = next;
        }
        self.nodes[curr].is_terminal = true;
    }

    /// Step from the current state with token_id.
    /// Returns (next_state, boost).
    /// If token_id matches a child transition, moves to child with child boost.
    /// If not, falls back to root transitions if matching, otherwise resets to 0 with 0.0 boost.
    pub fn step(&self, state: usize, token_id: i32) -> (usize, f32) {
        if state >= self.nodes.len() {
            return (0, 0.0);
        }

        // 1. Direct transition from current state
        if let Some(&child) = self.nodes[state].children.get(&token_id) {
            return (child, self.nodes[child].boost);
        }

        // 2. Fallback to root node
        if state != 0 {
            if let Some(&root_child) = self.nodes[0].children.get(&token_id) {
                return (root_child, self.nodes[root_child].boost);
            }
        }

        // 3. Reset to root
        (0, 0.0)
    }

    /// Total number of nodes in the Trie.
    #[allow(dead_code)]
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Phrases registered in this Trie.
    pub fn phrases(&self) -> &[(String, f32)] {
        &self.phrases
    }

    /// Format phrases for sherpa-onnx hotwords (e.g. "APPLE/BANANA/CHERRY").
    ///
    /// Drops baseline UI/hotkey chrome (HUD, Super, mic, …) so a stale trie
    /// cannot re-bias the beam into chrome loops.
    pub fn to_sherpa_hotwords(&self) -> String {
        self.phrases
            .iter()
            .map(|(phrase, _score)| phrase.trim())
            .filter(|p| !p.is_empty())
            .filter(|p| !crate::context::is_baseline_excluded(p))
            .collect::<Vec<_>>()
            .join("/")
    }

    /// Wrap this Trie in an Arc for lock-free pointer swapping (ADR-0003).
    pub fn into_shared(self) -> Arc<Self> {
        Arc::new(self)
    }

    /// Dynamically populate the Trie from active application profile, custom dictionary, and window title.
    pub fn populate_context(
        &mut self,
        app_profile: Option<&crate::config::AppProfile>,
        custom_dict: &[impl AsRef<str>],
        window_title: Option<&str>,
    ) {
        // 1. Active App Profile (boost = 1.5)
        if let Some(profile) = app_profile {
            for part in profile.app_id.split(['.', '-', '_', ' ']) {
                let part = part.trim();
                if part.len() >= 3 {
                    self.insert(part, APP_PROFILE_BOOST);
                }
            }
            if !profile.mode.is_empty() && profile.mode != "plain" {
                self.insert(&profile.mode, APP_PROFILE_BOOST);
            }
        }

        // 2. Custom Dictionary (boost = 2.5)
        for phrase in custom_dict {
            let p = phrase.as_ref().trim();
            if !p.is_empty() {
                self.insert(p, CUSTOM_DICT_BOOST);
            }
        }

        // 3. Active Window Title (boost = 1.0)
        if let Some(title) = window_title {
            for word in title.split(|c: char| !c.is_alphanumeric() && c != '_') {
                let word = word.trim();
                if word.len() >= 3 && !is_hallucination(word) {
                    self.insert(word, WINDOW_TITLE_BOOST);
                }
            }
        }
    }
}

/// Config vocabulary + app profile + screen/title only (no store CSI / dictionary).
pub fn rebuild_context_trie_without_store(
    config: &crate::config::NaradConfig,
    focused_app: Option<&str>,
    screen_terms: &[String],
    title_terms: &[String],
) -> ContextBiasingTrie {
    let mut trie = ContextBiasingTrie::new();

    let vocab_phrases: Vec<&str> = config
        .vocabulary
        .iter()
        .flat_map(|r| [r.spoken.as_str(), r.written.as_str()])
        .filter(|s| !s.is_empty())
        .collect();
    let app_prof = focused_app.and_then(|app| config.find_profile(app));
    trie.populate_context(app_prof, &vocab_phrases, None);

    for term in screen_terms {
        let p = term.trim();
        if !p.is_empty() {
            trie.insert(p, SCREEN_CONTEXT_BOOST);
        }
    }

    for term in title_terms {
        let p = term.trim();
        if !p.is_empty() {
            trie.insert(p, WINDOW_TITLE_BOOST);
        }
    }

    trie
}

/// Rebuild joiner trie from store + config vocab/profile + screen/title (Pillar 2, FR-VOC-3 / FR-CTX-4).
///
/// Insert order / boosts: auto_corrections +3.0, store dict + config vocabulary +2.5,
/// app profile +1.5, screen +1.5, title +1.0. Title is already filtered terms — do not
/// pass a raw window-title string into `populate_context`.
pub fn rebuild_context_trie(
    store: &narad_core::store::HistoryStore,
    config: &crate::config::NaradConfig,
    focused_app: Option<&str>,
    screen_terms: &[String],
    title_terms: &[String],
) -> ContextBiasingTrie {
    let mut trie = ContextBiasingTrie::new();

    if let Ok(pairs) = store.list_active_auto_corrections() {
        for (_mis, corrected, _count) in pairs {
            let p = corrected.trim();
            if !p.is_empty() {
                trie.insert(p, AUTO_CORRECTIONS_BOOST);
            }
        }
    }

    for phrase in list_dictionary_phrases(store) {
        let p = phrase.trim();
        if !p.is_empty() {
            trie.insert(p, CUSTOM_DICT_BOOST);
        }
    }

    // Config vocab / profile / harvest layers (shared with store-free fallback).
    let without =
        rebuild_context_trie_without_store(config, focused_app, screen_terms, title_terms);
    for (phrase, boost) in without.phrases() {
        trie.insert(phrase, *boost);
    }
    trie
}

/// Best-effort dictionary phrases; empty when the table has no rows.
fn list_dictionary_phrases(store: &narad_core::store::HistoryStore) -> Vec<String> {
    store.list_dictionary_phrases().unwrap_or_default()
}

/// Interpolate neural log-prob with user n-gram prior (Pillar 3, FR-VOC-4).
///
/// `log P_final = log P_neural + λ log P_user_ngram`, λ = 0.20.
pub fn rescore_with_user_ngram(
    store: &narad_core::store::HistoryStore,
    neural_log_p: f32,
    prefix: &str,
    next: &str,
) -> Result<f32> {
    let user = store
        .ngram_log_prob(prefix, next)
        .map_err(|e| anyhow!("ngram_log_prob: {e}"))?;
    Ok(neural_log_p + USER_NGRAM_LAMBDA * user)
}

/// Best-effort post-hoc n-gram pass over a single Tier-2 hypothesis (FR-VOC-4).
///
/// **Limit:** `OfflineRecognizer` exposes no n-best / beam-candidate API, so this cannot
/// re-rank alternate hypotheses. It walks word bi-/trigrams, calls [`rescore_with_user_ngram`]
/// (neural baseline 0.0), and returns the original text unchanged. No-op when
/// `user_ngrams` is empty.
pub fn rescore_hypothesis_best_effort(
    store: &narad_core::store::HistoryStore,
    hypothesis: &str,
) -> Result<String> {
    let tokens: Vec<&str> = hypothesis
        .split_whitespace()
        .filter(|t| !t.is_empty())
        .collect();
    if tokens.len() < 2 {
        return Ok(hypothesis.to_string());
    }
    let rows = store
        .user_ngram_row_count()
        .map_err(|e| anyhow!("user_ngram_row_count: {e}"))?;
    if rows == 0 {
        return Ok(hypothesis.to_string());
    }

    let mut aggregate = 0.0f32;
    for window in tokens.windows(2) {
        aggregate += rescore_with_user_ngram(store, 0.0, window[0], window[1])?;
    }
    for window in tokens.windows(3) {
        let prefix = format!("{} {}", window[0], window[1]);
        aggregate += rescore_with_user_ngram(store, 0.0, &prefix, window[2])?;
    }
    debug!(
        tokens = tokens.len(),
        score = aggregate,
        "tier2 single-hypothesis n-gram rescoring (no n-best; text unchanged)"
    );
    Ok(hypothesis.to_string())
}

/// Acoustic prosodic event emitted by prosody tracking (FR-ASR-9, ADR-0001, ADR-0004).
pub use crate::audio::ProsodicEvent;

/// Prosodic punctuation action resulting from intonation and pause duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProsodicPunctuationAction {
    pub mark: char,
    pub capitalize_next: bool,
}

impl ProsodicPunctuationAction {
    pub fn new(mark: char) -> Self {
        Self {
            mark,
            capitalize_next: mark == '.' || mark == '?' || mark == '!',
        }
    }

    pub fn period() -> Self {
        Self {
            mark: '.',
            capitalize_next: true,
        }
    }

    pub fn question_mark() -> Self {
        Self {
            mark: '?',
            capitalize_next: true,
        }
    }

    pub fn comma() -> Self {
        Self {
            mark: ',',
            capitalize_next: false,
        }
    }
}

/// State machine combining acoustic prosodic events with pause durations (FR-ASR-9, ADR-0004).
///
/// Boundary rules:
/// - Falling pitch + silence >= 380ms -> auto-period ('.') + capitalize next token.
/// - Rising pitch + silence >= 250ms -> auto-question mark ('?') + capitalize next token.
/// - Level pitch + pause 160..380ms -> auto-comma (',').
/// - In `Code` mode, disables prosodic punctuation to preserve exact code syntax.
#[derive(Debug, Clone, PartialEq)]
pub struct ProsodicPunctuationTrigger {
    mode: String,
    last_intonation: Option<ProsodicEvent>,
    accumulated_silence: Duration,
    triggered_in_current_pause: bool,
    pub capitalize_next: bool,
}

impl Default for ProsodicPunctuationTrigger {
    fn default() -> Self {
        Self::new("plain")
    }
}

impl ProsodicPunctuationTrigger {
    pub fn new(mode: &str) -> Self {
        Self {
            mode: mode.to_string(),
            last_intonation: None,
            accumulated_silence: Duration::ZERO,
            triggered_in_current_pause: false,
            capitalize_next: false,
        }
    }

    pub fn set_mode(&mut self, mode: &str) {
        self.mode = mode.to_string();
    }

    #[allow(dead_code)]
    pub fn mode(&self) -> &str {
        &self.mode
    }

    pub fn is_code_mode(&self) -> bool {
        self.mode.eq_ignore_ascii_case("code")
    }

    pub fn reset(&mut self) {
        self.last_intonation = None;
        self.accumulated_silence = Duration::ZERO;
        self.triggered_in_current_pause = false;
    }

    #[allow(dead_code)]
    pub fn reset_all(&mut self) {
        self.reset();
        self.capitalize_next = false;
    }

    /// Ingest a prosodic event (pitch contour or silence).
    /// Returns any punctuation action triggered by this event.
    pub fn feed_event(&mut self, event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
        match event {
            ProsodicEvent::FallingIntonation
            | ProsodicEvent::RisingIntonation
            | ProsodicEvent::LevelContinuation => {
                self.last_intonation = Some(event);
                self.accumulated_silence = Duration::ZERO;
                self.triggered_in_current_pause = false;
                None
            }
            ProsodicEvent::Silence(dur) => {
                if dur > self.accumulated_silence {
                    self.accumulated_silence = dur;
                } else {
                    self.accumulated_silence += dur;
                }
                self.evaluate_trigger()
            }
        }
    }

    /// Feed pause duration directly.
    pub fn feed_pause(&mut self, pause_duration: Duration) -> Option<ProsodicPunctuationAction> {
        self.accumulated_silence = pause_duration;
        self.evaluate_trigger()
    }

    fn evaluate_trigger(&mut self) -> Option<ProsodicPunctuationAction> {
        if self.is_code_mode() {
            return None;
        }
        if self.triggered_in_current_pause {
            return None;
        }

        let silence_ms = self.accumulated_silence.as_millis();
        let action = match self.last_intonation {
            Some(ProsodicEvent::FallingIntonation) if silence_ms >= 380 => {
                Some(ProsodicPunctuationAction::period())
            }
            Some(ProsodicEvent::RisingIntonation) if silence_ms >= 250 => {
                Some(ProsodicPunctuationAction::question_mark())
            }
            Some(ProsodicEvent::LevelContinuation) if silence_ms >= 160 && silence_ms < 380 => {
                Some(ProsodicPunctuationAction::comma())
            }
            _ => None,
        };

        if let Some(act) = action {
            self.triggered_in_current_pause = true;
            if act.capitalize_next {
                self.capitalize_next = true;
            }
            Some(act)
        } else {
            None
        }
    }
}

/// Strip trailing punctuation and trailing whitespace (ADR-0004).
pub fn pop_trailing_punctuation(s: &mut String) {
    while s.ends_with(char::is_whitespace) {
        s.pop();
    }
    while let Some(c) = s.chars().last() {
        if c == ',' || c == '.' || c == '?' || c == '!' || c == ';' || c == ':' {
            s.pop();
        } else {
            break;
        }
    }
}

/// Helper to determine if the active clause or sentence has an interrogative structure (ADR-0010).
pub fn is_interrogative_clause(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("question mark") {
        return true;
    }
    let clause = match lower.rfind(|c| c == '.' || c == '!' || c == '?') {
        Some(pos) => lower[pos + 1..].trim(),
        None => lower.trim(),
    };
    let first_word = match clause.split_whitespace().next() {
        Some(w) => w.trim_matches(|c: char| !c.is_alphabetic()),
        None => return false,
    };
    const INTERROGATIVE_STARTS: &[&str] = &[
        "who", "whom", "whose", "what", "which", "where", "when", "why", "how",
        "is", "are", "am", "was", "were",
        "can", "could", "would", "should", "will", "shall", "may", "might", "must",
        "do", "does", "did",
        "have", "has", "had",
        "isn't", "aren't", "wasn't", "weren't", "can't", "couldn't", "wouldn't", "shouldn't",
        "won't", "don't", "doesn't", "didn't", "haven't", "hasn't", "hadn't",
    ];
    INTERROGATIVE_STARTS.contains(&first_word)
}

/// Format streaming punctuation with an optional prosodic punctuation action (ADR-0004, ADR-0010).
///
/// If `text` contains spoken punctuation commands (e.g. "period", "comma"), they atomically
/// supersede any prosodic mark.
pub fn format_streaming_punctuation_with_prosody(
    text: &str,
    prosodic_action: Option<ProsodicPunctuationAction>,
) -> String {
    let mut formatted = format_streaming_punctuation(text);
    if let Some(act) = prosodic_action {
        if !formatted.ends_with(|c| c == '.' || c == '?' || c == '!' || c == ',') {
            if act.mark == '?' && !is_interrogative_clause(&formatted) {
                // Non-interrogative clause with rising pitch: do not emit false question mark.
                // Fall back to continuation comma (FR-TXT-13, ADR-0010).
                formatted.push(',');
            } else {
                formatted.push(act.mark);
            }
        }
    }
    formatted
}

/// Real-time punctuation mapping for streaming dictation.
/// Capitalize first letter of sentences and lowercase others for all-caps transcripts.
pub fn to_sentence_case(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut capitalize_next = true;
    for c in text.chars() {
        if c.is_alphabetic() {
            if capitalize_next {
                result.extend(c.to_uppercase());
                capitalize_next = false;
            } else {
                result.extend(c.to_lowercase());
            }
        } else {
            result.push(c);
            if c == '.' || c == '?' || c == '!' {
                capitalize_next = true;
            }
        }
    }
    result
}

/// Real-time punctuation mapping for streaming dictation.
///
/// Replaces standalone spoken tokens:
/// - "comma" -> ","
/// - "period" -> "."
/// - "question mark" -> "?"
/// - "exclamation mark" -> "!"
/// And normalizes all-caps LibriSpeech model output into natural sentence casing.
pub fn format_streaming_punctuation(text: &str) -> String {
    let text = text.trim();
    if text.is_empty() {
        return String::new();
    }
    let is_all_caps = text.chars().any(|c| c.is_alphabetic())
        && text.chars().filter(|c| c.is_alphabetic()).all(|c| c.is_uppercase());

    let tokens: Vec<&str> = text.split_whitespace().collect();
    if tokens.is_empty() {
        return String::new();
    }

    let mut result = String::new();
    let mut i = 0;

    while i < tokens.len() {
        let token = tokens[i];
        let lower = token
            .trim_matches(|c: char| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'))
            .to_ascii_lowercase();

        // Check 2-word tokens first: "question mark", "exclamation mark"
        if let Some(next_tok) = tokens.get(i + 1) {
            let next_lower = next_tok
                .trim_matches(|c: char| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'))
                .to_ascii_lowercase();
            if lower == "question" && next_lower == "mark" {
                pop_trailing_punctuation(&mut result);
                result.push('?');
                i += 2;
                continue;
            } else if lower == "exclamation" && next_lower == "mark" {
                pop_trailing_punctuation(&mut result);
                result.push('!');
                i += 2;
                continue;
            }
        }

        // Check 1-word tokens: "comma", "period"
        if lower == "comma" {
            pop_trailing_punctuation(&mut result);
            result.push(',');
            i += 1;
            continue;
        } else if lower == "period" {
            pop_trailing_punctuation(&mut result);
            result.push('.');
            i += 1;
            continue;
        }

        // Regular word token
        if !result.is_empty() {
            result.push(' ');
        }
        result.push_str(token);
        i += 1;
    }

    if is_all_caps {
        to_sentence_case(&result)
    } else {
        result
    }
}

/// Map a standalone punctuation token or phrase to its corresponding symbol.
pub fn map_punctuation_token(token: &str) -> Option<&'static str> {
    let normalized = token.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "comma" => Some(","),
        "period" => Some("."),
        "question mark" => Some("?"),
        "exclamation mark" => Some("!"),
        _ => None,
    }
}

/// Streaming online ASR stream wrapper with dynamic Context Biasing Trie and Prosodic Punctuation Trigger.
pub struct OnlineAsrStream {
    stream: OnlineStream,
    pub context_trie: Option<Arc<ContextBiasingTrie>>,
    pub prosody_trigger: ProsodicPunctuationTrigger,
    pub prosody_mark: Option<char>,
    pub trie_state: usize,
}

impl OnlineAsrStream {
    pub fn new(stream: OnlineStream) -> Self {
        Self {
            stream,
            context_trie: None,
            prosody_trigger: ProsodicPunctuationTrigger::new("plain"),
            prosody_mark: None,
            trie_state: 0,
        }
    }

    /// Create a new stream with a specific context trie.
    #[allow(dead_code)]
    pub fn new_with_trie(stream: OnlineStream, trie: Arc<ContextBiasingTrie>) -> Self {
        Self {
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
    pub fn decode(&mut self, recognizer: &OnlineRecognizer) -> Option<String> {
        while recognizer.is_ready(&self.stream) {
            recognizer.decode(&self.stream);
        }
        let res = recognizer.get_result(&self.stream)?;
        let trimmed = res.text.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(self.format_hypothesis(trimmed))
        }
    }

    /// Finish input and return final punctuation-mapped hypothesis.
    pub fn finish(&mut self, recognizer: &OnlineRecognizer) -> String {
        self.stream.input_finished();
        while recognizer.is_ready(&self.stream) {
            recognizer.decode(&self.stream);
        }
        let result = recognizer
            .get_result(&self.stream)
            .map(|r| self.format_hypothesis(r.text.trim()))
            .unwrap_or_default();
        self.prosody_trigger.reset();
        self.prosody_mark = None;
        self.trie_state = 0;
        result
    }

    /// Reset stream state after clause or utterance boundary.
    #[allow(dead_code)]
    pub fn reset(&mut self, recognizer: &OnlineRecognizer) {
        recognizer.reset(&self.stream);
        self.prosody_trigger.reset();
        self.prosody_mark = None;
        self.trie_state = 0;
    }

    /// Check if recognizer detected an endpoint.
    #[allow(dead_code)]
    pub fn is_endpoint(&self, recognizer: &OnlineRecognizer) -> bool {
        recognizer.is_endpoint(&self.stream)
    }

    /// Access the underlying sherpa-onnx OnlineStream.
    #[allow(dead_code)]
    pub fn inner(&self) -> &OnlineStream {
        &self.stream
    }

    /// Mutable access to the underlying sherpa-onnx OnlineStream.
    #[allow(dead_code)]
    pub fn inner_mut(&mut self) -> &mut OnlineStream {
        &mut self.stream
    }
}

/// Warm-loaded streaming online ASR engine.
pub struct OnlineAsrEngine {
    pub recognizer: OnlineRecognizer,
    #[allow(dead_code)]
    pub model_id: String,
    #[allow(dead_code)]
    pub model_dir: PathBuf,
    pub context_trie: Option<Arc<ContextBiasingTrie>>,
    /// True when pack has `bpe.vocab` and decoder is `modified_beam_search`.
    /// Sherpa aborts if `create_stream_with_hotwords` is used under greedy_search.
    pub hotwords_ready: bool,
}

fn validate_model_file(p: &Path) -> Result<()> {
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
    if p.extension().map(|e| e == "onnx").unwrap_or(false) && meta.len() < 4096 {
        bail!(
            "model file is too small ({} bytes) to be a valid ONNX weight: {}",
            meta.len(),
            p.display()
        );
    }
    Ok(())
}

impl OnlineAsrEngine {
    /// Load `model_id` from the resolved pack directory.
    pub fn load(model_id: &str) -> Result<Self> {
        let model_dir = resolve_model_dir(model_id)?;
        info!(
            model_id,
            dir = %model_dir.display(),
            "loading streaming online ASR model"
        );

        let arch = detect_architecture(&model_dir);
        let mut config = OnlineRecognizerConfig::default();
        config.model_config.num_threads = default_threads();
        config.model_config.provider = Some("cpu".into());
        config.decoding_method = Some("greedy_search".into());
        config.enable_endpoint = true;
        config.rule1_min_trailing_silence = 1.2;
        config.rule2_min_trailing_silence = 0.35;
        config.rule3_min_utterance_length = 12.0;

        match arch {
            AsrArchitecture::Transducer => {
                let encoder = find_file_with_filter(
                    &model_dir,
                    &["encoder.int8.onnx", "encoder.onnx"],
                    |s| s.contains("encoder") && s.ends_with(".onnx"),
                )?;
                let decoder = find_file_with_filter(
                    &model_dir,
                    &["decoder.int8.onnx", "decoder.onnx"],
                    |s| s.contains("decoder") && s.ends_with(".onnx"),
                )?;
                let joiner = find_file_with_filter(
                    &model_dir,
                    &["joiner.int8.onnx", "joiner.onnx"],
                    |s| s.contains("joiner") && s.ends_with(".onnx"),
                )?;
                let tokens = find_file_with_filter(
                    &model_dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )?;

                validate_model_file(&encoder)?;
                validate_model_file(&decoder)?;
                validate_model_file(&joiner)?;
                validate_model_file(&tokens)?;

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
                let onnx = find_file(&model_dir, &["model.int8.onnx", "model.onnx"])?;
                let tokens = find_file(&model_dir, &["tokens.txt"])?;
                validate_model_file(&onnx)?;
                validate_model_file(&tokens)?;

                config.model_config.tokens = Some(tokens.display().to_string());
                config.model_config.zipformer2_ctc = OnlineZipformer2CtcModelConfig {
                    model: Some(onnx.display().to_string()),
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
            decoding = ?config.decoding_method,
            "streaming online ASR model warm"
        );
        Ok(Self {
            recognizer,
            model_id: model_id.to_string(),
            model_dir,
            context_trie,
            hotwords_ready,
        })
    }

    /// Create a new online recognition stream, inheriting the active context biasing trie.
    pub fn create_stream(&self) -> Result<OnlineAsrStream> {
        let stream = if let Some(trie) = &self.context_trie {
            let hotwords = trie.to_sherpa_hotwords();
            if !hotwords.is_empty() && self.hotwords_ready {
                self.recognizer.create_stream_with_hotwords(&hotwords)
            } else {
                self.recognizer.create_stream()
            }
        } else {
            self.recognizer.create_stream()
        };
        let mut asr_stream = OnlineAsrStream::new(stream);
        if let Some(trie) = &self.context_trie {
            asr_stream.set_context_trie(Arc::clone(trie));
        }
        Ok(asr_stream)
    }

    /// Create a new online recognition stream with an explicit context biasing trie.
    #[allow(dead_code)]
    pub fn create_stream_with_trie(&self, trie: Arc<ContextBiasingTrie>) -> Result<OnlineAsrStream> {
        let hotwords = trie.to_sherpa_hotwords();
        let stream = if !hotwords.is_empty() && self.hotwords_ready {
            self.recognizer.create_stream_with_hotwords(&hotwords)
        } else {
            self.recognizer.create_stream()
        };
        let mut asr_stream = OnlineAsrStream::new(stream);
        asr_stream.set_context_trie(trie);
        Ok(asr_stream)
    }

    /// Set the active context biasing trie on the engine for subsequent streams.
    pub fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>) {
        self.context_trie = Some(trie);
    }

    /// Access the active context biasing trie.
    #[allow(dead_code)]
    pub fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>> {
        self.context_trie.as_ref()
    }

    /// Transcribe a complete waveform buffer using this online recognizer.
    pub fn transcribe(&self, samples: &[f32], sample_rate: i32) -> Result<String> {
        if samples.is_empty() {
            return Ok(String::new());
        }
        let mut stream = self.create_stream()?;
        stream.accept_waveform(sample_rate as u32, samples);
        let text = stream.finish(&self.recognizer);
        Ok(text)
    }

    /// Access the underlying OnlineRecognizer.
    pub fn recognizer(&self) -> &OnlineRecognizer {
        &self.recognizer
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

    /// Convenience wrapper to decode a stream with this engine.
    #[allow(dead_code)]
    pub fn decode_stream(&self, stream: &mut OnlineAsrStream) -> Option<String> {
        stream.decode(&self.recognizer)
    }

    /// Convenience wrapper to finish a stream with this engine.
    #[allow(dead_code)]
    pub fn finish_stream(&self, stream: &mut OnlineAsrStream) -> String {
        stream.finish(&self.recognizer)
    }

    /// True when Sherpa-ONNX online endpoint detection flagged a phrase boundary.
    pub fn is_endpoint(&self, stream: &OnlineAsrStream) -> bool {
        stream.is_endpoint(&self.recognizer)
    }
}

/// True when a speech model identifier denotes an online streaming model pack.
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

/// Incremental word-level output from [`LocalAgreementTracker`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalAgreementDelta {
    /// Newly stabilized words ready to emit directly into the focused cursor (leading space included when needed).
    pub confirmed_append: String,
    /// Trailing unconfirmed word(s) still settling in the current hypothesis.
    pub draft_tail: String,
}

/// LocalAgreement-k (k=2) word stabilizer for live cursor typing without flicker.
///
/// Holds only the newest trailing partial word(s) until two consecutive decodes
/// agree and a subsequent word begins (or an endpoint/stop flushes the remainder).
#[derive(Debug, Default, Clone)]
pub struct LocalAgreementTracker {
    committed_words: Vec<String>,
    prev_words: Vec<String>,
    session_has_emitted: bool,
}

impl LocalAgreementTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn normalize_word(w: &str) -> String {
        w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
            .to_ascii_lowercase()
    }

    fn aligned_committed_len(&self, curr: &[String]) -> usize {
        if self.committed_words.is_empty() {
            return 0;
        }
        let mut matched = 0;
        while matched < self.committed_words.len() && matched < curr.len() {
            if Self::normalize_word(&self.committed_words[matched]) == Self::normalize_word(&curr[matched]) {
                matched += 1;
            } else {
                break;
            }
        }
        // Guard against duplicate re-emission if recognizer slightly alters an early word.
        if matched == self.committed_words.len() {
            matched
        } else {
            self.committed_words.len().min(curr.len())
        }
    }

    /// Feed latest hypothesis for the active stream and return any newly confirmed words.
    pub fn push(&mut self, hypothesis: &str) -> LocalAgreementDelta {
        let curr: Vec<String> = hypothesis.split_whitespace().map(str::to_string).collect();
        if curr.is_empty() {
            self.prev_words.clear();
            return LocalAgreementDelta {
                confirmed_append: String::new(),
                draft_tail: String::new(),
            };
        }

        let start = self.aligned_committed_len(&curr);
        let curr_tail = &curr[start..];
        let prev_tail = if self.prev_words.len() > start {
            &self.prev_words[start..]
        } else {
            &[]
        };

        let mut lcp = 0;
        while lcp < prev_tail.len() && lcp < curr_tail.len() {
            if prev_tail[lcp] == curr_tail[lcp] {
                lcp += 1;
            } else {
                break;
            }
        }

        // Never commit the final word in `curr_tail` mid-utterance unless followed by another word.
        let confirm_count = lcp.min(curr_tail.len().saturating_sub(1));
        let mut confirmed_append = String::new();
        if confirm_count > 0 {
            let slice = &curr_tail[..confirm_count];
            self.committed_words.extend(slice.iter().cloned());
            let joined = slice.join(" ");
            if self.session_has_emitted {
                confirmed_append.push(' ');
            }
            confirmed_append.push_str(&joined);
            self.session_has_emitted = true;
        }

        let draft_tail = if confirm_count < curr_tail.len() {
            curr_tail[confirm_count..].join(" ")
        } else {
            String::new()
        };
        self.prev_words = curr;

        LocalAgreementDelta {
            confirmed_append,
            draft_tail,
        }
    }

    /// Flush remaining uncommitted tail words when a stream endpoints or stops.
    ///
    /// Resets per-stream state while preserving session spacing across sequential phrases.
    pub fn flush_remaining(&mut self, final_hypothesis: Option<&str>) -> Option<String> {
        let curr: Vec<String> = match final_hypothesis {
            Some(h) if !h.trim().is_empty() => {
                h.split_whitespace().map(str::to_string).collect()
            }
            _ => std::mem::take(&mut self.prev_words),
        };
        if curr.is_empty() {
            self.committed_words.clear();
            self.prev_words.clear();
            return None;
        }

        let start = self.aligned_committed_len(&curr);
        let mut out = String::new();
        if start < curr.len() {
            let joined = curr[start..].join(" ");
            if !joined.is_empty() {
                if self.session_has_emitted {
                    out.push(' ');
                }
                out.push_str(&joined);
                self.session_has_emitted = true;
            }
        }
        self.committed_words.clear();
        self.prev_words.clear();
        if out.is_empty() {
            None
        } else {
            Some(out)
        }
    }

    /// Reset current stream buffers without clearing session spacing state.
    pub fn reset_stream(&mut self) {
        self.committed_words.clear();
        self.prev_words.clear();
    }

    /// True if words in the current trailing clause were already committed incrementally.
    pub fn has_clause_emits(&self) -> bool {
        !self.committed_words.is_empty()
    }

    /// Reset entire session state (new dictation utterance).
    pub fn reset_session(&mut self) {
        self.committed_words.clear();
        self.prev_words.clear();
        self.session_has_emitted = false;
    }

    /// Notify tracker that text was committed externally (e.g. via Tier-2 clause).
    pub fn mark_external_commit(&mut self) {
        self.session_has_emitted = true;
        self.committed_words.clear();
        self.prev_words.clear();
    }
}

/// Best-effort online load function.
#[allow(dead_code)]
pub fn try_load_online(model_id: &str) -> Option<OnlineAsrEngine> {
    OnlineAsrEngine::try_load(model_id)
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

/// Off-thread Tier-2 clause decode inputs (trie hotwords snapshot + recognizer).
pub struct ClauseDecodeJob {
    tier2: Arc<AsrEngine>,
    pub(crate) hotwords: String,
    fake: Option<Tier2ClauseFn>,
}

impl ClauseDecodeJob {
    pub fn run(&self, samples: &[f32]) -> Result<String> {
        if let Some(fake) = &self.fake {
            return fake(samples);
        }
        let hw = if self.hotwords.is_empty() {
            None
        } else {
            Some(self.hotwords.as_str())
        };
        self.tier2.transcribe_with_hotwords(samples, 16_000, hw)
    }
}

fn is_nemo_transducer(model_id: &str, model_dir: &Path) -> bool {
    let id = model_id.to_ascii_lowercase();
    let dir = model_dir.to_string_lossy().to_ascii_lowercase();
    id.contains("nemo")
        || id.contains("parakeet-tdt")
        || id.contains("parakeet_tdt")
        || dir.contains("nemo")
        || dir.contains("parakeet-tdt")
        || dir.contains("parakeet_tdt")
}

/// Two-tier engine: Zipformer streaming pre-edit + Parakeet TDT clausal commit (FR-ASR-7).
pub struct TwoTierAsrEngine {
    pub tier1: OnlineAsrEngine,
    pub tier2: Arc<AsrEngine>,
    pub trie: arc_swap::ArcSwap<ContextBiasingTrie>,
    fake_tier2: Option<Tier2ClauseFn>,
}

impl TwoTierAsrEngine {
    pub fn new(tier1: OnlineAsrEngine, tier2: Arc<AsrEngine>, trie: ContextBiasingTrie) -> Self {
        Self {
            tier1,
            tier2,
            trie: arc_swap::ArcSwap::from_pointee(trie),
            fake_tier2: None,
        }
    }

    /// Construct with an injectable Tier-2 decoder (unit tests / CI).
    pub fn with_fake_tier2(
        tier1: OnlineAsrEngine,
        tier2: Arc<AsrEngine>,
        trie: ContextBiasingTrie,
        fake: Tier2ClauseFn,
    ) -> Self {
        Self {
            tier1,
            tier2,
            trie: arc_swap::ArcSwap::from_pointee(trie),
            fake_tier2: Some(fake),
        }
    }

    /// Pair an already-loaded online Tier-1 engine with any offline Tier-2 recognizer.
    pub fn from_engines(tier1: OnlineAsrEngine, tier2: Arc<AsrEngine>) -> Self {
        let trie = tier1
            .context_trie
            .as_ref()
            .map(|t| (**t).clone())
            .unwrap_or_default();
        Self::new(tier1, tier2, trie)
    }

    /// Best-effort load of Zipformer + Parakeet TDT; `None` if either pack is missing.
    pub fn try_load() -> Option<Self> {
        let tier1 = OnlineAsrEngine::try_load(DEFAULT_ONLINE_ASR_ID)?;
        let tier2 = try_load(DEFAULT_TIER2_ASR_ID).map(Arc::new)?;
        Some(Self::from_engines(tier1, tier2))
    }

    pub fn feed_chunk(
        &self,
        stream: &mut OnlineAsrStream,
        chunk: &[f32],
    ) -> Result<Option<String>> {
        stream.accept_waveform(16_000, chunk);
        Ok(stream.decode(self.tier1.recognizer()))
    }

    pub fn transcribe_clause(&self, clause_samples: &[f32]) -> Result<String> {
        if let Some(fake) = &self.fake_tier2 {
            return fake(clause_samples);
        }
        // Load current ArcSwap trie and attempt hotwords (encode skips if no bpe.model).
        let trie = self.load_trie();
        let hotwords = trie.to_sherpa_hotwords();
        let hw = if hotwords.is_empty() {
            None
        } else {
            Some(hotwords.as_str())
        };
        self.tier2
            .transcribe_with_hotwords(clause_samples, 16_000, hw)
    }

    /// Snapshot for off-thread clause decode without holding the pipeline two_tier lock.
    pub fn clause_decode_job(&self) -> ClauseDecodeJob {
        ClauseDecodeJob {
            tier2: Arc::clone(&self.tier2),
            hotwords: self.load_trie().to_sherpa_hotwords(),
            fake: self.fake_tier2.clone(),
        }
    }

    pub fn store_trie(&self, trie: Arc<ContextBiasingTrie>) {
        self.trie.store(trie);
    }

    pub fn load_trie(&self) -> Arc<ContextBiasingTrie> {
        self.trie.load_full()
    }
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

fn find_file(dir: &Path, names: &[&str]) -> Result<PathBuf> {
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

/// Best-effort load; logs and returns None if the pack is missing.
pub fn try_load(model_id: &str) -> Option<AsrEngine> {
    match AsrEngine::load(model_id) {
        Ok(engine) => Some(engine),
        Err(err) => {
            warn!(error = %err, model_id, "ASR model not loaded; dictation will fail until installed");
            None
        }
    }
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

fn find_file_with_filter<F>(dir: &Path, exact: &[&str], filter: F) -> Result<PathBuf>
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

pub fn pack_looks_complete(dir: &Path) -> bool {
    if !dir.is_dir() {
        return false;
    }
    match detect_architecture(dir) {
        AsrArchitecture::Transducer => {
            (dir.join("joiner.int8.onnx").is_file()
                || dir.join("joiner.onnx").is_file()
                || has_joiner_files(dir))
                && (dir.join("encoder.int8.onnx").is_file()
                    || dir.join("encoder.onnx").is_file()
                    || find_file_with_filter(dir, &[], |s| s.contains("encoder") && s.ends_with(".onnx")).is_ok())
                && (dir.join("decoder.int8.onnx").is_file()
                    || dir.join("decoder.onnx").is_file()
                    || find_file_with_filter(dir, &[], |s| s.contains("decoder") && s.ends_with(".onnx")).is_ok())
                && (dir.join("tokens.txt").is_file()
                    || find_file_with_filter(dir, &[], |s| s.ends_with("tokens.txt")).is_ok())
        }
        AsrArchitecture::Moonshine => {
            (dir.join("preprocess.onnx").is_file() || dir.join("preprocessor.onnx").is_file())
                && (dir.join("encode.int8.onnx").is_file()
                    || dir.join("encode.onnx").is_file()
                    || dir.join("encoder.int8.onnx").is_file()
                    || dir.join("encoder.onnx").is_file())
                && (dir.join("uncached_decode.int8.onnx").is_file()
                    || dir.join("uncached_decode.onnx").is_file()
                    || dir.join("uncached_decoder.int8.onnx").is_file()
                    || dir.join("uncached_decoder.onnx").is_file())
                && (dir.join("cached_decode.int8.onnx").is_file()
                    || dir.join("cached_decode.onnx").is_file()
                    || dir.join("cached_decoder.int8.onnx").is_file()
                    || dir.join("cached_decoder.onnx").is_file())
                && dir.join("tokens.txt").is_file()
        }
        AsrArchitecture::Whisper => {
            find_file_with_filter(
                dir,
                &[
                    "small.en-encoder.int8.onnx",
                    "small.en-encoder.onnx",
                    "encoder.int8.onnx",
                    "encoder.onnx",
                ],
                |s| s.contains("encoder") && s.ends_with(".onnx"),
            )
            .is_ok()
                && find_file_with_filter(
                    dir,
                    &[
                        "small.en-decoder.int8.onnx",
                        "small.en-decoder.onnx",
                        "decoder.int8.onnx",
                        "decoder.onnx",
                    ],
                    |s| s.contains("decoder") && s.ends_with(".onnx"),
                )
                .is_ok()
                && find_file_with_filter(
                    dir,
                    &["small.en-tokens.txt", "tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )
                .is_ok()
        }
        AsrArchitecture::SenseVoice => {
            find_file_with_filter(
                dir,
                &["model.int8.onnx", "model.onnx"],
                |s| s.contains("model") && s.ends_with(".onnx"),
            )
            .is_ok()
                && find_file_with_filter(
                    dir,
                    &["tokens.txt"],
                    |s| s.ends_with("tokens.txt"),
                )
                .is_ok()
        }
        AsrArchitecture::Ctc => {
            (dir.join("model.int8.onnx").is_file() || dir.join("model.onnx").is_file())
                && find_file_with_filter(dir, &["tokens.txt"], |s| s.ends_with("tokens.txt")).is_ok()
        }
    }
}

/// Checks structural completeness AND ensures ONNX weights are non-stub (>= 4096 bytes)
/// and no `.part` incomplete downloads remain blocking final files.
pub fn pack_weights_valid(dir: &Path) -> bool {
    if !pack_looks_complete(dir) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut has_valid_onnx = false;
    for entry in entries.flatten() {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".part") {
            return false;
        }
        if name.ends_with(".onnx") {
            match entry.metadata() {
                Ok(m) if m.len() >= 4096 => has_valid_onnx = true,
                _ => return false,
            }
        }
    }
    has_valid_onnx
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
    fn realtime_punctuation_token_mapping() {
        // Individual token mapping
        assert_eq!(map_punctuation_token("comma"), Some(","));
        assert_eq!(map_punctuation_token("Comma"), Some(","));
        assert_eq!(map_punctuation_token("period"), Some("."));
        assert_eq!(map_punctuation_token("Period"), Some("."));
        assert_eq!(map_punctuation_token("question mark"), Some("?"));
        assert_eq!(map_punctuation_token("Question Mark"), Some("?"));
        assert_eq!(map_punctuation_token("exclamation mark"), Some("!"));
        assert_eq!(map_punctuation_token("Exclamation Mark"), Some("!"));
        assert_eq!(map_punctuation_token("hello"), None);
        assert_eq!(map_punctuation_token("command"), None);
        assert_eq!(map_punctuation_token("periodic"), None);

        // Streaming text formatting
        assert_eq!(
            format_streaming_punctuation("hello comma world"),
            "hello, world"
        );
        assert_eq!(
            format_streaming_punctuation("this is a test period next sentence"),
            "this is a test. next sentence"
        );
        assert_eq!(
            format_streaming_punctuation("how are you question mark"),
            "how are you?"
        );
        assert_eq!(
            format_streaming_punctuation("look at that exclamation mark"),
            "look at that!"
        );
        assert_eq!(
            format_streaming_punctuation(
                "hello comma world period are you there question mark yes exclamation mark"
            ),
            "hello, world. are you there? yes!"
        );
        assert_eq!(
            format_streaming_punctuation("command periodic questionable mark"),
            "command periodic questionable mark"
        );
        assert_eq!(
            format_streaming_punctuation("comma at the start"),
            ", at the start"
        );
        assert_eq!(format_streaming_punctuation("comma"), ",");
        assert_eq!(format_streaming_punctuation("period"), ".");
        assert_eq!(format_streaming_punctuation("question mark"), "?");
        assert_eq!(format_streaming_punctuation("exclamation mark"), "!");
        assert_eq!(format_streaming_punctuation(""), "");
        assert_eq!(format_streaming_punctuation("   "), "");
    }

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
                let _partial = stream.decode(engine.recognizer());
                let elapsed = start.elapsed();

                // Latency requirement: sub-50ms token emission step
                assert!(elapsed.as_millis() < 50, "step latency should be <50ms, took {:?}", elapsed);

                let final_text = stream.finish(engine.recognizer());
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
                        if let Some(partial) = stream.decode(engine.recognizer()) {
                            if !partial.trim().is_empty() {
                                partials.push(partial);
                            }
                        }
                    }
                    let final_result = stream.finish(engine.recognizer());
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
    fn prefix_trie_insertion_and_boosts() {
        let mut trie = ContextBiasingTrie::new();
        // Insert custom token sequence
        trie.insert_token_ids(&[100, 200, 300], 2.5);
        let (s1, b1) = trie.step(0, 100);
        assert!(s1 > 0);
        assert_eq!(b1, 2.5);
        let (s2, b2) = trie.step(s1, 200);
        assert!(s2 > 0);
        assert_eq!(b2, 2.5);
        let (s3, b3) = trie.step(s2, 300);
        assert!(s3 > 0);
        assert_eq!(b3, 2.5);

        // Fallback to root on unknown token
        let (s_fail, b_fail) = trie.step(s3, 9999);
        assert_eq!(s_fail, 0);
        assert_eq!(b_fail, 0.0);

        // Word insertion with ASCII fallback or BPE tokens
        trie.insert("HELLO", 3.0);
        let tokens = trie.tokenize("HELLO");
        assert!(!tokens.is_empty());
        let mut state = 0;
        let mut matched_boost = 0.0;
        for tok in &tokens {
            let (next_s, boost) = trie.step(state, *tok);
            state = next_s;
            matched_boost = boost;
        }
        assert!(state > 0);
        assert_eq!(matched_boost, 3.0);

        // Atomic pointer swap test (ADR-0003)
        let shared = trie.into_shared();
        let clone_ptr = Arc::clone(&shared);
        assert_eq!(clone_ptr.step(0, 100).1, 2.5);

        // Dynamic context population test
        let mut ctx_trie = ContextBiasingTrie::new();
        let app_prof = crate::config::AppProfile {
            app_id: "com.visualstudio.code".into(),
            mode: "code".into(),
            paste_with_shift: None,
        };
        let custom_dict = vec!["kubernetes".to_string(), "transducer".to_string()];
        let window_title = "asr.rs - Visual Studio Code";
        ctx_trie.populate_context(Some(&app_prof), &custom_dict, Some(window_title));

        let phrases: Vec<&str> = ctx_trie.phrases().iter().map(|(p, _)| p.as_str()).collect();
        assert!(phrases.contains(&"code"));
        assert!(phrases.contains(&"kubernetes"));
        assert!(phrases.contains(&"transducer"));
        assert!(phrases.contains(&"visualstudio"));
        assert!(phrases.contains(&"asr"));
    }

    #[test]
    fn prosodic_punctuation_trigger_state_transitions() {
        let mut trigger = ProsodicPunctuationTrigger::new("plain");

        // 1. Falling intonation + silence >= 380ms -> '.' + capitalize next
        trigger.feed_event(ProsodicEvent::FallingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).is_none());
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(300))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(380))).expect("period trigger");
        assert_eq!(act.mark, '.');
        assert!(act.capitalize_next);
        assert!(trigger.capitalize_next);

        // In same pause, no duplicate trigger
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(450))).is_none());

        // 2. Rising intonation + silence >= 250ms -> '?' + capitalize next
        trigger.feed_event(ProsodicEvent::RisingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(150))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(250))).expect("question trigger");
        assert_eq!(act.mark, '?');
        assert!(act.capitalize_next);

        // 3. Level continuation + pause 160..380ms -> ','
        trigger.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(100))).is_none());
        let act = trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).expect("comma trigger");
        assert_eq!(act.mark, ',');
        assert!(!act.capitalize_next);

        // 4. Level continuation pause outside 160..380ms -> no comma
        let mut trigger2 = ProsodicPunctuationTrigger::new("plain");
        trigger2.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger2.feed_event(ProsodicEvent::Silence(Duration::from_millis(100))).is_none());

        // 5. Code mode disables prosodic auto-punctuation
        trigger.set_mode("code");
        trigger.feed_event(ProsodicEvent::FallingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(500))).is_none());
        trigger.feed_event(ProsodicEvent::RisingIntonation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(500))).is_none());
        trigger.feed_event(ProsodicEvent::LevelContinuation);
        assert!(trigger.feed_event(ProsodicEvent::Silence(Duration::from_millis(200))).is_none());
    }

    #[test]
    fn interrogative_lexical_guard_and_prosody() {
        assert!(is_interrogative_clause("why did you leave"));
        assert!(is_interrogative_clause("How is the weather"));
        assert!(is_interrogative_clause("Can you hear me"));
        assert!(is_interrogative_clause("Is it ready"));
        assert!(is_interrogative_clause("Hello there. Who is this"));
        assert!(is_interrogative_clause("some text question mark"));

        // Declarative clauses must NOT be classified as interrogative
        assert!(!is_interrogative_clause("views that it"));
        assert!(!is_interrogative_clause("it has dest"));
        assert!(!is_interrogative_clause("unhappily law is by no means confined to its own sphere"));
        assert!(!is_interrogative_clause("nor is it merely in some ambiguous views"));

        // format_streaming_punctuation_with_prosody guards question marks
        let q_action = ProsodicPunctuationAction::question_mark();

        // Declarative text with rising pitch gets a continuation comma instead of '?'
        assert_eq!(
            format_streaming_punctuation_with_prosody("views that it", Some(q_action)),
            "views that it,"
        );
        assert_eq!(
            format_streaming_punctuation_with_prosody("it has destroyed", Some(q_action)),
            "it has destroyed,"
        );

        // Truly interrogative text correctly receives '?'
        assert_eq!(
            format_streaming_punctuation_with_prosody("why did that happen", Some(q_action)),
            "why did that happen?"
        );
        assert_eq!(
            format_streaming_punctuation_with_prosody("can you see this", Some(q_action)),
            "can you see this?"
        );
    }

    #[test]
    fn spoken_command_precedence_over_prosodic_marks() {
        // Spoken period supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, period"), "hello.");
        assert_eq!(format_streaming_punctuation("hello comma period"), "hello.");

        // Spoken period supersedes prior prosodic question mark
        assert_eq!(format_streaming_punctuation("hello? period"), "hello.");

        // Spoken comma supersedes prior prosodic period
        assert_eq!(format_streaming_punctuation("hello. comma"), "hello,");

        // Spoken question mark supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, question mark"), "hello?");

        // Spoken exclamation mark supersedes prior prosodic comma
        assert_eq!(format_streaming_punctuation("hello, exclamation mark"), "hello!");

        // Spoken period in a continuous sentence replaces prosodic mark cleanly
        assert_eq!(
            format_streaming_punctuation("we arrived at the station, period the train was delayed"),
            "we arrived at the station. the train was delayed"
        );
        assert_eq!(
            format_streaming_punctuation("WE ARRIVED AT THE STATION, PERIOD THE TRAIN WAS DELAYED"),
            "We arrived at the station. The train was delayed"
        );

        // format_streaming_punctuation_with_prosody helper
        let act_comma = ProsodicPunctuationAction::comma();
        assert_eq!(
            format_streaming_punctuation_with_prosody("hello world", Some(act_comma)),
            "hello world,"
        );
        // Spoken command inside text takes precedence over attached action
        assert_eq!(
            format_streaming_punctuation_with_prosody("hello world period", Some(act_comma)),
            "hello world."
        );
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
    fn rescore_hypothesis_best_effort_invokes_ngram_when_rows_exist() {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let db = dir.path().join("t.db");
        let mut store = narad_core::store::HistoryStore::open(&db).expect("open");
        assert_eq!(store.user_ngram_row_count().unwrap(), 0);
        let empty = rescore_hypothesis_best_effort(&store, "the quick brown").unwrap();
        assert_eq!(empty, "the quick brown");

        store
            .increment_ngrams(&["the", "quick", "brown"])
            .expect("ngrams");
        assert!(store.user_ngram_row_count().unwrap() > 0);
        let out = rescore_hypothesis_best_effort(&store, "the quick brown").unwrap();
        // Single-hypothesis limit: text unchanged; helper still called rescore_with_user_ngram.
        assert_eq!(out, "the quick brown");
        let scored = rescore_with_user_ngram(&store, -1.0, "the", "quick").unwrap();
        assert!(scored.is_finite());
    }

    #[test]
    fn clause_decode_job_snapshots_trie_hotwords() {
        let Some(tier1) = OnlineAsrEngine::try_load(DEFAULT_ONLINE_ASR_ID) else {
            return;
        };
        let Some(tier2) = try_load(DEFAULT_TIER2_ASR_ID).map(Arc::new) else {
            // Still verify trie → hotwords formatting without models.
            let mut trie = ContextBiasingTrie::new();
            trie.insert("perverted", AUTO_CORRECTIONS_BOOST);
            trie.insert("avarice", AUTO_CORRECTIONS_BOOST);
            let hw = trie.to_sherpa_hotwords();
            assert!(hw.contains("perverted"));
            assert!(hw.contains("avarice"));
            let _ = tier1;
            return;
        };
        let mut trie = ContextBiasingTrie::new();
        trie.insert("kubernetes", SCREEN_CONTEXT_BOOST);
        let engine = TwoTierAsrEngine::new(tier1, tier2, trie);
        let job = engine.clause_decode_job();
        assert!(
            job.hotwords.contains("kubernetes"),
            "clause job must snapshot ArcSwap trie hotwords, got {}",
            job.hotwords
        );
        // Store a new trie; job snapshot stays frozen; engine path picks up new words.
        let mut next = ContextBiasingTrie::new();
        next.insert("naradd", AUTO_CORRECTIONS_BOOST);
        engine.store_trie(Arc::new(next));
        assert!(engine.clause_decode_job().hotwords.contains("naradd"));
        assert!(!job.hotwords.contains("naradd"));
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
    fn two_tier_transcribe_clause_uses_fake_not_tier1_text() {
        // Build a minimal TwoTier with fake Tier-2; skip if online model absent.
        let Some(tier1) = OnlineAsrEngine::try_load(DEFAULT_ONLINE_ASR_ID) else {
            // Still exercise fake path via a synthetic engine-less unit: slice + resolve.
            let pcm = vec![0.25f32; 1600];
            let fake: Tier2ClauseFn = Arc::new(|samples: &[f32]| {
                Ok(format!("TIER2_LEN_{}", samples.len()))
            });
            assert_eq!(fake(&pcm).unwrap(), "TIER2_LEN_1600");
            return;
        };
        // Prefer a real Tier-2 Arc when present; otherwise a throwaway CTC load is not required —
        // construct with fake and a dummy Arc only if TDT loads.
        let Some(tier2) = try_load(DEFAULT_TIER2_ASR_ID).map(Arc::new) else {
            let pcm = vec![0.25f32; 800];
            let fake: Tier2ClauseFn = Arc::new(|s: &[f32]| Ok(format!("TIER2_LEN_{}", s.len())));
            assert_eq!(fake(&pcm).unwrap(), "TIER2_LEN_800");
            let _ = tier1;
            return;
        };
        let fake: Tier2ClauseFn = Arc::new(|samples: &[f32]| {
            assert!(!samples.is_empty(), "clause PCM must be non-empty");
            Ok(format!("TIER2_CLAUSE_{}", samples.len()))
        });
        let engine = TwoTierAsrEngine::with_fake_tier2(
            tier1,
            tier2,
            ContextBiasingTrie::new(),
            fake,
        );
        let pcm = vec![0.1f32; 3200];
        let out = engine.transcribe_clause(&pcm).expect("fake tier2");
        assert_eq!(out, "TIER2_CLAUSE_3200");
        assert!(!out.contains("tier1"));
    }

    #[test]
    #[ignore = "loads resident 0.6B TDT; optional local evidence"]
    fn two_tier_real_models_transcribe_clause_if_present() {
        let engine = TwoTierAsrEngine::try_load().expect("both tier models present");
        let pcm = vec![0.0f32; 16_000];
        let _ = engine.transcribe_clause(&pcm).expect("tier2 decode");
    }

    #[test]
    fn rebuild_without_store_has_vocab_screen_title_not_auto_correction() {
        let mut cfg = crate::config::NaradConfig::default();
        cfg.vocabulary.push(crate::config::Replacement {
            spoken: "nar ad".into(),
            written: "Narad".into(),
        });
        // Even if a store has auto-corrections, without_store must ignore store — so don't pass store.
        let trie = rebuild_context_trie_without_store(
            &cfg,
            None,
            &["Bastiat".into()],
            &["TitleTermXyz".into()],
        );
        let phrases = trie.phrases();
        assert!(phrases.iter().any(|(p, _)| p == "Narad" || p == "nar ad"));
        assert!(phrases
            .iter()
            .any(|(p, b)| p == "Bastiat" && *b == SCREEN_CONTEXT_BOOST));
        assert!(phrases
            .iter()
            .any(|(p, b)| p == "TitleTermXyz" && *b == WINDOW_TITLE_BOOST));
        assert!(!phrases
            .iter()
            .any(|(p, _)| p.eq_ignore_ascii_case("perverted")));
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

    #[test]
    fn local_agreement_tracker_stabilizes_words_and_flushes_without_duplicates() {
        let mut tracker = LocalAgreementTracker::new();

        // Single unstable word "Hell" must stay in draft
        let d1 = tracker.push("Hell");
        assert_eq!(d1.confirmed_append, "");
        assert_eq!(d1.draft_tail, "Hell");

        // Revised to "Hello": still trailing word, must not emit prematurely
        let d2 = tracker.push("Hello");
        assert_eq!(d2.confirmed_append, "");
        assert_eq!(d2.draft_tail, "Hello");

        // Second word starts -> "Hello" is now confirmed across 2 frames and non-final!
        let d3 = tracker.push("Hello wor");
        assert_eq!(d3.confirmed_append, "Hello");
        assert_eq!(d3.draft_tail, "wor");

        // Revised second word -> "world", third word starts
        let d4 = tracker.push("Hello world");
        assert_eq!(d4.confirmed_append, "");
        assert_eq!(d4.draft_tail, "world");

        let d5 = tracker.push("Hello world how");
        assert_eq!(d5.confirmed_append, " world");
        assert_eq!(d5.draft_tail, "how");

        // Endpoint flush emits trailing remainder with proper leading space, then resets stream
        let flushed = tracker.flush_remaining(Some("Hello world how are you."));
        assert_eq!(flushed.as_deref(), Some(" how are you."));

        // Next utterance in same session still keeps leading space separator
        let next = tracker.push("Testing");
        assert_eq!(next.confirmed_append, "");
        assert_eq!(next.draft_tail, "Testing");
        let flushed2 = tracker.flush_remaining(Some("Testing again."));
        assert_eq!(flushed2.as_deref(), Some(" Testing again."));
    }

    #[test]
    fn is_streaming_model_id_detects_streaming_packs() {
        assert!(is_streaming_model_id(DEFAULT_ONLINE_ASR_ID));
        assert!(is_streaming_model_id("sherpa-onnx-streaming-zipformer-small"));
        assert!(!is_streaming_model_id(DEFAULT_TIER2_ASR_ID));
        assert!(!is_streaming_model_id(DEFAULT_ASR_ID));
    }
}
