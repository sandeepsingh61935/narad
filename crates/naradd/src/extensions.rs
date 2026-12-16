//! Pluggable post-stop transcript extension seam and live session commit ledger.
//!
//! Real-time streaming commits/displays text during speech while recording raw clauses
//! and cursor-span accounting in [`SessionCommitLedger`]. On session Stop, active
//! [`TranscriptExtension`] transforms execute with timeout and failure resilience:
//! if an extension errors or times out, verbatim raw speech is preserved intact.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::Result;
use tracing::warn;

/// Default maximum runtime budget for any post-stop extension transform.
pub const DEFAULT_EXTENSION_TIMEOUT: Duration = Duration::from_secs(10);

/// Input supplied to a post-stop [`TranscriptExtension`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionContext {
    pub raw_text: String,
    pub clauses: Vec<String>,
    pub utterance_mode: String,
    pub extension_id: Option<String>,
    pub focused_app: Option<String>,
    pub surrounding_text: Option<String>,
}

/// Transform result from a [`TranscriptExtension`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExtensionOutcome {
    /// Leave the streamed/raw transcript unchanged.
    PassThrough,
    /// Replace the full session transcript with transformed text.
    ReplaceText(String),
}

pub type ExtensionFuture<'a> = Pin<Box<dyn Future<Output = Result<ExtensionOutcome>> + Send + 'a>>;

/// Async post-transcription extension seam (built-in transforms, local LLM, or future subprocess plugins).
pub trait TranscriptExtension: Send + Sync {
    fn id(&self) -> &str;

    fn name(&self) -> &str;

    /// True when the extension is expected to rewrite/translate the full session output on Stop.
    fn rewrites_full_session(&self) -> bool {
        true
    }

    fn transform<'a>(&'a self, ctx: &'a ExtensionContext) -> ExtensionFuture<'a>;
}

/// Default built-in no-op extension for plain real-time dictation.
pub struct PassThroughExtension;

impl TranscriptExtension for PassThroughExtension {
    fn id(&self) -> &str {
        "none"
    }

    fn name(&self) -> &str {
        "Pass-through"
    }

    fn rewrites_full_session(&self) -> bool {
        false
    }

    fn transform<'a>(&'a self, _ctx: &'a ExtensionContext) -> ExtensionFuture<'a> {
        Box::pin(async { Ok(ExtensionOutcome::PassThrough) })
    }
}

/// Outcome of running the active extension chain with failure/timeout safety.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtensionRunResult {
    pub raw_text: String,
    pub final_text: String,
    pub replaced: bool,
    pub error: Option<String>,
}

/// Thread-safe registry of transcript extensions selectable per session or profile.
#[derive(Clone)]
pub struct ExtensionRegistry {
    inner: Arc<RwLock<HashMap<String, Arc<dyn TranscriptExtension>>>>,
}

impl Default for ExtensionRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionRegistry {
    pub fn new() -> Self {
        let mut map: HashMap<String, Arc<dyn TranscriptExtension>> = HashMap::new();
        let passthrough: Arc<dyn TranscriptExtension> = Arc::new(PassThroughExtension);
        map.insert(passthrough.id().to_string(), passthrough);
        Self {
            inner: Arc::new(RwLock::new(map)),
        }
    }

    pub fn register(&self, ext: Arc<dyn TranscriptExtension>) {
        if let Ok(mut g) = self.inner.write() {
            g.insert(ext.id().to_string(), ext);
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn TranscriptExtension>> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.get(id).map(Arc::clone))
    }

    /// True if `extension_id` is registered and rewrites the full session output at Stop.
    pub fn rewrites_full_session(&self, extension_id: Option<&str>) -> bool {
        let Some(id) = extension_id.map(str::trim).filter(|s| !s.is_empty() && *s != "none") else {
            return false;
        };
        self.get(id)
            .map(|e| e.rewrites_full_session())
            .unwrap_or(false)
    }

    /// Execute the active extension cleanly; on error/timeout, returns raw speech untouched.
    pub async fn run_with_fallback(
        &self,
        ctx: &ExtensionContext,
        timeout: Duration,
    ) -> ExtensionRunResult {
        let raw = ctx.raw_text.clone();
        let Some(id) = ctx
            .extension_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "none")
        else {
            return ExtensionRunResult {
                raw_text: raw.clone(),
                final_text: raw,
                replaced: false,
                error: None,
            };
        };

        let Some(ext) = self.get(id) else {
            warn!(extension_id = %id, "requested transcript extension not found; keeping raw speech");
            return ExtensionRunResult {
                raw_text: raw.clone(),
                final_text: raw,
                replaced: false,
                error: Some(format!("extension '{id}' not registered")),
            };
        };

