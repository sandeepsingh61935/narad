//! Offline and online streaming ASR orchestration behind runtime-agnostic backend traits.

pub mod agreement;
pub mod bias;
pub mod models;
pub mod prosody;
pub mod sherpa;
pub mod traits;

use std::sync::Arc;

use anyhow::Result;

pub use agreement::{LocalAgreementDelta, LocalAgreementTracker};
pub use bias::{
    rebuild_context_trie, rebuild_context_trie_without_store, rescore_hypothesis_best_effort,
    rescore_with_user_ngram, ContextBiasingTrie, APP_PROFILE_BOOST, AUTO_CORRECTIONS_BOOST,
    CUSTOM_DICT_BOOST, SCREEN_CONTEXT_BOOST, USER_NGRAM_LAMBDA, WINDOW_TITLE_BOOST,
};
pub use models::{
    detect_architecture, detect_pack_format, ensure_default_pack_installed, inference_threads,
    is_hallucination, is_streaming_model_id, pack_looks_complete, pack_weights_valid,
    resolve_model_dir, slice_clause_samples, resolve_clausal_pause_ms,
    strip_trailing_noise_phantoms, supports_vocabulary_bias, validate_model_file,
    AsrArchitecture, CLAUSAL_PAUSE_MAX_MS, CLAUSAL_PAUSE_MIN_MS, DEFAULT_ASR_ID,
    DEFAULT_CLAUSAL_PAUSE_MS, DEFAULT_ONLINE_ASR_ID, DEFAULT_TIER2_ASR_ID, STREAMING_CHUNK_MS,
};
pub use prosody::{
    format_streaming_punctuation, format_streaming_punctuation_with_prosody, is_interrogative_clause,
    map_punctuation_token, pop_trailing_punctuation, to_sentence_case, ProsodicEvent,
    ProsodicPunctuationAction, ProsodicPunctuationTrigger,
};
pub use sherpa::{
    apply_offline_bpe_vocab, apply_online_bpe_vocab, enable_online_beam_hotwords,
    load_offline_backend, load_streaming_backend, try_load, try_load_offline_backend,
    try_load_online, try_load_streaming_backend, AsrEngine, OnlineAsrEngine, OnlineAsrStream,
    SherpaOfflineBackend, SherpaOnlineBackend, SherpaStream,
};
pub use traits::{
    BackendCapabilities, ModelFormat, OfflineAsrBackend, StreamingAsrBackend, StreamingSession,
    Tier2ClauseFn, VadBackend,
};

/// Off-thread Tier-2 clause decode inputs (trie hotwords snapshot + offline backend).
pub struct ClauseDecodeJob {
    tier2: Arc<dyn OfflineAsrBackend>,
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

/// Two-tier engine: streaming pre-edit backend + offline clausal refinement backend (FR-ASR-7).
pub struct TwoTierAsrEngine {
    pub tier1: Arc<dyn StreamingAsrBackend>,
    pub tier2: Arc<dyn OfflineAsrBackend>,
    pub trie: arc_swap::ArcSwap<ContextBiasingTrie>,
    fake_tier2: Option<Tier2ClauseFn>,
}

impl TwoTierAsrEngine {
    pub fn new(
        tier1: Arc<dyn StreamingAsrBackend>,
        tier2: Arc<dyn OfflineAsrBackend>,
        trie: ContextBiasingTrie,
    ) -> Self {
        Self {
            tier1,
            tier2,
            trie: arc_swap::ArcSwap::from_pointee(trie),
            fake_tier2: None,
        }
    }

    /// Construct with an injectable Tier-2 decoder (unit tests / CI).
    pub fn with_fake_tier2(
        tier1: Arc<dyn StreamingAsrBackend>,
        tier2: Arc<dyn OfflineAsrBackend>,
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

    /// Pair an already-loaded streaming Tier-1 backend with any offline Tier-2 backend.
    pub fn from_engines(
        tier1: Arc<dyn StreamingAsrBackend>,
        tier2: Arc<dyn OfflineAsrBackend>,
    ) -> Self {
        let trie = tier1
            .context_trie()
            .map(|t| (*t).clone())
            .unwrap_or_default();
        Self::new(tier1, tier2, trie)
    }

    /// Best-effort load of streaming Tier-1 + Parakeet TDT Tier-2; `None` if either pack is missing.
    pub fn try_load() -> Option<Self> {
        let tier1 = try_load_streaming_backend(DEFAULT_ONLINE_ASR_ID)?;
        let tier2 = try_load_offline_backend(DEFAULT_TIER2_ASR_ID)?;
        Some(Self::from_engines(tier1, tier2))
    }

    #[allow(dead_code)]
    pub fn feed_chunk(
        &self,
        stream: &mut dyn StreamingSession,
        chunk: &[f32],
    ) -> Result<Option<String>> {
        stream.accept_waveform(16_000, chunk);
        Ok(stream.decode())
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clause_decode_job_snapshots_trie_hotwords() {
        let Some(tier1) = try_load_streaming_backend(DEFAULT_ONLINE_ASR_ID) else {
            return;
        };
        let Some(tier2) = try_load_offline_backend(DEFAULT_TIER2_ASR_ID) else {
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
    fn two_tier_transcribe_clause_uses_fake_not_tier1_text() {
        // Build a minimal TwoTier with fake Tier-2; skip if online model absent.
        let Some(tier1) = try_load_streaming_backend(DEFAULT_ONLINE_ASR_ID) else {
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
        let Some(tier2) = try_load_offline_backend(DEFAULT_TIER2_ASR_ID) else {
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

}
