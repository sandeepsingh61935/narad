//! Native IBus component manifest generator and engine state protocol bridge.
//!
//! Exposes inline pre-edit text updates, clause-commit triggers, and IME capability detection
//! for direct streaming injection on Linux Wayland desktop applications.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::{mpsc, RwLock as AsyncRwLock};
use tracing::{debug, info};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::{Array, Dict, OwnedObjectPath, OwnedValue, Signature, StructureBuilder, Value};
use zbus::{interface, Connection};

/// Post-commit dwell window for passive diff-match observation (FR-VOC-3, ADR-0012).
pub const DWELL_SECS: f32 = 5.0;

/// Functional stopwords ignored by auto-learning (ADR-0012).
pub const FUNCTIONAL_STOPWORDS: &[&str] = &[
    "a", "about", "all", "an", "and", "are", "as", "at", "be", "been", "but", "by", "for",
    "from", "has", "have", "he", "her", "his", "in", "is", "it", "its", "not", "of", "on",
    "or", "so", "that", "the", "their", "there", "they", "this", "to", "was", "we", "were",
    "with", "you", "your",
];

/// Dwell observation lifecycle (Pillar 1).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DwellState {
    Observing,
    Corrected {
        misrecognized: String,
        corrected: String,
    },
    Accepted,
    Invalidated,
}

/// Non-blocking post-`CommitText` observation window.
#[derive(Debug, Clone)]
pub struct DwellObservation {
    pub id: u64,
    pub clause_text: String,
    pub committed_at: Instant,
    pub cursor_anchor: u32,
    pub backspace_count: usize,
    pub typed_replacement: String,
    pub state: DwellState,
}

impl DwellObservation {
    /// Start observing a freshly committed clause.
    pub fn begin(clause_text: impl Into<String>) -> Self {
        Self {
            id: 0,
            clause_text: clause_text.into(),
            committed_at: Instant::now(),
            cursor_anchor: 0,
            backspace_count: 0,
            typed_replacement: String::new(),
            state: DwellState::Observing,
        }
    }

    pub fn with_id(mut self, id: u64) -> Self {
        self.id = id;
        self
    }

    pub fn with_cursor_anchor(mut self, cursor_anchor: u32) -> Self {
        self.cursor_anchor = cursor_anchor;
        self
    }

    pub fn is_expired(&self) -> bool {
        self.committed_at.elapsed() >= Duration::from_secs_f32(DWELL_SECS)
    }

    pub fn record_backspace(&mut self) {
        if matches!(self.state, DwellState::Observing) && !self.is_expired() {
            self.backspace_count = self.backspace_count.saturating_add(1);
        }
    }

    pub fn record_typed(&mut self, ch: char) {
        if matches!(self.state, DwellState::Observing) && !self.is_expired() {
            self.typed_replacement.push(ch);
        }
    }

    /// Rebuild text after backspaces + typed replacement against `clause_text`.
    pub fn reconstructed_text(&self) -> String {
        let mut chars: Vec<char> = self.clause_text.chars().collect();
        let drop_n = self.backspace_count.min(chars.len());
        chars.truncate(chars.len() - drop_n);
        let mut out: String = chars.into_iter().collect();
        out.push_str(&self.typed_replacement);
        out
    }

    pub fn mark_corrected(&mut self, misrecognized: impl Into<String>, corrected: impl Into<String>) {
        self.state = DwellState::Corrected {
            misrecognized: misrecognized.into(),
            corrected: corrected.into(),
        };
    }

    pub fn mark_accepted(&mut self) {
        self.state = DwellState::Accepted;
    }

    pub fn mark_invalidated(&mut self) {
        self.state = DwellState::Invalidated;
    }

    /// Active correction pair when the dwell produced a learned edit.
    pub fn correction_pair(&self) -> Option<(&str, &str)> {
        match &self.state {
            DwellState::Corrected {
                misrecognized,
                corrected,
            } => Some((misrecognized.as_str(), corrected.as_str())),
            _ => None,
        }
    }
}

/// True if `word` is a functional stopword (case-insensitive).
pub fn is_functional_stopword(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    FUNCTIONAL_STOPWORDS.iter().any(|w| *w == lower)
}

fn tokenize_words(text: &str) -> Vec<String> {
    text.split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect()
}

/// Myers / LCS word-level replacements: contiguous delete+insert pairs.
pub fn myers_word_replacements(observed: &str, corrected: &str) -> Vec<(String, String)> {
    let a = tokenize_words(observed);
    let b = tokenize_words(corrected);
    if a == b {
        return Vec::new();
    }

    let n = a.len();
    let m = b.len();
    // LCS lengths DP (O(nm); utterance clauses are short).
    let mut dp = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            if a[i] == b[j] {
                dp[i][j] = dp[i + 1][j + 1] + 1;
            } else {
                dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
            }
        }
    }

    let mut i = 0;
    let mut j = 0;
    let mut pending_del: Vec<String> = Vec::new();
    let mut pending_ins: Vec<String> = Vec::new();
    let mut pairs = Vec::new();

    let flush = |dels: &mut Vec<String>, ins: &mut Vec<String>, out: &mut Vec<(String, String)>| {
        if dels.is_empty() && ins.is_empty() {
            return;
        }
        let d = dels.join(" ");
        let i = ins.join(" ");
        if !d.is_empty() && !i.is_empty() {
            out.push((d, i));
        }
        dels.clear();
        ins.clear();
    };

    while i < n || j < m {
        if i < n && j < m && a[i] == b[j] {
            flush(&mut pending_del, &mut pending_ins, &mut pairs);
            i += 1;
            j += 1;
        } else if j < m && (i == n || dp[i][j + 1] >= dp[i + 1][j]) {
            pending_ins.push(b[j].clone());
            j += 1;
        } else if i < n {
            pending_del.push(a[i].clone());
            i += 1;
        }
    }
    flush(&mut pending_del, &mut pending_ins, &mut pairs);
    pairs
}

/// Myers replacements with stopword / length filter (FR-VOC-3).
///
/// Rejects a candidate when either side is a functional stopword, or either
/// side is shorter than 2 characters.
pub fn extract_filtered_corrections(observed: &str, corrected: &str) -> Vec<(String, String)> {
    myers_word_replacements(observed, corrected)
        .into_iter()
        .filter(|(mis, cor)| {
            if mis.len() < 2 || cor.len() < 2 || mis == cor {
                return false;
            }
            // Reject if either side is a functional stopword (the/is/at/...).
            !is_functional_stopword(mis) && !is_functional_stopword(cor)
        })
        .collect()
}

/// Component name registered on the session D-Bus.
pub const IBUS_COMPONENT_NAME: &str = "org.freedesktop.IBus.Narad";
/// Engine name switched on-demand by the GNOME desktop bridge.
pub const IBUS_ENGINE_NAME: &str = "narad";

/// IBus capability flag: client text widget supports pre-edit text (underlined transient draft).
pub const IBUS_CAP_PREEDIT_TEXT: u32 = 1 << 0;
/// IBus capability flag: client text widget supports auxiliary/candidate text windows.
pub const IBUS_CAP_AUXILIARY_TEXT: u32 = 1 << 1;
/// IBus capability flag: client text widget supports commit string operations.
pub const IBUS_CAP_COMMIT_TEXT: u32 = 1 << 2;
/// IBus capability flag: client text widget supports focus events.
pub const IBUS_CAP_FOCUS: u32 = 1 << 3;
/// IBus capability flag: client text widget supports property lists.
pub const IBUS_CAP_PROPERTY: u32 = 1 << 4;
/// IBus capability flag: client text widget supports surrounding text queries.
pub const IBUS_CAP_SURROUNDING_TEXT: u32 = 1 << 5;

