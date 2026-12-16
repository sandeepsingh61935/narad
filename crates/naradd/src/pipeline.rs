//! Dictation session: idle → listening → processing → inserted|copied|cancelled|error|undone → idle.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use narad_core::store::{HistoryStore, InsertStatus, NewHistoryEntry};
use narad_dbus::{ModelInfo, ModelTelemetry, SessionState, OBJECT_PATH};
use tracing::{debug, info, trace, warn};
use zbus::Connection;

use crate::asr::{
    self, AsrEngine, LocalAgreementTracker, OfflineAsrBackend, StreamingAsrBackend,
    StreamingSession, Tier2ClauseFn, TwoTierAsrEngine, VadBackend,
};
use crate::audio::{self, CaptureHandle};
use crate::config::{DictationDeliveryMode, FallbackTypingStrategy, NaradConfig};
use crate::context;
use crate::denoise;
use crate::extensions::{
    ExtensionContext, ExtensionRegistry, LiveChannel, SessionCommitLedger,
    DEFAULT_EXTENSION_TIMEOUT,
};
use crate::insert::{self, InsertOutcome, StreamingTypingSession};
use crate::ipc::DaemonIpc;
use crate::wakeword::{WakeWordDetection, WakeWordSpotter};

/// HUD outcome signaled on `StateChanged`.
///
/// `Undone` includes the deleted text (FR-INS-5). Inserted, copied, cancelled,
/// and error stay the existing brief outcomes.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)]
pub enum HudOutcome {
    Inserted,
    Copied,
    Cancelled,
    Error,
    Undone(String),
}

impl HudOutcome {
    fn state_name(&self) -> &'static str {
        match self {
            HudOutcome::Inserted => SessionState::INSERTED,
            HudOutcome::Copied => SessionState::COPIED,
            HudOutcome::Cancelled => SessionState::CANCELLED,
            HudOutcome::Error => SessionState::ERROR,
            HudOutcome::Undone(_) => SessionState::UNDONE,
        }
    }

    pub fn deleted_text(&self) -> Option<&str> {
        match self {
            HudOutcome::Undone(text) => Some(text.as_str()),
            _ => None,
        }
    }
}

enum UndoTarget {
    Delete(String),
    Refuse(&'static str),
}

struct SessionRuntime {
    dbus_state: String,
    mode: String,
    /// User manually called set_mode during the current focus context (FR-CTX-2).
    manual_mode_override: bool,
    paused: bool,
    hud_visible: bool,
    /// Active speech model identifier (FR-MDL-10).
    active_model: String,
    capture: Option<CaptureHandle>,
    listen_started: Option<Instant>,
    /// Bumped on each successful `begin_listen` so listen timers ignore stale sessions.
    listen_generation: u64,
    /// True while a dictate-key press is still down (hold). Silence stop stays off.
    awaiting_hold_release: bool,
    /// Bumped when a press is classified as a tap, so a late `begin_listen` does not re-arm hold.
    hold_epoch: u64,
    /// Cancel flag observed by the processing task.
    cancel: Arc<AtomicBool>,
    /// Mode captured when this recording started. Menu changes apply next time.
    utterance_mode: String,
    /// Latest app id from `ReportFocus`. Empty or never reported is `None`.
    focused_app: Option<String>,
    /// Focused app when this recording started. Written to history `app_id` (FR-CTX-1).
    app_id_at_start: Option<String>,
    /// Focused app when text was last pasted. In memory for later undo / terminal chord.
    app_id_at_paste: Option<String>,
    /// Final text of the last successful insertion. A copied row does not set this.
    last_inserted: Option<String>,
    /// Latest brief HUD outcome, including deleted text after undo.
    hud_outcome: Option<HudOutcome>,
    /// Deleted text, or the reason an undo was refused. Empty otherwise.
    outcome_detail: String,
    /// Active selection text captured when selection command started (FR-INS-6).
    selection_context: Option<String>,
    /// Accumulated clausal commits during streaming dictation (ADR-0004).
    clausal_commits: Vec<String>,
    /// Sample index where the current uncommitted clause begins (FR-ASR-7).
    clause_start_sample: usize,
    /// Screen / surrounding / IDE tokens from the latest dictate-start harvest (FR-CTX-3/4).
    harvest_screen_terms: Vec<String>,
    /// Window-title tokens from the latest harvest (WINDOW_TITLE_BOOST).
    harvest_title_terms: Vec<String>,
    /// Latest uncommitted streaming hypothesis for incomplete-clause silence grace.
    latest_partial: String,
}

struct PipelineInner {
    config: NaradConfig,
    state: Mutex<SessionRuntime>,
    store: Mutex<HistoryStore>,
    asr: Mutex<Option<Arc<dyn OfflineAsrBackend>>>,
    online_asr: Mutex<Option<Arc<dyn StreamingAsrBackend>>>,
    /// Tier-1 streaming engine paired dynamically with active offline Tier-2 (FR-ASR-7).
    two_tier: Mutex<Option<TwoTierAsrEngine>>,
    /// Test/CI injectable Tier-2 clause decoder (takes precedence when set).
    tier2_override: Mutex<Option<Tier2ClauseFn>>,
    /// Neural Silero VAD gate (energy fallback when model absent).
    vad: Arc<dyn VadBackend>,
    ibus_engine: Arc<Mutex<crate::ibus::IbusEngineState>>,
    ibus_bridge: crate::ibus::IbusBridgeHandle,
    extensions: ExtensionRegistry,
    active_extension: Mutex<Option<String>>,
    commit_ledger: Mutex<SessionCommitLedger>,
    agreement: Mutex<LocalAgreementTracker>,
    typing_session: tokio::sync::Mutex<Option<StreamingTypingSession>>,
    wake_spotter: Mutex<Option<WakeWordSpotter>>,
    last_activity: Mutex<Instant>,
    conn: OnceLock<Connection>,
    /// Prevent overlapping stop/process tasks.
    processing: AtomicBool,
    /// One file transcription at a time. Dictate start refuses while this is set.
    transcribing: AtomicBool,
    /// Reset decoder stream and prosody tracker on next pump tick (e.g. physical key arbitration).
    stream_reset_requested: AtomicBool,
    /// `$XDG_DATA_HOME/narad/audio`. Created on the first retained write.
    audio_dir: PathBuf,
    /// Abort handle for the active 5s dwell expiry task (FR-VOC-3).
    dwell_timer_abort: Mutex<Option<tokio::task::AbortHandle>>,
    /// Live speed and memory telemetry for the active speech model.
    telemetry: Mutex<ModelTelemetry>,
}

fn read_linux_memory_mb() -> (f64, f64) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return (0.0, 0.0);
    };
    let mut rss_kb = 0.0;
    let mut hwm_kb = 0.0;
    for line in status.lines() {
        if let Some(rest) = line.strip_prefix("VmRSS:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                rss_kb = val;
            }
        } else if let Some(rest) = line.strip_prefix("VmHWM:") {
            if let Some(val) = rest.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()) {
                hwm_kb = val;
            }
        }
    }
    let rss_mb = rss_kb / 1024.0;
    let peak_mb = (hwm_kb / 1024.0).max(rss_mb);
    (rss_mb, peak_mb)
}

fn model_arch_label(model_id: &str) -> String {
    if let Ok(dir) = crate::asr::resolve_model_dir(model_id) {
        if let Ok(pack) = crate::hardware::inspect_model_directory(&dir) {
            return pack.architecture().display_name().to_string();
        }
    }
    let lower = model_id.to_ascii_lowercase();
    if lower.contains("whisper") {
        "Whisper".into()
    } else if lower.contains("moonshine") {
        "Moonshine".into()
    } else if lower.contains("sense") {
        "SenseVoice".into()
    } else if lower.contains("zipformer") || lower.contains("tdt") {
        "Streaming Transducer / Zipformer".into()
    } else {
        "Speech Recognition".into()
    }
}

/// How often uptime retention runs after the startup pass (FR-HIS-7).
const RETENTION_PURGE_EVERY: Duration = Duration::from_secs(24 * 60 * 60);

/// Shared handle used by D-Bus IPC and the hotkeys task.
#[derive(Clone)]
pub struct PipelineHandle {
    inner: Arc<PipelineInner>,
}

impl Drop for PipelineInner {
    fn drop(&mut self) {
        if let Ok(slot) = self.dwell_timer_abort.get_mut() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
    }
}

impl PipelineHandle {
    pub fn new(
        config: NaradConfig,
        store: HistoryStore,
        asr: Option<AsrEngine>,
        audio_dir: PathBuf,
    ) -> Self {
        let asr_arc: Option<Arc<dyn OfflineAsrBackend>> =
            asr.map(|engine| Arc::new(engine) as Arc<dyn OfflineAsrBackend>);
        let effective_active_model = asr_arc
            .as_ref()
            .map(|a| a.model_id().to_string())
            .unwrap_or_else(|| config.models.asr_english.clone());

        // Skip eager Tier-2 pairing under unit tests (CI); inject via set_tier2_override.
        let (online_asr, two_tier) = if cfg!(test) {
            (
                crate::asr::try_load_streaming_backend(crate::asr::DEFAULT_ONLINE_ASR_ID),
                None,
            )
        } else if asr::is_streaming_model_id(&effective_active_model) {
            let online = crate::asr::try_load_streaming_backend(&effective_active_model)
                .or_else(|| {
                    crate::asr::try_load_streaming_backend(crate::asr::DEFAULT_ONLINE_ASR_ID)
                });
            (online, None)
        } else if config.audio.streaming_live_preview {
            let tier1 = crate::asr::try_load_streaming_backend(crate::asr::DEFAULT_ONLINE_ASR_ID);
            let tier2 = asr_arc
                .as_ref()
                .map(Arc::clone)
                .or_else(|| crate::asr::try_load_offline_backend(crate::asr::DEFAULT_TIER2_ASR_ID));
            match (tier1, tier2) {
                (Some(t1), Some(t2)) => (None, Some(TwoTierAsrEngine::from_engines(t1, t2))),
                (Some(t1), None) => (Some(t1), None),
                (None, _) => (None, None),
            }
        } else {
            (None, None)
        };

        let vad: Arc<dyn VadBackend> = Arc::new(if cfg!(test) {
            crate::vad::VadGate::energy_only()
        } else {
            crate::vad::VadGate::new()
        });

        Self::with_backends(
            config,
            store,
            asr_arc,
            online_asr,
            two_tier,
            vad,
            audio_dir,
        )
    }

    /// Construct a pipeline directly from abstract ASR and VAD trait backends.
    pub fn with_backends(
        config: NaradConfig,
        store: HistoryStore,
        asr: Option<Arc<dyn OfflineAsrBackend>>,
        online_asr: Option<Arc<dyn StreamingAsrBackend>>,
        two_tier: Option<TwoTierAsrEngine>,
        vad: Arc<dyn VadBackend>,
        audio_dir: PathBuf,
    ) -> Self {
        let wake_spotter = if config.activation.wake_word_enabled {
            Some(WakeWordSpotter::new(
                &config.activation.wake_word_phrase,
                crate::wakeword::DEFAULT_CONFIDENCE_THRESHOLD,
            ))
        } else {
            None
        };
        let effective_active_model = asr
            .as_ref()
            .map(|a| a.model_id().to_string())
            .unwrap_or_else(|| config.models.asr_english.clone());
        let model_loaded = asr.is_some()
            || two_tier.is_some()
            || (online_asr.is_some() && asr::is_streaming_model_id(&effective_active_model));
        let (rss_mb, peak_rss_mb) = read_linux_memory_mb();
        let initial_telemetry = ModelTelemetry {
            model_id: effective_active_model.clone(),
            model_loaded,
            architecture: model_arch_label(&effective_active_model),
            last_decode_ms: 0.0,
            last_audio_ms: 0.0,
            rtf: 0.0,
            rss_mb,
            peak_rss_mb,
            threads: crate::asr::inference_threads() as u32,
            measurements: 0,
            measured_at_ms: 0,
        };
        let ibus_engine = Arc::new(Mutex::new(crate::ibus::IbusEngineState::new()));
        let ibus_bridge = crate::ibus::IbusBridgeHandle::new(Arc::clone(&ibus_engine));
        Self {
            inner: Arc::new(PipelineInner {
                config: config.clone(),
                state: Mutex::new(SessionRuntime {
                    dbus_state: SessionState::IDLE.to_string(),
                    mode: config.general.active_mode.clone(),
                    manual_mode_override: false,
                    utterance_mode: config.general.active_mode.clone(),
                    paused: false,
                    hud_visible: true,
                    active_model: effective_active_model,
                    capture: None,
                    listen_started: None,
                    listen_generation: 0,
                    awaiting_hold_release: false,
                    hold_epoch: 0,
                    cancel: Arc::new(AtomicBool::new(false)),
                    focused_app: None,
                    app_id_at_start: None,
                    app_id_at_paste: None,
                    last_inserted: None,
                    hud_outcome: None,
                    outcome_detail: String::new(),
                    selection_context: None,
                    clausal_commits: Vec::new(),
                    clause_start_sample: 0,
                    harvest_screen_terms: Vec::new(),
                    harvest_title_terms: Vec::new(),
                    latest_partial: String::new(),
                }),
                store: Mutex::new(store),
                asr: Mutex::new(asr),
                online_asr: Mutex::new(online_asr),
                two_tier: Mutex::new(two_tier),
                tier2_override: Mutex::new(None),
                vad,
                ibus_engine,
                ibus_bridge,
                extensions: ExtensionRegistry::new(),
                active_extension: Mutex::new(None),
                commit_ledger: Mutex::new(SessionCommitLedger::new()),
                agreement: Mutex::new(LocalAgreementTracker::new()),
                typing_session: tokio::sync::Mutex::new(None),
                wake_spotter: Mutex::new(wake_spotter),
                last_activity: Mutex::new(Instant::now()),
                conn: OnceLock::new(),
                processing: AtomicBool::new(false),
                transcribing: AtomicBool::new(false),
                stream_reset_requested: AtomicBool::new(false),
                audio_dir,
                dwell_timer_abort: Mutex::new(None),
                telemetry: Mutex::new(initial_telemetry),
            }),
        }
    }