        match tokio::time::timeout(timeout, ext.transform(ctx)).await {
            Ok(Ok(ExtensionOutcome::PassThrough)) => ExtensionRunResult {
                raw_text: raw.clone(),
                final_text: raw,
                replaced: false,
                error: None,
            },
            Ok(Ok(ExtensionOutcome::ReplaceText(transformed))) => {
                let cleaned = transformed.trim().to_string();
                if cleaned.is_empty() {
                    warn!(extension_id = %id, "extension produced empty output; keeping raw speech");
                    ExtensionRunResult {
                        raw_text: raw.clone(),
                        final_text: raw,
                        replaced: false,
                        error: Some(format!("extension '{id}' returned empty text")),
                    }
                } else {
                    let changed = cleaned != raw;
                    ExtensionRunResult {
                        raw_text: raw,
                        final_text: cleaned,
                        replaced: changed,
                        error: None,
                    }
                }
            }
            Ok(Err(err)) => {
                warn!(extension_id = %id, error = %err, "transcript extension failed; keeping raw speech");
                ExtensionRunResult {
                    raw_text: raw.clone(),
                    final_text: raw,
                    replaced: false,
                    error: Some(err.to_string()),
                }
            }
            Err(_) => {
                warn!(extension_id = %id, timeout_ms = timeout.as_millis(), "transcript extension timed out; keeping raw speech");
                ExtensionRunResult {
                    raw_text: raw.clone(),
                    final_text: raw,
                    replaced: false,
                    error: Some(format!("extension '{id}' timed out")),
                }
            }
        }
    }
}

/// Transport channel used to emit text into the focused desktop window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveChannel {
    IbusPreedit,
    IbusCommitted,
    LibeiDirect,
}

/// Tracks live-emitted cursor text and raw clauses within the currently focused window.
#[derive(Debug, Default, Clone)]
pub struct SessionCommitLedger {
    raw_clauses: Vec<String>,
    live_emitted_text: String,
    live_emitted_chars: usize,
    ibus_preedit_held: bool,
    cursor_compromised: bool,
    last_channel: Option<LiveChannel>,
}

impl SessionCommitLedger {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn record_preedit_held(&mut self, held: bool) {
        self.ibus_preedit_held = held;
        if held {
            self.last_channel = Some(LiveChannel::IbusPreedit);
        }
    }

    /// Record committed/typed text written into the currently focused cursor.
    pub fn record_live_emit(&mut self, text: &str, channel: LiveChannel) {
        if text.is_empty() {
            return;
        }
        self.live_emitted_chars = self.live_emitted_chars.saturating_add(text.chars().count());
        self.live_emitted_text.push_str(text);
        self.ibus_preedit_held = false;
        self.last_channel = Some(channel);
    }

    pub fn record_clause(&mut self, clause: &str) {
        let trimmed = clause.trim();
        if !trimmed.is_empty() {
            self.raw_clauses.push(trimmed.to_string());
        }
    }

    /// Focus switched to a different window: reset active-window span so Stop never backspaces
    /// inside the wrong window, while keeping `raw_clauses` intact.
    pub fn on_focus_changed(&mut self) {
        self.live_emitted_chars = 0;
        self.live_emitted_text.clear();
        self.ibus_preedit_held = false;
        self.cursor_compromised = false;
    }

    /// Physical navigation/edit invalidated contiguous cursor span assumptions.
    pub fn on_physical_key_dirty(&mut self) {
        self.cursor_compromised = true;
    }

    pub fn live_emitted_chars(&self) -> usize {
        self.live_emitted_chars
    }

    pub fn live_emitted_text(&self) -> &str {
        &self.live_emitted_text
    }

    /// Record a live in-place cursor replacement (e.g. stripping trailing '.' to attach '?').
    pub fn record_live_replace(&mut self, backspace_chars: usize, replacement: &str) {
        self.live_emitted_chars = self
            .live_emitted_chars
            .saturating_sub(backspace_chars)
            .saturating_add(replacement.chars().count());
        let cut = backspace_chars.min(self.live_emitted_text.chars().count());
        if cut > 0 {
            let keep = self.live_emitted_text.chars().count() - cut;
            let byte_end = self
                .live_emitted_text
                .char_indices()
                .nth(keep)
                .map(|(i, _)| i)
                .unwrap_or(self.live_emitted_text.len());
            self.live_emitted_text.truncate(byte_end);
        }
        self.live_emitted_text.push_str(replacement);
        self.ibus_preedit_held = false;
    }