/// Pre-edit underline attribute type (IBus standard).
pub const IBUS_ATTR_TYPE_UNDERLINE: u32 = 1;
pub const IBUS_ATTR_UNDERLINE_NONE: u32 = 0;
pub const IBUS_ATTR_UNDERLINE_SINGLE: u32 = 1;
pub const IBUS_ATTR_UNDERLINE_DOUBLE: u32 = 2;
pub const IBUS_ATTR_UNDERLINE_LOW: u32 = 3;
pub const IBUS_ATTR_UNDERLINE_ERROR: u32 = 4;

/// Linux input event keyvals for collision testing and physical input handling.
pub const KEYVAL_BACKSPACE: u32 = 0xff08; // XKB/IBus Backspace
pub const KEYVAL_RETURN: u32 = 0xff0d;    // XKB/IBus Return / Enter
pub const KEYVAL_ENTER: u32 = 0xff8d;     // Keypad Enter
pub const KEYVAL_ESCAPE: u32 = 0xff1b;    // Escape

/// Pre-edit text underline / styling attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IbusAttribute {
    pub attr_type: u32,
    pub value: u32,
    pub start_index: u32,
    pub end_index: u32,
}

impl IbusAttribute {
    pub fn underline(start: u32, end: u32) -> Self {
        Self {
            attr_type: IBUS_ATTR_TYPE_UNDERLINE,
            value: IBUS_ATTR_UNDERLINE_SINGLE,
            start_index: start,
            end_index: end,
        }
    }
}

/// Outcome of handling a physical key during input method operation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PhysicalKeyAction {
    /// No active pre-edit; the physical key passes through untouched.
    PassThrough,
    /// Pre-edit was active; it was atomically committed, and the physical key can now be applied.
    CommittedPreeditAndPassThrough { committed_text: String },
    /// Pre-edit was active; trailing word was popped from pre-edit buffer without forwarding to app (ADR-0002).
    WordRewind { remaining_preedit: String },
    /// Pre-edit was active; pre-edit draft was discarded without committing (ADR-0002).
    DiscardedPreedit,
}

impl PhysicalKeyAction {
    /// Returns true if the physical key should pass through to the underlying application.
    pub fn is_passthrough(&self) -> bool {
        matches!(self, Self::PassThrough | Self::CommittedPreeditAndPassThrough { .. })
    }

    /// Returns the committed text if the pre-edit buffer was atomically committed.
    pub fn committed_text(&self) -> Option<&str> {
        match self {
            Self::CommittedPreeditAndPassThrough { committed_text } => Some(committed_text),
            _ => None,
        }
    }
}

/// Pops the trailing word from a text string (Word-Level Rewind per ADR-0002).
///
/// Trims trailing whitespace, strips trailing non-whitespace characters (the last word and any trailing punctuation),
/// and strips any whitespace immediately preceding that word.
pub fn pop_trailing_word(text: &str) -> &str {
    let trimmed = text.trim_end();
    if trimmed.is_empty() {
        return "";
    }
    if let Some(last_space_idx) = trimmed.rfind(|c: char| c.is_whitespace()) {
        trimmed[..last_space_idx].trim_end()
    } else {
        ""
    }
}

/// Determines whether a physical keyval represents a printable character key.
pub fn is_printable_key(keyval: u32) -> bool {
    // Standard ASCII printable range (space ' ' through tilde '~')
    if (0x20..=0x7e).contains(&keyval) {
        return true;
    }
    // Latin-1 Supplement printable range
    if (0xa0..=0xff).contains(&keyval) {
        return true;
    }
    // XKB Unicode direct mapping (0x01000000 | codepoint)
    if (keyval & 0xff000000) == 0x01000000 {
        let codepoint = keyval & 0x00ffffff;
        if let Some(c) = char::from_u32(codepoint) {
            return !c.is_control();
        }
    }
    // Direct Unicode codepoint below standard X11 keysym range
    if keyval < 0xff00 {
        if let Some(c) = char::from_u32(keyval) {
            return !c.is_control();
        }
    }
    false
}

/// Formats text considering the surrounding text context before and after the cursor.
///
/// Rules:
/// 1. After period + space (or !/? + space, or empty buffer): capitalize first word of incoming text.
/// 2. Mid-sentence insertion: ensures proper spacing without duplicating spaces or broken punctuation.
pub fn format_surrounding_context(before: &str, after: &str, incoming: &str) -> String {
    if incoming.is_empty() {
        return String::new();
    }

    let mut result = incoming.to_string();

    // 1. Capitalization: After period + space (or !, ? + space, start of buffer, or after newline)
    let should_capitalize = if before.trim().is_empty() || before.ends_with('\n') {
        true
    } else {
        let trimmed_end = before.trim_end();
        let has_trailing_space = before.ends_with(' ') || before.ends_with('\t');
        let ends_with_sentence_punct = trimmed_end.ends_with('.') || trimmed_end.ends_with('?') || trimmed_end.ends_with('!');
        ends_with_sentence_punct && has_trailing_space
    };

    if should_capitalize {
        if let Some((idx, first_char)) = result.char_indices().find(|(_, c)| c.is_alphabetic()) {
            if first_char.is_lowercase() {
                let upper = first_char.to_uppercase().to_string();
                result.replace_range(idx..idx + first_char.len_utf8(), &upper);
            }
        }
    }

    // 2. Mid-sentence spacing:
    let is_first_char_punct = result.chars().next().map_or(false, |c| {
        c == '.' || c == ',' || c == '?' || c == '!' || c == ':' || c == ';' || c == ')' || c == ']' || c == '}'
    });

    if !before.is_empty() {
        let before_has_space = before.ends_with(' ') || before.ends_with('\t') || before.ends_with('\n');
        let incoming_has_leading_space = result.starts_with(' ') || result.starts_with('\t');

        if !before_has_space && !is_first_char_punct && !incoming_has_leading_space {
            // Need a space before incoming text
            result.insert(0, ' ');
        } else if before_has_space && incoming_has_leading_space {
            // Remove duplicate leading space
            result.remove(0);
        }
    }

    // Trailing space handling (if inserting mid-sentence before non-empty 'after'):
    if !after.is_empty() {
        let after_has_space = after.starts_with(' ') || after.starts_with('\t') || after.starts_with('\n');
        let after_starts_with_punct = after.starts_with('.') || after.starts_with(',') || after.starts_with('?') || after.starts_with('!') || after.starts_with(':') || after.starts_with(';');
        let result_has_trailing_space = result.ends_with(' ') || result.ends_with('\t');

        if !after_has_space && !after_starts_with_punct && !result_has_trailing_space {
            result.push(' ');
        } else if after_has_space && result_has_trailing_space {
            result.pop();
        }
    }

    result
}

/// Checks if an active client input context capability bitmask supports inline pre-edit rendering.
pub fn is_ime_supported(context_capabilities: u32) -> bool {
    // If capabilities are unspecified (0), assume default IME support in standard GTK/Qt/Electron widgets.
    if context_capabilities == 0 {
        return true;
    }
    (context_capabilities & IBUS_CAP_PREEDIT_TEXT) != 0
}