    /// Sleep then return to idle (error toast / copied toast).
    fn schedule_idle_after(&self, delay: Duration) {
        let handle = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            handle.set_state(SessionState::IDLE).await;
        });
    }

    pub fn set_connection(&self, conn: Connection) {
        let _ = self.inner.conn.set(conn);
    }

    pub fn config(&self) -> NaradConfig {
        self.inner.config.clone()
    }

    /// FR-HIS-7: purge once now, then every 24 hours of uptime.
    ///
    /// `retain_audio` is not a timer. Audio TTL runs only when `audio_retention_days` is set.
    pub fn start_retention_purge(&self) {
        self.purge_history_retention();
        let handle = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(RETENTION_PURGE_EVERY).await;
                handle.purge_history_retention();
            }
        });
    }

    fn purge_history_retention(&self) {
        let text_days = self.inner.config.history.text_retention_days;
        let audio_days = self.inner.config.history.audio_retention_days;
        if text_days.is_none() && audio_days.is_none() {
            return;
        }
        let now_ms = match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            Ok(elapsed) => elapsed.as_millis() as i64,
            Err(err) => {
                warn!(error = %err, "history retention purge skipped; clock before epoch");
                return;
            }
        };
        match self.with_store(|store| {
            store
                .purge_retention(now_ms, text_days, audio_days)
                .map_err(|err| err.to_string())
        }) {
            Ok(stats) => {
                if stats.text_deleted > 0 || stats.audio_cleared > 0 {
                    info!(
                        text_deleted = stats.text_deleted,
                        audio_cleared = stats.audio_cleared,
                        "history retention purge"
                    );
                }
            }
            Err(err) => warn!(error = %err, "history retention purge failed"),
        }
    }

    pub fn with_store<F, R>(&self, f: F) -> Result<R, String>
    where
        F: FnOnce(&mut HistoryStore) -> Result<R, String>,
    {
        let mut store = self
            .inner
            .store
            .lock()
            .map_err(|e| format!("store lock: {e}"))?;
        f(&mut store)
    }

    pub fn snapshot_props(&self) -> Result<(String, String, bool, bool), String> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        let active_mode = if st.dbus_state == SessionState::LISTENING || st.dbus_state == SessionState::PROCESSING {
            st.utterance_mode.clone()
        } else {
            st.mode.clone()
        };
        Ok((
            st.dbus_state.clone(),
            active_mode,
            st.paused,
            st.hud_visible,
        ))
    }

    pub fn set_hud_visible(&self, visible: bool) -> Result<(), String> {
        let mut st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        st.hud_visible = visible;
        Ok(())
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), String> {
        let mut st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        st.paused = paused;
        Ok(())
    }

    /// Active speech model identifier (FR-MDL-10).
    pub fn active_engine(&self) -> Result<String, String> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        Ok(st.active_model.clone())
    }

    /// Snapshot live speed and memory telemetry for the active speech model.
    pub fn get_model_telemetry(&self) -> Result<ModelTelemetry, String> {
        let active_id = self.active_engine()?;
        let (rss_mb, peak_rss_mb) = read_linux_memory_mb();
        let mut tel = self
            .inner
            .telemetry
            .lock()
            .map_err(|e| format!("telemetry lock: {e}"))?;
        if tel.model_id != active_id {
            tel.model_id = active_id.clone();
            tel.architecture = model_arch_label(&active_id);
            tel.last_decode_ms = 0.0;
            tel.last_audio_ms = 0.0;
            tel.rtf = 0.0;
            tel.measurements = 0;
            tel.measured_at_ms = 0;
        }
        if rss_mb > 0.0 {
            tel.rss_mb = rss_mb;
            tel.peak_rss_mb = tel.peak_rss_mb.max(peak_rss_mb);
        }
        Ok(tel.clone())
    }

    fn record_telemetry_sample(&self, model_id: &str, decode_ms: f64, audio_ms: f64, arch: &str) {
        let (rss_mb, peak_rss_mb) = read_linux_memory_mb();
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        let safe_audio = audio_ms.max(1.0);
        let rtf = decode_ms / safe_audio;
        if let Ok(mut tel) = self.inner.telemetry.lock() {
            let same_model = tel.model_id == model_id;
            tel.model_id = model_id.to_string();
            tel.model_loaded = true;
            if !arch.is_empty() {
                tel.architecture = arch.to_string();
            } else {
                tel.architecture = model_arch_label(model_id);
            }
            tel.last_decode_ms = decode_ms;
            tel.last_audio_ms = audio_ms;
            tel.rtf = rtf;
            if rss_mb > 0.0 {
                tel.rss_mb = rss_mb;
                tel.peak_rss_mb = if same_model {
                    tel.peak_rss_mb.max(peak_rss_mb)
                } else {
                    peak_rss_mb
                };
            }
            tel.threads = crate::asr::inference_threads() as u32;
            tel.measurements = if same_model { tel.measurements.saturating_add(1) } else { 1 };
            tel.measured_at_ms = now_ms;
        }
    }

    /// Hot-swap active speech model at runtime (FR-MDL-10).
    pub fn set_active_model(&self, model_type: &str, model_id: &str) -> Result<(), String> {
        let model_type_clean = model_type.trim().to_ascii_lowercase();
        if !matches!(model_type_clean.as_str(), "asr" | "speech" | "") {
            return Err(format!(
                "unsupported model type: '{model_type}'; only 'asr' is supported in this phase"
            ));
        }
        let model_id_clean = model_id.trim();
        if model_id_clean.is_empty() {
            return Err("model_id cannot be empty".into());
        }

        if self.transcribing() || self.is_listening() {
            return Err("cannot change active model while recording or transcribing".into());
        }

        // Verify model pack completeness and weight integrity on disk
        let model_dir = crate::asr::resolve_model_dir(model_id_clean)
            .map_err(|e| format!("model '{model_id_clean}' not found on disk: {e}"))?;
        if !crate::asr::pack_weights_valid(&model_dir) {
            return Err(format!(
                "model '{model_id_clean}' has incomplete or corrupted weight files at {}",
                model_dir.display()
            ));
        }

        let is_streaming = crate::asr::is_streaming_model_id(model_id_clean)
            || model_dir.to_string_lossy().to_ascii_lowercase().contains("streaming");

        if is_streaming {
            // Unload heavy offline weights before keeping lightweight streaming engine (~110 MB RSS).
            if let Ok(mut tt) = self.inner.two_tier.lock() {
                *tt = None;
            }
            if let Ok(mut asr_guard) = self.inner.asr.lock() {
                *asr_guard = None;
            }
            let new_online = crate::asr::load_streaming_backend(model_id_clean)
                .map_err(|e| format!("failed to load streaming model '{model_id_clean}': {e}"))?;
            let mut online_guard = self
                .inner
                .online_asr
                .lock()
                .map_err(|e| format!("online_asr lock: {e}"))?;
            *online_guard = Some(new_online);
        } else {
            // Preserve warm Tier-1 across offline swaps, and drop old offline weights first.
            let preserved_tier1 = self
                .inner
                .two_tier
                .lock()
                .ok()
                .and_then(|mut g| g.take().map(|tt| Arc::clone(&tt.tier1)))
                .or_else(|| {
                    self.inner
                        .online_asr
                        .lock()
                        .ok()
                        .and_then(|mut g| g.take())
                });
            if let Ok(mut asr_guard) = self.inner.asr.lock() {
                *asr_guard = None;
            }

            let new_engine = crate::asr::load_offline_backend(model_id_clean)
                .map_err(|e| format!("failed to load '{model_id_clean}': {e}"))?;
            {
                let mut asr_guard = self.inner.asr.lock().map_err(|e| format!("asr lock: {e}"))?;
                *asr_guard = Some(Arc::clone(&new_engine));
            }

            if self.inner.config.audio.streaming_live_preview {
                let tier1 = preserved_tier1.or_else(|| {
                    crate::asr::try_load_streaming_backend(crate::asr::DEFAULT_ONLINE_ASR_ID)
                });
                if let Some(t1) = tier1 {
                    if let Ok(mut tt) = self.inner.two_tier.lock() {
                        *tt = Some(TwoTierAsrEngine::from_engines(t1, new_engine));
                    }
                }
            } else if let Some(t1) = preserved_tier1 {
                if let Ok(mut g) = self.inner.online_asr.lock() {
                    *g = Some(t1);
                }
            }
        }

        // Update runtime session state
        {
            let mut st = self.inner.state.lock().map_err(|e| format!("state lock: {e}"))?;
            st.active_model = model_id_clean.to_string();
        }

        // Refresh telemetry baseline with new RSS and model metadata
        let (rss_mb, peak_rss_mb) = read_linux_memory_mb();
        if let Ok(mut tel) = self.inner.telemetry.lock() {
            let changed = tel.model_id != model_id_clean;
            tel.model_id = model_id_clean.to_string();
            tel.model_loaded = true;
            tel.architecture = model_arch_label(model_id_clean);
            tel.rss_mb = rss_mb;
            tel.peak_rss_mb = peak_rss_mb;
            tel.threads = crate::asr::inference_threads() as u32;
            if changed {
                tel.last_decode_ms = 0.0;
                tel.last_audio_ms = 0.0;
                tel.rtf = 0.0;
                tel.measurements = 0;
                tel.measured_at_ms = 0;
            }
        }

        // Persist to ~/.config/narad/config.toml if config path exists
        if let Some(config_path) = crate::config::resolve_config_path() {
            if let Ok(mut cfg) = crate::config::load(&config_path) {
                cfg.models.asr_english = model_id_clean.to_string();
                let _ = crate::config::save(&config_path, &cfg);
            }
        }

        info!(model_id = %model_id_clean, is_streaming, "successfully hot-swapped active speech model");
        Ok(())
    }

    /// List locally installed model packs with valid non-stub weights (FR-MDL-1).
    pub fn list_models(&self) -> Result<Vec<ModelInfo>, String> {
        let active_id = {
            let st = self.inner.state.lock().map_err(|e| format!("state lock: {e}"))?;
            st.active_model.clone()
        };

        let mut scanned_dirs = Vec::new();
        if let Some(data_dir) = crate::paths::resolve_data_dir() {
            let asr_dir = data_dir.join("models").join("asr");
            if asr_dir.is_dir() {
                scanned_dirs.push(asr_dir);
            }
        }

        let spike_dir = PathBuf::from("spikes/asr-bench/models");
        if spike_dir.is_dir() {
            scanned_dirs.push(spike_dir);
        }

        let mut models_map: std::collections::HashMap<String, ModelInfo> =
            std::collections::HashMap::new();

        for parent in scanned_dirs {
            if let Ok(entries) = std::fs::read_dir(parent) {
                for entry in entries.flatten() {
                    let path = entry.path();
                    if path.is_dir() {
                        let dir_name = path.file_name().and_then(|n| n.to_str()).unwrap_or_default();
                        if dir_name.starts_with('.') {
                            continue;
                        }
                        if !crate::asr::pack_weights_valid(&path) {
                            continue;
                        }
                        if let Ok(pack) = crate::hardware::inspect_model_directory(&path) {
                            let id = pack.model_id().to_string();
                            let is_active = id == active_id || dir_name == active_id;
                            let arch_str = pack.architecture().display_name().to_string();
                            let size_bytes: u64 = pack
                                .files()
                                .iter()
                                .filter_map(|f| std::fs::metadata(path.join(f)).ok().map(|m| m.len()))
                                .sum();

                            models_map.entry(id.clone()).or_insert_with(|| ModelInfo {
                                id,
                                name: dir_name.to_string(),
                                architecture: arch_str,
                                size_bytes,
                                is_active,
                            });
                        }
                    }
                }
            }
        }

        // If active model is missing from scan, ensure it appears in the output
        if !models_map.values().any(|m| m.is_active) {
            models_map.insert(
                active_id.clone(),
                ModelInfo {
                    id: active_id.clone(),
                    name: active_id.clone(),
                    architecture: model_arch_label(&active_id),
                    size_bytes: 0,
                    is_active: true,
                },
            );
        }

        let mut list: Vec<ModelInfo> = models_map.into_values().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(list)
    }

    /// Measure real decode latency (ms) and RTF on a 1.5s 16 kHz clip for an installed model (FR-MDL-4).
    pub fn benchmark(&self, model_id: &str) -> Result<(f64, f64), String> {
        let model_id_clean = if model_id.trim().is_empty() {
            self.active_engine()?
        } else {
            model_id.trim().to_string()
        };
        let dir = crate::asr::resolve_model_dir(&model_id_clean)
            .map_err(|e| format!("model '{model_id_clean}' not found: {e}"))?;
        if !crate::asr::pack_weights_valid(&dir) {
            return Err(format!("model '{model_id_clean}' has invalid or incomplete weights"));
        }

        let audio_secs = 1.5_f64;
        let audio_ms = audio_secs * 1000.0;
        // 1.5 seconds of quiet ambient 16 kHz audio for real CPU inference timing
        let sample_buf = vec![0.0_f32; (audio_secs * 16_000.0) as usize];
        let is_streaming =
            model_id_clean.contains("streaming") || dir.to_string_lossy().contains("streaming");

        let decode_ms = if is_streaming {
            let engine = crate::asr::load_streaming_backend(&model_id_clean)
                .map_err(|e| format!("benchmark load failed: {e}"))?;
            let t0 = Instant::now();
            let _ = engine
                .transcribe(&sample_buf, 16_000)
                .map_err(|e| format!("benchmark decode failed: {e}"))?;
            t0.elapsed().as_secs_f64() * 1000.0
        } else {
            // Reuse resident engine when benchmarking the active model
            let resident_matches = self
                .inner
                .asr
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|e| e.model_id() == model_id_clean))
                .unwrap_or(false);
            if resident_matches {
                let guard = self.inner.asr.lock().map_err(|e| format!("asr lock: {e}"))?;
                let engine = guard.as_ref().ok_or_else(|| "engine missing".to_string())?;
                let t0 = Instant::now();
                let _ = engine
                    .transcribe(&sample_buf, 16_000)
                    .map_err(|e| format!("benchmark decode failed: {e}"))?;
                t0.elapsed().as_secs_f64() * 1000.0
            } else {
                let engine = crate::asr::load_offline_backend(&model_id_clean)
                    .map_err(|e| format!("benchmark load failed: {e}"))?;
                let t0 = Instant::now();
                let _ = engine
                    .transcribe(&sample_buf, 16_000)
                    .map_err(|e| format!("benchmark decode failed: {e}"))?;
                t0.elapsed().as_secs_f64() * 1000.0
            }
        };

        let rtf = decode_ms / audio_ms;
        let active_now = self.active_engine().unwrap_or_default();
        if active_now == model_id_clean {
            let arch = model_arch_label(&model_id_clean);
            self.record_telemetry_sample(&model_id_clean, decode_ms, audio_ms, &arch);
        }
        Ok((decode_ms, rtf))
    }

    /// Session mode for the next utterance. An in-progress `utterance_mode` stays
    /// as copied at listen start. Does not rewrite `config.toml`.
    pub fn set_mode(&self, mode: &str) -> Result<(), String> {
        let mode = mode.trim();
        if !matches!(mode, "plain" | "clean" | "email" | "bullet" | "code" | "selection") {
            return Err(format!("unknown mode: {mode}"));
        }
        let mut st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        st.mode = mode.to_string();
        st.manual_mode_override = true;
        Ok(())
    }

    /// Cache the focused app id and switch mode to matching profile (FR-CTX-2).
    /// Empty string clears it (`None`).
    pub fn report_focus(&self, app_id: &str) -> Result<(), String> {
        let mut focus_changed_while_listening = false;
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            let norm = normalize_app_id(app_id);
            if norm != st.focused_app {
                if st.dbus_state == SessionState::LISTENING {
                    focus_changed_while_listening = true;
                }
                st.manual_mode_override = false;
                if let Some(app) = norm.as_deref() {
                    if let Some(prof) = self.inner.config.find_profile(app) {
                        st.mode = prof.mode.clone();
                    } else {
                        st.mode = self.inner.config.general.active_mode.clone();
                    }
                } else {
                    st.mode = self.inner.config.general.active_mode.clone();
                }
                st.focused_app = norm;
            }
        }
        let terminal = self.focused_is_terminal();
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            ibus.set_terminal(terminal);
        }
        if focus_changed_while_listening {
            self.inner
                .stream_reset_requested
                .store(true, Ordering::SeqCst);
            if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                ledger.on_focus_changed();
            }
        }
        Ok(())
    }

    /// Register a future post-stop transcript extension on the daemon registry.
    pub fn register_extension(&self, ext: Arc<dyn crate::extensions::TranscriptExtension>) {
        self.inner.extensions.register(ext);
    }

    /// Select (or clear) the active post-stop transcript extension ID.
    pub fn set_active_extension(&self, id: Option<String>) {
        if let Ok(mut g) = self.inner.active_extension.lock() {
            *g = id.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
        }
    }

    pub fn active_extension(&self) -> Option<String> {
        self.inner
            .active_extension
            .lock()
            .ok()
            .and_then(|g| g.clone())
    }

    /// Start background consumer for real IBus D-Bus events (FocusIn/Out, PhysicalKey).
    pub fn start_ibus_event_loop(&self) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        self.inner.ibus_bridge.set_event_sender(tx);
        let handle = self.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    crate::ibus::IbusHostEvent::FocusOut => {
                        if handle.is_listening() {
                            handle
                                .inner
                                .stream_reset_requested
                                .store(true, Ordering::SeqCst);
                            if let Ok(mut ledger) = handle.inner.commit_ledger.lock() {
                                ledger.on_focus_changed();
                            }
                        }
                    }
                    crate::ibus::IbusHostEvent::PhysicalKey { action, .. } => match action {
                        crate::ibus::PhysicalKeyAction::CommittedPreeditAndPassThrough {
                            committed_text,
                        } => {
                            if let Err(err) = handle.on_dwell_expired(None) {
                                warn!(error = %err, "dwell end on ibus physical key failed");
                            }
                            if let Ok(mut st) = handle.inner.state.lock() {
                                st.clausal_commits.push(committed_text.clone());
                            }
                            if let Ok(mut ledger) = handle.inner.commit_ledger.lock() {
                                ledger.record_clause(&committed_text);
                                ledger.record_live_emit(
                                    &committed_text,
                                    LiveChannel::IbusCommitted,
                                );
                                ledger.on_physical_key_dirty();
                            }
                            handle
                                .inner
                                .stream_reset_requested
                                .store(true, Ordering::SeqCst);
                        }
                        crate::ibus::PhysicalKeyAction::PassThrough => {
                            if handle.is_listening() {
                                if let Ok(mut ledger) = handle.inner.commit_ledger.lock() {
                                    ledger.on_physical_key_dirty();
                                }
                            }
                        }
                        crate::ibus::PhysicalKeyAction::WordRewind { .. }
                        | crate::ibus::PhysicalKeyAction::DiscardedPreedit => {}
                    },
                    crate::ibus::IbusHostEvent::FocusIn
                    | crate::ibus::IbusHostEvent::Capabilities(_)
                    | crate::ibus::IbusHostEvent::SurroundingText { .. } => {}
                }
            }
        });
    }

    fn live_preedit_supported(&self) -> bool {
        self.inner.ibus_bridge.is_focused_with_preedit()
    }

    fn session_rewrites_full_utterance(&self) -> bool {
        let ext_id = self.active_extension();
        self.inner
            .extensions
            .rewrites_full_session(ext_id.as_deref())
    }

    async fn emit_live_preedit(&self, text: &str) {
        let len_bytes = text.len() as u32;
        let visible = !text.is_empty();
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            if visible {
                ibus.update_preedit(text, len_bytes, true);
            } else {
                ibus.hide_preedit();
            }
        }
        if self.live_preedit_supported() {
            let char_len = text.chars().count() as u32;
            match self
                .inner
                .ibus_bridge
                .emit_preedit(text, char_len, visible)
                .await
            {
                Ok(true) => {
                    if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                        ledger.record_preedit_held(visible);
                    }
                }
                Ok(false) => {}
                Err(err) => warn!(error = %err, "IBus emit_preedit failed"),
            }
        }
    }

    async fn emit_live_typing(&self, text: &str) {
        if text.is_empty() {
            return;
        }
        let terminal = self.focused_is_terminal();
        let outcome = {
            let mut guard = self.inner.typing_session.lock().await;
            let session = guard.get_or_insert_with(StreamingTypingSession::new);
            session.emit_text(text, terminal).await
        };
        if matches!(outcome, InsertOutcome::Inserted) {
            if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                ledger.record_live_emit(text, LiveChannel::LibeiDirect);
            }
        }
    }

    async fn finish_typing_session(&self) {
        let session = {
            let mut guard = self.inner.typing_session.lock().await;
            guard.take()
        };
        if let Some(sess) = session {
            sess.finish().await;
        }
    }

    /// Delegates physical key press handling to the native IBus engine state (ADR-0002).
    pub fn handle_physical_key(
        &self,
        keyval: u32,
        keycode: u32,
        state: u32,
    ) -> crate::ibus::PhysicalKeyAction {
        // Pre-edit commit replaces active_dwell; resolve the prior window first.
        let may_commit_preedit = {
            let eng = self.ibus_engine_state();
            eng.is_preedit_active()
                && (crate::ibus::is_printable_key(keyval)
                    || keyval == crate::ibus::KEYVAL_RETURN
                    || keyval == crate::ibus::KEYVAL_ENTER)
        };
        if may_commit_preedit {
            if let Err(err) = self.on_dwell_expired(None) {
                warn!(error = %err, "prior dwell end before preedit commit failed");
            }
        }
        if let Ok(mut engine) = self.inner.ibus_engine.lock() {
            let action = engine.handle_physical_key(keyval, keycode, state);
            let new_dwell_id = match &action {
                crate::ibus::PhysicalKeyAction::CommittedPreeditAndPassThrough {
                    ref committed_text,
                } => {
                    if let Ok(mut st) = self.inner.state.lock() {
                        st.clausal_commits.push(committed_text.clone());
                    }
                    self.inner
                        .stream_reset_requested
                        .store(true, Ordering::SeqCst);
                    engine.active_dwell.as_ref().map(|d| d.id)
                }
                crate::ibus::PhysicalKeyAction::WordRewind {
                    ref remaining_preedit,
                } => {
                    let _ = remaining_preedit;
                    // Do not reset the stream on word rewind; the remaining pre-edit words in ibus_engine
                    // are preserved (ADR-0007).
                    None
                }
                _ => None,
            };
            drop(engine);
            if let Some(id) = new_dwell_id {
                self.schedule_dwell_expiry(id);
            }
            action
        } else {
            crate::ibus::PhysicalKeyAction::PassThrough
        }
    }

    /// Access snapshot of current IBus engine state.
    pub fn ibus_engine_state(&self) -> crate::ibus::IbusEngineState {
        self.inner
            .ibus_engine
            .lock()
            .map(|e| e.clone())
            .unwrap_or_default()
    }

    /// Live IBus D-Bus bridge handle.
    pub fn ibus_bridge(&self) -> crate::ibus::IbusBridgeHandle {
        self.inner.ibus_bridge.clone()
    }

    /// Set surrounding text context on the active IBus engine (ADR-0004).
    #[allow(dead_code)]
    pub fn set_ibus_surrounding_text(&self, text: &str, cursor_pos: u32, anchor_pos: u32) {
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            ibus.set_surrounding_text(text, cursor_pos, anchor_pos);
        }
    }

    /// Access copy of accumulated clausal commits for the active/latest session.
    pub fn clausal_commits(&self) -> Vec<String> {
        self.inner
            .state
            .lock()
            .map(|st| st.clausal_commits.clone())
            .unwrap_or_default()
    }

    /// If `clause_raw` (after noise-phantom stripping) is a standalone spoken punctuation command
    /// such as `"Question mark."` and a prior clause exists in this session, attach the mark onto the
    /// prior clause instead of emitting a stray punctuated fragment.
    /// Returns `Some((popped_prior_punct, mark))` when attached.
    fn try_attach_cross_pause_punctuation(&self, clause_raw: &str) -> Option<(bool, &'static str)> {
        let stripped = asr::strip_trailing_noise_phantoms(clause_raw);
        let mark = crate::text::extract_standalone_punctuation(&stripped)?;
        let popped = {
            let mut st = self.inner.state.lock().ok()?;
            let last = st.clausal_commits.last_mut()?;
            let trimmed = last.trim_end().to_string();
            *last = trimmed;
            let had_punct = last
                .chars()
                .last()
                .is_some_and(|c| matches!(c, '.' | ',' | '?' | '!' | ';' | ':'));
            if had_punct {
                last.pop();
            }
            last.push_str(mark);
            had_punct
        };
        if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
            ledger.attach_trailing_punctuation_to_last_clause(mark);
        }
        Some((popped, mark))
    }

    /// Clean and record a finalized clause in session ledger without re-emitting already-typed text.
    fn record_cleaned_clause(&self, clause_raw: &str) -> Option<(String, bool)> {
        let mode = self
            .inner
            .state
            .lock()
            .ok()
            .map(|st| st.utterance_mode.clone())
            .unwrap_or_else(|| "plain".into());
        let cleanup_res = self.accepted_transcript(clause_raw, &mode)?;
        let raw_clean = cleanup_res.text.trim().to_string();
        if raw_clean.is_empty() {
            return None;
        }
        let has_prior = self
            .inner
            .state
            .lock()
            .map(|st| !st.clausal_commits.is_empty())
            .unwrap_or(false);
        if let Ok(mut st) = self.inner.state.lock() {
            st.clausal_commits.push(raw_clean.clone());
        }
        if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
            ledger.record_clause(&raw_clean);
        }
        Some((raw_clean, has_prior))
    }

    /// Clausal pause auto-commit: cleans clause, commits via IBus or persistent libei inserter (ADR-0004).
    pub async fn commit_clause(&self, clause_raw: &str) -> Option<String> {
        if let Some((popped, mark)) = self.try_attach_cross_pause_punctuation(clause_raw) {
            if self.live_preedit_supported() {
                let preedit_held = self
                    .inner
                    .commit_ledger
                    .lock()
                    .map(|l| l.ibus_preedit_held())
                    .unwrap_or(false);
                if preedit_held {
                    let full_draft = self.clausal_commits().join(" ");
                    self.emit_live_preedit(&full_draft).await;
                }
            } else {
                let replaceable = self
                    .inner
                    .commit_ledger
                    .lock()
                    .ok()
                    .and_then(|l| l.replaceable_char_count());
                if replaceable.is_some() {
                    let bs = if popped { 1 } else { 0 };
                    let terminal = self.focused_is_terminal();
                    let outcome = {
                        let mut guard = self.inner.typing_session.lock().await;
                        let session = guard.get_or_insert_with(StreamingTypingSession::new);
                        session.replace_span(bs, mark, terminal).await
                    };
                    if matches!(outcome, InsertOutcome::Inserted) {
                        if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                            ledger.record_live_replace(bs, mark);
                        }
                    }
                }
            }
            return Some(mark.to_string());
        }

        let (raw_clean, has_prior) = self.record_cleaned_clause(clause_raw)?;
        let for_insert = if has_prior {
            format!(" {raw_clean}")
        } else {
            raw_clean.clone()
        };

        if self.live_preedit_supported() && self.session_rewrites_full_utterance() {
            let full_draft = self.clausal_commits().join(" ");
            self.emit_live_preedit(&full_draft).await;
            return Some(raw_clean);
        }

        // End prior dwell (learn or accept) before CommitText replaces it.
        if let Err(err) = self.on_dwell_expired(None) {
            warn!(error = %err, "prior dwell end before commit_clause failed");
        }
        let (committed, dwell_id) = if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            let committed = ibus.commit_text(&for_insert);
            let dwell_id = ibus.active_dwell.as_ref().map(|d| d.id);
            (committed, dwell_id)
        } else {
            (for_insert.clone(), None)
        };
        if let Some(id) = dwell_id {
            self.schedule_dwell_expiry(id);
        }

        if self.live_preedit_supported() {
            match self.inner.ibus_bridge.emit_commit(&committed).await {
                Ok(true) => {
                    if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                        ledger.record_live_emit(&committed, LiveChannel::IbusCommitted);
                    }
                    return Some(raw_clean);
                }
                Ok(false) => {}
                Err(err) => warn!(error = %err, "IBus emit_commit failed; falling back to libei"),
            }
        }

        self.emit_live_typing(&committed).await;
        Some(raw_clean)
    }

    /// Sample index where the current uncommitted clause begins.
    pub fn clause_start_sample(&self) -> usize {
        self.inner
            .state
            .lock()
            .map(|st| st.clause_start_sample)
            .unwrap_or(0)
    }

    /// Default 350ms; prefers typed `VoiceProfile` tempo scaling, else JSON ms override.
    pub fn clausal_pause_threshold(&self) -> Duration {
        let path = self.voice_profile_file_path();
        if path.is_file() {
            let profile = audio::load_voice_profile(&path);
            if let Some(ms) = Self::read_voice_profile_pause_ms_at(&path) {
                return Duration::from_millis(asr::resolve_clausal_pause_ms(Some(ms)));
            }
            return audio::clausal_pause_threshold(&profile);
        }
        Duration::from_millis(asr::resolve_clausal_pause_ms(None))
    }

    fn voice_profile_file_path(&self) -> PathBuf {
        self.inner
            .audio_dir
            .parent()
            .unwrap_or(self.inner.audio_dir.as_path())
            .join("voice_profile.json")
    }

    fn read_voice_profile_pause_ms_at(path: &Path) -> Option<u64> {
        let raw = std::fs::read_to_string(path).ok()?;
        let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
        v.get("clausal_pause_ms")
            .and_then(|x| x.as_u64())
            .or_else(|| v.get("clausal_pause_threshold_ms").and_then(|x| x.as_u64()))
            .or_else(|| v.get("pause_ms").and_then(|x| x.as_u64()))
    }

    fn has_tier2_path(&self) -> bool {
        if self
            .inner
            .tier2_override
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
        {
            return true;
        }
        if self.inner.config.audio.delivery_mode == DictationDeliveryMode::BatchOnStop {
            return false;
        }
        self.inner
            .two_tier
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false)
    }

    /// Install injectable Tier-2 decoder (tests/CI without loading 0.6B).
    pub fn set_tier2_override(&self, f: Tier2ClauseFn) {
        if let Ok(mut g) = self.inner.tier2_override.lock() {
            *g = Some(f);
        }
    }

    /// Tier-2 PCM clause commit: never uses Tier-1 hypothesis as final text (FR-ASR-7).
    /// Advances `clause_start_sample` to `next_cursor` after a successful commit.
    ///
    /// Pump callers must pass `require_listening = true` so an in-flight commit aborts once
    /// `begin_stop` has moved the session to PROCESSING (avoids duplicate clause text).
    pub async fn commit_clause_audio(
        &self,
        clause_samples: &[f32],
        next_cursor: usize,
        _tier1_hypothesis: &str,
    ) -> Option<String> {
        self.commit_clause_audio_gated(clause_samples, next_cursor, true, true)
            .await
    }

    async fn commit_clause_audio_gated(
        &self,
        clause_samples: &[f32],
        next_cursor: usize,
        require_listening: bool,
        emit_to_cursor: bool,
    ) -> Option<String> {
        self.commit_clause_audio_with_overlap(
            clause_samples,
            next_cursor,
            require_listening,
            emit_to_cursor,
            None,
        )
        .await
    }

    async fn commit_clause_audio_with_overlap(
        &self,
        clause_samples: &[f32],
        next_cursor: usize,
        require_listening: bool,
        emit_to_cursor: bool,
        prior_overlap_tail: Option<&str>,
    ) -> Option<String> {
        if clause_samples.is_empty() {
            return None;
        }
        if require_listening && !self.is_listening() {
            return None;
        }
        let has_override = self
            .inner
            .tier2_override
            .lock()
            .map(|g| g.is_some())
            .unwrap_or(false);
        let gated_pcm: Vec<f32> = if has_override {
            audio::trim_silence(clause_samples, audio::TARGET_SAMPLE_RATE).unwrap_or_default()
        } else {
            self.inner
                .vad
                .extract_speech_pcm(clause_samples)
                .unwrap_or_default()
        };
        if gated_pcm.is_empty() {
            if let Ok(mut st) = self.inner.state.lock() {
                st.clause_start_sample = st.clause_start_sample.max(next_cursor);
            }
            if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
                ibus.hide_preedit();
            }
            return None;
        }
        let raw_text = self
            .transcribe_clause_pcm(gated_pcm)
            .await
            .ok()?;
        let text = match prior_overlap_tail {
            Some(prev) => merge_overlap_words(prev, &raw_text),
            None => raw_text,
        };
        // Re-check after await: stop may have flipped LISTENING → PROCESSING mid-decode.
        if require_listening && !self.is_listening() {
            return None;
        }
        if text.trim().is_empty() {
            if let Ok(mut st) = self.inner.state.lock() {
                st.clause_start_sample = st.clause_start_sample.max(next_cursor);
            }
            return None;
        }
        let committed = if emit_to_cursor {
            self.commit_clause(&text).await?
        } else if let Some((_, mark)) = self.try_attach_cross_pause_punctuation(&text) {
            mark.to_string()
        } else {
            self.record_cleaned_clause(&text).map(|(c, _)| c)?
        };
        if let Ok(mut st) = self.inner.state.lock() {
            st.clause_start_sample = next_cursor;
        }
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            ibus.hide_preedit();
        }
        Some(committed)
    }

    /// Pump-facing clausal path (FR-ASR-7): gate on silence ≥ pause threshold, then Tier-2 PCM commit.
    ///
    /// Returns `Some(text)` only on success — caller may reset stream/hypothesis.
    /// Returns `None` when threshold not met, Tier-2 missing/failed, empty inputs, or no longer LISTENING.
    pub async fn try_pump_clausal_tier2_commit(
        &self,
        silence_dur: Duration,
        clause_pcm: &[f32],
        next_cursor: usize,
        tier1_hypothesis: &str,
    ) -> Option<String> {
        self.try_pump_clausal_tier2_commit_with_emit(
            silence_dur,
            clause_pcm,
            next_cursor,
            tier1_hypothesis,
            true,
        )
        .await
    }

    async fn try_pump_clausal_tier2_commit_with_emit(
        &self,
        silence_dur: Duration,
        clause_pcm: &[f32],
        next_cursor: usize,
        tier1_hypothesis: &str,
        emit_to_cursor: bool,
    ) -> Option<String> {
        if !self.is_listening() {
            return None;
        }
        if silence_dur < self.clausal_pause_threshold() {
            return None;
        }
        if tier1_hypothesis.trim().is_empty() || clause_pcm.is_empty() {
            return None;
        }
        if !self.has_tier2_path() {
            return None;
        }
        if !self.is_listening() {
            return None;
        }
        self.commit_clause_audio_gated(clause_pcm, next_cursor, true, emit_to_cursor)
            .await
    }

    /// ADR-0009 soft ceiling applies only when Tier-2 is absent (no sample-aligned sentence cut).
    pub(crate) fn soft_ceiling_uses_tier1_text(has_tier2: bool) -> bool {
        !has_tier2
    }

    async fn transcribe_clause_pcm(&self, samples: Vec<f32>) -> anyhow::Result<String> {
        if let Ok(guard) = self.inner.tier2_override.lock() {
            if let Some(f) = guard.as_ref() {
                return f(&samples);
            }
        }
        // Snapshot trie hotwords + Tier-2 engine under lock, decode off-thread.
        let job = self
            .inner
            .two_tier
            .lock()
            .ok()
            .and_then(|g| g.as_ref().map(|tt| tt.clause_decode_job()));
        let Some(job) = job else {
            anyhow::bail!("no Tier-2 clause decoder available");
        };
        let audio_ms = (samples.len() as f64 / audio::TARGET_SAMPLE_RATE as f64) * 1000.0;
        let t0 = Instant::now();
        let text = tokio::task::spawn_blocking(move || job.run(&samples))
            .await
            .map_err(|e| anyhow::anyhow!("tier2 join: {e}"))??;
        let decode_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let active_id = self.active_engine().unwrap_or_else(|_| crate::asr::DEFAULT_TIER2_ASR_ID.to_string());
        self.record_telemetry_sample(&active_id, decode_ms, audio_ms, "");
        // Post-hoc user n-gram pass (single-hypothesis limit; see rescore_hypothesis_best_effort).
        let rescored = self
            .with_store(|store| {
                asr::rescore_hypothesis_best_effort(store, &text).map_err(|e| e.to_string())
            })
            .unwrap_or(text);
        Ok(rescored)
    }

    pub fn is_listening(&self) -> bool {
        self.inner
            .state
            .lock()
            .map(|s| s.dbus_state == SessionState::LISTENING)
            .unwrap_or(false)
    }

    /// True while a file transcription has not finished. Dictate start must refuse.
    pub fn transcribing(&self) -> bool {
        self.inner.transcribing.load(Ordering::SeqCst)
    }

    pub fn request_start(&self, mode: Option<String>) {
        self.spawn_listen(mode, ListenTrigger::Open);
    }

    /// Feed audio stream in idle for wake word detection (FR-ACT-6).
    ///
    /// If wake word detection is disabled or the session is not idle, returns `None`.
    /// When the configured wake phrase is spotted in idle audio:
    /// - Logs `wake word detected, starting dictation hands-free`
    /// - Automatically starts dictation session in current mode
    /// - Returns `Some(WakeWordDetection)`
    pub fn feed_idle_pcm(
        &self,
        samples: &[f32],
        sample_rate: u32,
    ) -> Option<WakeWordDetection> {
        if !self.inner.config.activation.wake_word_enabled {
            return None;
        }

        let mode = {
            let st = self.inner.state.lock().ok()?;
            if st.dbus_state != SessionState::IDLE {
                return None;
            }
            st.mode.clone()
        };

        let mut spotter_guard = self.inner.wake_spotter.lock().ok()?;
        let spotter = spotter_guard.as_mut()?;
        let detection = spotter.process_pcm(samples, sample_rate)?;

        trace!("wake word detected, starting dictation hands-free");
        info!(
            phrase = %detection.phrase,
            confidence = format!("{:.3}", detection.confidence),
            "wake word detected, starting dictation hands-free"
        );

        self.request_start(Some(mode));

        Some(detection)
    }

    /// Process audio stream in idle for wake word spotting (alias for `feed_idle_pcm`).
    #[allow(dead_code)]
    pub fn process_idle_audio(
        &self,
        samples: &[f32],
        sample_rate: u32,
    ) -> Option<WakeWordDetection> {
        self.feed_idle_pcm(samples, sample_rate)
    }

    /// Check if wake word engine is enabled in this pipeline.
    #[allow(dead_code)]
    pub fn is_wake_word_enabled(&self) -> bool {
        self.inner.config.activation.wake_word_enabled
    }

    /// Spawn continuous microphone capture tap in idle when wake word is enabled (FR-AUD-1, FR-ACT-6).
    #[allow(dead_code)]
    pub fn spawn_idle_audio_tap(&self) -> Option<tokio::task::JoinHandle<()>> {
        if !self.inner.config.activation.wake_word_enabled {
            return None;
        }
        let handle = self.clone();
        Some(tokio::spawn(async move {
            handle.run_idle_audio_tap().await;
        }))
    }

    #[allow(dead_code)]
    async fn run_idle_audio_tap(&self) {
        let mut tick = tokio::time::interval(Duration::from_millis(100));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let mut active_capture: Option<CaptureHandle> = None;
        let mut scanned = 0;

        loop {
            tick.tick().await;

            let is_idle = self
                .inner
                .state
                .lock()
                .map(|st| st.dbus_state == SessionState::IDLE)
                .unwrap_or(false);

            if !is_idle {
                if active_capture.is_some() {
                    active_capture.take();
                    scanned = 0;
                }
                continue;
            }

            // In idle: ensure capture is running
            if active_capture.is_none() {
                match CaptureHandle::start(&self.inner.config.audio.input_target) {
                    Ok(cap) => {
                        active_capture = Some(cap);
                        scanned = 0;
                    }
                    Err(err) => {
                        warn!(error = %err, "idle audio tap failed to start capture");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue;
                    }
                }
            }

            if let Some(ref capture) = active_capture {
                let (new_samples, new_scanned) = capture.copy_from(scanned);
                scanned = new_scanned;
                if !new_samples.is_empty()
                    && self
                        .feed_idle_pcm(&new_samples, audio::TARGET_SAMPLE_RATE as u32)
                        .is_some()
                {
                    // Wake word detected; release idle capture handle so begin_listen can capture.
                    active_capture.take();
                    scanned = 0;
                }
            }
        }
    }

    /// Undo-last shortcut. One press deletes; release is not a second action.
    pub fn request_undo_last(&self) {
        let handle = self.clone();
        tokio::spawn(async move {
            if let Err(err) = handle.undo_last().await {
                warn!(error = %err, "undo last failed");
                handle.set_outcome_detail("Couldn't undo");
                handle.signal_hud(HudOutcome::Error).await;
                handle.schedule_idle_after(Duration::from_millis(800));
            }
        });
    }

    /// Paste-last shortcut. One press pastes; release is not a second action.
    pub fn request_paste_last(&self) {
        let handle = self.clone();
        tokio::spawn(async move {
            if let Err(err) = handle.paste_last().await {
                warn!(error = %err, "paste last failed");
                handle.set_state(SessionState::ERROR).await;
                handle.schedule_idle_after(Duration::from_millis(800));
            }
        });
    }

    /// Hotkey press. Silence stop stays off until the release is a tap (or this was a HUD/open start).
    pub fn request_hotkey_press(&self) {
        let epoch = self.inner.state.lock().map(|st| st.hold_epoch).unwrap_or(0);
        self.spawn_listen(None, ListenTrigger::Hotkey { epoch });
    }

    /// Dictate key released before the hold threshold. Listening continues; silence stop may run.
    pub fn note_tap_release(&self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.awaiting_hold_release = false;
            st.hold_epoch = st.hold_epoch.wrapping_add(1);
        }
    }

    fn spawn_listen(&self, mode: Option<String>, trigger: ListenTrigger) {
        let handle = self.clone();
        tokio::spawn(async move {
            if let Err(err) = handle.begin_listen(mode, trigger).await {
                handle.clear_hold_gate();
                warn!(error = %err, "begin_listen failed");
                handle.set_state(SessionState::ERROR).await;
                handle.schedule_idle_after(Duration::from_millis(800));
            }
        });
    }

    pub fn request_stop(&self) {
        let handle = self.clone();
        tokio::spawn(async move {
            if let Err(err) = handle.begin_stop().await {
                warn!(error = %err, "begin_stop failed");
                handle.set_state(SessionState::ERROR).await;
                handle.schedule_idle_after(Duration::from_millis(800));
            }
        });
    }

    /// Explicit Stop & Insert for streaming dictation.
    pub fn request_stop_and_insert(&self) {
        self.request_stop();
    }

    pub fn request_cancel(&self) {
        let handle = self.clone();
        tokio::spawn(async move {
            handle.cancel_listen().await;
        });
    }

    /// Discard current streaming dictation without inserting or saving to history.
    pub fn request_discard(&self) {
        self.request_cancel();
    }

    pub fn request_toggle(&self, mode: Option<String>) {
        if self.is_listening() {
            self.request_stop();
        } else {
            self.request_start(mode);
        }
    }

    /// Selection command mode (FR-INS-6). Captures primary selection and listens for instruction.
    pub fn request_selection_command(&self) {
        let selection = insert::read_primary_selection();
        match selection {
            None => {
                self.set_outcome_detail("No text selected");
                let handle = self.clone();
                tokio::spawn(async move {
                    handle.signal_hud(HudOutcome::Error).await;
                    handle.schedule_idle_after(Duration::from_millis(800));
                });
            }
            Some(text) => {
                if let Ok(mut st) = self.inner.state.lock() {
                    st.selection_context = Some(text);
                }
                self.spawn_listen(Some("selection".to_string()), ListenTrigger::Open);
            }
        }
    }

    async fn begin_listen(
        &self,
        mode: Option<String>,
        trigger: ListenTrigger,
    ) -> Result<(), String> {
        if self.inner.transcribing.load(Ordering::SeqCst) {
            return Err("transcription in progress".into());
        }
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            if st.dbus_state == SessionState::LISTENING || st.dbus_state == SessionState::PROCESSING
            {
                return Ok(());
            }
            st.clausal_commits.clear();
            st.clause_start_sample = 0;
            st.latest_partial.clear();
            if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
                ledger.reset();
            }
            if let Ok(mut ag) = self.inner.agreement.lock() {
                ag.reset_session();
            }
            if let Some(m) = mode {
                if !m.is_empty() {
                    if m == "selection" {
                        st.utterance_mode = m;
                    } else {
                        st.mode = m;
                        st.utterance_mode = st.mode.clone();
                    }
                }
            } else {
                st.utterance_mode = st.mode.clone();
            }
            st.cancel.store(false, Ordering::SeqCst);
            self.inner.stream_reset_requested.store(false, Ordering::SeqCst);
            snapshot_focus_at_start(&mut st);
        }

        if let Ok(mut g) = self.inner.wake_spotter.lock() {
            if let Some(spotter) = g.as_mut() {
                spotter.reset();
            }
        }

        audio::play_cue("start", self.inner.config.audio.sounds_enabled);

        let capture = CaptureHandle::start_with_denoise(
            &self.inner.config.audio.input_target,
            self.inner.config.audio.noise_suppression,
        )
        .map_err(|e| e.to_string())?;
        let rms_bits = capture.rms_bits.clone();

        let listen_gen = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            st.capture = Some(capture);
            st.listen_started = Some(Instant::now());
            st.listen_generation = st.listen_generation.wrapping_add(1);
            st.awaiting_hold_release = hold_flag_for_listen(&trigger, st.hold_epoch);
            st.dbus_state = SessionState::LISTENING.to_string();
            st.listen_generation
        };

        self.emit_state(SessionState::LISTENING).await;
        // Harvest before pumps so ArcSwap + stream trie include screen terms (FR-CTX-3/4).
        self.apply_dictate_harvest().await;
        self.spawn_level_pump(rms_bits);
        self.spawn_streaming_pump(listen_gen);
        self.spawn_max_duration_timer(listen_gen);
        self.spawn_silence_timer(listen_gen);
        info!("listening");
        Ok(())
    }

    /// On-dictate harvest → rebuild bias trie with screen terms at SCREEN_CONTEXT_BOOST.
    ///
    /// Soft-fails (empty terms) when harvest is disabled or AT-SPI is absent. Public so
    /// integration tests can exercise the seam without starting audio capture.
    /// Context harvest toggle/dirs prefer on-disk `config.toml` (live Privacy) over the
    /// in-memory snapshot taken at daemon start.
    pub async fn apply_dictate_harvest(&self) {
        let surrounding = self
            .inner
            .ibus_engine
            .lock()
            .ok()
            .map(|e| e.surrounding_text.clone())
            .unwrap_or_default();

        let dict_set: HashSet<String> = self
            .inner
            .config
            .vocabulary
            .iter()
            .map(|r| r.written.to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();

        let ctx = effective_context_config(&self.inner.config);
        let snap = context::harvest_on_dictate(&ctx, &dict_set, &surrounding).await;

        // Union already capped in harvest_on_dictate (≤ HARVEST_MAX_TOKENS).
        let screen = snap.screen_terms;

        let title = context::tokens_from_window_title(&snap.window_name, &dict_set);

        if let Some(err) = snap.error.as_deref() {
            debug!(error = %err, "dictate harvest soft-fail");
        }

        if let Ok(mut st) = self.inner.state.lock() {
            st.harvest_screen_terms = screen.clone();
            st.harvest_title_terms = title.clone();
        }

        if let Err(err) = hot_swap_context_trie(self, &screen, &title) {
            warn!(error = %err, "dictate harvest trie hot-swap failed");
        }
    }

    /// Latest harvest screen/title terms retained for pump rebuilds and dwell hot-swaps.
    pub fn harvest_terms(&self) -> (Vec<String>, Vec<String>) {
        self.inner
            .state
            .lock()
            .map(|st| (st.harvest_screen_terms.clone(), st.harvest_title_terms.clone()))
            .unwrap_or_default()
    }

    /// Hard max recording length (FR-AUD-3). `0` disables this cap only.
    fn spawn_max_duration_timer(&self, listen_gen: u64) {
        let Some(limit) = configured_timeout(self.inner.config.audio.max_duration_secs) else {
            return;
        };
        let handle = self.clone();
        tokio::spawn(async move {
            tokio::time::sleep(limit).await;
            let still_this_listen = handle
                .inner
                .state
                .lock()
                .map(|s| {
                    s.dbus_state == SessionState::LISTENING && s.listen_generation == listen_gen
                })
                .unwrap_or(false);
            if still_this_listen {
                info!(
                    max_secs = limit.as_secs(),
                    "max_duration_secs reached; auto-stop"
                );
                handle.request_stop();
            }
        });
    }

    /// Tap-mode and HUD silence auto-stop (FR-AUD-3). Hold does not stop.
    /// In continuous mode, applies unattended_silence_secs as a safety failsafe.
    /// `0` disables this timer only.
    fn spawn_silence_timer(&self, listen_gen: u64) {
        let continuous = self.inner.config.audio.continuous_mode;
        let secs = if continuous {
            self.inner.config.audio.unattended_silence_secs
        } else {
            self.inner.config.audio.auto_stop_silence_secs
        };
        let Some(limit) = configured_timeout(secs) else {
            return;
        };
        let grace_limit = if continuous {
            None
        } else {
            Some(INCOMPLETE_CLAUSE_SILENCE_GRACE)
        };
        let handle = self.clone();
        tokio::spawn(async move {
            let mut watch = SilenceWatch::with_grace(Some(limit), Instant::now(), grace_limit);
            let mut tick = tokio::time::interval(Duration::from_millis(50));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tick.tick().await;
                let Some(poll) = handle.silence_poll(listen_gen, watch.scanned) else {
                    break;
                };
                watch.scanned = poll.end;
                if watch.observe_with_partial(
                    Instant::now(),
                    &poll.fresh,
                    audio::TARGET_SAMPLE_RATE,
                    poll.awaiting_hold,
                    &poll.latest_partial,
                ) {
                    info!(
                        silence_secs = limit.as_secs(),
                        continuous,
                        "silence threshold reached; auto-stop"
                    );
                    handle.request_stop();
                    break;
                }
            }
        });
    }

    fn silence_poll(&self, listen_gen: u64, scanned: usize) -> Option<SilencePoll> {
        let st = self.inner.state.lock().ok()?;
        if st.dbus_state != SessionState::LISTENING || st.listen_generation != listen_gen {
            return None;
        }
        let (fresh, end) = match st.capture.as_ref() {
            Some(capture) => capture.copy_from(scanned),
            None => (Vec::new(), scanned),
        };
        Some(SilencePoll {
            fresh,
            end,
            awaiting_hold: st.awaiting_hold_release,
            latest_partial: st.latest_partial.clone(),
        })
    }

    fn set_latest_partial(&self, partial: &str) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.latest_partial.clear();
            st.latest_partial.push_str(partial);
        }
    }

    fn clear_hold_gate(&self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.awaiting_hold_release = false;
        }
    }

    fn spawn_level_pump(&self, rms_bits: Arc<std::sync::atomic::AtomicU32>) {
        let handle = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(33));
            loop {
                tick.tick().await;
                if !handle.is_listening() {
                    break;
                }
                let rms = f32::from_bits(rms_bits.load(Ordering::Relaxed)) as f64;
                handle.emit_level(rms).await;
            }
        });
    }

    /// Rebuild unified context trie (store CSI + config vocab/profile + harvest) for the stream pump.
    fn rebuild_stream_context_trie(
        &self,
        focused_app: Option<&str>,
        screen_terms: &[String],
        title_terms: &[String],
    ) -> Option<Arc<crate::asr::ContextBiasingTrie>> {
        match self.with_store(|store| {
            Ok(asr::rebuild_context_trie(
                store,
                &self.inner.config,
                focused_app,
                screen_terms,
                title_terms,
            ))
        }) {
            Ok(trie) => Some(Arc::new(trie)),
            Err(err) => {
                warn!(error = %err, "store lock failed; falling back to config/harvest trie");
                Some(Arc::new(asr::rebuild_context_trie_without_store(
                    &self.inner.config,
                    focused_app,
                    screen_terms,
                    title_terms,
                )))
            }
        }
    }

    fn create_online_stream(&self) -> Option<Box<dyn StreamingSession>> {
        if let Ok(tt) = self.inner.two_tier.lock() {
            if let Some(engine) = tt.as_ref() {
                return engine.tier1.create_session().ok();
            }
        }
        let asr_guard = self.inner.online_asr.lock().ok()?;
        asr_guard.as_ref()?.create_session().ok()
    }

    fn set_online_context_trie(&self, trie: Arc<crate::asr::ContextBiasingTrie>) {
        if let Ok(tt) = self.inner.two_tier.lock() {
            if let Some(engine) = tt.as_ref() {
                engine.store_trie(Arc::clone(&trie));
                engine.tier1.set_context_trie(Arc::clone(&trie));
                return;
            }
        }
        if let Ok(asr_guard) = self.inner.online_asr.lock() {
            if let Some(engine) = asr_guard.as_ref() {
                engine.set_context_trie(trie);
            }
        }
    }

    /// Slice capture PCM `[clause_start_sample, scanned)` for Tier-2 commit.
    fn copy_clause_pcm_with_overlap(
        &self,
        scanned: usize,
        left_overlap_samples: usize,
    ) -> Option<(Vec<f32>, usize, usize, bool)> {
        let st = self.inner.state.lock().ok()?;
        let start = st.clause_start_sample;
        let capture = st.capture.as_ref()?;
        let has_overlap = start > 0 && left_overlap_samples > 0;
        let fetch_start = if has_overlap {
            start.saturating_sub(left_overlap_samples)
        } else {
            start
        };
        let (from_fetch, end) = capture.copy_from(fetch_start);
        let end = end.min(scanned).max(start);
        let len = end.saturating_sub(fetch_start).min(from_fetch.len());
        Some((from_fetch[..len].to_vec(), start, end, has_overlap))
    }

    /// Pumps audio frames incrementally into OnlineAsrStream and emits live cursor pre-edit / typing.
    fn spawn_streaming_pump(&self, listen_gen: u64) {
        let handle = self.clone();
        tokio::spawn(async move {
            let mut scanned = 0;
            let mut tick = tokio::time::interval(std::time::Duration::from_millis(
                asr::STREAMING_CHUNK_MS,
            ));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let Some(mut stream) = handle.create_online_stream() else {
                return;
            };

            let mut prosody_tracker = audio::ProsodyTracker::new();
            let live_streaming =
                handle.inner.config.audio.delivery_mode == DictationDeliveryMode::StreamingLive;
            let fallback_strategy = handle.inner.config.audio.fallback_typing_strategy;

            let initial_mode = handle
                .inner
                .state
                .lock()
                .ok()
                .map(|st| st.utterance_mode.clone())
                .unwrap_or_else(|| "plain".into());
            stream.set_mode(&initial_mode);

            let initial_app = handle
                .inner
                .state
                .lock()
                .ok()
                .and_then(|st| st.focused_app.clone());
            let mut last_focused_app = initial_app.clone();

            let (screen0, title0) = handle.harvest_terms();
            if let Some(shared_trie) =
                handle.rebuild_stream_context_trie(initial_app.as_deref(), &screen0, &title0)
            {
                stream.set_context_trie(Arc::clone(&shared_trie));
                handle.set_online_context_trie(shared_trie);
            }
            if let Ok(mut ibus) = handle.inner.ibus_engine.lock() {
                ibus.set_terminal(handle.focused_is_terminal());
            }

            let mut last_partial = String::new();
            let mut current_hypothesis = String::new();

            loop {
                tick.tick().await;
                if !handle.is_listening() {
                    break;
                }

                if handle
                    .inner
                    .stream_reset_requested
                    .swap(false, Ordering::SeqCst)
                {
                    stream.reset();
                    prosody_tracker.reset();
                    if let Ok(mut ag) = handle.inner.agreement.lock() {
                        ag.reset_stream();
                    }
                    current_hypothesis.clear();
                    last_partial.clear();
                    handle.set_latest_partial("");
                    handle.emit_live_preedit("").await;
                }

                let current_app = handle
                    .inner
                    .state
                    .lock()
                    .ok()
                    .and_then(|st| st.focused_app.clone());
                if current_app != last_focused_app {
                    last_focused_app = current_app.clone();
                    let (screen, title) = handle.harvest_terms();
                    if let Some(shared) =
                        handle.rebuild_stream_context_trie(current_app.as_deref(), &screen, &title)
                    {
                        stream.set_context_trie(Arc::clone(&shared));
                        handle.set_online_context_trie(shared);
                    }
                    if let Ok(mut ibus) = handle.inner.ibus_engine.lock() {
                        ibus.set_terminal(handle.focused_is_terminal());
                    }
                }

                let Some(poll) = handle.silence_poll(listen_gen, scanned) else {
                    break;
                };
                scanned = poll.end;

                if !poll.fresh.is_empty() {
                    let events = prosody_tracker.process_chunk(&poll.fresh);
                    for event in events {
                        match event {
                            audio::ProsodicEvent::Silence(dur) => {
                                stream.feed_prosodic_pause(dur);
                            }
                            ev => {
                                stream.feed_prosodic_event(ev);
                            }
                        }
                    }
                    stream.accept_waveform(audio::TARGET_SAMPLE_RATE as u32, &poll.fresh);
                    if let Some(partial) = stream.decode() {
                        if !partial.is_empty() {
                            current_hypothesis = partial.clone();
                            if partial != last_partial {
                                last_partial = partial.clone();
                                handle.set_latest_partial(&partial);
                                handle.emit_partial_transcript(&partial).await;
                                if live_streaming {
                                    handle
                                        .emit_streaming_partial_update(&partial, fallback_strategy)
                                        .await;
                                }
                            }
                        }
                    }
                } else {
                    let silence_dur = prosody_tracker.silence_duration();
                    if silence_dur > Duration::ZERO {
                        stream.feed_prosodic_pause(silence_dur);
                        if !current_hypothesis.is_empty() {
                            if let Some(partial) = stream.decode() {
                                if !partial.is_empty() && partial != last_partial {
                                    current_hypothesis = partial.clone();
                                    last_partial = partial.clone();
                                    handle.set_latest_partial(&partial);
                                    handle.emit_partial_transcript(&partial).await;
                                    if live_streaming {
                                        handle
                                            .emit_streaming_partial_update(
                                                &partial,
                                                fallback_strategy,
                                            )
                                            .await;
                                    }
                                }
                            }
                        }
                    }
                }

                if !live_streaming {
                    continue;
                }

                let silence_dur = prosody_tracker.silence_duration();
                let word_count = current_hypothesis.split_whitespace().count();
                let has_tier2 = handle.has_tier2_path();
                let is_endpoint = stream.is_endpoint();
                let pause_threshold = handle.clausal_pause_threshold();

                // Soft ceiling (ADR-0009): Tier-1 text prune only when Tier-2 absent.
                let mut sentence_split = None;
                if PipelineHandle::soft_ceiling_uses_tier1_text(has_tier2) && word_count >= 20 {
                    if let Some(pos) = current_hypothesis.rfind(|c| c == '.' || c == '?') {
                        let completed = current_hypothesis[..=pos].trim().to_string();
                        let subsequent = current_hypothesis[pos + 1..].trim().to_string();
                        if !completed.is_empty()
                            && (!subsequent.is_empty()
                                || silence_dur >= Duration::from_millis(1500))
                        {
                            sentence_split = Some((completed, subsequent));
                        }
                    }
                }

                if let Some((completed, subsequent)) = sentence_split {
                    let already_typed = !handle.live_preedit_supported()
                        && fallback_strategy == FallbackTypingStrategy::LocalAgreement
                        && handle
                            .inner
                            .agreement
                            .lock()
                            .map(|g| g.has_clause_emits())
                            .unwrap_or(false);
                    if already_typed {
                        let tail = handle
                            .inner
                            .agreement
                            .lock()
                            .ok()
                            .and_then(|mut ag| ag.flush_remaining(Some(&completed)));
                        if let Some(t) = tail {
                            handle.emit_live_typing(&t).await;
                        }
                        handle.record_cleaned_clause(&completed);
                        if let Ok(mut ag) = handle.inner.agreement.lock() {
                            ag.mark_external_commit();
                        }
                    } else {
                        handle.commit_clause(&completed).await;
                    }
                    if let Ok(mut st) = handle.inner.state.lock() {
                        st.clause_start_sample = scanned;
                    }
                    if subsequent.is_empty() {
                        prosody_tracker.reset();
                        current_hypothesis.clear();
                        last_partial.clear();
                        handle.set_latest_partial("");
                    } else {
                        current_hypothesis = subsequent.clone();
                        last_partial = subsequent.clone();
                        handle.set_latest_partial(&subsequent);
                        handle
                            .emit_streaming_partial_update(&subsequent, fallback_strategy)
                            .await;
                    }
                } else if !current_hypothesis.trim().is_empty() {
                    let incomplete_boundary =
                        crate::cleanup::ends_with_incomplete_clause_boundary(&current_hypothesis);
                    if has_tier2 {
                        let turn_samples = scanned.saturating_sub(handle.clause_start_sample());
                        let turn_pause = clausal_turn_pause_threshold(incomplete_boundary);
                        if turn_samples >= MAX_SINGLE_PASS_TURN_SAMPLES && silence_dur >= turn_pause {
                            if let Some((pcm, _start, end, has_overlap)) =
                                handle.copy_clause_pcm_with_overlap(scanned, LEFT_OVERLAP_SAMPLES)
                            {
                                let hyp = current_hypothesis.clone();
                                let already_typed = !handle.live_preedit_supported()
                                    && fallback_strategy == FallbackTypingStrategy::LocalAgreement
                                    && handle
                                        .inner
                                        .agreement
                                        .lock()
                                        .map(|g| g.has_clause_emits())
                                        .unwrap_or(false);
                                if already_typed {
                                    let tail = handle
                                        .inner
                                        .agreement
                                        .lock()
                                        .ok()
                                        .and_then(|mut ag| ag.flush_remaining(Some(&hyp)));
                                    if let Some(t) = tail {
                                        handle.emit_live_typing(&t).await;
                                    }
                                }
                                let prior_tail = if has_overlap {
                                    handle.clausal_commits().last().cloned()
                                } else {
                                    None
                                };
                                let commit_res = handle
                                    .commit_clause_audio_with_overlap(
                                        &pcm,
                                        end,
                                        true,
                                        !already_typed,
                                        prior_tail.as_deref(),
                                    )
                                    .await;
                                match commit_res {
                                    Some(_) => {
                                        if let Ok(mut ag) = handle.inner.agreement.lock() {
                                            ag.mark_external_commit();
                                        }
                                        stream.reset();
                                        prosody_tracker.reset();
                                        current_hypothesis.clear();
                                        last_partial.clear();
                                        handle.set_latest_partial("");
                                    }
                                    None => {
                                        if already_typed {
                                            handle.record_cleaned_clause(&hyp);
                                            if let Ok(mut st) = handle.inner.state.lock() {
                                                st.clause_start_sample = end;
                                            }
                                            if let Ok(mut ag) = handle.inner.agreement.lock() {
                                                ag.mark_external_commit();
                                            }
                                            stream.reset();
                                            prosody_tracker.reset();
                                            current_hypothesis.clear();
                                            last_partial.clear();
                                            handle.set_latest_partial("");
                                        } else {
                                            warn!(
                                                "Tier-2 long-turn chunk commit failed or skipped; retaining pre-edit and clause cursor"
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    } else if single_pass_pause_ready(
                        incomplete_boundary,
                        is_endpoint,
                        silence_dur,
                        pause_threshold,
                    ) {
                        // Single-pass streaming commit on endpoint or pause (no offline Tier-2 wait).
                        let already_typed = !handle.live_preedit_supported()
                            && fallback_strategy == FallbackTypingStrategy::LocalAgreement;
                        if already_typed {
                            let tail = handle
                                .inner
                                .agreement
                                .lock()
                                .ok()
                                .and_then(|mut ag| ag.flush_remaining(Some(&current_hypothesis)));
                            if let Some(t) = tail {
                                handle.emit_live_typing(&t).await;
                            }
                            handle.record_cleaned_clause(&current_hypothesis);
                        } else {
                            handle.commit_clause(&current_hypothesis).await;
                        }
                        if let Ok(mut ag) = handle.inner.agreement.lock() {
                            ag.mark_external_commit();
                        }
                        if let Ok(mut st) = handle.inner.state.lock() {
                            st.clause_start_sample = scanned;
                        }
                        stream.reset();
                        prosody_tracker.reset();
                        current_hypothesis.clear();
                        last_partial.clear();
                        handle.set_latest_partial("");
                    }
                }
            }

            prosody_tracker.reset();
            if !handle.inner.processing.load(Ordering::SeqCst) {
                handle.emit_live_preedit("").await;
            }
        });
    }

    async fn emit_streaming_partial_update(
        &self,
        partial: &str,
        fallback_strategy: FallbackTypingStrategy,
    ) {
        if self.live_preedit_supported() {
            let display = if self.session_rewrites_full_utterance() {
                let held = self.clausal_commits();
                if held.is_empty() {
                    partial.to_string()
                } else {
                    format!("{} {}", held.join(" "), partial)
                }
            } else {
                partial.to_string()
            };
            self.emit_live_preedit(&display).await;
            return;
        }

        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            ibus.update_preedit(partial, partial.len() as u32, true);
        }

        if fallback_strategy == FallbackTypingStrategy::LocalAgreement {
            let delta = self
                .inner
                .agreement
                .lock()
                .ok()
                .map(|mut ag| ag.push(partial));
            if let Some(d) = delta {
                if !d.confirmed_append.is_empty() {
                    self.emit_live_typing(&d.confirmed_append).await;
                }
            }
        }
    }

    async fn cancel_listen(&self) {
        audio::play_cue("cancel", self.inner.config.audio.sounds_enabled);
        let capture = {
            let mut st = match self.inner.state.lock() {
                Ok(s) => s,
                Err(_) => return,
            };
            st.cancel.store(true, Ordering::SeqCst);
            st.listen_started = None;
            st.awaiting_hold_release = false;
            st.selection_context = None;
            st.clausal_commits.clear();
            st.clause_start_sample = 0;
            st.latest_partial.clear();
            st.capture.take()
        };
        drop(capture);
        if let Ok(mut ledger) = self.inner.commit_ledger.lock() {
            ledger.reset();
        }
        if let Ok(mut ag) = self.inner.agreement.lock() {
            ag.reset_session();
        }
        self.emit_live_preedit("").await;
        self.finish_typing_session().await;
        self.inner.processing.store(false, Ordering::SeqCst);
        self.set_state(SessionState::CANCELLED).await;
        info!("cancelled");
        self.schedule_idle_after(Duration::from_millis(1200));
    }

    async fn begin_stop(&self) -> Result<(), String> {
        if !self
            .inner
            .processing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Ok(());
        }

        let batch_on_stop =
            self.inner.config.audio.delivery_mode == DictationDeliveryMode::BatchOnStop;
        let fallback_strategy = self.inner.config.audio.fallback_typing_strategy;
        let use_tier2_stop = self.has_tier2_path();
        let active_id_snapshot = self.active_engine().unwrap_or_default();
        let has_capture = self
            .inner
            .state
            .lock()
            .map(|st| st.capture.is_some())
            .unwrap_or(false);
        let prefer_offline_active = batch_on_stop
            || (!use_tier2_stop
                && has_capture
                && !asr::is_streaming_model_id(&active_id_snapshot)
                && (self.inner.asr.lock().map(|g| g.is_some()).unwrap_or(false)
                    || crate::asr::resolve_model_dir(&active_id_snapshot).is_ok()));

        let trailing_preedit = self
            .inner
            .ibus_engine
            .lock()
            .ok()
            .and_then(|ibus| {
                if ibus.is_preedit_active() {
                    Some(ibus.preedit_text.clone())
                } else {
                    None
                }
            });
        let la_emitted_tail = !batch_on_stop
            && !self.live_preedit_supported()
            && fallback_strategy == FallbackTypingStrategy::LocalAgreement
            && self
                .inner
                .agreement
                .lock()
                .map(|g| g.has_clause_emits())
                .unwrap_or(false);

        if self.is_listening() && !batch_on_stop && !use_tier2_stop && !prefer_offline_active {
            if la_emitted_tail {
                let tail = self
                    .inner
                    .agreement
                    .lock()
                    .ok()
                    .and_then(|mut ag| ag.flush_remaining(trailing_preedit.as_deref()));
                if let Some(t) = tail {
                    self.emit_live_typing(&t).await;
                }
                if let Some(ref pre) = trailing_preedit {
                    self.record_cleaned_clause(pre);
                }
            } else if let Some(ref trailing) = trailing_preedit {
                self.commit_clause(trailing).await;
            }
        } else if self.is_listening() && prefer_offline_active {
            if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
                ibus.hide_preedit();
            }
        }

        let (capture, started, mode, cancel_flag, selection_context) = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            if st.dbus_state != SessionState::LISTENING {
                self.inner.processing.store(false, Ordering::SeqCst);
                return Ok(());
            }
            let capture = st.capture.take();
            let started = st.listen_started.take();
            let selection_context = st.selection_context.take();
            st.awaiting_hold_release = false;
            st.dbus_state = SessionState::PROCESSING.to_string();
            (
                capture,
                started,
                st.utterance_mode.clone(),
                st.cancel.clone(),
                selection_context,
            )
        };

        audio::play_cue("stop", self.inner.config.audio.sounds_enabled);
        self.emit_state(SessionState::PROCESSING).await;

        let had_prior_clauses = self
            .inner
            .state
            .lock()
            .map(|st| !st.clausal_commits.is_empty())
            .unwrap_or(false);

        let denoised_live = capture.as_ref().map(|c| c.denoised_live()).unwrap_or(false);
        let (raw_samples, device_rate) = match capture {
            Some(c) => c.stop().map_err(|e| e.to_string())?,
            None => {
                if !had_prior_clauses && !use_tier2_stop {
                    self.finish_typing_session().await;
                    self.inner.processing.store(false, Ordering::SeqCst);
                    self.set_state(SessionState::IDLE).await;
                    return Ok(());
                }
                (Vec::new(), audio::TARGET_SAMPLE_RATE)
            }
        };

        if cancel_flag.load(Ordering::SeqCst) {
            self.finish_typing_session().await;
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::CANCELLED).await;
            self.schedule_idle_after(Duration::from_millis(1200));
            return Ok(());
        }

        let duration_ms = started
            .map(|t| t.elapsed().as_millis() as u32)
            .unwrap_or(0)
            .min(u32::MAX);

        let samples_16k = audio::resample_to_16k(&raw_samples, device_rate);
        // Off (or already applied live in read_pcm_loop): avoid double-denoising (FR-AUD-5).
        let samples_16k = denoise::apply(
            samples_16k,
            self.inner.config.audio.noise_suppression && !denoised_live,
        );

        let retained_samples = self
            .inner
            .config
            .history
            .retain_audio
            .then(|| samples_16k.clone());

        let mut tier2_reconciled_tail = false;
        if use_tier2_stop {
            // Re-read after capture stop: an in-flight pump commit may have advanced the cursor.
            let clause_start = self.clause_start_sample();
            let has_long_overlap =
                samples_16k.len() > MAX_SINGLE_PASS_TURN_SAMPLES && clause_start > 0;
            let tail = select_reconcile_turn_samples(&samples_16k, clause_start, has_long_overlap);
            let prior_tail = if has_long_overlap {
                self.clausal_commits().last().cloned()
            } else {
                None
            };
            let mut tier2_ok = false;
            if !tail.is_empty() {
                let next = samples_16k.len();
                tier2_ok = self
                    .commit_clause_audio_with_overlap(
                        tail,
                        next,
                        false,
                        !la_emitted_tail,
                        prior_tail.as_deref(),
                    )
                    .await
                    .is_some();
                tier2_reconciled_tail = tier2_ok;
                if !tier2_ok {
                    warn!(
                        clause_start,
                        tail_n = tail.len(),
                        "tier2 stop turn decode produced no text"
                    );
                }
            }
            if !tier2_ok && la_emitted_tail {
                let has_override = self
                    .inner
                    .tier2_override
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false);
                let tail_has_speech = !tail.is_empty()
                    && (has_override || self.inner.vad.extract_speech_pcm(tail).is_some());
                if tail_has_speech {
                    let tail_text = self
                        .inner
                        .agreement
                        .lock()
                        .ok()
                        .and_then(|mut ag| ag.flush_remaining(trailing_preedit.as_deref()));
                    if let Some(t) = tail_text {
                        self.emit_live_typing(&t).await;
                    }
                    if let Some(ref pre) = trailing_preedit {
                        self.record_cleaned_clause(pre);
                    }
                }
            }
            if !self.session_rewrites_full_utterance() || !tier2_ok {
                self.emit_live_preedit("").await;
            }
        }

        let clausal_commits = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            std::mem::take(&mut st.clausal_commits)
        };

        if clausal_commits.is_empty() && use_tier2_stop {
            if let Some(chars) = self
                .inner
                .commit_ledger
                .lock()
                .ok()
                .and_then(|l| l.replaceable_char_count())
            {
                let terminal = self.focused_is_terminal();
                let mut guard = self.inner.typing_session.lock().await;
                let sess = guard.get_or_insert_with(StreamingTypingSession::new);
                let _ = sess.replace_span(chars, "", terminal).await;
            }
        }

        if !clausal_commits.is_empty() {
            let terminal = self.focused_is_terminal();
            let focused_app_now = self
                .inner
                .state
                .lock()
                .ok()
                .and_then(|st| st.focused_app.clone());
            let surrounding_now = self
                .inner
                .ibus_engine
                .lock()
                .ok()
                .and_then(|e| e.has_surrounding_context.then(|| e.surrounding_text.clone()));
            let raw_joined = clausal_commits.join(" ");
            let ext_ctx = ExtensionContext {
                raw_text: raw_joined.clone(),
                clauses: clausal_commits,
                utterance_mode: mode.clone(),
                extension_id: self.active_extension(),
                focused_app: focused_app_now,
                surrounding_text: surrounding_now,
            };
            let ext_res = self
                .inner
                .extensions
                .run_with_fallback(&ext_ctx, DEFAULT_EXTENSION_TIMEOUT)
                .await;

            let (ibus_held, replaceable_chars, live_differs) = self
                .inner
                .commit_ledger
                .lock()
                .map(|l| {
                    (
                        l.ibus_preedit_held(),
                        l.replaceable_char_count(),
                        l.live_emitted_text() != ext_res.final_text,
                    )
                })
                .unwrap_or((false, None, false));

            if ext_res.replaced
                || (use_tier2_stop
                    && tier2_reconciled_tail
                    && ext_res.error.is_none()
                    && live_differs)
            {
                if self.live_preedit_supported() && ibus_held {
                    let _ = self.inner.ibus_bridge.emit_commit(&ext_res.final_text).await;
                } else if let Some(chars) = replaceable_chars {
                    let outcome = {
                        let mut guard = self.inner.typing_session.lock().await;
                        let sess = guard.get_or_insert_with(StreamingTypingSession::new);
                        sess.replace_span(chars, &ext_res.final_text, terminal).await
                    };
                    if matches!(outcome, InsertOutcome::Copied) {
                        self.set_outcome_detail(insert::paste_hint(terminal));
                    }
                } else if ext_res.replaced {
                    let _ = insert::insert_text(&ext_res.final_text, terminal).await;
                }
            } else if self.live_preedit_supported() && ibus_held {
                let _ = self.inner.ibus_bridge.emit_commit(&ext_res.final_text).await;
            } else if !use_tier2_stop {
                self.emit_live_preedit("").await;
            }

            if ext_res.error.is_some() {
                self.set_outcome_detail("Extension failed; kept raw speech");
            }

            self.finish_typing_session().await;

            let kind = if selection_context.is_some() {
                "selection_command"
            } else {
                "dictation"
            };
            let effective_model_id = self
                .inner
                .two_tier
                .lock()
                .ok()
                .and_then(|g| g.as_ref().map(|e| e.tier2.model_id().to_string()))
                .or_else(|| {
                    self.inner
                        .asr
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|e| e.model_id().to_string()))
                })
                .or_else(|| {
                    self.inner
                        .online_asr
                        .lock()
                        .ok()
                        .and_then(|g| g.as_ref().map(|e| e.model_id().to_string()))
                })
                .unwrap_or(active_id_snapshot);
            let history_id = self.record_entry(
                kind,
                duration_ms,
                mode.clone(),
                effective_model_id,
                ext_res.raw_text,
                ext_res.final_text,
                false,
                InsertOutcome::Inserted,
                retained_samples.as_deref().unwrap_or(&[]),
            )?;
            if let Some(id) = history_id {
                self.emit_entry_added(id).await;
            }
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::INSERTED).await;
            self.schedule_idle_after(Duration::from_millis(1200));
            return Ok(());
        }

        // Tier-2 stop path already considered the clause tail — never fall back to
        // full-buffer monolithic offline decode (would re-decode committed audio).
        if use_tier2_stop {
            self.finish_typing_session().await;
            info!("tier2 stop produced no text; returning to idle");
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::IDLE).await;
            return Ok(());
        }

        if samples_16k.len() < audio::TARGET_SAMPLE_RATE as usize / 10 {
            info!("recording too short; returning to idle");
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::IDLE).await;
            return Ok(());
        }

        let model_id = {
            let st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            st.active_model.clone()
        };
        let retained_samples = self
            .inner
            .config
            .history
            .retain_audio
            .then(|| samples_16k.clone());
        // Run decode on a blocking pool; lock only inside the worker (Standards #5).
        let asr_slot = Arc::clone(&self.inner);
        let target_model_id = model_id.clone();
        let decode_samples = samples_16k.clone();
        let audio_ms = (decode_samples.len() as f64 / audio::TARGET_SAMPLE_RATE as f64) * 1000.0;
        let transcribed = tokio::task::spawn_blocking(move || {
            let mut asr_guard = asr_slot.asr.lock().map_err(|e| format!("asr lock: {e}"))?;
            let is_streaming_target = target_model_id.contains("streaming");
            if !is_streaming_target {
                let needs_reload = match asr_guard.as_ref() {
                    Some(engine) => engine.model_id() != target_model_id,
                    None => true,
                };
                if needs_reload {
                    match crate::asr::load_offline_backend(&target_model_id) {
                        Ok(engine) => {
                            info!(model_id = %target_model_id, "dynamically loaded configured ASR model");
                            *asr_guard = Some(engine);
                        }
                        Err(e) => {
                            warn!(error = %e, model_id = %target_model_id, "failed to load configured ASR model; clearing resident model");
                            *asr_guard = None;
                        }
                    }
                }
            }
            if let Ok(mut last) = asr_slot.last_activity.lock() {
                *last = Instant::now();
            }
            if !is_streaming_target {
                if let Some(engine) = asr_guard.as_ref() {
                    let t0 = Instant::now();
                    return engine
                        .transcribe(&decode_samples, audio::TARGET_SAMPLE_RATE)
                        .map_err(|e| e.to_string())
                        .map(|t| Some((t, target_model_id, t0.elapsed().as_secs_f64() * 1000.0)));
                }
            }
            if let Ok(guard) = asr_slot.two_tier.lock() {
                if let Some(ref tt) = *guard {
                    let t0 = Instant::now();
                    match tt.transcribe_clause(&decode_samples) {
                        Ok(text) => {
                            return Ok(Some((
                                text,
                                tt.tier2.model_id().to_string(),
                                t0.elapsed().as_secs_f64() * 1000.0,
                            )));
                        }
                        Err(e) => warn!(error = %e, "fallback two-tier clause transcribe failed"),
                    }
                }
            }
            // Fall back to online_asr if offline asr / Tier-2 is not available
            if let Ok(guard) = asr_slot.online_asr.lock() {
                if let Some(ref online) = *guard {
                    let t0 = Instant::now();
                    match online.transcribe(&decode_samples, audio::TARGET_SAMPLE_RATE) {
                        Ok(text) => {
                            return Ok(Some((
                                text,
                                online.model_id().to_string(),
                                t0.elapsed().as_secs_f64() * 1000.0,
                            )));
                        }
                        Err(e) => warn!(error = %e, "fallback online asr transcribe failed"),
                    }
                }
            }
            Ok(None)
        })
        .await
        .map_err(|e| format!("asr join: {e}"))?;

        let (text, effective_model_id) = match transcribed {
            Ok(Some((t, m, decode_ms))) => {
                self.record_telemetry_sample(&m, decode_ms, audio_ms, "");
                (t, m)
            }
            Ok(None) => {
                warn!("ASR engine not loaded");
                self.inner.processing.store(false, Ordering::SeqCst);
                self.set_state(SessionState::ERROR).await;
                self.schedule_idle_after(Duration::from_millis(800));
                return Ok(());
            }
            Err(e) => {
                self.inner.processing.store(false, Ordering::SeqCst);
                return Err(e);
            }
        };

        if text.trim().is_empty() {
            info!("ASR decoded empty transcript; returning to idle");
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::IDLE).await;
            return Ok(());
        }

        if cancel_flag.load(Ordering::SeqCst) {
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::CANCELLED).await;
            self.schedule_idle_after(Duration::from_millis(1200));
            return Ok(());
        }

        let had_selection = selection_context.is_some();
        let (effective_mode, raw_text_for_history) = match crate::cleanup::extract_spoken_mode_prefix(&text) {
            Some((spoken_mode, _)) => (spoken_mode.to_string(), text.clone()),
            None => (mode.clone(), text.clone()),
        };

        let Some(cleanup_res) = self.accepted_transcript_with_selection(&text, &mode, selection_context) else {
            info!(raw = %text, "hallucination filter dropped output");
            self.inner.processing.store(false, Ordering::SeqCst);
            self.set_state(SessionState::IDLE).await;
            return Ok(());
        };
        let terminal = self.focused_is_terminal();
        let outcome = insert::insert_text(&cleanup_res.text, terminal).await;
        if matches!(outcome, InsertOutcome::Copied) {
            self.set_outcome_detail(insert::paste_hint(terminal));
        }
        let kind = if had_selection {
            "selection_command"
        } else {
            "dictation"
        };
        let history_id = self.record_entry(
            kind,
            duration_ms,
            effective_mode,
            effective_model_id,
            raw_text_for_history,
            cleanup_res.text,
            cleanup_res.flagged,
            outcome,
            retained_samples.as_deref().unwrap_or(&[]),
        )?;
        if let Some(id) = history_id {
            self.emit_entry_added(id).await;
        }

        self.inner.processing.store(false, Ordering::SeqCst);
        match outcome {
            InsertOutcome::Inserted => {
                info!(?history_id, "inserted");
                self.set_state(SessionState::INSERTED).await;
                self.schedule_idle_after(Duration::from_millis(1200));
            }
            InsertOutcome::Copied => {
                info!(?history_id, "copied (no focus / paste failed)");
                self.set_state(SessionState::COPIED).await;
                self.schedule_idle_after(Duration::from_secs(2));
            }
        }
        Ok(())
    }

    /// Hallucination filter, commands, replacements, vocabulary, and mode cleanup (FR-TXT-1..4, 6..8, FR-ACT-5, FR-INS-6).
    fn accepted_transcript(&self, raw: &str, mode: &str) -> Option<crate::cleanup::CleanupResult> {
        let selection_ctx = self
            .inner
            .state
            .lock()
            .ok()
            .and_then(|mut st| st.selection_context.take());
        self.accepted_transcript_with_selection(raw, mode, selection_ctx)
    }

    fn accepted_transcript_with_selection(
        &self,
        raw: &str,
        mode: &str,
        selection_ctx: Option<String>,
    ) -> Option<crate::cleanup::CleanupResult> {
        let stripped_phantoms = asr::strip_trailing_noise_phantoms(raw);
        let raw = stripped_phantoms.trim();
        if raw.is_empty() || asr::is_hallucination(raw) {
            return None;
        }

        let (effective_mode, effective_raw) = match crate::cleanup::extract_spoken_mode_prefix(raw) {
            Some((spoken_mode, stripped)) => {
                info!(spoken_mode, original_mode = mode, "spoken mode prefix matched");
                (spoken_mode, stripped)
            }
            None => (mode, raw),
        };

        if let Some(selected) = selection_ctx {
            let final_text = crate::cleanup::apply_selection_command(&selected, effective_raw);
            return Some(crate::cleanup::CleanupResult {
                text: final_text,
                flagged: false,
                applied: true,
            });
        }

        let replacements = phrase_table(&self.inner.config.replacements);
        let vocabulary = phrase_table(&self.inner.config.vocabulary);
        let enable_itn = !effective_mode.eq_ignore_ascii_case("plain")
            && !effective_mode.eq_ignore_ascii_case("code");
        let pre_cleanup = crate::text::apply_commands_replacements_vocab_and_itn(
            effective_raw,
            &replacements,
            &vocabulary,
            enable_itn,
        );
        let mut cleanup_res = crate::cleanup::apply_cleanup(&pre_cleanup, effective_mode);
        if effective_mode.eq_ignore_ascii_case("code") {
            cleanup_res.text = crate::text::format_mode_punctuation(&cleanup_res.text, effective_mode);
        }
        Some(cleanup_res)
    }

    /// Finishes transcript processing without audio recording (used in tests and commands).
    pub async fn finish_transcript(&self, raw: &str) -> Result<Option<i64>, String> {
        let (mode, selection_context) = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            let sel = st.selection_context.take();
            (st.mode.clone(), sel)
        };
        let had_selection = selection_context.is_some();
        let (effective_mode, raw_text_for_history) = match crate::cleanup::extract_spoken_mode_prefix(raw) {
            Some((spoken_mode, _)) => (spoken_mode.to_string(), raw.to_string()),
            None => (mode.clone(), raw.to_string()),
        };

        let Some(cleanup_res) = self.accepted_transcript_with_selection(raw, &mode, selection_context) else {
            self.set_state(SessionState::IDLE).await;
            return Ok(None);
        };
        let terminal = self.focused_is_terminal();
        let outcome = insert::insert_text(&cleanup_res.text, terminal).await;
        if matches!(outcome, InsertOutcome::Copied) {
            self.set_outcome_detail(insert::paste_hint(terminal));
        }
        let kind = if had_selection {
            "selection_command"
        } else {
            "dictation"
        };
        let history_id = self.record_entry(
            kind,
            100,
            effective_mode,
            "test".into(),
            raw_text_for_history,
            cleanup_res.text,
            cleanup_res.flagged,
            outcome,
            &[],
        )?;
        if let Some(id) = history_id {
            self.emit_entry_added(id).await;
        }
        match outcome {
            InsertOutcome::Inserted => {
                self.set_state(SessionState::INSERTED).await;
                self.schedule_idle_after(Duration::from_millis(1200));
            }
            InsertOutcome::Copied => {
                self.set_state(SessionState::COPIED).await;
                self.schedule_idle_after(Duration::from_secs(2));
            }
        }
        Ok(history_id)
    }

    /// Paste the newest history row's `final_text` (FR-INS-4).
    ///
    /// Not [`Self::reinsert`]: no entry id. A copied (`skipped`) row still counts.
    /// No final text signals the HUD error outcome and pastes nothing.
    pub async fn paste_last(&self) -> Result<(), String> {
        let Some(text) = self.newest_final_text()? else {
            self.set_state(SessionState::ERROR).await;
            self.schedule_idle_after(Duration::from_millis(800));
            return Ok(());
        };
        let terminal = self.focused_is_terminal();
        let outcome = insert::insert_text(&text, terminal).await;
        if matches!(outcome, InsertOutcome::Copied) {
            self.set_outcome_detail(insert::paste_hint(terminal));
        }
        if matches!(outcome, InsertOutcome::Inserted) {
            if let Ok(mut st) = self.inner.state.lock() {
                note_paste_focus(&mut st, &text);
            }
        }
        match outcome {
            InsertOutcome::Inserted => Ok(()),
            InsertOutcome::Copied => {
                self.set_state(SessionState::COPIED).await;
                self.schedule_idle_after(Duration::from_secs(2));
                Ok(())
            }
        }
    }

    /// Delete the last inserted final text when focus is still that app (FR-INS-5).
    ///
    /// A copied history row is not an insertion. Missing paste-time app id, missing
    /// current focus, or a different app sends nothing and signals the HUD error outcome.
    /// Success signals `undone` and includes the deleted text.
    /// Also invalidates any dwell-learned auto-correction and rebuilds the trie (FR-VOC-3).
    pub async fn undo_last(&self) -> Result<HudOutcome, String> {
        let text = match self.undo_target()? {
            UndoTarget::Delete(text) => text,
            UndoTarget::Refuse(reason) => {
                self.set_outcome_detail(reason);
                self.signal_hud(HudOutcome::Error).await;
                self.schedule_idle_after(Duration::from_millis(800));
                return Ok(HudOutcome::Error);
            }
        };
        let count = text.chars().count();
        if let Err(err) = insert::send_backspaces(count).await {
            warn!(error = %err, "undo backspaces failed");
            self.signal_hud(HudOutcome::Error).await;
            self.schedule_idle_after(Duration::from_millis(800));
            return Ok(HudOutcome::Error);
        }
        {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            st.last_inserted = None;
        }
        // Pillar 1: invalidate dwell-learned pair + hot-swap trie.
        let pairs = {
            let mut eng = self
                .inner
                .ibus_engine
                .lock()
                .map_err(|e| format!("ibus lock: {e}"))?;
            let pairs: Vec<(String, String)> = eng
                .active_dwell
                .as_ref()
                .and_then(|d| d.correction_pair())
                .map(|(m, c)| vec![(m.to_string(), c.to_string())])
                .unwrap_or_default();
            if let Some(obs) = eng.active_dwell.as_mut() {
                obs.mark_invalidated();
            }
            pairs
        };
        if !pairs.is_empty() {
            if let Err(err) = self.with_store(|store| {
                undo_dwell_corrections(store, &pairs)?;
                Ok(())
            }) {
                warn!(error = %err, "undo auto_correction invalidate failed");
            }
            let (screen, title) = self.harvest_terms();
            if let Err(err) = hot_swap_context_trie(self, &screen, &title) {
                warn!(error = %err, "undo trie hot-swap failed");
            }
        }
        let outcome = HudOutcome::Undone(text);
        self.signal_hud(outcome.clone()).await;
        self.schedule_idle_after(Duration::from_millis(1200));
        Ok(outcome)
    }

    /// Text to delete, or why undo must not touch the focused field.
    fn undo_target(&self) -> Result<UndoTarget, String> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        let Some(text) = st.last_inserted.clone() else {
            return Ok(UndoTarget::Refuse("Nothing to undo"));
        };
        let Some(pasted_in) = st.app_id_at_paste.clone() else {
            return Ok(UndoTarget::Refuse("Focus unknown"));
        };
        let Some(focused) = st.focused_app.clone() else {
            return Ok(UndoTarget::Refuse("Focus unknown"));
        };
        if focused != pasted_in {
            return Ok(UndoTarget::Refuse("App changed"));
        }
        Ok(UndoTarget::Delete(text))
    }

    fn set_outcome_detail(&self, detail: &str) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.outcome_detail = detail.to_string();
        }
    }

    /// Deleted text after a successful undo, or the refuse reason. Empty otherwise.
    pub fn outcome_detail(&self) -> Result<String, String> {
        let st = self
            .inner
            .state
            .lock()
            .map_err(|e| format!("state lock: {e}"))?;
        Ok(st.outcome_detail.clone())
    }

    /// Newest row by `created_at`, then id. Empty `final_text` is nothing to paste.
    fn newest_final_text(&self) -> Result<Option<String>, String> {
        self.with_store(|store| {
            let rows = store.list(0, 1).map_err(|e| e.to_string())?;
            Ok(rows.into_iter().next().and_then(|row| {
                if row.final_text.is_empty() {
                    None
                } else {
                    Some(row.final_text)
                }
            }))
        })
    }

    pub async fn reinsert(&self, id: i64) -> Result<(), String> {
        let entry = {
            let store = self
                .inner
                .store
                .lock()
                .map_err(|e| format!("store lock: {e}"))?;
            store
                .get(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("entry {id} not found"))?
        };
        let terminal = self.focused_is_terminal();
        let outcome = insert::insert_text(&entry.final_text, terminal).await;
        if matches!(outcome, InsertOutcome::Copied) {
            self.set_outcome_detail(insert::paste_hint(terminal));
        }
        if matches!(outcome, InsertOutcome::Inserted) {
            if let Ok(mut st) = self.inner.state.lock() {
                note_paste_focus(&mut st, &entry.final_text);
            }
        }
        match outcome {
            InsertOutcome::Inserted => Ok(()),
            InsertOutcome::Copied => {
                self.set_state(SessionState::COPIED).await;
                self.schedule_idle_after(Duration::from_secs(2));
                Ok(())
            }
        }
    }

    async fn signal_hud(&self, outcome: HudOutcome) {
        let name = outcome.state_name();
        if let Ok(mut st) = self.inner.state.lock() {
            st.dbus_state = name.to_string();
            st.outcome_detail = match &outcome {
                HudOutcome::Undone(text) => text.clone(),
                HudOutcome::Error => st.outcome_detail.clone(),
                _ => String::new(),
            };
            st.hud_outcome = Some(outcome);
        }
        self.emit_state(name).await;
    }

    async fn set_state(&self, state: &str) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.dbus_state = state.to_string();
            if state == SessionState::IDLE {
                st.outcome_detail.clear();
                st.hud_outcome = None;
            }
        }
        if state == SessionState::IDLE {
            if let Ok(mut g) = self.inner.wake_spotter.lock() {
                if let Some(spotter) = g.as_mut() {
                    spotter.reset();
                }
            }
        }
        self.emit_state(state).await;
    }

    async fn emit_state(&self, state: &str) {
        let Some(conn) = self.inner.conn.get() else {
            return;
        };
        match conn
            .object_server()
            .interface::<_, DaemonIpc>(OBJECT_PATH)
            .await
        {
            Ok(iface) => {
                if let Err(err) = DaemonIpc::emit_state(iface.signal_emitter(), state).await {
                    warn!(error = %err, "emit StateChanged");
                }
            }
            Err(err) => warn!(error = %err, "StateChanged interface"),
        }
    }

    async fn emit_level(&self, rms: f64) {
        let Some(conn) = self.inner.conn.get() else {
            return;
        };
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, DaemonIpc>(OBJECT_PATH)
            .await
        {
            let _ = DaemonIpc::emit_level(iface.signal_emitter(), rms).await;
        }
    }

    async fn emit_entry_added(&self, id: i64) {
        let Some(conn) = self.inner.conn.get() else {
            return;
        };
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, DaemonIpc>(OBJECT_PATH)
            .await
        {
            if let Err(err) = DaemonIpc::emit_entry_added(iface.signal_emitter(), id).await {
                warn!(error = %err, "emit EntryAdded");
            }
        }
    }

    /// Emits `PartialTranscript` signal to active D-Bus subscribers.
    pub async fn emit_partial_transcript(&self, text: &str) {
        let Some(conn) = self.inner.conn.get() else {
            return;
        };
        if let Ok(iface) = conn
            .object_server()
            .interface::<_, DaemonIpc>(OBJECT_PATH)
            .await
        {
            if let Err(err) = DaemonIpc::emit_partial_transcript(iface.signal_emitter(), text).await {
                warn!(error = %err, "emit PartialTranscript");
            }
        }
    }

    /// Paste already happened (`outcome`). Write a history row unless paused (FR-HIS-7).
    ///
    /// `Ok(None)` means no row, so the caller must not emit `EntryAdded`.
    /// File transcription uses [`Self::store_file_row`], not this.
    #[allow(dead_code)]
    fn record_dictation(
        &self,
        duration_ms: u32,
        mode: String,
        asr_model: String,
        raw_text: String,
        final_text: String,
        cleanup_flagged: bool,
        outcome: InsertOutcome,
        samples: &[f32],
    ) -> Result<Option<i64>, String> {
        self.record_entry(
            "dictation",
            duration_ms,
            mode,
            asr_model,
            raw_text,
            final_text,
            cleanup_flagged,
            outcome,
            samples,
        )
    }

    fn record_entry(
        &self,
        kind: &str,
        duration_ms: u32,
        mode: String,
        asr_model: String,
        raw_text: String,
        final_text: String,
        cleanup_flagged: bool,
        outcome: InsertOutcome,
        samples: &[f32],
    ) -> Result<Option<i64>, String> {
        let insert_status = match outcome {
            InsertOutcome::Inserted => InsertStatus::Success,
            InsertOutcome::Copied => InsertStatus::Skipped,
        };
        let paused = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            if st.paused && insert_status == InsertStatus::Success {
                note_paste_focus(&mut st, &final_text);
            }
            st.paused
        };
        if paused {
            return Ok(None);
        }
        let id = self.commit_entry(
            kind,
            duration_ms,
            mode,
            asr_model,
            raw_text,
            final_text,
            cleanup_flagged,
            insert_status,
        )?;
        let mut store = self
            .inner
            .store
            .lock()
            .map_err(|e| format!("store lock: {e}"))?;
        crate::retained::attach_retained_audio(
            &mut store,
            self.inner.config.history.retain_audio,
            &self.inner.audio_dir,
            id,
            samples,
        )?;
        Ok(Some(id))
    }

    fn commit_entry(
        &self,
        kind: &str,
        duration_ms: u32,
        mode: String,
        asr_model: String,
        raw_text: String,
        final_text: String,
        cleanup_flagged: bool,
        insert_status: InsertStatus,
    ) -> Result<i64, String> {
        let app_id = {
            let mut st = self
                .inner
                .state
                .lock()
                .map_err(|e| format!("state lock: {e}"))?;
            if insert_status == InsertStatus::Success {
                note_paste_focus(&mut st, &final_text);
            }
            st.app_id_at_start.clone()
        };
        let mut store = self
            .inner
            .store
            .lock()
            .map_err(|e| format!("store lock: {e}"))?;
        store
            .insert(&NewHistoryEntry {
                duration_ms,
                mode,
                src_lang: "en".into(),
                dst_lang: "en".into(),
                asr_model,
                mt_model: None,
                llm_model: None,
                app_id,
                raw_text,
                final_text,
                insert_status,
                cleanup_flagged,
                audio_path: None,
                pinned: false,
                kind: kind.to_string(),
            })
            .map_err(|e| e.to_string())
    }

    #[allow(dead_code)]
    fn commit_dictation(
        &self,
        duration_ms: u32,
        mode: String,
        asr_model: String,
        raw_text: String,
        final_text: String,
        cleanup_flagged: bool,
        insert_status: InsertStatus,
    ) -> Result<i64, String> {
        self.commit_entry(
            "dictation",
            duration_ms,
            mode,
            asr_model,
            raw_text,
            final_text,
            cleanup_flagged,
            insert_status,
        )
    }

    /// Transcribe one file into a `kind=file` row. Does not paste or copy.
    ///
    /// Empty `mode` is the session mode at the start of this call. A non-empty
    /// trimmed `dst_lang` is refused. `EntryAdded` is emitted by the D-Bus method.
    pub fn transcribe(&self, path: &str, mode: &str, dst_lang: &str) -> Result<i64, String> {
        if self.inner.transcribing.load(Ordering::SeqCst) {
            return Err("transcription in progress".into());
        }
        if !dst_lang.trim().is_empty() {
            return Err("translation is a Phase 3 feature".into());
        }
        let session = self.snapshot_props()?.1;
        let mode = resolved_mode(mode, &session)?;
        let path = std::path::Path::new(path);
        if !path.is_file() {
            return Err("no file".into());
        }
        let _busy = self.begin_file_transcription()?;
        let model_id = self.loaded_model_id()?;
        let samples = crate::retained::load_pcm_f32(path)?;
        let raw = self.transcribe_loaded(&model_id, &samples)?;
        let Some(cleanup_res) = self.accepted_transcript(&raw, &mode) else {
            return Err("hallucination filter dropped output".into());
        };
        self.store_file_row(&mode, &model_id, &raw, &cleanup_res.text, cleanup_res.flagged, &samples)
    }

    fn begin_file_transcription(&self) -> Result<FileTranscription, String> {
        if self
            .inner
            .transcribing
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            return Err("transcription in progress".into());
        }
        Ok(FileTranscription {
            inner: Arc::clone(&self.inner),
        })
    }

    pub fn is_asr_loaded(&self) -> bool {
        self.inner
            .asr
            .lock()
            .map(|guard| guard.is_some())
            .unwrap_or(false)
    }

    pub fn loaded_model_id(&self) -> Result<String, String> {
        let guard = self
            .inner
            .asr
            .lock()
            .map_err(|err| format!("asr lock: {err}"))?;
        match guard.as_ref() {
            Some(engine) => Ok(engine.model_id().to_string()),
            None => Err("model is not loaded".into()),
        }
    }

    /// Check and unload idle ASR model (FR-MDL-5).
    pub fn check_idle_unload(&self) {
        let Some(mins) = self.inner.config.models.idle_unload_minutes else {
            return;
        };
        if mins == 0 {
            return;
        }
        let threshold = Duration::from_secs(mins as u64 * 60);
        let elapsed = self
            .inner
            .last_activity
            .lock()
            .map(|t| t.elapsed())
            .unwrap_or(Duration::ZERO);
        if elapsed >= threshold {
            if let Ok(mut asr) = self.inner.asr.lock() {
                if asr.is_some() {
                    info!(mins, "unloading idle ASR model (FR-MDL-5)");
                    *asr = None;
                }
            }
        }
    }

    #[cfg(test)]
    pub fn set_last_activity(&self, when: Instant) {
        if let Ok(mut last) = self.inner.last_activity.lock() {
            *last = when;
        }
    }

    /// One `kind=file` row. Writes even when history is paused. Does not paste.
    ///
    /// `duration_ms` is `samples.len() / 16`. `app_id` stays empty.
    fn store_file_row(
        &self,
        mode: &str,
        asr_model: &str,
        raw_text: &str,
        final_text: &str,
        cleanup_flagged: bool,
        samples: &[f32],
    ) -> Result<i64, String> {
        let duration_ms = u32::try_from(samples.len() / 16).unwrap_or(u32::MAX);
        let retain = self.inner.config.history.retain_audio;
        let audio_dir = self.inner.audio_dir.clone();
        self.with_store(|store| {
            let id = store
                .insert(&NewHistoryEntry {
                    duration_ms,
                    mode: mode.to_string(),
                    src_lang: "en".into(),
                    dst_lang: "en".into(),
                    asr_model: asr_model.to_string(),
                    mt_model: None,
                    llm_model: None,
                    app_id: None,
                    raw_text: raw_text.to_string(),
                    final_text: final_text.to_string(),
                    insert_status: InsertStatus::Failed,
                    cleanup_flagged,
                    audio_path: None,
                    pinned: false,
                    kind: "file".into(),
                })
                .map_err(|err| err.to_string())?;
            crate::retained::attach_retained_audio(store, retain, &audio_dir, id, samples)?;
            Ok(id)
        })
    }

    /// WAV bytes for a row. Missing row, empty path, missing file, or empty
    /// bytes is an error. This does not play audio.
    pub fn read_audio(&self, id: i64) -> Result<Vec<u8>, String> {
        let path = self.with_store(|store| {
            let row = store
                .get(id)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("no history row {id}"))?;
            match row.audio_path {
                Some(path) if !path.is_empty() => Ok(path),
                _ => Err("no audio".into()),
            }
        })?;
        match std::fs::read(&path) {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            _ => Err("no audio".into()),
        }
    }

    /// New `retranscribe` row from retained audio. Does not paste, does not
    /// write a WAV, and is allowed while history is paused.
    ///
    /// `EntryAdded` is emitted by the D-Bus method after this returns an id.
    pub fn retranscribe(&self, id: i64, mode: &str, model_id: &str) -> Result<i64, String> {
        let source = self.with_store(|store| {
            store
                .get(id)
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("no history row {id}"))
        })?;
        let bytes = match source.audio_path.as_deref().filter(|path| !path.is_empty()) {
            Some(path) => match std::fs::read(path) {
                Ok(bytes) if !bytes.is_empty() => bytes,
                _ => return Err("no audio".into()),
            },
            None => return Err("no audio".into()),
        };
        if repeats_source_mode_and_model(&source.mode, &source.asr_model, mode, model_id) {
            return Err("same mode and model".into());
        }
        self.require_loaded_model(model_id)?;
        let pcm = crate::retained::decode_pcm16_wav(&bytes)
            .map_err(|_| "wav is not pcm16 16 khz mono".to_string())?;
        let samples = crate::retained::pcm16_to_f32(&pcm);
        let raw = self.transcribe_loaded(model_id, &samples)?;
        let Some(cleanup_res) = self.accepted_transcript(&raw, mode) else {
            return Err("hallucination filter dropped output".into());
        };
        let duration_ms = u32::try_from(pcm.len() / 16).unwrap_or(u32::MAX);
        self.with_store(|store| {
            store
                .insert(&NewHistoryEntry {
                    duration_ms,
                    mode: mode.to_string(),
                    src_lang: source.src_lang.clone(),
                    dst_lang: source.dst_lang.clone(),
                    asr_model: model_id.to_string(),
                    mt_model: None,
                    llm_model: None,
                    app_id: source.app_id.clone(),
                    raw_text: raw,
                    final_text: cleanup_res.text,
                    insert_status: InsertStatus::Failed,
                    cleanup_flagged: cleanup_res.flagged,
                    audio_path: None,
                    pinned: false,
                    kind: "retranscribe".into(),
                })
                .map_err(|err| err.to_string())
        })
    }

    fn require_loaded_model(&self, model_id: &str) -> Result<(), String> {
        if model_id.is_empty() {
            return Err("model is not loaded".into());
        }
        let guard = self
            .inner
            .asr
            .lock()
            .map_err(|err| format!("asr lock: {err}"))?;
        match guard.as_ref() {
            Some(engine) if engine.model_id() == model_id => Ok(()),
            _ => Err("model is not loaded".into()),
        }
    }

    fn transcribe_loaded(&self, model_id: &str, samples: &[f32]) -> Result<String, String> {
        self.require_loaded_model(model_id)?;
        let guard = self
            .inner
            .asr
            .lock()
            .map_err(|err| format!("asr lock: {err}"))?;
        let engine = guard
            .as_ref()
            .ok_or_else(|| "model is not loaded".to_string())?;
        if engine.model_id() != model_id {
            return Err("model is not loaded".into());
        }
        engine
            .transcribe(samples, audio::TARGET_SAMPLE_RATE)
            .map_err(|err| err.to_string())
    }
}