    /// Attach a standalone spoken punctuation mark onto the end of the previous clause,
    /// stripping any model-supplied trailing sentence punctuation first.
    /// Returns `Some(true)` if a trailing character was popped before attaching `mark`,
    /// `Some(false)` if appended directly, or `None` if there is no prior clause.
    pub fn attach_trailing_punctuation_to_last_clause(&mut self, mark: &str) -> Option<bool> {
        let last = self.raw_clauses.last_mut()?;
        let trimmed = last.trim_end().to_string();
        *last = trimmed;
        let popped = last
            .chars()
            .last()
            .is_some_and(|c| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'));
        if popped {
            last.pop();
        }
        last.push_str(mark);
        Some(popped)
    }

    pub fn has_live_emits(&self) -> bool {
        self.live_emitted_chars > 0 || !self.raw_clauses.is_empty()
    }

    pub fn ibus_preedit_held(&self) -> bool {
        self.ibus_preedit_held
    }

    pub fn last_channel(&self) -> Option<LiveChannel> {
        self.last_channel
    }

    pub fn raw_clauses(&self) -> &[String] {
        &self.raw_clauses
    }

    pub fn full_raw_text(&self) -> String {
        self.raw_clauses.join(" ")
    }

    /// Number of contiguous characters safe to replace at cursor, or `None` if user moved cursor.
    pub fn replaceable_char_count(&self) -> Option<usize> {
        if self.cursor_compromised || self.live_emitted_chars == 0 {
            None
        } else {
            Some(self.live_emitted_chars)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct UppercaseExt;
    impl TranscriptExtension for UppercaseExt {
        fn id(&self) -> &str {
            "upper"
        }
        fn name(&self) -> &str {
            "Uppercase"
        }
        fn transform<'a>(&'a self, ctx: &'a ExtensionContext) -> ExtensionFuture<'a> {
            Box::pin(async move { Ok(ExtensionOutcome::ReplaceText(ctx.raw_text.to_uppercase())) })
        }
    }

    struct FailingExt;
    impl TranscriptExtension for FailingExt {
        fn id(&self) -> &str {
            "fail"
        }
        fn name(&self) -> &str {
            "Failing"
        }
        fn transform<'a>(&'a self, _ctx: &'a ExtensionContext) -> ExtensionFuture<'a> {
            Box::pin(async { Err(anyhow::anyhow!("boom")) })
        }
    }

    struct SlowExt;
    impl TranscriptExtension for SlowExt {
        fn id(&self) -> &str {
            "slow"
        }
        fn name(&self) -> &str {
            "Slow"
        }
        fn transform<'a>(&'a self, _ctx: &'a ExtensionContext) -> ExtensionFuture<'a> {
            Box::pin(async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                Ok(ExtensionOutcome::ReplaceText("late".into()))
            })
        }
    }

    fn sample_ctx(ext_id: Option<&str>) -> ExtensionContext {
        ExtensionContext {
            raw_text: "create table users".into(),
            clauses: vec!["create table users".into()],
            utterance_mode: "plain".into(),
            extension_id: ext_id.map(str::to_string),
            focused_app: Some("antigravity".into()),
            surrounding_text: None,
        }
    }

    #[tokio::test]
    async fn registry_transforms_and_falls_back_safely_on_error_and_timeout() {
        let reg = ExtensionRegistry::new();
        reg.register(Arc::new(UppercaseExt));
        reg.register(Arc::new(FailingExt));
        reg.register(Arc::new(SlowExt));

        let pass = reg
            .run_with_fallback(&sample_ctx(None), Duration::from_secs(1))
            .await;
        assert_eq!(pass.final_text, "create table users");
        assert!(!pass.replaced);
        assert!(pass.error.is_none());

        let ok = reg
            .run_with_fallback(&sample_ctx(Some("upper")), Duration::from_secs(1))
            .await;
        assert_eq!(ok.raw_text, "create table users");
        assert_eq!(ok.final_text, "CREATE TABLE USERS");
        assert!(ok.replaced);
        assert!(ok.error.is_none());

        let err = reg
            .run_with_fallback(&sample_ctx(Some("fail")), Duration::from_secs(1))
            .await;
        assert_eq!(err.final_text, "create table users");
        assert!(!err.replaced);
        assert!(err.error.is_some());

        let timed_out = reg
            .run_with_fallback(&sample_ctx(Some("slow")), Duration::from_millis(20))
            .await;
        assert_eq!(timed_out.final_text, "create table users");
        assert!(!timed_out.replaced);
        assert!(timed_out.error.as_deref().unwrap_or("").contains("timed out"));
    }

    #[test]
    fn ledger_resets_cursor_span_on_focus_change_and_keeps_raw_clauses() {
        let mut ledger = SessionCommitLedger::new();
        ledger.record_live_emit("hello ", LiveChannel::LibeiDirect);
        ledger.record_live_emit("café", LiveChannel::LibeiDirect);
        ledger.record_clause("hello café");
        assert_eq!(ledger.replaceable_char_count(), Some(10));

        ledger.on_focus_changed();
        assert_eq!(ledger.replaceable_char_count(), None);
        assert_eq!(ledger.full_raw_text(), "hello café");

        ledger.record_live_emit("next", LiveChannel::LibeiDirect);
        assert_eq!(ledger.replaceable_char_count(), Some(4));

        ledger.on_physical_key_dirty();
        assert_eq!(ledger.replaceable_char_count(), None);
    }
}
