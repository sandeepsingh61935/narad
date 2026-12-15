//! Read/write `~/.config/narad/config.toml` (FR-HIS-9).
//! Mirrors `naradd::config` known sections; unknown keys are dropped on save.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;

/// Editable settings exposed to the Svelte Settings UI.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DashboardConfig {
    pub activation: ActivationConfig,
    pub audio: AudioConfig,
    pub general: GeneralConfig,
    pub models: ModelsConfig,
    pub history: HistoryConfig,
    /// Spoken → written phrases (FR-TXT-3). Round-tripped so a save does not drop them.
    pub replacements: Vec<Replacement>,
    /// Names and jargon applied after replacements (FR-TXT-2).
    pub vocabulary: Vec<Replacement>,
    /// Per-app dictation profiles (FR-CTX-2).
    #[serde(default)]
    pub profiles: Vec<AppProfile>,
    /// On-screen / project-folder harvest for ASR bias (FR-CTX-3/4).
    #[serde(default)]
    pub context: ContextConfig,
}

impl Default for DashboardConfig {
    fn default() -> Self {
        Self {
            activation: ActivationConfig::default(),
            audio: AudioConfig::default(),
            general: GeneralConfig::default(),
            models: ModelsConfig::default(),
            history: HistoryConfig::default(),
            replacements: Vec::new(),
            vocabulary: Vec::new(),
            profiles: Vec::new(),
            context: ContextConfig::default(),
        }
    }
}

/// AT-SPI / IDE / surrounding-token harvest (FR-CTX-3/4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    pub harvest_enabled: bool,
    pub project_dirs: Vec<String>,
}

impl Default for ContextConfig {
    fn default() -> Self {
        Self {
            harvest_enabled: true,
            project_dirs: Vec::new(),
        }
    }
}

/// Dictation profile for a specific application (FR-CTX-2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppProfile {
    pub app_id: String,
    pub mode: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paste_with_shift: Option<bool>,
}

/// One user replacement. Matching is case-insensitive and whole-phrase.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Replacement {
    pub spoken: String,
    pub written: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ActivationConfig {
    pub dictate_hotkey: String,
    /// Press-only paste of the newest final text (FR-INS-4). Round-tripped so a save does not drop it.
    pub paste_last_hotkey: String,
    /// Press-only undo of the last insertion (FR-INS-5). Round-tripped so a save does not drop it.
    #[serde(default = "default_undo_last_hotkey")]
    pub undo_last_hotkey: String,
    /// Selection command hotkey (FR-INS-6). Round-tripped so a save does not drop it.
    #[serde(default = "default_selection_hotkey")]
    pub selection_hotkey: String,
    /// Mode hotkeys enabled (Ctrl+Alt+1..5) (FR-ACT-4). Round-tripped so a save does not drop it.
    #[serde(default = "default_mode_hotkeys_enabled")]
    pub mode_hotkeys_enabled: bool,
    pub hold_tap_threshold_ms: u64,
    #[serde(default)]
    pub wake_word_enabled: bool,
    #[serde(default = "default_wake_word_phrase")]
    pub wake_word_phrase: String,
}

fn default_undo_last_hotkey() -> String {
    "Ctrl+Alt+Z".to_string()
}

fn default_selection_hotkey() -> String {
    "Ctrl+Alt+R".to_string()
}

fn default_mode_hotkeys_enabled() -> bool {
    true
}

fn default_wake_word_phrase() -> String {
    "hey narad".to_string()
}

impl Default for ActivationConfig {
    fn default() -> Self {
        Self {
            dictate_hotkey: "Ctrl+Alt+Space".to_string(),
            paste_last_hotkey: "Ctrl+Alt+V".to_string(),
            undo_last_hotkey: "Ctrl+Alt+Z".to_string(),
            selection_hotkey: default_selection_hotkey(),
            mode_hotkeys_enabled: default_mode_hotkeys_enabled(),
            hold_tap_threshold_ms: 250,
            wake_word_enabled: false,
            wake_word_phrase: default_wake_word_phrase(),
        }
    }
}