/// Silence threshold before committing a >20s Two-Tier turn split, extended on incomplete clauses.
pub(crate) fn clausal_turn_pause_threshold(incomplete_boundary: bool) -> Duration {
    let extra_ms = if incomplete_boundary { 400 } else { 0 };
    Duration::from_millis(crate::vad::TURN_PAUSE_THRESHOLD_MS + extra_ms)
}

/// Whether single-pass streaming (no Tier-2) should flush and commit the current hypothesis now.
pub(crate) fn single_pass_pause_ready(
    incomplete_boundary: bool,
    is_endpoint: bool,
    silence_dur: Duration,
    pause_threshold: Duration,
) -> bool {
    if incomplete_boundary {
        silence_dur >= pause_threshold.max(Duration::from_millis(700))
    } else {
        is_endpoint || silence_dur >= pause_threshold
    }
}

/// Empty `requested` is the session mode captured at the start of the call.
/// The stored mode is this result, not a later read of the session mode.
fn resolved_mode(requested: &str, session: &str) -> Result<String, String> {
    let requested = requested.trim();
    let mode = if requested.is_empty() {
        session.trim()
    } else {
        requested
    };
    if !matches!(mode, "plain" | "clean" | "email" | "bullet" | "code") {
        return Err(format!("unknown mode: {mode}"));
    }
    Ok(mode.to_string())
}