/// Generates the standard IBus XML component definition string for Narad.
pub fn generate_component_xml(exec_path: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<component>
	<name>{IBUS_COMPONENT_NAME}</name>
	<description>Narad Voice Typing Component</description>
	<exec>{exec_path}</exec>
	<version>0.0.1</version>
	<author>Narad Team</author>
	<license>Apache-2.0</license>
	<homepage>https://narad.dev</homepage>
	<textdomain>narad</textdomain>
	<engines>
		<engine>
			<name>{IBUS_ENGINE_NAME}</name>
			<language>en</language>
			<license>Apache-2.0</license>
			<author>Narad Team</author>
			<icon>audio-input-microphone</icon>
			<layout>default</layout>
			<longname>Narad Voice Typing</longname>
			<description>Local real-time streaming voice typing</description>
			<rank>99</rank>
		</engine>
	</engines>
</component>
"#
    )
}

/// Resolves standard XDG component directory: `~/.local/share/ibus/component/`.
pub fn default_component_dir() -> Option<PathBuf> {
    if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("ibus").join("component"));
        }
    }
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share/ibus/component"))
}

/// Writes `narad.xml` component manifest to `target_dir` (defaults to `~/.local/share/ibus/component/`).
pub fn write_ibus_component_manifest(target_dir: Option<&Path>) -> Result<PathBuf> {
    let dir = match target_dir {
        Some(d) => d.to_path_buf(),
        None => default_component_dir().context("cannot resolve ibus component dir")?,
    };

    fs::create_dir_all(&dir).with_context(|| format!("create directory {}", dir.display()))?;
    let path = dir.join("narad.xml");

    let current_exe = std::env::current_exe()
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|_| "/usr/bin/naradd".to_string());

    let xml = generate_component_xml(&current_exe);
    fs::write(&path, xml).with_context(|| format!("write {}", path.display()))?;
    info!(path = %path.display(), "wrote ibus component manifest");
    Ok(path)
}

/// In-memory engine state representing the active client text field pre-edit buffer and history.
#[derive(Debug, Clone)]
pub struct IbusEngineState {
    pub preedit_text: String,
    pub cursor_pos: u32,
    pub visible: bool,
    pub preedit_attrs: Vec<IbusAttribute>,
    pub committed_buffer: Vec<String>,
    pub capabilities: u32,
    pub is_terminal: bool,
    pub has_surrounding_context: bool,
    pub surrounding_text: String,
    pub surrounding_cursor_pos: u32,
    pub surrounding_anchor_pos: u32,
    /// Active post-commit dwell observation (FR-VOC-3).
    pub active_dwell: Option<DwellObservation>,
    next_dwell_id: u64,
}

impl Default for IbusEngineState {
    fn default() -> Self {
        Self {
            preedit_text: String::new(),
            cursor_pos: 0,
            visible: false,
            preedit_attrs: Vec::new(),
            committed_buffer: Vec::new(),
            capabilities: IBUS_CAP_PREEDIT_TEXT | IBUS_CAP_COMMIT_TEXT | IBUS_CAP_SURROUNDING_TEXT,
            is_terminal: false,
            has_surrounding_context: false,
            surrounding_text: String::new(),
            surrounding_cursor_pos: 0,
            surrounding_anchor_pos: 0,
            active_dwell: None,
            next_dwell_id: 1,
        }
    }
}

impl IbusEngineState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capabilities(capabilities: u32, is_terminal: bool) -> Self {
        Self {
            capabilities,
            is_terminal,
            ..Default::default()
        }
    }

    pub fn set_capabilities(&mut self, capabilities: u32) {
        self.capabilities = capabilities;
    }

    pub fn set_terminal(&mut self, is_terminal: bool) {
        self.is_terminal = is_terminal;
    }

    pub fn is_ime_supported(&self) -> bool {
        if self.is_terminal {
            return false;
        }
        is_ime_supported(self.capabilities)
    }

    pub fn set_surrounding_text(&mut self, text: &str, cursor_pos: u32, anchor_pos: u32) {
        self.surrounding_text = text.to_string();
        self.surrounding_cursor_pos = cursor_pos;
        self.surrounding_anchor_pos = anchor_pos;
        self.has_surrounding_context = true;
    }

    pub fn format_incoming(&self, text: &str) -> String {
        if !self.has_surrounding_context {
            return text.to_string();
        }
        let cursor_idx = (self.surrounding_cursor_pos as usize).min(self.surrounding_text.len());
        let before = &self.surrounding_text[..cursor_idx];
        let after = &self.surrounding_text[cursor_idx..];
        format_surrounding_context(before, after, text)
    }

    /// Updates the active pre-edit draft string and cursor position.
    /// If the target is a raw terminal or lacks pre-edit capability, pre-edit emission is bypassed.
    pub fn update_preedit(&mut self, text: &str, cursor_pos: u32, visible: bool) {
        if !self.is_ime_supported() {
            // VTE Terminal / raw terminal bypass: do not emit pre-edit underline or text
            self.hide_preedit();
            return;
        }

        let formatted = self.format_incoming(text);
        let len = formatted.len() as u32;
        self.preedit_text = formatted;
        self.cursor_pos = cursor_pos.min(len);
        self.visible = visible;
        if visible && len > 0 {
            self.preedit_attrs = vec![IbusAttribute::underline(0, len)];
        } else {
            self.preedit_attrs.clear();
        }
    }

    /// Hides and clears the in-progress pre-edit text without committing.
    pub fn hide_preedit(&mut self) {
        self.preedit_text.clear();
        self.cursor_pos = 0;
        self.visible = false;
        self.preedit_attrs.clear();
    }

    /// Commits the specified text into the document, clearing active pre-edit text.
    /// Starts a 5.0s dwell observation window (FR-VOC-3).
    pub fn commit_text(&mut self, text: &str) -> String {
        self.hide_preedit();
        if text.is_empty() {
            return String::new();
        }
        let final_text = self.format_incoming(text);
        self.committed_buffer.push(final_text.clone());

        // Update internal surrounding text context
        if self.has_surrounding_context {
            let cursor_idx = (self.surrounding_cursor_pos as usize).min(self.surrounding_text.len());
            self.surrounding_text.insert_str(cursor_idx, &final_text);
            self.surrounding_cursor_pos += final_text.len() as u32;
            self.surrounding_anchor_pos = self.surrounding_cursor_pos;
        }

        let id = self.next_dwell_id;
        self.next_dwell_id = self.next_dwell_id.wrapping_add(1);
        self.active_dwell = Some(
            DwellObservation::begin(final_text.clone())
                .with_id(id)
                .with_cursor_anchor(self.surrounding_cursor_pos),
        );

        final_text
    }

    /// Feed a physical key into the active dwell window when pre-edit is idle.
    pub fn observe_dwell_key(&mut self, keyval: u32) {
        let Some(obs) = self.active_dwell.as_mut() else {
            return;
        };
        if !matches!(obs.state, DwellState::Observing) || obs.is_expired() {
            return;
        }
        if keyval == KEYVAL_BACKSPACE {
            obs.record_backspace();
        } else if is_printable_key(keyval) {
            if let Some(ch) = char::from_u32(keyval) {
                obs.record_typed(ch);
            }
        }
    }

    /// Finalize dwell edit into filtered correction pairs (empty if none).
    pub fn finalize_dwell_corrections(&mut self) -> Vec<(String, String)> {
        let Some(obs) = self.active_dwell.as_mut() else {
            return Vec::new();
        };
        if !matches!(obs.state, DwellState::Observing) {
            return Vec::new();
        }
        if obs.backspace_count == 0 || obs.typed_replacement.is_empty() {
            return Vec::new();
        }
        let corrected = obs.reconstructed_text();
        let pairs = extract_filtered_corrections(&obs.clause_text, &corrected);
        if let Some((m, c)) = pairs.first() {
            obs.mark_corrected(m.clone(), c.clone());
        }
        pairs
    }

    /// Returns true if the engine has active, visible pre-edit text.
    pub fn is_preedit_active(&self) -> bool {
        self.visible && !self.preedit_text.is_empty()
    }

    /// Handles a physical key event during input method operation (ADR-0002).
    ///
    /// - **Printable Character Keys**: When pre-edit is visible/active, atomically commits the active
    ///   pre-edit text to the document and passes the physical key through. The dictation session and
    ///   microphone remain open.
    /// - **Backspace (`KEYVAL_BACKSPACE`)**:
    ///   - When pre-edit is active, executes Word-Level Rewind: pops the trailing spoken word from the
    ///     pre-edit buffer and updates the pre-edit underline without forwarding backspace to the app.
    ///   - When pre-edit is empty, passes Backspace through to the document.
    /// - **Return / Enter (`KEYVAL_RETURN`, `KEYVAL_ENTER`)**:
    ///   - Atomically commits the pre-edit buffer and forwards the newline.
    /// - **Escape (`KEYVAL_ESCAPE`)**:
    ///   - Discard pre-edit buffer (`hide_preedit()`).
    pub fn handle_physical_key(&mut self, keyval: u32, _keycode: u32, _state: u32) -> PhysicalKeyAction {
        match keyval {
            KEYVAL_BACKSPACE => {
                if self.is_preedit_active() {
                    let remaining = pop_trailing_word(&self.preedit_text);
                    if remaining.is_empty() {
                        self.hide_preedit();
                        PhysicalKeyAction::WordRewind {
                            remaining_preedit: String::new(),
                        }
                    } else {
                        let len = remaining.len() as u32;
                        self.preedit_text = remaining.to_string();
                        self.cursor_pos = len;
                        self.visible = true;
                        self.preedit_attrs = vec![IbusAttribute::underline(0, len)];
                        PhysicalKeyAction::WordRewind {
                            remaining_preedit: self.preedit_text.clone(),
                        }
                    }
                } else {
                    self.observe_dwell_key(keyval);
                    PhysicalKeyAction::PassThrough
                }
            }
            KEYVAL_RETURN | KEYVAL_ENTER => {
                if self.is_preedit_active() {
                    let active = self.preedit_text.clone();
                    let committed = self.commit_text(&active);
                    PhysicalKeyAction::CommittedPreeditAndPassThrough {
                        committed_text: committed,
                    }
                } else {
                    PhysicalKeyAction::PassThrough
                }
            }
            KEYVAL_ESCAPE => {
                if self.is_preedit_active() {
                    self.hide_preedit();
                    PhysicalKeyAction::DiscardedPreedit
                } else {
                    PhysicalKeyAction::PassThrough
                }
            }
            _ if is_printable_key(keyval) => {
                if self.is_preedit_active() {
                    let active = self.preedit_text.clone();
                    let committed = self.commit_text(&active);
                    PhysicalKeyAction::CommittedPreeditAndPassThrough {
                        committed_text: committed,
                    }
                } else {
                    self.observe_dwell_key(keyval);
                    PhysicalKeyAction::PassThrough
                }
            }
            _ => PhysicalKeyAction::PassThrough,
        }
    }

    /// Total count of committed clauses.
    pub fn committed_clause_count(&self) -> usize {
        self.committed_buffer.len()
    }
}