/// Audio preferences. Mirrors `naradd` `AudioConfig` so a settings save preserves daemon streaming keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub sounds_enabled: bool,
    /// Seconds without speech before auto-stop. `0` disables it and does not restore 2.
    pub auto_stop_silence_secs: u32,
    /// Hard cap on one recording. `0` disables it and does not restore 300.
    pub max_duration_secs: u32,
    /// PipeWire source id (FR-AUD-4). Empty follows the system default.
    pub input_target: String,
    /// RNNoise before VAD/ASR (FR-AUD-5). Off until the user turns it on.
    pub noise_suppression: bool,
    #[serde(default = "default_continuous_mode")]
    pub continuous_mode: bool,
    #[serde(default = "default_unattended_silence_secs")]
    pub unattended_silence_secs: u32,
    #[serde(default = "default_delivery_mode")]
    pub delivery_mode: String,
    #[serde(default = "default_streaming_live_preview")]
    pub streaming_live_preview: bool,
    #[serde(default = "default_fallback_typing_strategy")]
    pub fallback_typing_strategy: String,
}

fn default_continuous_mode() -> bool {
    true
}

fn default_unattended_silence_secs() -> u32 {
    30
}

fn default_delivery_mode() -> String {
    "streaming_live".to_string()
}

fn default_streaming_live_preview() -> bool {
    true
}

