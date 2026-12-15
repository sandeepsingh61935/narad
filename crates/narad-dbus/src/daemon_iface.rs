//! Client proxy and method signatures for `dev.narad.Daemon` (Phase 1).
//!
//! `ListModels`, `SetActiveModel`, `Benchmark` are included (FR-MDL-1, FR-MDL-10).
//! `SelectionCommand` is included (FR-INS-6).
//! `Transcribe` is included (FR-ASR-6).
//! `PasteLast` is included (FR-INS-4).
//! `UndoLast` is included (FR-INS-5).
//! `ReportFocus` is included (FR-CTX-1).
//! `ReadAudio` and `Retranscribe` are included (FR-HIS-5).
//! `SetPinned` and `SetTags` are included (FR-HIS-6).
//! `Export` and `DeleteAll` are included (FR-HIS-6).
//! `Stats` is included (FR-HIS-8).

use crate::types::{HistoryEntry, HistoryStats, ModelInfo, ModelTelemetry};
use zbus::proxy;

/// Phase 1 D-Bus interface for the Narad daemon (ARCHITECTURE §6).
///
/// Use [`DaemonProxy`] on clients. On the daemon, implement the same method names with
/// [`zbus::interface`](zbus::interface) (see `naradd` `ipc` module).
#[proxy(
    interface = "dev.narad.Daemon",
    default_service = "dev.narad.Daemon",
    default_path = "/dev/narad/Daemon"
)]
pub trait Daemon {
    async fn start(&self, mode: &str) -> zbus::Result<()>;

    async fn stop(&self) -> zbus::Result<()>;

    /// Stop streaming dictation, apply cleanup, and commit transformed sentence.
    async fn stop_and_insert(&self) -> zbus::Result<()>;

    async fn cancel(&self) -> zbus::Result<()>;

    /// Discard current streaming dictation without inserting or saving to history.
    async fn discard(&self) -> zbus::Result<()>;

    async fn toggle(&self, mode: &str) -> zbus::Result<()>;

    /// Selection command mode (FR-INS-6): transforms current selection with spoken instruction.
    async fn selection_command(&self) -> zbus::Result<()>;

    /// List or search history. Empty filter strings are omitted (FR-HIS-3).
    ///
    /// `from_day` and `to_day` are `YYYY-MM-DD` in the daemon's local timezone,
    /// inclusive. A bad date fails and returns no rows.
    async fn history(
        &self,
        query: &str,
        offset: u32,
        limit: u32,
        from_day: &str,
        to_day: &str,
        mode: &str,
        app_id: &str,
        src_lang: &str,
    ) -> zbus::Result<Vec<HistoryEntry>>;

    async fn reinsert_entry(&self, id: i64) -> zbus::Result<()>;

    /// Re-insert the newest history row's final text (FR-INS-4). No arguments.
    async fn paste_last(&self) -> zbus::Result<()>;

    /// Remove the last insertion when focus is unchanged (FR-INS-5). No arguments.
    async fn undo_last(&self) -> zbus::Result<()>;

    /// Deleted text after undo, or the reason undo was refused. Empty otherwise.
    #[zbus(property)]
    fn outcome_detail(&self) -> zbus::Result<String>;

    /// Clients may pass a slice; the daemon interface deserializes as `Vec<i64>`.
    async fn delete_entries(&self, ids: &[i64]) -> zbus::Result<()>;

    /// Retained WAV bytes. Missing row, empty path, or a missing file is `Failed`.
    /// An empty array is not success. The daemon does not play the bytes.
    async fn read_audio(&self, id: i64) -> zbus::Result<Vec<u8>>;

    /// New history row from the source audio. Does not paste. Allowed while paused.
    async fn retranscribe(&self, id: i64, mode: &str, model_id: &str) -> zbus::Result<i64>;