/// IBus `UpdatePreeditText` mode: clear draft if focus leaves without commit.
pub const IBUS_ENGINE_PREEDIT_CLEAR: u32 = 0;
/// IBus modifier state bit indicating key release event (ignored on interception).
pub const IBUS_RELEASE_MASK: u32 = 1 << 30;
/// Default D-Bus path returned by `org.freedesktop.IBus.Factory::CreateEngine`.
pub const IBUS_FACTORY_PATH: &str = "/org/freedesktop/IBus/Factory";
/// Object path prefix for Narad's live IBus engine instance.
pub const IBUS_ENGINE_PATH_PREFIX: &str = "/org/freedesktop/IBus/Engine/Narad";

/// Events emitted by the live IBus D-Bus Engine back to `PipelineHandle`.
#[derive(Debug, Clone)]
pub enum IbusHostEvent {
    FocusIn,
    FocusOut,
    Capabilities(u32),
    SurroundingText {
        text: String,
        cursor_pos: u32,
        anchor_pos: u32,
    },
    PhysicalKey {
        action: PhysicalKeyAction,
        keyval: u32,
        keycode: u32,
        state: u32,
    },
}

fn empty_ibus_attrs() -> Dict<'static, 'static> {
    Dict::new(&Signature::Str, &Signature::Variant)
}

/// Serialize `IBusText` `(sa{sv}sv)` wrapped as a `zvariant::OwnedValue` (`v`).
pub fn serialize_ibus_text(text: &str, underline: Option<(u32, u32)>) -> Result<OwnedValue> {
    let mut attr_array = Array::new(&Signature::Variant);
    if let Some((start, end)) = underline {
        if end > start {
            let attr_struct = StructureBuilder::new()
                .add_field("IBusAttribute")
                .append_field(Value::from(empty_ibus_attrs()))
                .add_field(IBUS_ATTR_TYPE_UNDERLINE)
                .add_field(IBUS_ATTR_UNDERLINE_SINGLE)
                .add_field(start)
                .add_field(end)
                .build()?;
            attr_array.append(Value::Value(Box::new(Value::Structure(attr_struct))))?;
        }
    }

    let attr_list = StructureBuilder::new()
        .add_field("IBusAttrList")
        .append_field(Value::from(empty_ibus_attrs()))
        .append_field(Value::from(attr_array))
        .build()?;

    let ibus_text = StructureBuilder::new()
        .add_field("IBusText")
        .append_field(Value::from(empty_ibus_attrs()))
        .add_field(text)
        .add_field(Value::Structure(attr_list))
        .build()?;

    OwnedValue::try_from(Value::Structure(ibus_text)).map_err(Into::into)
}

/// Extract plain string from an incoming serialized `IBusText` variant `(sa{sv}sv)`.
pub fn deserialize_ibus_text_plain(val: &Value<'_>) -> Option<String> {
    let inner = match val {
        Value::Value(boxed) => boxed.as_ref(),
        other => other,
    };
    let Value::Structure(s) = inner else {
        return None;
    };
    let fields = s.fields();
    let text_field = fields.get(2)?;
    match text_field {
        Value::Str(s) => Some(s.as_str().to_string()),
        _ => None,
    }
}