/// Same mode and same model cannot be retranscribed. Missing audio is not decided here.
fn repeats_source_mode_and_model(
    source_mode: &str,
    source_model: &str,
    mode: &str,
    model_id: &str,
) -> bool {
    source_mode == mode && source_model == model_id
}

fn phrase_table(pairs: &[crate::config::Replacement]) -> Vec<crate::text::Replacement> {
    pairs
        .iter()
        .map(|pair| crate::text::Replacement {
            spoken: pair.spoken.clone(),
            written: pair.written.clone(),
        })
        .collect()
}

fn normalize_app_id(app_id: &str) -> Option<String> {
    if app_id.is_empty() {
        None
    } else {
        Some(app_id.to_string())
    }
}

fn snapshot_focus_at_start(st: &mut SessionRuntime) {
    st.app_id_at_start = st.focused_app.clone();
}

impl PipelineHandle {
    fn focused_is_terminal(&self) -> bool {
        self.inner
            .state
            .lock()
            .map(|st| {
                if let Some(app) = st.focused_app.as_deref() {
                    if let Some(profile) = self.inner.config.find_profile(app) {
                        if let Some(paste_with_shift) = profile.paste_with_shift {
                            return paste_with_shift;
                        }
                    }
                }
                insert::uses_terminal_paste(st.focused_app.as_deref())
            })
            .unwrap_or(false)
    }
}

