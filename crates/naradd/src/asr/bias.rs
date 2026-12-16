//! Context biasing trie, dynamic hotword formatting, and n-gram rescoring (ADR-0003, ADR-0012).

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use anyhow::{anyhow, Result};
use tracing::debug;

use super::models::{is_hallucination, resolve_model_dir, DEFAULT_ONLINE_ASR_ID};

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

#[cfg(test)]
mod tests {
    use super::*;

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

}