/// Serialize `IBusComponent` `(sa{sv}ssssssssavav)` for `org.freedesktop.IBus.RegisterComponent`.
pub fn serialize_ibus_component(exec_path: &str) -> Result<OwnedValue> {
    let engine_desc = StructureBuilder::new()
        .add_field("IBusEngineDesc")
        .append_field(Value::from(empty_ibus_attrs()))
        .add_field(IBUS_ENGINE_NAME)
        .add_field("Narad Voice Typing")
        .add_field("Local real-time streaming voice typing")
        .add_field("en")
        .add_field("Apache-2.0")
        .add_field("Narad Team")
        .add_field("audio-input-microphone")
        .add_field("default")
        .add_field(99u32)
        .add_field("")
        .add_field("")
        .add_field("")
        .add_field("")
        .add_field("")
        .add_field("0.0.1")
        .add_field("narad")
        .add_field("")
        .build()?;

    let observed_paths = Array::new(&Signature::Variant);
    let mut engines = Array::new(&Signature::Variant);
    engines.append(Value::Value(Box::new(Value::Structure(engine_desc))))?;

    let component = StructureBuilder::new()
        .add_field("IBusComponent")
        .append_field(Value::from(empty_ibus_attrs()))
        .add_field(IBUS_COMPONENT_NAME)
        .add_field("Narad Voice Typing Component")
        .add_field("0.0.1")
        .add_field("Apache-2.0")
        .add_field("Narad Team")
        .add_field("https://narad.dev")
        .add_field(exec_path)
        .add_field("narad")
        .append_field(Value::from(observed_paths))
        .append_field(Value::from(engines))
        .build()?;

    OwnedValue::try_from(Value::Structure(component)).map_err(Into::into)
}

/// Parse `IBUS_ADDRESS=...` line from an `~/.config/ibus/bus/*` session file.
pub fn parse_ibus_address_file(content: &str) -> Option<String> {
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("IBUS_ADDRESS=") {
            let addr = rest.trim().trim_matches('\'').trim_matches('"');
            if !addr.is_empty() {
                return Some(addr.to_string());
            }
        }
    }
    None
}

/// Discover the active user's private `ibus-daemon` D-Bus socket address.
pub fn discover_ibus_address() -> Option<String> {
    if let Ok(addr) = std::env::var("IBUS_ADDRESS") {
        let trimmed = addr.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_string());
        }
    }

    if let Some(bus_dir) = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/ibus/bus"))
    {
        if let Ok(entries) = fs::read_dir(&bus_dir) {
            let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = entries
                .flatten()
                .filter_map(|e| {
                    let path = e.path();
                    if !path.is_file() {
                        return None;
                    }
                    let modified = e
                        .metadata()
                        .and_then(|m| m.modified())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                    Some((modified, path))
                })
                .collect();
            candidates.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, path) in candidates {
                if let Ok(raw) = fs::read_to_string(&path) {
                    if let Some(addr) = parse_ibus_address_file(&raw) {
                        return Some(addr);
                    }
                }
            }
        }
    }

    if let Ok(out) = std::process::Command::new("ibus").arg("address").output() {
        if out.status.success() {
            let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !s.is_empty() && s != "(null)" {
                return Some(s);
            }
        }
    }
    None
}

/// Runtime handle driving live `org.freedesktop.IBus.Engine` D-Bus signals and tracking focus.
#[derive(Clone)]
pub struct IbusBridgeHandle {
    conn: Arc<AsyncRwLock<Option<Connection>>>,
    engine_path: Arc<RwLock<Option<OwnedObjectPath>>>,
    focused: Arc<AtomicBool>,
    capabilities: Arc<AtomicU32>,
    engine_state: Arc<Mutex<IbusEngineState>>,
    event_tx: Arc<Mutex<Option<mpsc::UnboundedSender<IbusHostEvent>>>>,
    next_engine_seq: Arc<AtomicU64>,
}

impl Default for IbusBridgeHandle {
    fn default() -> Self {
        Self::new(Arc::new(Mutex::new(IbusEngineState::new())))
    }
}