fn note_paste_focus(st: &mut SessionRuntime, text: &str) {
    st.app_id_at_paste = st.focused_app.clone();
    st.last_inserted = Some(text.to_string());
}

/// Why listening started. Hold suppresses silence stop until the key release is a tap.
#[derive(Clone, Copy)]
enum ListenTrigger {
    /// HUD click or D-Bus Start/Toggle: not waiting for key release.
    Open,
    /// Dictate key went down. A tap release bumps `hold_epoch` so this does not stick.
    Hotkey { epoch: u64 },
}

fn hold_flag_for_listen(trigger: &ListenTrigger, hold_epoch: u64) -> bool {
    match *trigger {
        ListenTrigger::Open => false,
        ListenTrigger::Hotkey { epoch } => epoch == hold_epoch,
    }
}

/// `0` disables that one timer. It does not restore the FR-AUD-3 default.
fn configured_timeout(secs: u32) -> Option<Duration> {
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(u64::from(secs)))
    }
}

/// Hard cap on the single incomplete-clause grace extension in tap auto-stop mode.
const INCOMPLETE_CLAUSE_SILENCE_GRACE: Duration = Duration::from_millis(1000);

struct SilencePoll {
    fresh: Vec<f32>,
    end: usize,
    awaiting_hold: bool,
    latest_partial: String,
}

/// Time since the last energy-VAD speech frame. Fires only when not awaiting hold release.
struct SilenceWatch {
    limit: Option<Duration>,
    last_speech: Instant,
    pending: Vec<f32>,
    scanned: usize,
    grace_limit: Option<Duration>,
    grace_used: bool,
}

impl SilenceWatch {
    #[cfg(test)]
    fn new(limit: Option<Duration>, now: Instant) -> Self {
        Self::with_grace(limit, now, None)
    }

    fn with_grace(limit: Option<Duration>, now: Instant, grace_limit: Option<Duration>) -> Self {
        Self {
            limit,
            last_speech: now,
            pending: Vec::new(),
            scanned: 0,
            grace_limit,
            grace_used: false,
        }
    }

    /// Observe fresh PCM without partial text (delegates with empty partial).
    #[allow(dead_code)]
    fn observe(&mut self, now: Instant, fresh: &[f32], rate: i32, awaiting_hold: bool) -> bool {
        self.observe_with_partial(now, fresh, rate, awaiting_hold, "")
    }

    /// `fresh` is audio appended since the previous poll. Speech on the shared energy gate
    /// resets the clock; trailing incomplete clauses receive a single bounded grace window.
    fn observe_with_partial(
        &mut self,
        now: Instant,
        fresh: &[f32],
        rate: i32,
        awaiting_hold: bool,
        latest_partial: &str,
    ) -> bool {
        self.pending.extend_from_slice(fresh);
        let frame = audio::speech_frame_len(rate);
        if frame > 0 && self.pending.len() >= frame {
            let usable = self.pending.len() - (self.pending.len() % frame);
            if audio::contains_speech(&self.pending[..usable], rate) {
                self.last_speech = now;
                self.grace_used = false;
            }
            self.pending.drain(..usable);
        }
        let Some(limit) = self.limit else {
            return false;
        };
        if awaiting_hold {
            return false;
        }
        let elapsed = elapsed_since(now, self.last_speech);
        if elapsed < limit {
            return false;
        }
        if let Some(grace) = self.grace_limit {
            if !self.grace_used && crate::cleanup::ends_with_incomplete_clause_boundary(latest_partial)
            {
                self.grace_used = true;
            }
            if self.grace_used
                && crate::cleanup::ends_with_incomplete_clause_boundary(latest_partial)
                && elapsed < limit + grace
            {
                return false;
            }
        }
        true
    }
}

fn elapsed_since(now: Instant, then: Instant) -> Duration {
    now.checked_duration_since(then).unwrap_or(Duration::ZERO)
}

/// Maximum continuous turn kept for single-pass Tier-2 Stop reconciliation (20s @ 16 kHz).
const MAX_SINGLE_PASS_TURN_SAMPLES: usize = 20 * (audio::TARGET_SAMPLE_RATE as usize);

/// Left audio overlap carried across >20s chunk splits so boundary words stay intact (1.5s @ 16 kHz).
const LEFT_OVERLAP_SAMPLES: usize = (1.5 * audio::TARGET_SAMPLE_RATE as f64) as usize;

/// Hard cap for legacy 1.5s stop-tail tests (ADR-0011).
const MAX_STOP_TAIL_SAMPLES: usize = (1.5 * audio::TARGET_SAMPLE_RATE as f64) as usize; // 24_000 @ 16 kHz

/// Legacy stop-path helper retained for unit-test coverage of ≤1.5s tail slicing.
#[allow(dead_code)]
fn select_stop_tail_samples(samples_16k: &[f32], clause_start_sample: usize) -> &[f32] {
    let start = clause_start_sample.min(samples_16k.len());
    let tail = &samples_16k[start..];
    if tail.len() > MAX_STOP_TAIL_SAMPLES {
        &tail[tail.len() - MAX_STOP_TAIL_SAMPLES..]
    } else {
        tail
    }
}

/// Full-utterance Tier-2 turn window: keeps up to 20s of uncommitted speech (`clause_start_sample..`),
/// optionally prepending `LEFT_OVERLAP_SAMPLES` when continuing a >20s chunk split.
fn select_reconcile_turn_samples(
    samples_16k: &[f32],
    clause_start_sample: usize,
    include_left_overlap: bool,
) -> &[f32] {
    let clamped = clause_start_sample.min(samples_16k.len());
    let start = if include_left_overlap && clamped > 0 {
        clamped.saturating_sub(LEFT_OVERLAP_SAMPLES)
    } else {
        clamped
    };
    let slice = &samples_16k[start..];
    if slice.len() > MAX_SINGLE_PASS_TURN_SAMPLES {
        &slice[slice.len() - MAX_SINGLE_PASS_TURN_SAMPLES..]
    } else {
        slice
    }
}

/// Strip duplicated boundary words from `next_chunk` when `next_chunk` was decoded with
/// `LEFT_OVERLAP_SAMPLES` prepended from the tail of `prior_chunk`.
fn merge_overlap_words(prior_chunk: &str, next_chunk: &str) -> String {
    let core = |w: &str| {
        w.trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase()
    };
    let prior_words: Vec<String> = prior_chunk
        .split_whitespace()
        .map(core)
        .filter(|w| !w.is_empty())
        .collect();
    let next_tokens: Vec<&str> = next_chunk.split_whitespace().collect();
    if prior_words.is_empty() || next_tokens.is_empty() {
        return next_chunk.trim().to_string();
    }
    let next_cores: Vec<String> = next_tokens.iter().map(|t| core(t)).collect();
    let max_k = prior_words.len().min(next_cores.len()).min(12);
    for k in (1..=max_k).rev() {
        let suffix = &prior_words[prior_words.len() - k..];
        let prefix = &next_cores[..k];
        if suffix == prefix && (k >= 2 || prefix[0].len() >= 4) {
            return next_tokens[k..].join(" ");
        }
    }
    next_chunk.trim().to_string()
}

impl PipelineHandle {
    /// Non-blocking 5s dwell expiry timer (FR-VOC-3). Stale ids are ignored.
    ///
    /// Skipped under `cfg!(test)` so tokio test runtimes are not held open for 5s;
    /// tests call `end_dwell_now_for_test` / next-commit `on_dwell_expired` instead.
    /// No-ops when no Tokio runtime is available. Aborts any prior timer.
    pub fn schedule_dwell_expiry(&self, dwell_id: u64) {
        self.abort_dwell_timer();
        if cfg!(test) {
            trace!(dwell_id, "cfg(test): dwell timer not scheduled");
            return;
        }
        let handle = self.clone();
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            trace!(dwell_id, "no tokio runtime; dwell timer not scheduled");
            return;
        };
        let join = rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs_f32(crate::ibus::DWELL_SECS)).await;
            if let Err(err) = handle.on_dwell_expired(Some(dwell_id)) {
                warn!(error = %err, dwell_id, "dwell expiry failed");
            }
        });
        if let Ok(mut slot) = self.inner.dwell_timer_abort.lock() {
            *slot = Some(join.abort_handle());
        }
    }

    fn abort_dwell_timer(&self) {
        if let Ok(mut slot) = self.inner.dwell_timer_abort.lock() {
            if let Some(handle) = slot.take() {
                handle.abort();
            }
        }
    }

    /// Resolve active dwell: edits → finalize+learn+hot_swap; else → accept (ngrams + voice profile).
    ///
    /// `expected_id`: when `Some`, no-op if the active dwell id differs (stale timer) or is absent.
    /// When `None`, resolves whatever Observing dwell is present (next-commit / tests).
    pub fn on_dwell_expired(&self, expected_id: Option<u64>) -> Result<(), String> {
        // Drop the pending timer so early end (next commit / tests) does not hold the runtime.
        if expected_id.is_none() {
            self.abort_dwell_timer();
        }
        let decision = {
            let mut eng = self
                .inner
                .ibus_engine
                .lock()
                .map_err(|e| format!("ibus lock: {e}"))?;
            let Some(obs) = eng.active_dwell.as_mut() else {
                return Ok(());
            };
            if let Some(id) = expected_id {
                if obs.id != id {
                    return Ok(());
                }
            }
            if !matches!(obs.state, crate::ibus::DwellState::Observing) {
                return Ok(());
            }
            let has_edits = obs.backspace_count > 0 && !obs.typed_replacement.is_empty();
            if has_edits {
                let pairs = eng.finalize_dwell_corrections();
                DwellEnd::Learn(pairs)
            } else {
                let obs = eng
                    .active_dwell
                    .take()
                    .expect("active_dwell checked above");
                DwellEnd::Accept(obs)
            }
        };

        match decision {
            DwellEnd::Learn(pairs) => {
                if pairs.is_empty() {
                    // Edits filtered to nothing — treat as accept to avoid empty Corrected state.
                    if let Ok(mut eng) = self.inner.ibus_engine.lock() {
                        if let Some(obs) = eng.active_dwell.take() {
                            drop(eng);
                            return self.accept_taken_dwell(obs);
                        }
                    }
                    return Ok(());
                }
                self.with_store(|store| {
                    learn_dwell_corrections(store, &pairs)?;
                    Ok(())
                })?;
                let (screen, title) = self.harvest_terms();
                if let Err(err) = hot_swap_context_trie(self, &screen, &title) {
                    warn!(error = %err, "dwell learn trie hot-swap failed");
                }
                // Leave active_dwell in Corrected so undo_last can invalidate.
                Ok(())
            }
            DwellEnd::Accept(obs) => self.accept_taken_dwell(obs),
        }
    }

    fn accept_taken_dwell(&self, mut obs: crate::ibus::DwellObservation) -> Result<(), String> {
        // Sibling of `audio/` → `…/narad/voice_profile.json` in production (same as XDG)
        // and `temp/voice_profile.json` in tests (audio_dir is temp/audio).
        let profile_path = self
            .inner
            .audio_dir
            .parent()
            .unwrap_or(self.inner.audio_dir.as_path())
            .join("voice_profile.json");
        self.with_store(|store| {
            accept_dwell_utterance(store, &mut obs, &profile_path, None)?;
            Ok(())
        })?;
        if let Ok(mut eng) = self.inner.ibus_engine.lock() {
            eng.active_dwell = Some(obs);
        }
        Ok(())
    }

    /// Test/helper: immediately run the same path as the 5s timer / next-commit replace.
    pub fn end_dwell_now_for_test(&self) -> Result<(), String> {
        self.on_dwell_expired(None)
    }

    /// Start a dwell via IBus `commit_text` without scheduling the 5s timer (CSI tests).
    /// Production `commit_clause` / preedit-commit paths call `schedule_dwell_expiry`.
    pub fn commit_text_start_dwell(&self, text: &str) -> String {
        if let Err(err) = self.on_dwell_expired(None) {
            warn!(error = %err, "prior dwell end before commit_text_start_dwell failed");
        }
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            ibus.commit_text(text)
        } else {
            text.to_string()
        }
    }

    /// Test/helper: mark the session LISTENING so pump/commit gates can run without capture.
    pub fn force_listening_for_test(&self) {
        if let Ok(mut st) = self.inner.state.lock() {
            st.dbus_state = SessionState::LISTENING.to_string();
            st.utterance_mode = "plain".to_string();
            st.listen_started = Some(Instant::now());
            st.cancel.store(false, Ordering::SeqCst);
        }
    }

    /// Test helper: filter `window_name` like dictate harvest and store `harvest_title_terms`.
    pub fn set_harvest_window_name_for_test(&self, window_name: &str) {
        let dict_set: HashSet<String> = self
            .inner
            .config
            .vocabulary
            .iter()
            .map(|r| r.written.to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect();
        let title = context::tokens_from_window_title(window_name, &dict_set);
        if let Ok(mut st) = self.inner.state.lock() {
            st.harvest_title_terms = title;
        }
    }

    /// Test/helper: emit an IBus `UpdatePreeditText`-equivalent update on the engine.
    pub fn update_preedit_for_test(&self, text: &str) {
        if let Ok(mut ibus) = self.inner.ibus_engine.lock() {
            let len = text.len() as u32;
            ibus.update_preedit(text, len, true);
        }
    }
}

enum DwellEnd {
    Learn(Vec<(String, String)>),
    Accept(crate::ibus::DwellObservation),
}

/// Persist Myers-filtered correction pairs into `auto_corrections` (Pillar 1).
pub fn learn_dwell_corrections(
    store: &mut HistoryStore,
    pairs: &[(String, String)],
) -> Result<usize, String> {
    let mut n = 0;
    for (mis, cor) in pairs {
        store
            .upsert_auto_correction(mis, cor)
            .map_err(|e| e.to_string())?;
        n += 1;
    }
    Ok(n)
}

