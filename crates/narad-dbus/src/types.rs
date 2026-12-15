//! Shared value types for the Narad D-Bus API.

use serde::{Deserialize, Serialize};
use zbus::zvariant::Type;

/// D-Bus `StateChanged` state values (ARCHITECTURE §6).
pub struct SessionState;

impl SessionState {
    pub const IDLE: &str = "idle";
    pub const LISTENING: &str = "listening";
    pub const PROCESSING: &str = "processing";
    pub const ERROR: &str = "error";
    pub const COPIED: &str = "copied";
    /// Brief outcome after successful paste (FR-DOT-2); daemon returns to idle shortly after.
    pub const INSERTED: &str = "inserted";
    /// Brief outcome after cancel (FR-DOT-2); daemon returns to idle shortly after.
    pub const CANCELLED: &str = "cancelled";
    /// Brief outcome after undo removes the last insertion (FR-INS-5).
    pub const UNDONE: &str = "undone";
}

/// One history row returned by [`DaemonProxy::history`].
///
/// Field layout matches `narad_core::store::HistoryEntry` (FR-HIS-1) for straightforward mapping in
/// `naradd`. `insert_status` uses the same string values as `InsertStatus::as_str` in core
/// (`success`, `failed`, `skipped`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct HistoryEntry {
    pub id: i64,
    /// Unix epoch milliseconds (UTC).
    pub created_at: i64,
    pub duration_ms: u32,
    pub mode: String,
    pub src_lang: String,
    pub dst_lang: String,
    pub asr_model: String,
    pub mt_model: Option<String>,
    pub llm_model: Option<String>,
    pub app_id: Option<String>,
    pub raw_text: String,
    pub final_text: String,
    pub insert_status: String,
    pub cleanup_flagged: bool,
    pub audio_path: Option<String>,
    pub pinned: bool,
    /// `dictation` or `retranscribe`.
    pub kind: String,
    /// Tag names in kept order. Last field on the D-Bus struct.
    pub tags: Vec<String>,
}

/// One day or Monday-week aggregate from [`crate::DaemonProxy::stats`] (FR-HIS-8).
///
/// `from_day` and `to_day` are inclusive `YYYY-MM-DD` in the daemon's local timezone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct HistoryStats {
    pub words: u64,
    pub utterances: u64,
    pub speaking_wpm: u64,
    pub time_saved_ms: i64,
    pub from_day: String,
    pub to_day: String,
}

/// One model pack reported by [`crate::DaemonProxy::list_models`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub architecture: String,
    pub size_bytes: u64,
    pub is_active: bool,
}

/// Real measured runtime speed and memory telemetry for the active ASR model (FR-MDL-4, NFR-T-4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Type)]
pub struct ModelTelemetry {
    pub model_id: String,
    pub model_loaded: bool,
    pub architecture: String,
    pub last_decode_ms: f64,
    pub last_audio_ms: f64,
    pub rtf: f64,
    pub rss_mb: f64,
    pub peak_rss_mb: f64,
    pub threads: u32,
    pub measurements: u64,
    pub measured_at_ms: i64,
}