impl IbusBridgeHandle {
    pub fn new(engine_state: Arc<Mutex<IbusEngineState>>) -> Self {
        Self {
            conn: Arc::new(AsyncRwLock::new(None)),
            engine_path: Arc::new(RwLock::new(None)),
            focused: Arc::new(AtomicBool::new(false)),
            capabilities: Arc::new(AtomicU32::new(
                IBUS_CAP_PREEDIT_TEXT | IBUS_CAP_COMMIT_TEXT | IBUS_CAP_SURROUNDING_TEXT,
            )),
            engine_state,
            event_tx: Arc::new(Mutex::new(None)),
            next_engine_seq: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn set_event_sender(&self, tx: mpsc::UnboundedSender<IbusHostEvent>) {
        if let Ok(mut g) = self.event_tx.lock() {
            *g = Some(tx);
        }
    }

    fn send_event(&self, ev: IbusHostEvent) {
        if let Ok(g) = self.event_tx.lock() {
            if let Some(tx) = g.as_ref() {
                let _ = tx.send(ev);
            }
        }
    }

    /// True when IBus daemon created Narad's engine AND a pre-edit-capable field is focused.
    pub fn is_focused_with_preedit(&self) -> bool {
        if !self.focused.load(Ordering::SeqCst) {
            return false;
        }
        let has_engine = self.engine_path.read().map(|p| p.is_some()).unwrap_or(false);
        if !has_engine {
            return false;
        }
        let caps = self.capabilities.load(Ordering::SeqCst);
        let terminal = self
            .engine_state
            .lock()
            .map(|s| s.is_terminal)
            .unwrap_or(false);
        !terminal && is_ime_supported(caps)
    }

    pub fn is_focused(&self) -> bool {
        self.focused.load(Ordering::SeqCst)
    }

    pub fn capabilities(&self) -> u32 {
        self.capabilities.load(Ordering::SeqCst)
    }

    /// Emit `UpdatePreeditText` (or clear when `visible == false`) over IBus D-Bus.
    pub async fn emit_preedit(&self, text: &str, cursor_pos: u32, visible: bool) -> Result<bool> {
        let Some(conn) = self.conn.read().await.clone() else {
            return Ok(false);
        };
        let Some(path) = self.engine_path.read().ok().and_then(|g| g.clone()) else {
            return Ok(false);
        };

        let char_len = text.chars().count() as u32;
        let underline = (visible && char_len > 0).then_some((0, char_len));
        let payload = serialize_ibus_text(if visible { text } else { "" }, underline)?;
        let iface_ref = conn
            .object_server()
            .interface::<_, NaradIbusEngine>(&path)
            .await
            .context("lookup NaradIbusEngine interface")?;
        let emitter = iface_ref.signal_emitter();
        NaradIbusEngine::update_preedit_text(
            emitter,
            Value::from(payload),
            cursor_pos.min(char_len),
            visible && char_len > 0,
            IBUS_ENGINE_PREEDIT_CLEAR,
        )
        .await
        .context("emit UpdatePreeditText")?;
        Ok(true)
    }

    /// Hide active IBus pre-edit and emit `CommitText` over IBus D-Bus.
    pub async fn emit_commit(&self, text: &str) -> Result<bool> {
        if text.is_empty() {
            return self.emit_preedit("", 0, false).await.map(|_| false);
        }
        let Some(conn) = self.conn.read().await.clone() else {
            return Ok(false);
        };
        let Some(path) = self.engine_path.read().ok().and_then(|g| g.clone()) else {
            return Ok(false);
        };

        let iface_ref = conn
            .object_server()
            .interface::<_, NaradIbusEngine>(&path)
            .await
            .context("lookup NaradIbusEngine interface")?;
        let emitter = iface_ref.signal_emitter();

        let empty_payload = serialize_ibus_text("", None)?;
        let _ = NaradIbusEngine::update_preedit_text(
            emitter,
            Value::from(empty_payload),
            0,
            false,
            IBUS_ENGINE_PREEDIT_CLEAR,
        )
        .await;

        let commit_payload = serialize_ibus_text(text, None)?;
        NaradIbusEngine::commit_text(emitter, Value::from(commit_payload))
            .await
            .context("emit CommitText")?;
        Ok(true)
    }
}

struct NaradIbusFactory {
    bridge: IbusBridgeHandle,
}

#[interface(name = "org.freedesktop.IBus.Factory")]
impl NaradIbusFactory {
    async fn create_engine(&self, name: &str) -> zbus::fdo::Result<OwnedObjectPath> {
        if !name.is_empty() && name != IBUS_ENGINE_NAME {
            return Err(zbus::fdo::Error::InvalidArgs(format!(
                "unknown engine '{name}'"
            )));
        }
        let id = self.bridge.next_engine_seq.fetch_add(1, Ordering::SeqCst);
        let path_str = format!("{IBUS_ENGINE_PATH_PREFIX}/{id}");
        let obj_path = OwnedObjectPath::try_from(path_str)
            .map_err(|e| zbus::fdo::Error::Failed(format!("invalid engine path: {e}")))?;

        if let Some(conn) = self.bridge.conn.read().await.clone() {
            let engine = NaradIbusEngine {
                bridge: self.bridge.clone(),
            };
            conn.object_server()
                .at(&obj_path, engine)
                .await
                .map_err(|e| zbus::fdo::Error::Failed(format!("serve engine: {e}")))?;
        }
        if let Ok(mut g) = self.bridge.engine_path.write() {
            *g = Some(obj_path.clone());
        }
        info!(path = %obj_path.as_str(), "created live IBus engine instance");
        Ok(obj_path)
    }
}

pub struct NaradIbusEngine {
    bridge: IbusBridgeHandle,
}

#[interface(name = "org.freedesktop.IBus.Engine")]
impl NaradIbusEngine {
    async fn focus_in(&self) {
        self.bridge.focused.store(true, Ordering::SeqCst);
        self.bridge.send_event(IbusHostEvent::FocusIn);
    }

    async fn focus_in_id(&self, _object_path: &str, _client: &str) {
        self.bridge.focused.store(true, Ordering::SeqCst);
        self.bridge.send_event(IbusHostEvent::FocusIn);
    }

    async fn focus_out(&self) {
        self.bridge.focused.store(false, Ordering::SeqCst);
        self.bridge.send_event(IbusHostEvent::FocusOut);
    }

    async fn focus_out_id(&self, _object_path: &str) {
        self.bridge.focused.store(false, Ordering::SeqCst);
        self.bridge.send_event(IbusHostEvent::FocusOut);
    }

    async fn enable(&self) {
        self.bridge.focused.store(true, Ordering::SeqCst);
    }

    async fn disable(&self) {
        self.bridge.focused.store(false, Ordering::SeqCst);
    }

    async fn reset(&self) {
        if let Ok(mut st) = self.bridge.engine_state.lock() {
            st.hide_preedit();
        }
    }

    async fn set_capabilities(&self, caps: u32) {
        self.bridge.capabilities.store(caps, Ordering::SeqCst);
        if let Ok(mut st) = self.bridge.engine_state.lock() {
            st.set_capabilities(caps);
        }
        self.bridge.send_event(IbusHostEvent::Capabilities(caps));
    }

    async fn set_cursor_location(&self, _x: i32, _y: i32, _w: i32, _h: i32) {}

    async fn set_surrounding_text(&self, text: Value<'_>, cursor_pos: u32, anchor_pos: u32) {
        let plain = deserialize_ibus_text_plain(&text).unwrap_or_default();
        if let Ok(mut st) = self.bridge.engine_state.lock() {
            st.set_surrounding_text(&plain, cursor_pos, anchor_pos);
        }
        self.bridge.send_event(IbusHostEvent::SurroundingText {
            text: plain,
            cursor_pos,
            anchor_pos,
        });
    }

    async fn process_key_event(
        &self,
        keyval: u32,
        keycode: u32,
        state: u32,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> bool {
        if (state & IBUS_RELEASE_MASK) != 0 {
            return false;
        }
        let action = if let Ok(mut st) = self.bridge.engine_state.lock() {
            st.handle_physical_key(keyval, keycode, state)
        } else {
            PhysicalKeyAction::PassThrough
        };

        self.bridge.send_event(IbusHostEvent::PhysicalKey {
            action: action.clone(),
            keyval,
            keycode,
            state,
        });

        match action {
            PhysicalKeyAction::PassThrough => false,
            PhysicalKeyAction::CommittedPreeditAndPassThrough { committed_text } => {
                if let Ok(empty) = serialize_ibus_text("", None) {
                    let _ = Self::update_preedit_text(
                        &emitter,
                        Value::from(empty),
                        0,
                        false,
                        IBUS_ENGINE_PREEDIT_CLEAR,
                    )
                    .await;
                }
                if let Ok(payload) = serialize_ibus_text(&committed_text, None) {
                    let _ = Self::commit_text(&emitter, Value::from(payload)).await;
                }
                false
            }
            PhysicalKeyAction::WordRewind { remaining_preedit } => {
                let char_len = remaining_preedit.chars().count() as u32;
                let visible = char_len > 0;
                if let Ok(payload) = serialize_ibus_text(
                    &remaining_preedit,
                    visible.then_some((0, char_len)),
                ) {
                    let _ = Self::update_preedit_text(
                        &emitter,
                        Value::from(payload),
                        char_len,
                        visible,
                        IBUS_ENGINE_PREEDIT_CLEAR,
                    )
                    .await;
                }
                true
            }
            PhysicalKeyAction::DiscardedPreedit => {
                if let Ok(empty) = serialize_ibus_text("", None) {
                    let _ = Self::update_preedit_text(
                        &emitter,
                        Value::from(empty),
                        0,
                        false,
                        IBUS_ENGINE_PREEDIT_CLEAR,
                    )
                    .await;
                }
                true
            }
        }
    }

    async fn property_activate(&self, _name: &str, _state: u32) {}
    async fn property_show(&self, _name: &str) {}
    async fn property_hide(&self, _name: &str) {}
    async fn candidate_clicked(&self, _index: u32, _button: u32, _state: u32) {}
    async fn page_up(&self) {}
    async fn page_down(&self) {}
    async fn cursor_up(&self) {}
    async fn cursor_down(&self) {}

    #[zbus(signal)]
    async fn commit_text(emitter: &SignalEmitter<'_>, text: Value<'_>) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn update_preedit_text(
        emitter: &SignalEmitter<'_>,
        text: Value<'_>,
        cursor_pos: u32,
        visible: bool,
        mode: u32,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn forward_key_event(
        emitter: &SignalEmitter<'_>,
        keyval: u32,
        keycode: u32,
        state: u32,
    ) -> zbus::Result<()>;
}

/// Connect to the session `ibus-daemon`, serve `org.freedesktop.IBus.Factory` + `Engine`,
/// and register Narad dynamically so `ibus list-engine` sees `"narad"`.
pub async fn start_ibus_bridge(bridge: IbusBridgeHandle) -> Result<()> {
    let Some(addr) = discover_ibus_address() else {
        debug!("IBus socket address unavailable; skipping live IBus engine registration");
        return Ok(());
    };

    let default_path = OwnedObjectPath::try_from(format!("{IBUS_ENGINE_PATH_PREFIX}/1"))?;
    let factory = NaradIbusFactory {
        bridge: bridge.clone(),
    };
    let initial_engine = NaradIbusEngine {
        bridge: bridge.clone(),
    };

    let conn = zbus::connection::Builder::address(addr.as_str())
        .with_context(|| format!("connect to IBus address {addr}"))?
        .name(IBUS_COMPONENT_NAME)
        .context("claim org.freedesktop.IBus.Narad on IBus bus")?
        .serve_at(IBUS_FACTORY_PATH, factory)
        .context("export org.freedesktop.IBus.Factory")?
        .serve_at(&default_path, initial_engine)
        .context("export initial NaradIbusEngine")?
        .build()
        .await
        .context("build IBus D-Bus connection")?;

    {
        let mut g = bridge.conn.write().await;
        *g = Some(conn.clone());
    }
    if let Ok(mut g) = bridge.engine_path.write() {
        *g = Some(default_path);
    }

    let exe_str = std::env::current_exe()
        .map(|p| format!("{} --ibus", p.to_string_lossy()))
        .unwrap_or_else(|_| "/usr/bin/naradd --ibus".to_string());
    let component = serialize_ibus_component(&exe_str)?;

    let proxy = zbus::Proxy::new(&conn, "org.freedesktop.IBus", "/org/freedesktop/IBus", "org.freedesktop.IBus")
        .await
        .context("connect org.freedesktop.IBus proxy")?;
    proxy
        .call_method("RegisterComponent", &(Value::from(component),))
        .await
        .context("org.freedesktop.IBus.RegisterComponent")?;

    info!(address = %addr, engine = IBUS_ENGINE_NAME, "registered live Narad IBus engine component");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn test_component_xml_generation() {
        let xml = generate_component_xml("/opt/narad/bin/naradd");
        assert!(xml.contains("<name>org.freedesktop.IBus.Narad</name>"));
        assert!(xml.contains("<exec>/opt/narad/bin/naradd</exec>"));
        assert!(xml.contains("<name>narad</name>"));
        assert!(xml.contains("<language>en</language>"));
        assert!(xml.contains("</component>"));
    }

    #[test]
    fn test_write_ibus_component_manifest() {
        let tmp = tempdir().expect("tempdir");
        let path = write_ibus_component_manifest(Some(tmp.path())).expect("write manifest");
        assert!(path.is_file());
        assert_eq!(path.file_name().unwrap(), "narad.xml");

        let content = fs::read_to_string(&path).expect("read manifest");
        assert!(content.contains(IBUS_COMPONENT_NAME));
        assert!(content.contains(IBUS_ENGINE_NAME));
    }

    #[test]
    fn test_ime_capability_detection() {
        // Zero capabilities: default permissive
        assert!(is_ime_supported(0));
        // Explicit pre-edit support
        assert!(is_ime_supported(IBUS_CAP_PREEDIT_TEXT));
        assert!(is_ime_supported(IBUS_CAP_PREEDIT_TEXT | IBUS_CAP_COMMIT_TEXT));
        // Missing pre-edit support (e.g. raw terminal or game without pre-edit)
        assert!(!is_ime_supported(IBUS_CAP_COMMIT_TEXT));
        assert!(!is_ime_supported(IBUS_CAP_AUXILIARY_TEXT));
    }

    #[test]
    fn test_ibus_engine_state_transitions() {
        let mut state = IbusEngineState::new();
        assert_eq!(state.preedit_text, "");
        assert_eq!(state.cursor_pos, 0);
        assert!(!state.visible);

        // Update preedit draft
        state.update_preedit("Hello world", 11, true);
        assert_eq!(state.preedit_text, "Hello world");
        assert_eq!(state.cursor_pos, 11);
        assert!(state.visible);
        assert_eq!(state.preedit_attrs.len(), 1);
        assert_eq!(state.preedit_attrs[0], IbusAttribute::underline(0, 11));

        // Natural pause: clause commit
        let committed = state.commit_text("Hello world.");
        assert_eq!(committed, "Hello world.");
        assert_eq!(state.preedit_text, "");
        assert_eq!(state.cursor_pos, 0);
        assert!(!state.visible);
        assert_eq!(state.committed_clause_count(), 1);

        // Next clause preedit
        state.update_preedit("Next sentence", 13, true);
        assert_eq!(state.preedit_text, "Next sentence");

        // Discard / cancel clears preedit without committing
        state.hide_preedit();
        assert_eq!(state.preedit_text, "");
        assert_eq!(state.committed_clause_count(), 1);
    }

    #[test]
    fn test_format_surrounding_context() {
        // After period + space -> capitalizes
        assert_eq!(
            format_surrounding_context("Hello world. ", "", "this is next"),
            "This is next"
        );
        // Empty buffer -> capitalizes
        assert_eq!(
            format_surrounding_context("", "", "start of sentence"),
            "Start of sentence"
        );
        // Mid-sentence no space -> prepends space
        assert_eq!(
            format_surrounding_context("Hello", "", "world"),
            " world"
        );
        // Mid-sentence with space -> does not duplicate space
        assert_eq!(
            format_surrounding_context("Hello ", "", "world"),
            "world"
        );
    }

    #[test]
    fn test_simultaneous_character_typing_commits_and_passes_through() {
        let mut state = IbusEngineState::new();
        state.update_preedit("Live voice streaming", 20, true);
        assert!(state.is_preedit_active());

        // Typing printable character '!' while pre-edit is active
        let action = state.handle_physical_key('!' as u32, 0, 0);
        assert_eq!(
            action,
            PhysicalKeyAction::CommittedPreeditAndPassThrough {
                committed_text: "Live voice streaming".to_string(),
            }
        );
        assert_eq!(state.preedit_text, "");
        assert!(!state.visible);
        assert_eq!(state.committed_clause_count(), 1);

        // Next character key with empty pre-edit passes through
        let action2 = state.handle_physical_key('a' as u32, 0, 0);
        assert_eq!(action2, PhysicalKeyAction::PassThrough);
        assert_eq!(state.committed_clause_count(), 1);
    }

    #[test]
    fn test_backspace_word_level_rewind_during_preedit() {
        let mut state = IbusEngineState::new();
        state.update_preedit("First second third", 18, true);
        assert!(state.is_preedit_active());

        // First Backspace pops "third"
        let action1 = state.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(
            action1,
            PhysicalKeyAction::WordRewind {
                remaining_preedit: "First second".to_string(),
            }
        );
        assert_eq!(state.preedit_text, "First second");
        assert!(state.visible);
        assert_eq!(state.cursor_pos, 12);
        assert_eq!(state.preedit_attrs, vec![IbusAttribute::underline(0, 12)]);
        assert_eq!(state.committed_clause_count(), 0);

        // Second Backspace pops "second"
        let action2 = state.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(
            action2,
            PhysicalKeyAction::WordRewind {
                remaining_preedit: "First".to_string(),
            }
        );
        assert_eq!(state.preedit_text, "First");
        assert!(state.visible);
        assert_eq!(state.cursor_pos, 5);
        assert_eq!(state.preedit_attrs, vec![IbusAttribute::underline(0, 5)]);

        // Third Backspace pops "First", clearing pre-edit
        let action3 = state.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(
            action3,
            PhysicalKeyAction::WordRewind {
                remaining_preedit: String::new(),
            }
        );
        assert_eq!(state.preedit_text, "");
        assert!(!state.visible);
        assert!(state.preedit_attrs.is_empty());

        // Fourth Backspace when pre-edit is empty passes through to document
        let action4 = state.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(action4, PhysicalKeyAction::PassThrough);
        assert_eq!(state.committed_clause_count(), 0);
    }

    #[test]
    fn test_return_commits_preedit_and_forwards_newline() {
        let mut state = IbusEngineState::new();
        state.update_preedit("A sentence to commit", 20, true);
        assert!(state.is_preedit_active());

        // Return key commits active pre-edit
        let action = state.handle_physical_key(KEYVAL_RETURN, 0, 0);
        assert_eq!(
            action,
            PhysicalKeyAction::CommittedPreeditAndPassThrough {
                committed_text: "A sentence to commit".to_string(),
            }
        );
        assert_eq!(state.preedit_text, "");
        assert!(!state.visible);
        assert_eq!(state.committed_clause_count(), 1);

        // Subsequent return on empty pre-edit passes through
        let action2 = state.handle_physical_key(KEYVAL_RETURN, 0, 0);
        assert_eq!(action2, PhysicalKeyAction::PassThrough);

        // Keypad Enter also commits active pre-edit
        state.update_preedit("Keypad paragraph", 16, true);
        let action3 = state.handle_physical_key(KEYVAL_ENTER, 0, 0);
        assert_eq!(
            action3,
            PhysicalKeyAction::CommittedPreeditAndPassThrough {
                committed_text: "Keypad paragraph".to_string(),
            }
        );
        assert_eq!(state.committed_clause_count(), 2);
    }

    #[test]
    fn test_escape_discards_preedit() {
        let mut state = IbusEngineState::new();
        state.update_preedit("Discard this speech draft", 25, true);
        assert!(state.is_preedit_active());

        // Escape discards pre-edit without committing
        let action = state.handle_physical_key(KEYVAL_ESCAPE, 0, 0);
        assert_eq!(action, PhysicalKeyAction::DiscardedPreedit);
        assert_eq!(state.preedit_text, "");
        assert!(!state.visible);
        assert!(state.preedit_attrs.is_empty());
        assert_eq!(state.committed_clause_count(), 0);

        // Subsequent escape on empty pre-edit passes through
        let action2 = state.handle_physical_key(KEYVAL_ESCAPE, 0, 0);
        assert_eq!(action2, PhysicalKeyAction::PassThrough);
    }

    #[test]
    fn test_modifier_keys_pass_through_without_committing() {
        let mut state = IbusEngineState::new();
        state.update_preedit("Speech draft", 12, true);

        // Shift_L (0xffe1) passes through without committing or altering pre-edit
        let action = state.handle_physical_key(0xffe1, 0, 0);
        assert_eq!(action, PhysicalKeyAction::PassThrough);
        assert_eq!(state.preedit_text, "Speech draft");
        assert!(state.visible);
        assert_eq!(state.committed_clause_count(), 0);

        // Control_L (0xffe3) passes through
        let action2 = state.handle_physical_key(0xffe3, 0, 0);
        assert_eq!(action2, PhysicalKeyAction::PassThrough);
        assert_eq!(state.preedit_text, "Speech draft");
        assert_eq!(state.committed_clause_count(), 0);
    }

    #[test]
    fn test_pop_trailing_word_cases() {
        assert_eq!(pop_trailing_word("hello world"), "hello");
        assert_eq!(pop_trailing_word("hello world "), "hello");
        assert_eq!(pop_trailing_word("hello   world"), "hello");
        assert_eq!(pop_trailing_word("hello"), "");
        assert_eq!(pop_trailing_word(""), "");
        assert_eq!(pop_trailing_word("   "), "");
        assert_eq!(pop_trailing_word("one two three"), "one two");
        assert_eq!(pop_trailing_word("hello world."), "hello");
        assert_eq!(pop_trailing_word("hello, world!"), "hello,");
    }

    #[test]
    fn test_is_printable_key() {
        assert!(is_printable_key('a' as u32));
        assert!(is_printable_key('Z' as u32));
        assert!(is_printable_key('0' as u32));
        assert!(is_printable_key(' ' as u32));
        assert!(is_printable_key('!' as u32));
        assert!(is_printable_key('.' as u32));
        assert!(!is_printable_key(KEYVAL_BACKSPACE));
        assert!(!is_printable_key(KEYVAL_RETURN));
        assert!(!is_printable_key(KEYVAL_ENTER));
        assert!(!is_printable_key(KEYVAL_ESCAPE));
        assert!(!is_printable_key(0xffe1)); // Shift_L
        assert!(!is_printable_key(0xffe3)); // Control_L
        assert!(!is_printable_key(0xff51)); // Left Arrow
    }

    #[test]
    fn test_ibus_text_wire_serialization_and_roundtrip() {
        let val = serialize_ibus_text("hello live", Some((0, 10))).expect("serialize");
        assert_eq!(val.value_signature().to_string(), "(sa{sv}sv)");
        let plain = deserialize_ibus_text_plain(&Value::from(val)).expect("decode text");
        assert_eq!(plain, "hello live");

        let empty = serialize_ibus_text("", None).expect("serialize empty");
        assert_eq!(empty.value_signature().to_string(), "(sa{sv}sv)");
        assert_eq!(
            deserialize_ibus_text_plain(&Value::from(empty)).as_deref(),
            Some("")
        );
    }

    #[test]
    fn test_ibus_component_wire_signature() {
        let comp = serialize_ibus_component("/usr/bin/naradd --ibus").expect("serialize component");
        assert_eq!(comp.value_signature().to_string(), "(sa{sv}ssssssssavav)");
    }

    #[test]
    fn test_parse_ibus_address_file() {
        let raw = r#"
# IBus session bus
IBUS_ADDRESS=unix:path=/tmp/dbus-test,guid=1234
IBUS_DAEMON_PID=999
"#;
        assert_eq!(
            parse_ibus_address_file(raw).as_deref(),
            Some("unix:path=/tmp/dbus-test,guid=1234")
        );
        assert!(parse_ibus_address_file("# empty\nFOO=bar\n").is_none());
    }

    #[test]
    fn test_ibus_bridge_focus_and_capability_gating() {
        let state = Arc::new(Mutex::new(IbusEngineState::new()));
        let bridge = IbusBridgeHandle::new(Arc::clone(&state));
        assert!(!bridge.is_focused_with_preedit());

        // Set engine path + focus + preedit capability
        *bridge.engine_path.write().unwrap() =
            Some(OwnedObjectPath::try_from("/org/freedesktop/IBus/Engine/Narad/1").unwrap());
        bridge.focused.store(true, Ordering::SeqCst);
        bridge
            .capabilities
            .store(IBUS_CAP_PREEDIT_TEXT | IBUS_CAP_COMMIT_TEXT, Ordering::SeqCst);
        assert!(bridge.is_focused_with_preedit());

        // Raw terminal disables pre-edit even when focused
        state.lock().unwrap().set_terminal(true);
        assert!(!bridge.is_focused_with_preedit());
    }
}