fn default_fallback_typing_strategy() -> String {
    "local_agreement".to_string()
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            sounds_enabled: true,
            auto_stop_silence_secs: 2,
            max_duration_secs: 300,
            input_target: String::new(),
            noise_suppression: false,
            continuous_mode: default_continuous_mode(),
            unattended_silence_secs: default_unattended_silence_secs(),
            delivery_mode: default_delivery_mode(),
            streaming_live_preview: default_streaming_live_preview(),
            fallback_typing_strategy: default_fallback_typing_strategy(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralConfig {
    pub active_mode: String,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            active_mode: "plain".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelsConfig {
    pub asr_english: String,
}

impl Default for ModelsConfig {
    fn default() -> Self {
        Self {
            asr_english: "parakeet-ctc-110m-int8".to_string(),
        }
    }
}

/// History retention. Mirrors `naradd` `HistoryConfig` so a settings save keeps the keys.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HistoryConfig {
    pub retain_audio: bool,
    pub text_retention_days: Option<u32>,
    pub audio_retention_days: Option<u32>,
}

impl Default for HistoryConfig {
    fn default() -> Self {
        Self {
            retain_audio: false,
            text_retention_days: None,
            audio_retention_days: None,
        }
    }
}

/// `$XDG_CONFIG_HOME/narad/config.toml` or `$HOME/.config/narad/config.toml`.
pub fn resolve_config_path() -> Result<PathBuf, String> {
    if let Ok(xdg) = std::env::var("XDG_CONFIG_HOME") {
        if !xdg.is_empty() {
            return Ok(PathBuf::from(xdg).join("narad").join("config.toml"));
        }
    }
    let home = std::env::var("HOME").map_err(|_| "HOME is unset".to_string())?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("narad")
        .join("config.toml"))
}

pub fn load_config() -> Result<DashboardConfig, String> {
    let path = resolve_config_path()?;
    if !path.is_file() {
        return Ok(DashboardConfig::default());
    }
    let text = fs::read_to_string(&path).map_err(|e| format!("read {}: {e}", path.display()))?;
    toml::from_str(&text).map_err(|e| format!("parse {}: {e}", path.display()))
}

pub fn save_config(config: &DashboardConfig) -> Result<(), String> {
    let path = resolve_config_path()?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
    }
    let text = toml::to_string_pretty(config).map_err(|e| format!("serialize config: {e}"))?;
    fs::write(&path, text).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_retention_is_off_and_durations_are_blank() {
        let cfg = DashboardConfig::default();
        assert!(!cfg.history.retain_audio);
        assert_eq!(cfg.history.text_retention_days, None);
        assert_eq!(cfg.history.audio_retention_days, None);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("retain_audio = false"));
        assert!(!text.contains("text_retention_days"));
        assert!(!text.contains("audio_retention_days"));
        let loaded: DashboardConfig = toml::from_str(&text).expect("parse");
        assert_eq!(loaded.history, cfg.history);
    }

    #[test]
    fn reserialize_keeps_retention_keys() {
        let raw = r#"
[activation]
dictate_hotkey = "Ctrl+Alt+D"

[history]
retain_audio = true
text_retention_days = 4
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert!(cfg.history.retain_audio);
        assert_eq!(cfg.history.text_retention_days, Some(4));
        assert_eq!(cfg.history.audio_retention_days, None);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("retain_audio = true"));
        assert!(text.contains("text_retention_days = 4"));
        assert!(!text.contains("audio_retention_days"));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.history, cfg.history);
        assert_eq!(again.activation.dictate_hotkey, "Ctrl+Alt+D");
        assert_eq!(again.activation.paste_last_hotkey, "Ctrl+Alt+V");
        assert_eq!(again.activation.hold_tap_threshold_ms, 250);
        assert_eq!(again.audio.input_target, "");
    }

    #[test]
    fn reserialize_keeps_paste_last_hotkey() {
        let raw = r#"
[activation]
dictate_hotkey = "Ctrl+Alt+Space"
paste_last_hotkey = "Ctrl+Shift+V"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.activation.dictate_hotkey, "Ctrl+Alt+Space");
        assert_eq!(cfg.activation.paste_last_hotkey, "Ctrl+Shift+V");
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("dictate_hotkey = \"Ctrl+Alt+Space\""));
        assert!(text.contains("paste_last_hotkey = \"Ctrl+Shift+V\""));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.activation, cfg.activation);
    }

    #[test]
    fn reserialize_keeps_selection_and_mode_hotkeys() {
        let raw = r#"
[activation]
selection_hotkey = "Ctrl+Shift+R"
mode_hotkeys_enabled = false
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.activation.selection_hotkey, "Ctrl+Shift+R");
        assert!(!cfg.activation.mode_hotkeys_enabled);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("selection_hotkey = \"Ctrl+Shift+R\""));
        assert!(text.contains("mode_hotkeys_enabled = false"));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.activation, cfg.activation);
    }

    #[test]
    fn default_selection_and_mode_hotkeys() {
        let cfg = DashboardConfig::default();
        assert_eq!(cfg.activation.selection_hotkey, "Ctrl+Alt+R");
        assert!(cfg.activation.mode_hotkeys_enabled);
    }

    #[test]
    fn reserialize_keeps_input_target() {
        let raw = r#"
[audio]
sounds_enabled = false
input_target = "alsa_input.usb"

[activation]
dictate_hotkey = "Ctrl+Alt+D"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.audio.input_target, "alsa_input.usb");
        assert!(!cfg.audio.sounds_enabled);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("input_target = \"alsa_input.usb\""));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.audio.input_target, "alsa_input.usb");
        assert_eq!(again.audio.auto_stop_silence_secs, 2);
        assert_eq!(again.audio.max_duration_secs, 300);
        assert!(!again.audio.noise_suppression);
    }

    #[test]
    fn reserialize_keeps_noise_suppression() {
        let raw = r#"
[audio]
sounds_enabled = false
noise_suppression = true
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert!(cfg.audio.noise_suppression);
        assert!(!cfg.audio.sounds_enabled);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("noise_suppression = true"));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert!(again.audio.noise_suppression);
        assert_eq!(again.audio.auto_stop_silence_secs, 2);
        assert_eq!(again.audio.max_duration_secs, 300);
        assert_eq!(again.audio.input_target, "");
    }

    #[test]
    fn reserialize_keeps_replacements() {
        let raw = r#"
[[replacements]]
spoken = "hi there"
written = "hello"

[activation]
dictate_hotkey = "Ctrl+Alt+D"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.replacements.len(), 1);
        assert_eq!(cfg.replacements[0].spoken, "hi there");
        assert_eq!(cfg.replacements[0].written, "hello");
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("spoken = \"hi there\""));
        assert!(text.contains("written = \"hello\""));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.replacements, cfg.replacements);
        assert_eq!(again.activation.paste_last_hotkey, "Ctrl+Alt+V");
        assert_eq!(again.activation.undo_last_hotkey, "Ctrl+Alt+Z");
        assert!(again.vocabulary.is_empty());
    }

    #[test]
    fn reserialize_keeps_vocabulary() {
        let raw = r#"
[[vocabulary]]
spoken = "nar ad"
written = "Narad"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.vocabulary[0].written, "Narad");
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("[[vocabulary]]"));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.vocabulary, cfg.vocabulary);
        assert!(again.replacements.is_empty());
    }

    #[test]
    fn default_noise_suppression_is_off() {
        let cfg = DashboardConfig::default();
        assert!(!cfg.audio.noise_suppression);
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("noise_suppression = false"));
        let loaded: DashboardConfig = toml::from_str(&text).expect("parse");
        assert!(!loaded.audio.noise_suppression);
    }

    #[test]
    fn default_profiles_is_empty() {
        let cfg = DashboardConfig::default();
        assert!(cfg.profiles.is_empty());
    }

    #[test]
    fn reserialize_keeps_profiles() {
        let raw = r#"
[[profiles]]
app_id = "code"
mode = "code"
paste_with_shift = false

[[profiles]]
app_id = "org.gnome.Terminal"
mode = "plain"
paste_with_shift = true

[activation]
dictate_hotkey = "Ctrl+Alt+D"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert_eq!(cfg.profiles.len(), 2);
        assert_eq!(cfg.profiles[0].app_id, "code");
        assert_eq!(cfg.profiles[0].mode, "code");
        assert_eq!(cfg.profiles[0].paste_with_shift, Some(false));
        assert_eq!(cfg.profiles[1].app_id, "org.gnome.Terminal");
        assert_eq!(cfg.profiles[1].mode, "plain");
        assert_eq!(cfg.profiles[1].paste_with_shift, Some(true));

        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("[[profiles]]"));
        assert!(text.contains("app_id = \"code\""));
        assert!(text.contains("paste_with_shift = true"));

        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.profiles, cfg.profiles);
    }

    #[test]
    fn default_wake_word_is_off_and_round_trips() {
        let cfg = DashboardConfig::default();
        assert!(!cfg.activation.wake_word_enabled);
        assert_eq!(cfg.activation.wake_word_phrase, "hey narad");
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("wake_word_enabled = false"));
        assert!(text.contains("wake_word_phrase = \"hey narad\""));
        let loaded: DashboardConfig = toml::from_str(&text).expect("parse");
        assert_eq!(loaded.activation.wake_word_enabled, false);
        assert_eq!(loaded.activation.wake_word_phrase, "hey narad");
    }

    #[test]
    fn reserialize_keeps_wake_word() {
        let raw = r#"
[activation]
wake_word_enabled = true
wake_word_phrase = "start recording"
"#;
        let cfg: DashboardConfig = toml::from_str(raw).expect("parse");
        assert!(cfg.activation.wake_word_enabled);
        assert_eq!(cfg.activation.wake_word_phrase, "start recording");
        let text = toml::to_string_pretty(&cfg).expect("serialize");
        assert!(text.contains("wake_word_enabled = true"));
        assert!(text.contains("wake_word_phrase = \"start recording\""));
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.activation.wake_word_enabled, true);
        assert_eq!(again.activation.wake_word_phrase, "start recording");
    }

    #[test]
    fn context_config_defaults_and_round_trips() {
        let cfg = DashboardConfig::default();
        assert!(cfg.context.harvest_enabled);
        assert!(cfg.context.project_dirs.is_empty());

        let raw = r#"
[general]
active_mode = "plain"
[context]
harvest_enabled = false
project_dirs = ["/home/u/proj"]
"#;
        let loaded: DashboardConfig = toml::from_str(raw).expect("parse");
        assert!(!loaded.context.harvest_enabled);
        assert_eq!(
            loaded.context.project_dirs,
            vec!["/home/u/proj".to_string()]
        );
        let text = toml::to_string_pretty(&loaded).expect("serialize");
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.context, loaded.context);
    }

    #[test]
    fn streaming_delivery_fields_default_and_round_trip() {
        let cfg = DashboardConfig::default();
        assert!(cfg.audio.continuous_mode);
        assert_eq!(cfg.audio.unattended_silence_secs, 30);
        assert_eq!(cfg.audio.delivery_mode, "streaming_live");
        assert!(cfg.audio.streaming_live_preview);
        assert_eq!(cfg.audio.fallback_typing_strategy, "local_agreement");

        let raw = r#"
[audio]
continuous_mode = false
unattended_silence_secs = 45
delivery_mode = "batch_on_stop"
streaming_live_preview = false
fallback_typing_strategy = "endpoint_phrase"
"#;
        let loaded: DashboardConfig = toml::from_str(raw).expect("parse");
        assert!(!loaded.audio.continuous_mode);
        assert_eq!(loaded.audio.unattended_silence_secs, 45);
        assert_eq!(loaded.audio.delivery_mode, "batch_on_stop");
        assert!(!loaded.audio.streaming_live_preview);
        assert_eq!(loaded.audio.fallback_typing_strategy, "endpoint_phrase");

        let text = toml::to_string_pretty(&loaded).expect("serialize");
        let again: DashboardConfig = toml::from_str(&text).expect("reparse");
        assert_eq!(again.audio, loaded.audio);
    }
}