/// Soft-delete learned pairs on Ctrl+Z / UndoLast (Pillar 1).
pub fn undo_dwell_corrections(
    store: &mut HistoryStore,
    pairs: &[(String, String)],
) -> Result<(), String> {
    for (mis, cor) in pairs {
        store
            .invalidate_auto_correction(mis, cor)
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// True when the clause is mostly one repeated token (beam-loop garbage).
///
/// Skipping n-gram ingest for these prevents CSI from reinforcing HUD/hotkey
/// chrome loops (`Super Super Super…`, `mic mic…`).
pub fn is_repetition_loop_utterance(tokens: &[&str]) -> bool {
    if tokens.len() < 4 {
        return false;
    }
    let mut best = 0usize;
    let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for t in tokens {
        let c = counts.entry(*t).and_modify(|n| *n += 1).or_insert(1);
        best = best.max(*c);
    }
    // ≥4 copies of one token, or ≥50% of the utterance is one token.
    best >= 4 || (best * 2 >= tokens.len())
}

/// Accept utterance after dwell expiry: n-grams + voice profile (Pillars 3–4).
pub fn accept_dwell_utterance(
    store: &mut HistoryStore,
    obs: &mut crate::ibus::DwellObservation,
    profile_path: &Path,
    acoustic: Option<(f32, f32, f32)>,
) -> Result<(), String> {
    let tokens: Vec<String> = obs
        .clause_text
        .split_whitespace()
        .map(|w| {
            w.trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
                .to_ascii_lowercase()
        })
        .filter(|w| !w.is_empty())
        .collect();
    let token_refs: Vec<&str> = tokens.iter().map(String::as_str).collect();
    if token_refs.len() >= 2 && !is_repetition_loop_utterance(&token_refs) {
        store
            .increment_ngrams(&token_refs)
            .map_err(|e| e.to_string())?;
    }

    let prior = audio::load_voice_profile(profile_path);
    let updated = match acoustic {
        Some((f0, tempo, snr)) => audio::update_voice_profile_on_accept(&prior, f0, tempo, snr),
        None => {
            // Heuristic tempo from word count over a nominal 1s clause when no DSP stats.
            let tempo = (tokens.len() as f32 * 1.35).clamp(1.0, 8.0);
            audio::update_voice_profile_on_accept(&prior, prior.f0_mean, tempo, prior.snr_db)
        }
    };
    audio::save_voice_profile(profile_path, &updated).map_err(|e| e.to_string())?;
    obs.mark_accepted();
    Ok(())
}

/// Context section for the next harvest: prefer on-disk config.toml, else in-memory.
fn effective_context_config(in_memory: &NaradConfig) -> crate::config::ContextConfig {
    match crate::config::resolve_config_path() {
        Some(path) if path.is_file() => crate::config::load(&path)
            .map(|c| c.context)
            .unwrap_or_else(|_| in_memory.context.clone()),
        _ => in_memory.context.clone(),
    }
}

/// Hot-swap rebuilt trie into the two-tier engine when present (Pillar 2).
pub fn hot_swap_context_trie(
    handle: &PipelineHandle,
    screen_terms: &[String],
    title_terms: &[String],
) -> Result<(), String> {
    let focused = handle
        .inner
        .state
        .lock()
        .ok()
        .and_then(|st| st.focused_app.clone());
    let trie = match handle.with_store(|store| {
        Ok(asr::rebuild_context_trie(
            store,
            &handle.inner.config,
            focused.as_deref(),
            screen_terms,
            title_terms,
        ))
    }) {
        Ok(trie) => trie,
        Err(err) => {
            warn!(error = %err, "store lock failed; falling back to config/harvest trie");
            asr::rebuild_context_trie_without_store(
                &handle.inner.config,
                focused.as_deref(),
                screen_terms,
                title_terms,
            )
        }
    };
    let shared = Arc::new(trie);
    handle.set_online_context_trie(Arc::clone(&shared));
    Ok(())
}

/// Clears the file-transcription flag when the call returns, including on error.
struct FileTranscription {
    inner: Arc<PipelineInner>,
}

impl Drop for FileTranscription {
    fn drop(&mut self) {
        self.inner.transcribing.store(false, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use narad_core::store::HistoryStore;
    use tempfile::TempDir;

    #[test]
    fn transcript_filters_hallucinations_then_formats() {
        let mut cfg = NaradConfig::default();
        cfg.replacements.push(crate::config::Replacement {
            spoken: "hi".into(),
            written: "hello".into(),
        });
        cfg.vocabulary.push(crate::config::Replacement {
            spoken: "nar ad".into(),
            written: "Narad".into(),
        });
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
        let pipe = PipelineHandle::new(cfg, store, None, dir.path().join("audio"));

        assert!(pipe.accepted_transcript("thanks for watching", "plain").is_none());
        assert_eq!(
            pipe.accepted_transcript("hi period", "plain").map(|r| r.text).as_deref(),
            Some("hello.")
        );
        assert_eq!(
            pipe.accepted_transcript("nar ad", "plain").map(|r| r.text).as_deref(),
            Some("Narad")
        );
        assert_eq!(
            pipe.accepted_transcript("camel case user name", "plain").map(|r| r.text).as_deref(),
            Some("userName")
        );
        assert_eq!(
            pipe.accepted_transcript("hello world", "plain").map(|r| r.text).as_deref(),
            Some("hello world")
        );
    }

    fn test_pipe() -> (TempDir, PipelineHandle) {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
        let pipe = PipelineHandle::new(
            NaradConfig::default(),
            store,
            None,
            dir.path().join("audio"),
        );
        (dir, pipe)
    }

    #[test]
    fn runtime_model_listing_and_switching() {
        let (_dir, pipe) = test_pipe();
        assert_eq!(pipe.active_engine().expect("active engine"), "parakeet-ctc-110m-int8");

        let models = pipe.list_models().expect("list models");
        assert!(!models.is_empty(), "models list should not be empty");
        assert!(
            models.iter().any(|m| m.is_active && m.id == "parakeet-ctc-110m-int8"),
            "default model should be listed as active"
        );

        // Unsupported model type rejected
        let bad_type = pipe.set_active_model("invalid_type", "parakeet-ctc-110m-int8");
        assert!(bad_type.is_err());

        // Empty model id rejected
        let empty_id = pipe.set_active_model("asr", "   ");
        assert!(empty_id.is_err());

        // Non-existent model pack rejected
        let non_existent = pipe.set_active_model("asr", "non_existent_model_xyz");
        assert!(non_existent.is_err());
    }

    #[test]
    fn file_row_records_kind_duration_and_optional_wav() {
        let samples = [0.5f32; 16];
        let (dir, pipe) = test_pipe();
        let id = pipe
            .store_file_row("bullet", "", "hello file", "hello file", false, &samples)
            .expect("store");
        let row = pipe
            .with_store(|store| store.get(id).map_err(|err| err.to_string()))
            .expect("get")
            .expect("row");
        assert_eq!(row.kind, "file");
        assert_eq!(row.insert_status.as_str(), "failed");
        assert_eq!(row.duration_ms, 1);
        assert_eq!(row.mode, "bullet");
        assert_eq!(row.final_text, "hello file");
        assert!(row.audio_path.as_deref().unwrap_or("").is_empty());
        assert!(!dir.path().join("audio").join(format!("{id}.wav")).exists());

        let mut cfg = NaradConfig::default();
        cfg.history.retain_audio = true;
        let kept = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(kept.path().join("t.db")).expect("open");
        let pipe = PipelineHandle::new(cfg, store, None, kept.path().join("audio"));
        let id = pipe
            .store_file_row("bullet", "", "hello file", "hello file", false, &samples)
            .expect("store");
        let row = pipe
            .with_store(|store| store.get(id).map_err(|err| err.to_string()))
            .expect("get")
            .expect("row");
        let bytes = std::fs::read(row.audio_path.expect("audio")).expect("wav");
        let pcm = crate::retained::decode_pcm16_wav(&bytes).expect("decode");
        assert_eq!(pcm[0], 16384);
    }

    #[tokio::test]
    async fn file_transcribe_refuses_translation_and_overlap() {
        let (_dir, pipe) = test_pipe();
        let err = pipe
            .transcribe("/no/such/clip.mp3", "plain", "hi")
            .expect_err("hi");
        assert!(err.contains("translation is a Phase 3 feature"), "{err}");
        assert_eq!(row_count(&pipe), 0);

        pipe.inner.transcribing.store(true, Ordering::SeqCst);
        let err = pipe
            .transcribe("/no/such/clip.mp3", "", "")
            .expect_err("busy");
        assert!(err.contains("transcription in progress"), "{err}");
        assert_eq!(row_count(&pipe), 0);

        let err = pipe
            .begin_listen(None, ListenTrigger::Open)
            .await
            .expect_err("listen");
        assert!(err.contains("transcription in progress"), "{err}");
        let st = pipe.inner.state.lock().expect("state");
        assert!(st.capture.is_none());
        assert_ne!(st.dbus_state, SessionState::LISTENING);
    }

    #[test]
    fn resolved_mode_trims_or_uses_the_session_mode() {
        assert_eq!(resolved_mode("  code ", "plain").expect("code"), "code");
        assert_eq!(resolved_mode("", "bullet").expect("bullet"), "bullet");
        let err = resolved_mode("nope", "plain").expect_err("nope");
        assert!(err.contains("unknown mode: nope"), "{err}");
    }

    #[test]
    fn repetition_loop_utterance_detects_beam_chrome_spam() {
        assert!(!is_repetition_loop_utterance(&["hello", "world"]));
        assert!(!is_repetition_loop_utterance(&[
            "super", "super", "super"
        ])); // need ≥4
        assert!(is_repetition_loop_utterance(&[
            "super", "super", "super", "super", "for", "those"
        ]));
        assert!(is_repetition_loop_utterance(&[
            "mic", "mic", "mic", "mic", "mic", "mic", "desk"
        ]));
        assert!(!is_repetition_loop_utterance(&[
            "csi", "only", "learns", "from", "live", "dwell"
        ]));
    }

    #[test]
    fn set_mode_accepts_code_and_rejects_unknown() {
        let (_dir, pipe) = test_pipe();
        pipe.set_mode("code").expect("code");
        assert_eq!(pipe.snapshot_props().expect("props").1, "code");
        pipe.set_mode("  email  ").expect("trimmed");
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");
        let err = pipe.set_mode("nope").expect_err("nope");
        assert!(err.contains("unknown mode: nope"), "{err}");
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");
        let padded = pipe.set_mode("  nope  ").expect_err("padded");
        assert!(padded.contains("unknown mode: nope"), "{padded}");
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");
        assert_eq!(pipe.config().general.active_mode, "plain");
    }

    #[test]
    fn set_mode_while_listening_keeps_the_utterance_mode() {
        let (_dir, pipe) = test_pipe();
        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.mode = "plain".into();
            st.utterance_mode = "plain".into();
        }
        pipe.set_mode("email").expect("email");
        let st = pipe.inner.state.lock().expect("state");
        assert_eq!(st.utterance_mode, "plain");
        assert_eq!(st.mode, "email");
    }

    #[test]
    fn retained_dictation_stores_the_recognizer_samples() {
        let dir = TempDir::new().expect("tempdir");
        let mut cfg = NaradConfig::default();
        cfg.history.retain_audio = true;
        let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
        let audio = dir.path().join("audio");
        let pipe = PipelineHandle::new(cfg, store, None, audio.clone());
        let id = pipe
            .record_dictation(
                12,
                "plain".into(),
                "test".into(),
                "hello".into(),
                "hello".into(),
                false,
                InsertOutcome::Inserted,
                &[0.5],
            )
            .expect("record")
            .expect("id");
        let stored = pipe
            .with_store(|store| store.get(id).map_err(|err| err.to_string()))
            .expect("store")
            .expect("row");
        let wav = audio.join(format!("{id}.wav"));
        assert_eq!(stored.audio_path.as_deref(), Some(wav.to_str().unwrap()));
        let bytes = std::fs::read(wav).expect("wav");
        assert_eq!(&bytes[44..], &[0x00, 0x40]);
    }

    #[test]
    fn same_mode_and_model_refuses_and_a_different_mode_allows() {
        assert!(repeats_source_mode_and_model(
            "plain",
            "parakeet-ctc-110m-int8",
            "plain",
            "parakeet-ctc-110m-int8"
        ));
        assert!(!repeats_source_mode_and_model(
            "plain",
            "parakeet-ctc-110m-int8",
            "email",
            "parakeet-ctc-110m-int8"
        ));
    }

    #[test]
    fn retranscribe_without_audio_errors_and_keeps_the_row_count_while_paused() {
        let (_dir, pipe) = test_pipe();
        pipe.set_paused(true).expect("pause");
        let id = insert_hello(&pipe);
        assert_eq!(
            pipe.retranscribe(id, "email", "other-model")
                .expect_err("no audio"),
            "no audio"
        );
        assert_eq!(row_count(&pipe), 1);
    }

    #[test]
    fn retranscribe_same_mode_and_model_adds_no_row() {
        let (dir, pipe) = test_pipe();
        let id = insert_hello(&pipe);
        let audio = dir.path().join("audio");
        let wav = crate::retained::write_retained_wav(&audio, id, &[0.5]).expect("wav");
        let before = std::fs::read(&wav).expect("read");
        pipe.with_store(|store| {
            store
                .set_audio_path(id, wav.to_str().unwrap())
                .map_err(|err| err.to_string())
        })
        .expect("path");
        assert_eq!(
            pipe.retranscribe(id, "plain", "test").expect_err("same"),
            "same mode and model"
        );
        assert_eq!(row_count(&pipe), 1);
        let stored = pipe
            .with_store(|store| store.get(id).map_err(|err| err.to_string()))
            .expect("store")
            .expect("row");
        assert_eq!(stored.kind, "dictation");
        assert_eq!(stored.audio_path.as_deref(), Some(wav.to_str().unwrap()));
        assert_eq!(std::fs::read(&wav).expect("still"), before);
    }

    fn row_count(pipe: &PipelineHandle) -> usize {
        pipe.with_store(|store| Ok(store.list(0, 50).map_err(|err| err.to_string())?.len()))
            .expect("count")
    }

    fn mark_started(pipe: &PipelineHandle) {
        let mut st = pipe.inner.state.lock().expect("state");
        snapshot_focus_at_start(&mut st);
    }

    fn insert_hello(pipe: &PipelineHandle) -> i64 {
        pipe.commit_dictation(
            10,
            "plain".into(),
            "test".into(),
            "hello".into(),
            "hello".into(),
            false,
            InsertStatus::Success,
        )
        .expect("insert")
    }

    fn stored_app(pipe: &PipelineHandle, id: i64) -> Option<String> {
        pipe.with_store(|store| {
            Ok(store
                .get(id)
                .map_err(|e| e.to_string())?
                .expect("row")
                .app_id)
        })
        .expect("store")
    }

    #[test]
    fn reported_focus_is_what_the_next_insert_stores() {
        let (_dir, pipe) = test_pipe();

        mark_started(&pipe);
        let id = insert_hello(&pipe);
        assert!(id > 0);
        assert_eq!(stored_app(&pipe, id), None);
        assert_eq!(pipe.inner.state.lock().unwrap().app_id_at_paste, None);

        pipe.report_focus("").expect("clear");
        mark_started(&pipe);
        let id = insert_hello(&pipe);
        assert!(id > 0);
        assert_eq!(stored_app(&pipe, id), None);

        pipe.report_focus("org.gnome.TextEditor").expect("report");
        mark_started(&pipe);
        pipe.report_focus("org.gnome.Terminal")
            .expect("later focus");
        let id = insert_hello(&pipe);
        assert!(id > 0);
        assert_eq!(
            stored_app(&pipe, id).as_deref(),
            Some("org.gnome.TextEditor")
        );
        assert_eq!(
            pipe.inner.state.lock().unwrap().app_id_at_paste.as_deref(),
            Some("org.gnome.Terminal")
        );
    }

    /// Stand-in for `insert::insert_text`: non-empty text pastes successfully.
    fn paste_success(text: &str) -> InsertOutcome {
        assert!(!text.is_empty());
        InsertOutcome::Inserted
    }

    fn history_len(pipe: &PipelineHandle) -> usize {
        pipe.with_store(|store| {
            store
                .list(0, 50)
                .map(|rows| rows.len())
                .map_err(|e| e.to_string())
        })
        .expect("history len")
    }

    fn dictate(pipe: &PipelineHandle, text: &str) -> Result<Option<i64>, String> {
        let outcome = paste_success(text);
        pipe.record_dictation(
            12,
            "plain".into(),
            "test".into(),
            text.into(),
            text.into(),
            false,
            outcome,
            &[],
        )
    }

    #[tokio::test]
    async fn paste_last_picks_newest_final() {
        use std::sync::{Arc, Mutex};

        let (_dir, pipe) = test_pipe();
        let log = Arc::new(Mutex::new(Vec::new()));

        pipe.paste_last().await.expect("empty history");
        assert!(log.lock().expect("log").is_empty());
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::ERROR);

        let older = pipe
            .commit_dictation(
                10,
                "plain".into(),
                "test".into(),
                "older raw".into(),
                "older final".into(),
                false,
                InsertStatus::Success,
            )
            .expect("older");
        let newest = pipe
            .commit_dictation(
                11,
                "plain".into(),
                "test".into(),
                "newest raw".into(),
                "newest final".into(),
                false,
                InsertStatus::Skipped,
            )
            .expect("newest copied");
        assert!(newest > older);

        insert::with_test_inserts(Arc::clone(&log), pipe.paste_last())
            .await
            .expect("paste newest");
        assert_eq!(log.lock().expect("log").as_slice(), ["newest final"]);
        let status = pipe
            .with_store(|store| {
                Ok(store
                    .get(newest)
                    .map_err(|e| e.to_string())?
                    .expect("row")
                    .insert_status)
            })
            .expect("status");
        assert_eq!(status, InsertStatus::Skipped);
        assert_eq!(history_len(&pipe), 2);

        pipe.commit_dictation(
            12,
            "plain".into(),
            "test".into(),
            "blank raw".into(),
            String::new(),
            false,
            InsertStatus::Success,
        )
        .expect("empty final");
        pipe.paste_last().await.expect("no final text");
        assert_eq!(log.lock().expect("log").as_slice(), ["newest final"]);
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::ERROR);
    }

    fn count_backspaces(keys: &[i32]) -> usize {
        assert!(keys.iter().all(|key| *key == insert::KEY_BACKSPACE));
        keys.len()
    }

    async fn undo_with_keys(pipe: &PipelineHandle) -> (HudOutcome, Vec<i32>) {
        let log = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let outcome = insert::with_test_backspaces(std::sync::Arc::clone(&log), pipe.undo_last())
            .await
            .expect("undo");
        let keys = log.lock().expect("keys").clone();
        (outcome, keys)
    }

    fn commit_text(pipe: &PipelineHandle, text: &str, status: InsertStatus) -> i64 {
        pipe.commit_dictation(
            10,
            "plain".into(),
            "test".into(),
            text.into(),
            text.into(),
            false,
            status,
        )
        .expect("commit")
    }

    #[tokio::test]
    async fn undo_last_matching_focus_deletes_each_scalar() {
        let (_dir, pipe) = test_pipe();
        let text = "café";
        pipe.report_focus("org.gnome.TextEditor").expect("focus");
        commit_text(&pipe, text, InsertStatus::Success);

        let (outcome, keys) = undo_with_keys(&pipe).await;
        assert_eq!(outcome, HudOutcome::Undone(text.into()));
        assert_eq!(outcome.deleted_text(), Some(text));
        assert_eq!(pipe.outcome_detail().expect("detail"), text);
        assert_eq!(count_backspaces(&keys), text.chars().count());
        assert_ne!(text.chars().count(), text.len());
        assert_eq!(
            pipe.snapshot_props().expect("props").0,
            SessionState::UNDONE
        );
    }

    #[tokio::test]
    async fn undo_last_refuses_when_focus_app_differs() {
        let (_dir, pipe) = test_pipe();
        pipe.report_focus("org.gnome.TextEditor").expect("focus");
        commit_text(&pipe, "hello", InsertStatus::Success);
        pipe.report_focus("org.gnome.Terminal").expect("other app");

        let outcome = pipe.undo_last().await.expect("refuse");
        assert_eq!(outcome, HudOutcome::Error);
        assert!(outcome.deleted_text().is_none());
        assert_eq!(pipe.outcome_detail().expect("detail"), "App changed");
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::ERROR);

        pipe.report_focus("org.gnome.TextEditor").expect("back");
        let (outcome, keys) = undo_with_keys(&pipe).await;
        assert_eq!(outcome.deleted_text(), Some("hello"));
        assert_eq!(count_backspaces(&keys), "hello".chars().count());
    }

    #[tokio::test]
    async fn undo_last_refuses_when_paste_app_id_is_missing() {
        let (_dir, pipe) = test_pipe();
        commit_text(&pipe, "hello", InsertStatus::Success);
        assert!(pipe.inner.state.lock().unwrap().app_id_at_paste.is_none());
        pipe.report_focus("org.gnome.TextEditor")
            .expect("later focus");

        let outcome = pipe.undo_last().await.expect("refuse");
        assert_eq!(outcome, HudOutcome::Error);
        assert_eq!(pipe.outcome_detail().expect("detail"), "Focus unknown");
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::ERROR);
    }

    #[tokio::test]
    async fn undo_last_refuses_when_current_focus_is_missing() {
        let (_dir, pipe) = test_pipe();
        pipe.report_focus("org.gnome.TextEditor").expect("focus");
        commit_text(&pipe, "hello", InsertStatus::Success);
        pipe.report_focus("").expect("clear");

        let outcome = pipe.undo_last().await.expect("refuse");
        assert_eq!(outcome, HudOutcome::Error);
        assert_eq!(pipe.outcome_detail().expect("detail"), "Focus unknown");
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::ERROR);
    }

    #[tokio::test]
    async fn undo_last_skips_copied_rows() {
        let (_dir, pipe) = test_pipe();
        pipe.report_focus("org.gnome.TextEditor").expect("focus");
        commit_text(&pipe, "only copied", InsertStatus::Skipped);
        let outcome = pipe.undo_last().await.expect("no insertion");
        assert_eq!(outcome, HudOutcome::Error);
        assert_eq!(pipe.outcome_detail().expect("detail"), "Nothing to undo");

        let text = "café";
        commit_text(&pipe, text, InsertStatus::Success);
        commit_text(&pipe, "copied-row", InsertStatus::Skipped);
        let (outcome, keys) = undo_with_keys(&pipe).await;
        assert_eq!(outcome, HudOutcome::Undone(text.into()));
        assert_eq!(count_backspaces(&keys), text.chars().count());
        assert_ne!(count_backspaces(&keys), "copied-row".chars().count());
    }

    #[tokio::test]
    async fn undo_last_undoes_a_successful_paste_last() {
        use std::sync::{Arc, Mutex};

        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));

        pipe.report_focus("org.gnome.TextEditor").expect("focus");
        commit_text(&pipe, "old", InsertStatus::Success);
        commit_text(&pipe, "néw", InsertStatus::Skipped);
        insert::with_test_inserts(Arc::clone(&pasted), pipe.paste_last())
            .await
            .expect("paste");
        assert_eq!(pasted.lock().expect("pasted").as_slice(), ["néw"]);

        let (outcome, keys) = undo_with_keys(&pipe).await;
        assert_eq!(outcome, HudOutcome::Undone("néw".into()));
        assert_eq!(count_backspaces(&keys), "néw".chars().count());
        assert_ne!("néw".chars().count(), "néw".len());
        assert_eq!(pasted.lock().expect("pasted").as_slice(), ["néw"]);
        assert_eq!(
            pipe.snapshot_props().expect("props").0,
            SessionState::UNDONE
        );
    }

    #[tokio::test]
    async fn copied_paste_hint_follows_the_focused_app() {
        use std::sync::{Arc, Mutex};

        let (_dir, pipe) = test_pipe();
        commit_text(&pipe, "hello", InsertStatus::Skipped);
        let log = Arc::new(Mutex::new(Vec::new()));
        let chords = Arc::new(Mutex::new(Vec::new()));

        pipe.report_focus("org.gnome.Terminal").expect("terminal");
        insert::with_test_copied_inserts(Arc::clone(&log), Arc::clone(&chords), pipe.paste_last())
            .await
            .expect("terminal copy");
        assert_eq!(log.lock().expect("log").as_slice(), ["hello"]);
        assert_eq!(chords.lock().expect("chords").as_slice(), [true]);
        assert_eq!(pipe.outcome_detail().expect("detail"), "Ctrl+Shift+V");
        assert_eq!(
            pipe.snapshot_props().expect("props").0,
            SessionState::COPIED
        );

        pipe.report_focus("kgx").expect("console");
        insert::with_test_copied_inserts(Arc::clone(&log), Arc::clone(&chords), pipe.paste_last())
            .await
            .expect("console copy");

        pipe.report_focus("org.gnome.gedit").expect("editor");
        insert::with_test_copied_inserts(Arc::clone(&log), Arc::clone(&chords), pipe.paste_last())
            .await
            .expect("editor copy");
        assert_eq!(
            chords.lock().expect("chords").as_slice(),
            [true, true, false]
        );
        assert_eq!(pipe.outcome_detail().expect("detail"), "Ctrl+V");
        assert_eq!(
            pipe.snapshot_props().expect("props").0,
            SessionState::COPIED
        );
    }

    #[test]
    fn paused_dictation_pastes_without_a_row_and_unpaused_inserts() {
        let (_dir, pipe) = test_pipe();
        pipe.set_paused(true).expect("pause");
        assert!(pipe.snapshot_props().expect("props").2);

        let paused_id = dictate(&pipe, "hello").expect("paused dictation succeeds");
        assert!(paused_id.is_none());
        assert_eq!(history_len(&pipe), 0);

        let copied = pipe
            .record_dictation(
                12,
                "plain".into(),
                "test".into(),
                "hello".into(),
                "hello".into(),
                false,
                InsertOutcome::Copied,
                &[],
            )
            .expect("paused copy succeeds");
        assert!(copied.is_none());
        assert_eq!(history_len(&pipe), 0);

        // Ungated writer still inserts while paused (future transcribe / re-insert).
        let explicit = insert_hello(&pipe);
        assert!(explicit > 0);
        assert_eq!(history_len(&pipe), 1);

        pipe.set_paused(false).expect("unpause");
        assert!(!pipe.snapshot_props().expect("props").2);
        let id = dictate(&pipe, "hello")
            .expect("unpaused dictation")
            .expect("history id");
        assert!(id > 0);
        assert_eq!(history_len(&pipe), 2);
        let final_text = pipe
            .with_store(|store| {
                Ok(store
                    .get(id)
                    .map_err(|e| e.to_string())?
                    .expect("row")
                    .final_text)
            })
            .expect("row");
        assert_eq!(final_text, "hello");
    }

    #[test]
    fn zero_disables_one_timer_without_restoring_defaults() {
        assert_eq!(configured_timeout(0), None);
        assert_eq!(configured_timeout(2), Some(Duration::from_secs(2)));
        assert_eq!(configured_timeout(300), Some(Duration::from_secs(300)));
        assert_ne!(configured_timeout(0), Some(Duration::from_secs(2)));
        assert_ne!(configured_timeout(0), Some(Duration::from_secs(300)));
    }

    #[test]
    fn hud_listen_is_not_a_hold_and_a_late_tap_clears_it() {
        assert!(!hold_flag_for_listen(&ListenTrigger::Open, 0));
        assert!(hold_flag_for_listen(&ListenTrigger::Hotkey { epoch: 3 }, 3));
        // Tap release bumps `hold_epoch` before begin_listen commits the flag.
        assert!(!hold_flag_for_listen(
            &ListenTrigger::Hotkey { epoch: 3 },
            4
        ));
    }

    fn quiet_frame() -> Vec<f32> {
        vec![0.0; audio::speech_frame_len(audio::TARGET_SAMPLE_RATE)]
    }

    fn speech_frame() -> Vec<f32> {
        vec![0.2; audio::speech_frame_len(audio::TARGET_SAMPLE_RATE)]
    }

    #[test]
    fn tap_and_hud_stop_after_silence_but_hold_does_not() {
        let t0 = Instant::now();
        let limit = configured_timeout(2);
        let mut watch = SilenceWatch::new(limit, t0);
        let rate = audio::TARGET_SAMPLE_RATE;
        let quiet = quiet_frame();

        assert!(!watch.observe(t0, &quiet, rate, false));
        assert!(!watch.observe(t0 + Duration::from_millis(1_999), &quiet, rate, false));
        assert!(watch.observe(t0 + Duration::from_secs(2), &quiet, rate, false));

        let mut held = SilenceWatch::new(limit, t0);
        assert!(!held.observe(t0 + Duration::from_secs(10), &quiet, rate, true));
        // Key released as a tap: silence already exceeded, so stop on the next poll.
        assert!(held.observe(t0 + Duration::from_secs(10), &quiet, rate, false));
    }

    #[test]
    fn speech_resets_silence_stop_and_zero_never_stops() {
        let t0 = Instant::now();
        let mut watch = SilenceWatch::new(configured_timeout(2), t0);
        let rate = audio::TARGET_SAMPLE_RATE;

        assert!(!watch.observe(t0 + Duration::from_secs(1), &speech_frame(), rate, false));
        assert!(!watch.observe(t0 + Duration::from_secs(2), &quiet_frame(), rate, false));
        assert!(watch.observe(t0 + Duration::from_secs(3), &quiet_frame(), rate, false));

        let mut off = SilenceWatch::new(configured_timeout(0), t0);
        assert!(!off.observe(t0 + Duration::from_secs(30), &quiet_frame(), rate, false));
    }

    #[test]
    fn continuous_mode_unattended_silence_timeout_and_pause_behavior() {
        let t0 = Instant::now();
        // In continuous mode, limit is 30s unattended failsafe
        let mut continuous_watch = SilenceWatch::new(configured_timeout(30), t0);
        let rate = audio::TARGET_SAMPLE_RATE;
        let quiet = quiet_frame();

        // 2s pause does NOT trigger cutoff in continuous mode
        assert!(!continuous_watch.observe(t0 + Duration::from_secs(2), &quiet, rate, false));
        // 10s thinking pause does NOT trigger cutoff
        assert!(!continuous_watch.observe(t0 + Duration::from_secs(10), &quiet, rate, false));
        // 29s pause does NOT trigger cutoff
        assert!(!continuous_watch.observe(t0 + Duration::from_secs(29), &quiet, rate, false));
        // 30s unattended silence triggers safety cutoff
        assert!(continuous_watch.observe(t0 + Duration::from_secs(30), &quiet, rate, false));
    }

    #[test]
    fn incomplete_clause_boundary_grants_bounded_tap_grace_and_resets_on_speech() {
        let t0 = Instant::now();
        let rate = audio::TARGET_SAMPLE_RATE;
        let quiet = quiet_frame();
        let mut watch = SilenceWatch::with_grace(
            configured_timeout(2),
            t0,
            Some(INCOMPLETE_CLAUSE_SILENCE_GRACE),
        );

        // Trailing conjunction "because" delays tap auto-stop past 2s up to 3s cap.
        assert!(!watch.observe_with_partial(
            t0 + Duration::from_secs(2),
            &quiet,
            rate,
            false,
            "I left early because",
        ));
        assert!(!watch.observe_with_partial(
            t0 + Duration::from_millis(2_900),
            &quiet,
            rate,
            false,
            "I left early because",
        ));
        assert!(watch.observe_with_partial(
            t0 + Duration::from_secs(3),
            &quiet,
            rate,
            false,
            "I left early because",
        ));

        // Speech resumes before grace expires -> clock & grace both reset.
        let mut resumed = SilenceWatch::with_grace(
            configured_timeout(2),
            t0,
            Some(INCOMPLETE_CLAUSE_SILENCE_GRACE),
        );
        assert!(!resumed.observe_with_partial(
            t0 + Duration::from_secs(2),
            &quiet,
            rate,
            false,
            "send it to,",
        ));
        assert!(!resumed.observe_with_partial(
            t0 + Duration::from_millis(2_500),
            &speech_frame(),
            rate,
            false,
            "send it to, Bob.",
        ));
        // Complete clause ends cleanly right at 2s (t = 4.5s) without extra grace.
        assert!(resumed.observe_with_partial(
            t0 + Duration::from_millis(4_500),
            &quiet,
            rate,
            false,
            "send it to, Bob.",
        ));

        // Partial completes into a finished clause mid-grace (no new speech needed) -> stops immediately.
        let mut completed_mid_grace = SilenceWatch::with_grace(
            configured_timeout(2),
            t0,
            Some(INCOMPLETE_CLAUSE_SILENCE_GRACE),
        );
        assert!(!completed_mid_grace.observe_with_partial(
            t0 + Duration::from_secs(2),
            &quiet,
            rate,
            false,
            "I left early because",
        ));
        assert!(completed_mid_grace.observe_with_partial(
            t0 + Duration::from_millis(2_400),
            &quiet,
            rate,
            false,
            "I left early because it rained.",
        ));

        // Continuous mode (grace_limit = None) keeps 30s safety cutoff unaffected by incomplete clauses.
        let mut continuous = SilenceWatch::with_grace(configured_timeout(30), t0, None);
        assert!(!continuous.observe_with_partial(
            t0 + Duration::from_secs(29),
            &quiet,
            rate,
            false,
            "paused on and",
        ));
        assert!(continuous.observe_with_partial(
            t0 + Duration::from_secs(30),
            &quiet,
            rate,
            false,
            "paused on and",
        ));
    }

    #[test]
    fn accepted_transcript_applies_itn_in_cleanup_modes_and_skips_plain_and_code() {
        let (_dir, pipe) = test_pipe();

        let plain = pipe
            .accepted_transcript("pay twenty five dollars at three thirty p.m.", "plain")
            .expect("plain accepted");
        assert_eq!(plain.text, "pay twenty five dollars at three thirty p.m.");
        assert!(!plain.flagged);

        let clean_time = pipe
            .accepted_transcript("pay twenty five dollars at three thirty p.m.", "clean")
            .expect("clean time accepted");
        assert_eq!(clean_time.text, "Pay $25 at 3:30 PM.");
        assert!(!clean_time.flagged, "GroundingGuard must accept post-ITN tokens");

        let clean = pipe
            .accepted_transcript("um grow revenue by twelve point five percent period", "clean")
            .expect("clean accepted");
        assert_eq!(clean.text, "Grow revenue by 12.5%.");
        assert!(!clean.flagged, "GroundingGuard must accept post-ITN tokens");

        let code = pipe
            .accepted_transcript("port twenty five", "code")
            .expect("code accepted");
        assert_eq!(code.text, "port twenty five");
    }

    #[test]
    fn idle_unloading_configuration_and_behavior() {
        let (dir, pipe) = test_pipe();
        // Default: idle_unload_minutes is None, should not unload
        assert_eq!(pipe.config().models.idle_unload_minutes, None);
        pipe.check_idle_unload();

        // Configure idle_unload_minutes = Some(5)
        let mut cfg = NaradConfig::default();
        cfg.models.idle_unload_minutes = Some(5);
        let store = HistoryStore::open(dir.path().join("t2.db")).expect("open");
        let pipe = PipelineHandle::new(cfg.clone(), store, None, dir.path().join("audio2"));

        // If not loaded, check_idle_unload does not fail
        pipe.check_idle_unload();
        assert!(!pipe.is_asr_loaded());

        // When activity is fresh, check_idle_unload does not unload
        pipe.set_last_activity(Instant::now());
        pipe.check_idle_unload();

        // When activity elapsed >= 5 mins, check_idle_unload triggers unload
        let past = Instant::now()
            .checked_sub(Duration::from_secs(301))
            .unwrap_or(Instant::now());
        pipe.set_last_activity(past);
        pipe.check_idle_unload();
        assert!(!pipe.is_asr_loaded());

        // When engine is loaded, verify unload transition
        if let Some(engine) = asr::try_load(asr::DEFAULT_ASR_ID) {
            let store = HistoryStore::open(dir.path().join("t3.db")).expect("open");
            let loaded_pipe = PipelineHandle::new(cfg, store, Some(engine), dir.path().join("audio3"));
            assert!(loaded_pipe.is_asr_loaded());

            // Fresh activity: still loaded
            loaded_pipe.set_last_activity(Instant::now());
            loaded_pipe.check_idle_unload();
            assert!(loaded_pipe.is_asr_loaded());

            // Expired activity (5 mins elapsed): unloaded
            let past = Instant::now()
                .checked_sub(Duration::from_secs(301))
                .unwrap_or(Instant::now());
            loaded_pipe.set_last_activity(past);
            loaded_pipe.check_idle_unload();
            assert!(!loaded_pipe.is_asr_loaded());
        }
    }

    #[test]
    fn plain_mode_leaves_text_unchanged_and_cleanup_flagged_false() {
        let (_dir, pipe) = test_pipe();
        let raw = "um I think basically we should talk";
        let res = pipe.accepted_transcript(raw, "plain").expect("transcript");
        assert_eq!(res.text, raw);
        assert!(!res.applied);
        assert!(!res.flagged);

        let id = pipe
            .record_dictation(
                10,
                "plain".into(),
                "test".into(),
                raw.into(),
                res.text,
                res.flagged,
                InsertOutcome::Inserted,
                &[],
            )
            .expect("record")
            .expect("id");

        let entry = pipe
            .with_store(|s| s.get(id).map_err(|e| e.to_string()))
            .expect("store")
            .expect("entry");
        assert_eq!(entry.final_text, raw);
        assert_eq!(entry.mode, "plain");
        assert!(!entry.cleanup_flagged);
    }

    #[test]
    fn clean_mode_applies_heuristics_and_not_flagged() {
        let (_dir, pipe) = test_pipe();
        let raw = "um I think basically we should talk";
        let res = pipe.accepted_transcript(raw, "clean").expect("transcript");
        assert_eq!(res.text, "I think we should talk.");
        assert!(res.applied);
        assert!(!res.flagged);

        let id = pipe
            .record_dictation(
                10,
                "clean".into(),
                "test".into(),
                raw.into(),
                res.text,
                res.flagged,
                InsertOutcome::Inserted,
                &[],
            )
            .expect("record")
            .expect("id");

        let entry = pipe
            .with_store(|s| s.get(id).map_err(|e| e.to_string()))
            .expect("store")
            .expect("entry");
        assert_eq!(entry.final_text, "I think we should talk.");
        assert_eq!(entry.mode, "clean");
        assert!(!entry.cleanup_flagged);
    }

    #[test]
    fn ungrounded_cleanup_falls_back_to_pre_cleanup_and_records_cleanup_flagged_true() {
        let (_dir, pipe) = test_pipe();
        let raw = "The quick brown fox jumps over the lazy dog in the sunny park today.";
        let hallucinated =
            "The quick brown cat leaps above the sleepy wolf in the dark forest tonight.";

        // Grounding guard validates candidate against pre-cleanup text
        let guard = crate::cleanup::GroundingGuard::default();
        let cleanup_res = guard.validate(raw, hallucinated, "clean");
        assert_eq!(cleanup_res.text, raw); // Falls back to pre-cleanup text
        assert!(cleanup_res.flagged);
        assert!(!cleanup_res.applied);

        // Record in dictation history
        let id = pipe
            .record_dictation(
                15,
                "clean".into(),
                "test".into(),
                raw.into(),
                cleanup_res.text.clone(),
                cleanup_res.flagged,
                InsertOutcome::Inserted,
                &[],
            )
            .expect("record")
            .expect("id");

        let entry = pipe
            .with_store(|s| s.get(id).map_err(|e| e.to_string()))
            .expect("store")
            .expect("entry");
        assert_eq!(entry.final_text, raw); // pre-cleanup text restored
        assert!(entry.cleanup_flagged);

        // Also test file transcription store_file_row with ungrounded flagged in email mode
        let email_raw = "Short update.";
        let email_bloated = "Short update. ".repeat(30);
        let email_res = guard.validate(email_raw, &email_bloated, "email");
        assert_eq!(email_res.text, email_raw);
        assert!(email_res.flagged);

        let file_id = pipe
            .store_file_row(
                "email",
                "test",
                email_raw,
                &email_res.text,
                email_res.flagged,
                &[],
            )
            .expect("store file row");
        let file_entry = pipe
            .with_store(|s| s.get(file_id).map_err(|e| e.to_string()))
            .expect("store")
            .expect("entry");
        assert_eq!(file_entry.final_text, email_raw);
        assert!(file_entry.cleanup_flagged);
    }

    fn test_pipe_with_config(cfg: NaradConfig) -> (TempDir, PipelineHandle) {
        let dir = TempDir::new().expect("tempdir");
        let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
        let pipe = PipelineHandle::new(
            cfg,
            store,
            None,
            dir.path().join("audio"),
        );
        (dir, pipe)
    }

    #[test]
    fn focus_mode_switching_and_manual_override() {
        let mut cfg = NaradConfig::default();
        cfg.general.active_mode = "plain".to_string();
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "code".into(),
            mode: "code".into(),
            paste_with_shift: None,
        });
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "slack".into(),
            mode: "bullet".into(),
            paste_with_shift: None,
        });

        let (_dir, pipe) = test_pipe_with_config(cfg);
        // Initially default mode
        assert_eq!(pipe.snapshot_props().expect("props").1, "plain");

        // Focus app with profile: automatically switches mode
        pipe.report_focus("com.visualstudio.code").expect("focus");
        assert_eq!(pipe.snapshot_props().expect("props").1, "code");

        // Manual set_mode overrides while focused on this app
        pipe.set_mode("email").expect("set_mode");
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");

        // Reporting same focus keeps the manual override
        pipe.report_focus("com.visualstudio.code").expect("focus again");
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");

        // Switching focus to another app clears manual override and applies that app's profile mode
        pipe.report_focus("com.slack.Slack").expect("focus slack");
        assert_eq!(pipe.snapshot_props().expect("props").1, "bullet");

        // Switching focus to app without profile reverts to general.active_mode
        pipe.report_focus("org.mozilla.firefox").expect("focus firefox");
        assert_eq!(pipe.snapshot_props().expect("props").1, "plain");

        // Empty focus reverts to general.active_mode
        pipe.report_focus("com.visualstudio.code").expect("focus code");
        assert_eq!(pipe.snapshot_props().expect("props").1, "code");
        pipe.report_focus("").expect("focus empty");
        assert_eq!(pipe.snapshot_props().expect("props").1, "plain");
    }

    #[test]
    fn focused_is_terminal_profile_paste_with_shift_override() {
        let mut cfg = NaradConfig::default();
        // App that is NOT in TERMINAL_APPS, but has paste_with_shift = Some(true)
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "com.editor.CustomEditor".into(),
            mode: "plain".into(),
            paste_with_shift: Some(true),
        });
        // App that IS in TERMINAL_APPS (e.g. "org.gnome.Terminal"), but has paste_with_shift = Some(false)
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "org.gnome.Terminal".into(),
            mode: "plain".into(),
            paste_with_shift: Some(false),
        });
        // App with no shift override (None)
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "slack".into(),
            mode: "plain".into(),
            paste_with_shift: None,
        });

        let (_dir, pipe) = test_pipe_with_config(cfg);

        // Custom editor -> true even though not in TERMINAL_APPS
        pipe.report_focus("com.editor.CustomEditor").expect("focus");
        assert!(pipe.focused_is_terminal());

        // org.gnome.Terminal -> false even though in TERMINAL_APPS
        pipe.report_focus("org.gnome.Terminal").expect("focus");
        assert!(!pipe.focused_is_terminal());

        // Slack with None -> fallback to uses_terminal_paste -> false
        pipe.report_focus("com.slack.Slack").expect("focus");
        assert!(!pipe.focused_is_terminal());

        // Ptyxis with no profile -> fallback to uses_terminal_paste -> true
        pipe.report_focus("org.gnome.Ptyxis").expect("focus");
        assert!(pipe.focused_is_terminal());

        // No focus -> false
        pipe.report_focus("").expect("focus empty");
        assert!(!pipe.focused_is_terminal());
    }

    #[tokio::test]
    async fn request_selection_command_refuses_when_no_text_selected() {
        let (_dir, pipe) = test_pipe();
        let mock = Arc::new(Mutex::new(None));
        insert::with_test_primary_selection(mock, async {
            pipe.request_selection_command();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert_eq!(
                pipe.snapshot_props().expect("props").0,
                SessionState::ERROR
            );
            assert_eq!(pipe.outcome_detail().expect("detail"), "No text selected");
        })
        .await;
    }

    #[tokio::test]
    async fn request_selection_command_captures_selection_and_applies_spoken_instruction_on_finish() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));
        let mock = Arc::new(Mutex::new(Some("don't do it, won't work".to_string())));

        insert::with_test_inserts(Arc::clone(&pasted), async {
            insert::with_test_primary_selection(mock, async {
                pipe.request_selection_command();
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(pipe.snapshot_props().expect("props").1, "selection");

                let id = pipe
                    .finish_transcript("make this formal")
                    .await
                    .expect("finish")
                    .expect("id");
                assert_eq!(
                    pasted.lock().expect("pasted").as_slice(),
                    ["Do not do it, will not work."]
                );
                let entry = pipe
                    .with_store(|s| s.get(id).map_err(|e| e.to_string()))
                    .expect("store")
                    .expect("entry");
                assert_eq!(entry.kind, "selection_command");
                assert_eq!(entry.raw_text, "make this formal");
                assert_eq!(entry.final_text, "Do not do it, will not work.");
            })
            .await;
        })
        .await;
    }

    #[tokio::test]
    async fn spoken_prefix_overrides_active_mode_and_applies_email_formatting() {
        let (_dir, pipe) = test_pipe();
        assert_eq!(pipe.snapshot_props().expect("props").1, "plain");

        let res = pipe
            .accepted_transcript("email: meeting at two", "plain")
            .expect("transcript");
        assert_eq!(
            res.text,
            "Hi,\n\nMeeting at two.\n\nBest,\nSender"
        );

        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            let id = pipe
                .finish_transcript("email: meeting at two")
                .await
                .expect("finish")
                .expect("id");
            let entry = pipe
                .with_store(|s| s.get(id).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.mode, "email");
            assert_eq!(
                entry.final_text,
                "Hi,\n\nMeeting at two.\n\nBest,\nSender"
            );
        })
        .await;
    }

    #[test]
    fn set_mode_accepts_clean_and_selection() {
        let (_dir, pipe) = test_pipe();
        pipe.set_mode("clean").expect("clean");
        assert_eq!(pipe.snapshot_props().expect("props").1, "clean");
        pipe.set_mode("selection").expect("selection");
        assert_eq!(pipe.snapshot_props().expect("props").1, "selection");
    }

    #[tokio::test]
    async fn selection_command_preserves_persistent_session_mode_and_subsequent_dictation() {
        let (_dir, pipe) = test_pipe();
        assert_eq!(pipe.snapshot_props().expect("props").1, "plain");

        let mock_sel = Arc::new(Mutex::new(Some("original text".to_string())));
        insert::with_test_primary_selection(mock_sel, async {
            pipe.request_selection_command();
        })
        .await;

        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            let id = pipe
                .finish_transcript("uppercase")
                .await
                .expect("finish")
                .expect("id");
            let entry = pipe
                .with_store(|s| s.get(id).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.kind, "selection_command");
            assert_eq!(entry.final_text, "ORIGINAL TEXT");

            // Session mode must NOT be latched to selection
            assert_eq!(pipe.snapshot_props().expect("props").1, "plain");

            // Subsequent dictation must be classified as normal dictation in plain mode
            let next_id = pipe
                .finish_transcript("regular dictation")
                .await
                .expect("finish next")
                .expect("id next");
            let next_entry = pipe
                .with_store(|s| s.get(next_id).map_err(|e| e.to_string()))
                .expect("store")
                .expect("next entry");
            assert_eq!(next_entry.kind, "dictation");
            assert_eq!(next_entry.mode, "plain");
            assert_eq!(next_entry.final_text, "regular dictation");
        })
        .await;
    }

    #[test]
    fn wake_word_disabled_by_default_rejects_audio_and_stays_idle() {
        let (_dir, pipe) = test_pipe();
        assert!(!pipe.is_wake_word_enabled());
        let samples = crate::wakeword::generate_wake_phrase_samples("hey narad", 16_000);
        assert!(pipe.feed_idle_pcm(&samples, 16_000).is_none());
        assert!(pipe.process_idle_audio(&samples, 16_000).is_none());
        assert!(!pipe.is_listening());
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::IDLE);
    }

    #[tokio::test]
    async fn wake_word_enabled_detects_phrase_and_transitions_to_listening() {
        let mut cfg = NaradConfig::default();
        cfg.activation.wake_word_enabled = true;
        cfg.activation.wake_word_phrase = "hey narad".to_string();

        let (_dir, pipe) = test_pipe_with_config(cfg);
        assert!(pipe.is_wake_word_enabled());
        assert!(!pipe.is_listening());

        // 1. Feeding pure silence should not trigger
        let silence = vec![0.0f32; 16_000];
        assert!(pipe.feed_idle_pcm(&silence, 16_000).is_none());
        assert!(!pipe.is_listening());

        // 2. Feeding synthesized wake phrase triggers detection and automatic hands-free start
        let samples = crate::wakeword::generate_wake_phrase_samples("hey narad", 16_000);
        let detection = pipe.feed_idle_pcm(&samples, 16_000);
        assert!(detection.is_some(), "wake phrase must trigger detection in idle");
        let det = detection.unwrap();
        assert_eq!(det.phrase, "hey narad");
        assert!(det.confidence >= 0.70);

        // Allow spawned start task to complete
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(pipe.is_listening(), "pipeline must transition to listening state");
        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::LISTENING);

        // 3. While listening, additional audio feed is ignored
        assert!(
            pipe.feed_idle_pcm(&samples, 16_000).is_none(),
            "feed in non-idle state must be ignored"
        );
    }

    #[tokio::test]
    async fn wake_word_custom_phrase_and_mode_preservation() {
        let mut cfg = NaradConfig::default();
        cfg.activation.wake_word_enabled = true;
        cfg.activation.wake_word_phrase = "start recording".to_string();

        let (_dir, pipe) = test_pipe_with_config(cfg);
        pipe.set_mode("email").expect("set_mode");

        // "hey narad" does not trigger custom phrase
        let default_samples = crate::wakeword::generate_wake_phrase_samples("hey narad", 16_000);
        assert!(pipe.feed_idle_pcm(&default_samples, 16_000).is_none());
        assert!(!pipe.is_listening());

        // Custom phrase triggers
        let custom_samples = crate::wakeword::generate_wake_phrase_samples("start recording", 16_000);
        let detection = pipe.feed_idle_pcm(&custom_samples, 16_000);
        assert!(detection.is_some(), "custom wake phrase must trigger detection");
        assert_eq!(detection.unwrap().phrase, "start recording");

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(pipe.is_listening());
        assert_eq!(pipe.snapshot_props().expect("props").1, "email");
    }

    #[tokio::test]
    async fn clausal_pause_auto_commit_keeps_session_alive_and_in_listening() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));

        insert::with_test_inserts(Arc::clone(&pasted), async {
            // 1. Manually transition to LISTENING state
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
            }
            assert!(pipe.is_listening());
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::LISTENING);

            // 2. Simulate inline pre-edit text update on IBus engine
            if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
                ibus.update_preedit("First clause.", 13, true);
            }
            assert!(pipe.ibus_engine_state().is_preedit_active());
            assert_eq!(pipe.ibus_engine_state().preedit_text, "First clause.");

            // 3. Trigger Clausal Pause Auto-Commit on the first clause
            let committed1 = pipe.commit_clause("First clause.").await;
            assert_eq!(committed1.as_deref(), Some("First clause."));

            // Verification: Session remains alive and in LISTENING
            assert!(pipe.is_listening(), "clausal commit must keep session in LISTENING");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::LISTENING);
            assert_eq!(pipe.clausal_commits(), vec!["First clause."]);
            assert_eq!(pipe.ibus_engine_state().committed_buffer, vec!["First clause."]);
            assert!(!pipe.ibus_engine_state().is_preedit_active(), "commit clears pre-edit");
            assert_eq!(pasted.lock().expect("pasted").as_slice(), ["First clause."]);

            // 4. Update pre-edit with a second clause
            if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
                ibus.update_preedit("Second clause.", 14, true);
            }
            assert!(pipe.ibus_engine_state().is_preedit_active());

            // 5. Trigger Clausal Pause Auto-Commit on the second clause
            let committed2 = pipe.commit_clause("Second clause.").await;
            assert_eq!(committed2.as_deref(), Some("Second clause."));

            // Verification: Still in LISTENING with both clauses recorded
            assert!(pipe.is_listening());
            assert_eq!(
                pipe.clausal_commits(),
                vec!["First clause.", "Second clause."]
            );
            assert_eq!(
                pipe.ibus_engine_state().committed_buffer,
                vec!["First clause.", " Second clause."]
            );
            assert_eq!(
                pasted.lock().expect("pasted").as_slice(),
                ["First clause.", " Second clause."]
            );

            // 6. Finish session via begin_stop
            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            // Verify aggregated history entry: clauses joined without re-inserting
            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.final_text, "First clause. Second clause.");
            assert_eq!(entry.kind, "dictation");
            assert_eq!(entry.asr_model, crate::asr::DEFAULT_ONLINE_ASR_ID);

            // Verify no duplicate insertions took place in insert::insert_text
            assert_eq!(
                pasted.lock().expect("pasted").as_slice(),
                ["First clause.", " Second clause."],
                "begin_stop must not re-insert already committed clauses"
            );
        })
        .await;
    }

    #[tokio::test]
    async fn cancel_and_stop_paths_cleanly_shutdown_prosody_and_ibus_preedit() {
        let (_dir, pipe) = test_pipe();

        // 1. Cancel path: active preedit and accumulated clausal commit are discarded
        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.clausal_commits.push("in flight clause".to_string());
        }
        if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
            ibus.update_preedit("unfinished draft", 16, true);
        }
        assert!(pipe.ibus_engine_state().is_preedit_active());
        assert!(!pipe.clausal_commits().is_empty());

        pipe.cancel_listen().await;

        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::CANCELLED);
        assert!(!pipe.ibus_engine_state().is_preedit_active(), "cancel must hide pre-edit");
        assert!(pipe.ibus_engine_state().preedit_text.is_empty());
        assert!(pipe.clausal_commits().is_empty(), "cancel must clear clausal commits");

        // 2. Stop path: active preedit is cleanly hidden and clausal commits aggregate
        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.cancel.store(false, Ordering::SeqCst);
            st.clausal_commits.push("persisted clause.".to_string());
            st.listen_started = Some(Instant::now());
        }
        if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
            ibus.update_preedit("transient ending", 16, true);
        }
        assert!(pipe.ibus_engine_state().is_preedit_active());

        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            pipe.begin_stop().await.expect("begin_stop");
        })
        .await;

        assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);
        assert!(!pipe.ibus_engine_state().is_preedit_active(), "stop must hide pre-edit");
        assert!(pipe.ibus_engine_state().preedit_text.is_empty());

        let entries = pipe.inner.store.lock().expect("store").list(0, 10).expect("list");
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].final_text.contains("persisted clause."),
            "history should contain earlier clause: {}",
            entries[0].final_text
        );
        assert!(
            entries[0].final_text.to_lowercase().contains("transient ending"),
            "history should contain committed trailing pre-edit: {}",
            entries[0].final_text
        );
    }

    #[test]
    fn handle_physical_key_arbiter_and_preedit_rewind() {
        let (_dir, pipe) = test_pipe();

        // 1. Physical printable key commits active pre-edit and passes through (ADR-0002)
        if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
            ibus.update_preedit("typed speech", 12, true);
        }
        assert!(pipe.ibus_engine_state().is_preedit_active());

        // Press printable character 'x' (ASCII 120)
        let action = pipe.handle_physical_key(120, 0, 0);
        assert_eq!(
            action,
            crate::ibus::PhysicalKeyAction::CommittedPreeditAndPassThrough {
                committed_text: "typed speech".into()
            }
        );
        assert_eq!(pipe.clausal_commits(), vec!["typed speech"]);
        assert!(!pipe.ibus_engine_state().is_preedit_active());
        assert!(
            pipe.inner.stream_reset_requested.load(Ordering::SeqCst),
            "stream_reset_requested should be set when physical key commits preedit"
        );

        // 2. Backspace executes word-level rewind on active pre-edit
        pipe.inner.stream_reset_requested.store(false, Ordering::SeqCst);
        if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
            ibus.update_preedit("hello world again", 17, true);
        }
        assert!(pipe.ibus_engine_state().is_preedit_active());

        let action2 = pipe.handle_physical_key(crate::ibus::KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(
            action2,
            crate::ibus::PhysicalKeyAction::WordRewind {
                remaining_preedit: "hello world".into()
            }
        );
        assert_eq!(pipe.ibus_engine_state().preedit_text, "hello world");
        assert!(pipe.ibus_engine_state().is_preedit_active());
        assert!(
            !pipe.inner.stream_reset_requested.load(Ordering::SeqCst),
            "stream_reset_requested should NOT be set on word rewind (ADR-0007)"
        );

        // 3. Escape key discards pre-edit
        let action3 = pipe.handle_physical_key(crate::ibus::KEYVAL_ESCAPE, 0, 0);
        assert_eq!(action3, crate::ibus::PhysicalKeyAction::DiscardedPreedit);
        assert!(!pipe.ibus_engine_state().is_preedit_active());
        assert!(pipe.ibus_engine_state().preedit_text.is_empty());
    }

    #[test]
    fn dynamic_context_biasing_trie_refresh_on_focus_change() {
        let mut cfg = NaradConfig::default();
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "com.visualstudio.code".into(),
            mode: "code".into(),
            paste_with_shift: None,
        });
        cfg.profiles.push(crate::config::AppProfile {
            app_id: "org.gnome.Terminal".into(),
            mode: "plain".into(),
            paste_with_shift: Some(true),
        });

        let (_dir, pipe) = test_pipe_with_config(cfg);

        // Terminal focus switches terminal bypass flag in IBus engine state
        pipe.report_focus("org.gnome.Terminal").expect("focus");
        assert!(pipe.ibus_engine_state().is_terminal);
        assert!(!pipe.ibus_engine_state().is_ime_supported());

        // Code editor focus sets terminal bypass to false and enables IME pre-edit
        pipe.report_focus("com.visualstudio.code").expect("focus");
        assert!(!pipe.ibus_engine_state().is_terminal);
        assert!(pipe.ibus_engine_state().is_ime_supported());
        assert_eq!(pipe.snapshot_props().expect("props").1, "code");
    }

    #[test]
    fn prosody_tracker_silence_accumulation_and_reset() {
        let mut tracker = audio::ProsodyTracker::new();
        assert_eq!(tracker.silence_duration(), Duration::ZERO);

        // 2 seconds of pure silence = 32,000 samples @ 16 kHz, processed in 50ms chunks (800 samples)
        let quiet_chunk = vec![0.0f32; 32_000];
        for chunk in quiet_chunk.chunks(800) {
            tracker.process_chunk(chunk);
        }

        let silence_dur = tracker.silence_duration();
        assert!(
            silence_dur >= Duration::from_millis(1900),
            "expected ~2000ms silence, got {:?}",
            silence_dur
        );

        // Reset clears accumulated silence duration
        tracker.reset();
        assert_eq!(tracker.silence_duration(), Duration::ZERO);
    }

    #[test]
    fn code_mode_pipeline_formats_punctuation() {
        let (_dir, pipe) = test_pipe();
        let res = pipe
            .accepted_transcript("std :: vector", "code")
            .expect("transcript");
        assert_eq!(res.text, "std::vector");

        let res2 = pipe
            .accepted_transcript("let x : i32 ;", "code")
            .expect("transcript");
        assert_eq!(res2.text, "let x: i32;");
    }

    #[test]
    fn plain_mode_pipeline_leaves_speech_repairs_verbatim() {
        let (_dir, pipe) = test_pipe();
        let res = pipe
            .accepted_transcript("meet at four no wait five pm", "plain")
            .expect("transcript");
        assert_eq!(res.text, "meet at four no wait five pm");
        assert!(!res.applied);
        assert!(!res.flagged);
    }

    #[test]
    fn homophone_disambiguation_pipeline_end_to_end() {
        let (_dir, pipe) = test_pipe();
        let raw = "there going to put there bags over their";
        let res = pipe
            .accepted_transcript(raw, "clean")
            .expect("transcript");
        assert_eq!(res.text, "They're going to put their bags over there.");
    }

    #[tokio::test]
    async fn syntactic_soft_ceiling_preserves_decoder_and_spacing_in_editor() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));

        insert::with_test_inserts(Arc::clone(&pasted), async {
            pipe.spawn_listen(None, ListenTrigger::Open);
            for _ in 0..50 {
                if pipe.is_listening() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert!(pipe.is_listening());

            let c1 = pipe.commit_clause("First clause of text.").await;
            assert_eq!(c1.as_deref(), Some("First clause of text."));

            let c2 = pipe.commit_clause("Second clause follows.").await;
            assert_eq!(c2.as_deref(), Some("Second clause follows."));

            assert_eq!(
                pasted.lock().expect("pasted").as_slice(),
                ["First clause of text.", " Second clause follows."]
            );

            pipe.begin_stop().await.expect("begin_stop");
            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.final_text, "First clause of text. Second clause follows.");
            assert_eq!(entry.asr_model, crate::asr::DEFAULT_ONLINE_ASR_ID);
        })
        .await;
    }

    #[test]
    fn clausal_pause_threshold_defaults_to_350ms() {
        let (_dir, pipe) = test_pipe();
        assert_eq!(
            pipe.clausal_pause_threshold(),
            Duration::from_millis(asr::DEFAULT_CLAUSAL_PAUSE_MS)
        );
        assert_eq!(asr::STREAMING_CHUNK_MS, 40);
    }

    #[tokio::test]
    async fn clausal_pause_commits_tier2_text_and_advances_clause_cursor() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));

        pipe.set_tier2_override(Arc::new(|samples: &[f32]| {
            assert!(
                !samples.is_empty(),
                "Tier-2 must receive clause PCM, not Tier-1 text alone"
            );
            Ok(format!("Tier2 clause of {} samples.", samples.len()))
        }));
        assert!(pipe.has_tier2_path());
        assert_eq!(pipe.clause_start_sample(), 0);

        insert::with_test_inserts(Arc::clone(&pasted), async {
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.clause_start_sample = 0;
            }

            let tier1_hypothesis = "wrong tier one hypothesis";
            let pcm = vec![0.2f32; 6400]; // 400ms @ 16 kHz

            // Below threshold: pump helper must not commit or advance cursor.
            assert!(
                pipe.try_pump_clausal_tier2_commit(
                    Duration::from_millis(200),
                    &pcm,
                    pcm.len(),
                    tier1_hypothesis,
                )
                .await
                .is_none()
            );
            assert_eq!(pipe.clause_start_sample(), 0);
            assert!(pipe.clausal_commits().is_empty());

            // ≥350ms silence: same path the pump uses after copy_clause_pcm.
            let committed = pipe
                .try_pump_clausal_tier2_commit(
                    Duration::from_millis(350),
                    &pcm,
                    pcm.len(),
                    tier1_hypothesis,
                )
                .await
                .expect("tier2 commit at 350ms pause");

            assert!(
                committed.contains("Tier2 clause"),
                "final commit must be Tier-2 text, got {committed}"
            );
            assert!(
                !committed.contains("wrong tier one"),
                "must not commit Tier-1 hypothesis as final"
            );
            assert_eq!(pipe.clause_start_sample(), pcm.len());
            assert_eq!(
                pipe.clausal_commits(),
                vec![format!("Tier2 clause of {} samples.", pcm.len())]
            );

            let pcm2 = vec![0.1f32; 1600];
            let next = pipe.clause_start_sample() + pcm2.len();
            let committed2 = pipe
                .try_pump_clausal_tier2_commit(
                    Duration::from_millis(400),
                    &pcm2,
                    next,
                    "another tier1 draft",
                )
                .await
                .expect("second tier2 commit");
            assert!(committed2.contains("Tier2 clause of 1600"));
            assert_eq!(pipe.clause_start_sample(), next);
            assert_eq!(pipe.clausal_commits().len(), 2);
        })
        .await;
    }

    #[tokio::test]
    async fn clausal_tier2_commit_failure_preserves_clause_cursor() {
        let (_dir, pipe) = test_pipe();
        pipe.set_tier2_override(Arc::new(|_samples: &[f32]| {
            Err(anyhow::anyhow!("simulated tier2 failure"))
        }));

        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.utterance_mode = "plain".to_string();
            st.clause_start_sample = 100;
        }

        let pcm = vec![0.2f32; 1600];
        let outcome = pipe
            .try_pump_clausal_tier2_commit(
                Duration::from_millis(350),
                &pcm,
                100 + pcm.len(),
                "preedit still live",
            )
            .await;
        assert!(outcome.is_none(), "failed Tier-2 must not report success");
        assert_eq!(
            pipe.clause_start_sample(),
            100,
            "cursor must stay put on Tier-2 failure"
        );
        assert!(pipe.clausal_commits().is_empty());
        // Pump contract: None ⇒ do not reset stream / clear hypothesis (Important 1).
        assert!(!PipelineHandle::soft_ceiling_uses_tier1_text(true));
    }

    #[test]
    fn soft_ceiling_disabled_when_tier2_present() {
        assert!(PipelineHandle::soft_ceiling_uses_tier1_text(false));
        assert!(
            !PipelineHandle::soft_ceiling_uses_tier1_text(true),
            "with Tier-2, soft ceiling must defer to clausal pause (ADR-0009)"
        );
    }

    #[test]
    fn select_stop_tail_samples_uses_clause_cursor_not_full_buffer() {
        let pcm = vec![0.5f32; 48_000]; // 3.0s @ 16 kHz
        let clause_start = 40_000; // 2.5s already committed
        let tail = select_stop_tail_samples(&pcm, clause_start);
        assert_eq!(
            tail.len(),
            8_000,
            "stop must decode only clause_start_sample.. tail, got {}",
            tail.len()
        );
        assert!(
            (tail.len() as u64) * 1000 / audio::TARGET_SAMPLE_RATE as u64 <= 1500,
            "tail should be ≤1.5s for stop-latency budget"
        );
        assert!(select_stop_tail_samples(&pcm, pcm.len()).is_empty());
        assert_eq!(
            select_stop_tail_samples(&pcm, 0).len(),
            MAX_STOP_TAIL_SAMPLES,
            "clause_start=0 with buffer ≫1.5s must hard-cap to 1.5s"
        );
        assert_eq!(select_stop_tail_samples(&pcm, 99_999).len(), 0);
    }

    #[test]
    fn select_stop_tail_samples_caps_at_1_5s_when_clause_start_is_zero() {
        let pcm = vec![0.25f32; 80_000]; // 5.0s @ 16 kHz ≫ 1.5s
        let tail = select_stop_tail_samples(&pcm, 0);
        assert!(
            tail.len() <= (1.5 * audio::TARGET_SAMPLE_RATE as f64) as usize,
            "tail len {} exceeds 1.5s @ 16 kHz",
            tail.len()
        );
        assert_eq!(tail.len(), MAX_STOP_TAIL_SAMPLES);
        // Cap keeps the final 1.5s of the clause buffer.
        assert_eq!(tail[0], pcm[pcm.len() - MAX_STOP_TAIL_SAMPLES]);
        assert_eq!(*tail.last().unwrap(), *pcm.last().unwrap());
    }

    #[tokio::test]
    async fn pump_clausal_commit_aborts_when_session_not_listening() {
        let (_dir, pipe) = test_pipe();
        pipe.set_tier2_override(Arc::new(|samples: &[f32]| {
            Ok(format!("should not commit {}", samples.len()))
        }));
        {
            let mut st = pipe.inner.state.lock().expect("state");
            // Simulate begin_stop having flipped LISTENING → PROCESSING.
            st.dbus_state = SessionState::PROCESSING.to_string();
            st.clause_start_sample = 100;
            st.clausal_commits.clear();
        }
        let pcm = vec![0.2f32; 1600];
        assert!(
            pipe.try_pump_clausal_tier2_commit(
                Duration::from_millis(350),
                &pcm,
                100 + pcm.len(),
                "late pump hyp",
            )
            .await
            .is_none(),
            "pump must not commit once stop moved session off LISTENING"
        );
        assert_eq!(pipe.clause_start_sample(), 100);
        assert!(pipe.clausal_commits().is_empty());
    }

    #[tokio::test]
    async fn begin_stop_rereads_clause_cursor_after_inflight_pump_advance() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));
        let seen_lens = Arc::new(Mutex::new(Vec::new()));
        let seen_lens_c = Arc::clone(&seen_lens);

        pipe.set_tier2_override(Arc::new(move |samples: &[f32]| {
            seen_lens_c.lock().expect("seen").push(samples.len());
            Ok(format!("stop-tail {}", samples.len()))
        }));

        insert::with_test_inserts(Arc::clone(&pasted), async {
            let pcm = vec![0.2f32; 16_000];
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
                st.clausal_commits.push("Prior clause.".into());
                // Stale snapshot at stop entry would be 0; pump already advanced to mid-buffer.
                st.clause_start_sample = 8_000;
                st.capture = Some(audio::CaptureHandle::stub_for_test(pcm.clone()));
            }

            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            let lens = seen_lens.lock().expect("seen").clone();
            assert_eq!(
                lens,
                vec![8_000],
                "must re-read clause_start_sample (8000), not stale 0 → full 16000: {lens:?}"
            );
            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert!(entry.final_text.contains("Prior clause."));
            assert!(entry.final_text.contains("stop-tail 8000"));
        })
        .await;
    }

    #[tokio::test]
    async fn begin_stop_decodes_tier2_clause_tail_not_full_buffer_or_tier1_preedit() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));
        let seen_lens = Arc::new(Mutex::new(Vec::new()));
        let seen_lens_c = Arc::clone(&seen_lens);

        pipe.set_tier2_override(Arc::new(move |samples: &[f32]| {
            seen_lens_c
                .lock()
                .expect("seen")
                .push(samples.len());
            Ok(format!("tail tier2 {} samples", samples.len()))
        }));
        assert!(pipe.has_tier2_path());

        insert::with_test_inserts(Arc::clone(&pasted), async {
            // Prior clause already committed; uncommitted tail is last 0.5s of a 2s buffer.
            let pcm = vec![0.2f32; 32_000];
            let clause_start = 24_000;
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
                st.clausal_commits.push("Already committed clause.".into());
                st.clause_start_sample = clause_start;
                st.capture = Some(audio::CaptureHandle::stub_for_test(pcm.clone()));
            }
            // Tier-1 trailing pre-edit must NOT be committed as final when Tier-2 handles stop.
            if let Ok(mut ibus) = pipe.inner.ibus_engine.lock() {
                ibus.update_preedit("wrong tier one trailing", 22, true);
            }

            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            let lens = seen_lens.lock().expect("seen").clone();
            assert_eq!(
                lens,
                vec![8_000],
                "Tier-2 must see only clause tail (8k samples), not full 32k buffer: {lens:?}"
            );

            let commits = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert!(
                commits.final_text.contains("Already committed clause."),
                "prior clauses retained: {}",
                commits.final_text
            );
            assert!(
                commits.final_text.contains("tail tier2 8000 samples"),
                "history must include Tier-2 tail text: {}",
                commits.final_text
            );
            assert!(
                !commits.final_text.to_lowercase().contains("wrong tier one"),
                "must not finalize Tier-1 trailing pre-edit when Tier-2 path exists: {}",
                commits.final_text
            );
            assert!(!pipe.ibus_engine_state().is_preedit_active());
        })
        .await;
    }

    #[test]
    fn delivery_mode_controls_tier2_path_and_focus_change_resets_commit_ledger() {
        let mut batch_cfg = NaradConfig::default();
        assert_eq!(
            batch_cfg.audio.delivery_mode,
            DictationDeliveryMode::StreamingLive
        );
        batch_cfg.audio.delivery_mode = DictationDeliveryMode::BatchOnStop;
        let (_dir, pipe) = test_pipe_with_config(batch_cfg);
        assert!(
            !pipe.has_tier2_path(),
            "BatchOnStop must disable live Tier-2 streaming path unless explicitly overridden"
        );

        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.focused_app = Some("com.example.Editor".to_string());
        }
        {
            let mut ledger = pipe.inner.commit_ledger.lock().expect("ledger");
            ledger.record_clause("hello");
            ledger.record_live_emit("hello", crate::extensions::LiveChannel::LibeiDirect);
            assert_eq!(ledger.replaceable_char_count(), Some(5));
        }

        pipe.report_focus("org.gnome.Terminal")
            .expect("report_focus");

        let ledger = pipe.inner.commit_ledger.lock().expect("ledger");
        assert_eq!(
            ledger.replaceable_char_count(),
            None,
            "focus change must clear cursor span so Stop never backspaces into new window"
        );
        assert_eq!(ledger.raw_clauses(), &["hello".to_string()]);
    }

    struct ReplaceExt;
    impl crate::extensions::TranscriptExtension for ReplaceExt {
        fn id(&self) -> &str {
            "domain-rewrite"
        }

        fn name(&self) -> &str {
            "Domain Rewrite"
        }

        fn transform<'a>(
            &'a self,
            _ctx: &'a crate::extensions::ExtensionContext,
        ) -> crate::extensions::ExtensionFuture<'a> {
            Box::pin(async {
                Ok(crate::extensions::ExtensionOutcome::ReplaceText(
                    "DEPLOY COMPLETE.".to_string(),
                ))
            })
        }
    }

    struct FailingExt;
    impl crate::extensions::TranscriptExtension for FailingExt {
        fn id(&self) -> &str {
            "broken-ext"
        }

        fn name(&self) -> &str {
            "Broken Ext"
        }

        fn transform<'a>(
            &'a self,
            _ctx: &'a crate::extensions::ExtensionContext,
        ) -> crate::extensions::ExtensionFuture<'a> {
            Box::pin(async { Err(anyhow::anyhow!("boom")) })
        }
    }

    #[tokio::test]
    async fn extension_replaces_streamed_span_and_preserves_raw_text_in_history() {
        let (_dir, pipe) = test_pipe();
        pipe.register_extension(Arc::new(ReplaceExt));
        pipe.set_active_extension(Some("domain-rewrite".into()));
        pipe.set_tier2_override(Arc::new(|_samples: &[f32]| Ok(String::new())));

        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            let pcm = vec![0.1f32; 16_000];
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
                st.clausal_commits.push("hello world".into());
                st.clause_start_sample = 16_000;
                st.capture = Some(audio::CaptureHandle::stub_for_test(pcm));
            }
            {
                let mut ledger = pipe.inner.commit_ledger.lock().expect("ledger");
                ledger.record_clause("hello world");
                ledger.record_live_emit(
                    "hello world",
                    crate::extensions::LiveChannel::LibeiDirect,
                );
            }

            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            let log = pasted.lock().expect("pasted").clone();
            assert_eq!(
                log,
                vec!["<<BS:11>>".to_string(), "DEPLOY COMPLETE.".to_string()],
                "Stop must erase 11 live-typed chars and insert transformed extension text"
            );

            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.raw_text, "hello world");
            assert_eq!(entry.final_text, "DEPLOY COMPLETE.");
        })
        .await;
    }

    #[tokio::test]
    async fn failing_extension_keeps_raw_speech_in_history_and_sets_notice() {
        let (_dir, pipe) = test_pipe();
        pipe.register_extension(Arc::new(FailingExt));
        pipe.set_active_extension(Some("broken-ext".into()));
        pipe.set_tier2_override(Arc::new(|_samples: &[f32]| Ok(String::new())));

        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            let pcm = vec![0.1f32; 16_000];
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
                st.clausal_commits.push("raw spoken words".into());
                st.clause_start_sample = 16_000;
                st.capture = Some(audio::CaptureHandle::stub_for_test(pcm));
            }
            {
                let mut ledger = pipe.inner.commit_ledger.lock().expect("ledger");
                ledger.record_clause("raw spoken words");
                ledger.record_live_emit(
                    "raw spoken words",
                    crate::extensions::LiveChannel::LibeiDirect,
                );
            }

            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            let log = pasted.lock().expect("pasted").clone();
            assert!(
                log.is_empty(),
                "failing extension must not overwrite live-typed raw text: {log:?}"
            );
            assert_eq!(
                pipe.outcome_detail().expect("detail"),
                "Extension failed; kept raw speech"
            );

            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.raw_text, "raw spoken words");
            assert_eq!(entry.final_text, "raw spoken words");
        })
        .await;
    }

    #[tokio::test]
    async fn vad_gate_drops_digital_silence_without_calling_tier2() {
        let (_dir, pipe) = test_pipe();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_c = Arc::clone(&calls);
        pipe.set_tier2_override(Arc::new(move |_samples: &[f32]| {
            calls_c.fetch_add(1, Ordering::SeqCst);
            Ok("I'm sorry.".to_string())
        }));
        {
            let mut st = pipe.inner.state.lock().expect("state");
            st.dbus_state = SessionState::LISTENING.to_string();
            st.clause_start_sample = 0;
        }
        let silence = vec![0.0f32; 16_000];
        let res = pipe.commit_clause_audio(&silence, 16_000, "").await;
        assert!(res.is_none(), "silent buffer must be dropped before ASR");
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "Tier-2 decoder must never be called on silence"
        );
        assert_eq!(pipe.clause_start_sample(), 16_000);
    }

    #[tokio::test]
    async fn stop_reconciles_non_ibus_local_agreement_span_with_full_tier2_output() {
        let (_dir, pipe) = test_pipe();
        pipe.set_tier2_override(Arc::new(|_samples: &[f32]| {
            Ok("Hello world. I'm sorry.".to_string())
        }));
        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            let pcm = vec![0.2f32; 16_000];
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
                st.listen_started = Some(Instant::now());
                st.clause_start_sample = 0;
                st.capture = Some(audio::CaptureHandle::stub_for_test(pcm));
            }
            {
                let mut ag = pipe.inner.agreement.lock().expect("ag");
                ag.push("hello wurld extra");
                ag.push("hello wurld again");
            }
            {
                let mut ledger = pipe.inner.commit_ledger.lock().expect("ledger");
                ledger.record_live_emit("hello wurld", crate::extensions::LiveChannel::LibeiDirect);
            }

            pipe.begin_stop().await.expect("begin_stop");
            assert_eq!(pipe.snapshot_props().expect("props").0, SessionState::INSERTED);

            let log = pasted.lock().expect("pasted").clone();
            assert_eq!(
                log,
                vec!["<<BS:11>>".to_string(), "Hello world.".to_string()],
                "Stop must replace live Zipformer span with clean Tier-2 output stripped of trailing noise phantom: {log:?}"
            );
            let entry = pipe
                .with_store(|s| s.get(1).map_err(|e| e.to_string()))
                .expect("store")
                .expect("entry");
            assert_eq!(entry.final_text, "Hello world.");
        })
        .await;
    }

    #[tokio::test]
    async fn cross_pause_standalone_question_mark_attaches_to_prior_clause() {
        let (_dir, pipe) = test_pipe();
        let pasted = Arc::new(Mutex::new(Vec::new()));
        insert::with_test_inserts(Arc::clone(&pasted), async {
            {
                let mut st = pipe.inner.state.lock().expect("state");
                st.dbus_state = SessionState::LISTENING.to_string();
                st.utterance_mode = "plain".to_string();
            }
            let first = pipe.commit_clause("Wouldn't it.").await;
            assert_eq!(first.as_deref(), Some("Wouldn't it."));

            let second = pipe.commit_clause("Question mark. I'm sorry.").await;
            assert_eq!(second.as_deref(), Some("?"));
            assert_eq!(pipe.clausal_commits(), vec!["Wouldn't it?".to_string()]);

            let log = pasted.lock().expect("pasted").clone();
            assert_eq!(
                log,
                vec![
                    "Wouldn't it.".to_string(),
                    "<<BS:1>>".to_string(),
                    "?".to_string(),
                ]
            );
        })
        .await;
    }

    #[test]
    fn merge_overlap_words_deduplicates_chunk_boundary_without_truncating_new_words() {
        assert_eq!(
            merge_overlap_words(
                "We focus on the interface",
                "on the interface. Make it clean."
            ),
            "Make it clean."
        );
        assert_eq!(
            merge_overlap_words("Already clean.", "Completely new sentence."),
            "Completely new sentence."
        );
        assert_eq!(
            merge_overlap_words("End on interface", "interface"),
            ""
        );
    }

    #[test]
    fn select_reconcile_turn_samples_keeps_20s_turn_and_prepends_overlap_on_split() {
        let sr = audio::TARGET_SAMPLE_RATE as usize;
        let ten_sec = vec![0.1f32; 10 * sr];
        assert_eq!(
            select_reconcile_turn_samples(&ten_sec, 0, false).len(),
            ten_sec.len()
        );
        let twenty_five_sec = vec![0.1f32; 25 * sr];
        let second_chunk =
            select_reconcile_turn_samples(&twenty_five_sec, 20 * sr, true);
        assert_eq!(second_chunk.len(), 5 * sr + LEFT_OVERLAP_SAMPLES);
    }

    #[test]
    #[ignore = "uses local ~/.local/share/narad/audio/120.wav, silero_vad.onnx, and Parakeet TDT"]
    fn real_silero_vad_and_parakeet_tdt_clean_120_wav() {
        let home = std::env::var("HOME").expect("HOME");
        let wav_path = PathBuf::from(&home).join(".local/share/narad/audio/120.wav");
        if !wav_path.is_file() {
            eprintln!("skip: {:?} not found", wav_path);
            return;
        }
        let bytes = std::fs::read(&wav_path).expect("read 120.wav");
        let raw_pcm_i16 = crate::retained::decode_pcm16_wav(&bytes).expect("decode 120.wav");
        let raw_pcm: Vec<f32> = raw_pcm_i16.iter().map(|&s| s as f32 / 32768.0).collect();

        let mut denoiser = crate::denoise::StreamingDenoiser::new();
        let mut conditioned = Vec::with_capacity(raw_pcm.len());
        for chunk in raw_pcm.chunks(1600) {
            conditioned.extend_from_slice(&denoiser.process_chunk(chunk));
        }
        conditioned.extend_from_slice(&denoiser.flush());

        let vad = crate::vad::VadGate::new();
        assert!(vad.is_silero_active(), "Silero VAD must be active");
        let voiced = vad
            .extract_speech_pcm(&conditioned)
            .expect("120.wav contains speech");

        let two_tier = asr::TwoTierAsrEngine::try_load().expect("local TwoTierAsrEngine");
        let decoded = two_tier
            .transcribe_clause(&voiced)
            .expect("Parakeet TDT decode");

        let (_dir, pipe) = test_pipe();
        let plain_out = pipe
            .accepted_transcript(&decoded, "plain")
            .map(|r| r.text)
            .unwrap_or_default();
        let clean_out = pipe
            .accepted_transcript(&decoded, "clean")
            .map(|r| r.text)
            .unwrap_or_default();

        println!(
            "[120.wav] raw={:.2}s voiced={:.2}s",
            raw_pcm.len() as f64 / 16000.0,
            voiced.len() as f64 / 16000.0
        );
        println!("[120.wav decoded]: {decoded}");
        println!("[120.wav plain]:   {plain_out}");
        println!("[120.wav clean]:   {clean_out}");

        assert!(!plain_out.to_ascii_lowercase().contains("i'm sorry"));
        assert!(!clean_out.to_ascii_lowercase().contains("i'm sorry"));
        assert!(!clean_out.contains("Editor"));
    }

    #[tokio::test]
    async fn mock_backends_run_offline_and_streaming_paths_without_sherpa() {
        use std::path::{Path, PathBuf};
        use crate::asr::{
            BackendCapabilities, ContextBiasingTrie, ModelFormat, ProsodicEvent,
            ProsodicPunctuationAction,
        };

        struct MockOffline;
        impl OfflineAsrBackend for MockOffline {
            fn model_id(&self) -> &str {
                "mock-offline-ort"
            }
            fn model_dir(&self) -> &Path {
                Path::new("/tmp/mock-offline-ort")
            }
            fn capabilities(&self) -> BackendCapabilities {
                BackendCapabilities {
                    runtime_id: "onnxruntime",
                    format: ModelFormat::Ort,
                    supports_hotwords: true,
                    streaming_native: false,
                }
            }
            fn transcribe_with_hotwords(
                &self,
                samples: &[f32],
                _sample_rate: i32,
                hotwords: Option<&str>,
            ) -> anyhow::Result<String> {
                Ok(format!("mock offline {} hw={}", samples.len(), hotwords.is_some()))
            }
        }

        struct MockSession {
            samples_seen: usize,
            mode: String,
            trie: Option<Arc<ContextBiasingTrie>>,
        }
        impl StreamingSession for MockSession {
            fn set_context_trie(&mut self, trie: Arc<ContextBiasingTrie>) {
                self.trie = Some(trie);
            }
            fn context_trie(&self) -> Option<&Arc<ContextBiasingTrie>> {
                self.trie.as_ref()
            }
            fn set_mode(&mut self, mode: &str) {
                self.mode = mode.to_string();
            }
            fn feed_prosodic_event(&mut self, _event: ProsodicEvent) -> Option<ProsodicPunctuationAction> {
                None
            }
            fn feed_prosodic_pause(&mut self, _duration: Duration) -> Option<ProsodicPunctuationAction> {
                None
            }
            fn accept_waveform(&mut self, _sample_rate: u32, samples: &[f32]) {
                self.samples_seen += samples.len();
            }
            fn decode(&mut self) -> Option<String> {
                if self.samples_seen > 0 {
                    Some(format!("streamed {}", self.samples_seen))
                } else {
                    None
                }
            }
            fn finish(&mut self) -> String {
                self.decode().unwrap_or_default()
            }
            fn reset(&mut self) {
                self.samples_seen = 0;
            }
            fn is_endpoint(&self) -> bool {
                self.samples_seen >= 3200
            }
        }

        struct MockStreaming {
            trie: std::sync::RwLock<Option<Arc<ContextBiasingTrie>>>,
        }
        impl StreamingAsrBackend for MockStreaming {
            fn model_id(&self) -> &str {
                "mock-streaming-nnef"
            }
            fn model_dir(&self) -> &Path {
                Path::new("/tmp/mock-streaming-nnef")
            }
            fn capabilities(&self) -> BackendCapabilities {
                BackendCapabilities {
                    runtime_id: "tract",
                    format: ModelFormat::Nnef,
                    supports_hotwords: false,
                    streaming_native: true,
                }
            }
            fn create_session(&self) -> anyhow::Result<Box<dyn StreamingSession>> {
                Ok(Box::new(MockSession {
                    samples_seen: 0,
                    mode: "plain".to_string(),
                    trie: self.context_trie(),
                }))
            }
            fn create_session_with_trie(
                &self,
                trie: Arc<ContextBiasingTrie>,
            ) -> anyhow::Result<Box<dyn StreamingSession>> {
                Ok(Box::new(MockSession {
                    samples_seen: 0,
                    mode: "plain".to_string(),
                    trie: Some(trie),
                }))
            }
            fn set_context_trie(&self, trie: Arc<ContextBiasingTrie>) {
                if let Ok(mut g) = self.trie.write() {
                    *g = Some(trie);
                }
            }
            fn context_trie(&self) -> Option<Arc<ContextBiasingTrie>> {
                self.trie.read().ok().and_then(|g| g.clone())
            }
            fn transcribe(&self, samples: &[f32], _sample_rate: i32) -> anyhow::Result<String> {
                Ok(format!("mock stream {}", samples.len()))
            }
        }

        struct MockVad(Arc<std::sync::atomic::AtomicUsize>);
        impl VadBackend for MockVad {
            fn is_neural(&self) -> bool {
                false
            }
            fn extract_speech_pcm(&self, _samples_16k: &[f32]) -> Option<Vec<f32>> {
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Some(vec![0.25f32; 400])
            }
        }

        let tmp = tempfile::tempdir().expect("tempdir");
        let store = HistoryStore::open(tmp.path().join("mock.db")).expect("store");
        let cfg = NaradConfig::default();
        let streaming: Arc<dyn StreamingAsrBackend> = Arc::new(MockStreaming {
            trie: std::sync::RwLock::new(None),
        });
        let offline: Arc<dyn OfflineAsrBackend> = Arc::new(MockOffline);
        let vad_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let vad: Arc<dyn VadBackend> = Arc::new(MockVad(Arc::clone(&vad_calls)));
        let two_tier = TwoTierAsrEngine::from_engines(Arc::clone(&streaming), Arc::clone(&offline));
        let pipe = PipelineHandle::with_backends(
            cfg,
            store,
            Some(offline),
            Some(streaming),
            Some(two_tier),
            Arc::clone(&vad),
            PathBuf::from(tmp.path()),
        );

        assert!(!pipe.inner.vad.is_neural());
        assert_eq!(pipe.active_engine().unwrap(), "mock-offline-ort");
        assert!(pipe.has_tier2_path());
        pipe.set_online_context_trie(Arc::new(ContextBiasingTrie::new()));

        let mut session = pipe
            .create_online_stream()
            .expect("mock streaming session");
        assert!(!session.is_endpoint());
        session.accept_waveform(16_000, &[0.1f32; 3200]);
        assert_eq!(session.decode().as_deref(), Some("streamed 3200"));
        assert!(session.is_endpoint());
        session.reset();
        assert!(!session.is_endpoint());

        let clause_out = pipe
            .commit_clause_audio_gated(&[0.1f32; 800], 800, false, false)
            .await
            .expect("vad-gated mock tier2 clause");
        assert_eq!(vad_calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(clause_out, "mock offline 400 hw=false");
    }

    #[test]
    fn single_pass_and_two_tier_incomplete_clause_pause_thresholds() {
        let base_single = Duration::from_millis(350);
        // Complete clause commits on endpoint OR base 350ms pause.
        assert!(single_pass_pause_ready(false, true, Duration::from_millis(100), base_single));
        assert!(single_pass_pause_ready(false, false, Duration::from_millis(350), base_single));
        assert!(!single_pass_pause_ready(false, false, Duration::from_millis(349), base_single));

        // Incomplete clause suppresses early endpoint/350ms commit until >= 700ms.
        assert!(!single_pass_pause_ready(true, true, Duration::from_millis(500), base_single));
        assert!(!single_pass_pause_ready(true, false, Duration::from_millis(699), base_single));
        assert!(single_pass_pause_ready(true, false, Duration::from_millis(700), base_single));

        // Two-tier >20s turn split extends 700ms TURN_PAUSE_THRESHOLD_MS to 1100ms on incomplete clauses.
        assert_eq!(
            clausal_turn_pause_threshold(false),
            Duration::from_millis(crate::vad::TURN_PAUSE_THRESHOLD_MS)
        );
        assert_eq!(
            clausal_turn_pause_threshold(true),
            Duration::from_millis(crate::vad::TURN_PAUSE_THRESHOLD_MS + 400)
        );
    }
}