    /// Transcribe one audio or video file. Does not paste or copy.
    ///
    /// Empty `mode` uses the session mode. Empty `dst_lang` stays English.
    /// A non-empty `dst_lang` is an error. Returns the new history id.
    async fn transcribe(&self, path: &str, mode: &str, dst_lang: &str) -> zbus::Result<i64>;

    /// Set one row's pin. A missing row is an error and changes nothing.
    async fn set_pinned(&self, id: i64, pinned: bool) -> zbus::Result<()>;

    /// Replace one entry's tags. The daemon trims, drops blanks, and drops
    /// exact case-sensitive duplicates. A missing row writes no tag rows.
    async fn set_tags(&self, id: i64, names: &[&str]) -> zbus::Result<()>;

    /// One document for these ids, in this order. The daemon does not re-filter.
    ///
    /// `format` is `json`, `markdown`, or `txt`. A missing id or any other
    /// format is an error and returns no document.
    async fn export(&self, ids: &[i64], format: &str) -> zbus::Result<String>;

    /// Delete every history row, not the current filter, and unlink stored audio.
    async fn delete_all(&self) -> zbus::Result<()>;

    /// Dictation totals for `day` or `week` (Monday through Sunday). Any other
    /// range fails. `from_day` and `to_day` are inclusive.
    async fn stats(&self, range: &str) -> zbus::Result<HistoryStats>;

    /// Focused application id from the shell extension (FR-CTX-1).
    ///
    /// Empty string clears the cached focus. The daemon snapshots this when
    /// recording starts (history `app_id`) and again when text is pasted.
    async fn report_focus(&self, app_id: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    fn state_changed(&self, state: &str) -> zbus::Result<()>;

    #[zbus(signal)]
    fn level(&self, rms: f64) -> zbus::Result<()>;

    #[zbus(signal)]
    fn entry_added(&self, id: i64) -> zbus::Result<()>;

    /// Live streaming partial transcript update.
    #[zbus(signal)]
    fn partial_transcript(&self, text: &str) -> zbus::Result<()>;

    /// Session mode for the next utterance. Writable; proxy exposes `set_mode`.
    /// The daemon accepts `plain`, `email`, `bullet`, and `code` only.
    #[zbus(property)]
    fn mode(&self) -> zbus::Result<String>;

    #[zbus(property)]
    fn set_mode(&self, value: &str) -> zbus::Result<()>;

    /// When true, a finished dictation still pastes but writes no history row
    /// and emits no `EntryAdded` (FR-HIS-7). Explicit transcribe and re-insert
    /// are not gated. Writable; proxy exposes `set_paused`.
    #[zbus(property)]
    fn paused(&self) -> zbus::Result<bool>;

    #[zbus(property)]
    fn set_paused(&self, value: bool) -> zbus::Result<()>;

    /// Floating HUD visibility (ARCHITECTURE §6 / FR-DOT-3). Writable; proxy exposes `set_hud_visible`.
    #[zbus(property)]
    fn hud_visible(&self) -> zbus::Result<bool>;

    /// List locally installed model packs.
    async fn list_models(&self) -> zbus::Result<Vec<ModelInfo>>;

    /// Hot-swap active speech model at runtime (FR-MDL-10).
    async fn set_active_model(&self, model_type: &str, model_id: &str) -> zbus::Result<()>;

    /// Benchmark decode latency of an installed model (returns warm_decode_ms and rtf).
    async fn benchmark(&self, model_id: &str) -> zbus::Result<(f64, f64)>;

    /// Live speed and memory telemetry for the active speech model.
    async fn get_model_telemetry(&self) -> zbus::Result<ModelTelemetry>;

    /// Current active ASR engine identifier.
    #[zbus(property)]
    fn active_engine(&self) -> zbus::Result<String>;

    /// Emitted when active model is changed at runtime.
    #[zbus(signal)]
    fn active_model_changed(&self, model_type: &str, model_id: &str) -> zbus::Result<()>;
}
