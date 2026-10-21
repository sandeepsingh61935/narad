//! Pipeline wiring for FR-CTX-3/4: harvest → trie on dictate; surrounding format on commit.
//!
//! No live AT-SPI required — surrounding + disabled harvest paths are offline.

use narad_core::store::HistoryStore;
use naradd::asr::{
    rebuild_context_trie, AUTO_CORRECTIONS_BOOST, CUSTOM_DICT_BOOST, SCREEN_CONTEXT_BOOST,
    WINDOW_TITLE_BOOST,
};
use naradd::config::{NaradConfig, Replacement};
use naradd::pipeline::PipelineHandle;
use tempfile::TempDir;
use tokio::sync::{Mutex, MutexGuard};

/// Serialize tests that mutate `XDG_CONFIG_HOME` (process-global).
static XDG_TEST_LOCK: Mutex<()> = Mutex::const_new(());

fn test_pipe(cfg: NaradConfig) -> (TempDir, PipelineHandle) {
    let dir = TempDir::new().expect("tempdir");
    let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
    let pipe = PipelineHandle::new(cfg, store, None, dir.path().join("audio"));
    (dir, pipe)
}

/// Restores `XDG_CONFIG_HOME` when dropped so sibling tests keep a clean env.
struct XdgConfigHomeGuard {
    prev: Option<std::ffi::OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl XdgConfigHomeGuard {
    async fn lock_and_set(path: &std::path::Path) -> Self {
        let lock = XDG_TEST_LOCK.lock().await;
        let prev = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", path);
        Self { prev, _lock: lock }
    }

    /// Empty `narad/` under a temp XDG so `resolve_config_path` finds no file → in-memory wins.
    async fn isolate_memory_config() -> (tempfile::TempDir, Self) {
        let xdg = tempfile::tempdir().expect("xdg temp");
        std::fs::create_dir_all(xdg.path().join("narad")).expect("narad dir");
        let guard = Self::lock_and_set(xdg.path()).await;
        (xdg, guard)
    }
}

impl Drop for XdgConfigHomeGuard {
    fn drop(&mut self) {
        match self.prev.take() {
            Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[test]
fn screen_terms_land_in_sherpa_hotwords() {
    let dir = TempDir::new().expect("tempdir");
    let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
    let cfg = NaradConfig::default();
    let trie = rebuild_context_trie(&store, &cfg, None, &["Bastiat".into()], &[]);
    let hw = trie.to_sherpa_hotwords();
    assert!(
        hw.to_uppercase().contains("BASTIAT") || hw.contains("Bastiat"),
        "expected Bastiat in hotwords, got {hw}"
    );
    let boost = trie
        .phrases()
        .iter()
        .find(|(p, _)| p.eq_ignore_ascii_case("Bastiat"))
        .map(|(_, b)| *b);
    assert_eq!(boost, Some(SCREEN_CONTEXT_BOOST));
}

#[test]
fn rebuild_includes_auto_correction_and_config_vocab_and_screen() {
    let dir = TempDir::new().expect("tempdir");
    let mut store = HistoryStore::open(dir.path().join("t.db")).expect("open");
    store
        .upsert_auto_correction("insake", "avarice")
        .expect("upsert");
    let mut cfg = NaradConfig::default();
    cfg.vocabulary.push(Replacement {
        spoken: "nar ad".into(),
        written: "Narad".into(),
    });
    let trie = rebuild_context_trie(
        &store,
        &cfg,
        None,
        &["Bastiat".into()],
        &["TitleTermXyz".into()],
    );
    let phrases = trie.phrases();
    let boost = |needle: &str| {
        phrases
            .iter()
            .find(|(p, _)| p.eq_ignore_ascii_case(needle))
            .map(|(_, b)| *b)
    };
    assert_eq!(boost("avarice"), Some(AUTO_CORRECTIONS_BOOST));
    assert!(
        boost("Narad") == Some(CUSTOM_DICT_BOOST) || boost("nar ad") == Some(CUSTOM_DICT_BOOST),
        "expected config vocab in trie, got {phrases:?}"
    );
    assert_eq!(boost("Bastiat"), Some(SCREEN_CONTEXT_BOOST));
    assert_eq!(boost("TitleTermXyz"), Some(WINDOW_TITLE_BOOST));
}

#[tokio::test]
async fn dictate_harvest_pulls_surrounding_into_screen_terms() {
    let (_xdg, _xdg_guard) = XdgConfigHomeGuard::isolate_memory_config().await;
    let mut cfg = NaradConfig::default();
    cfg.context.harvest_enabled = true;
    cfg.context.project_dirs.clear();
    // Keep common words out of the bias set so Bastiat remains.
    cfg.vocabulary.clear();

    let (_dir, pipe) = test_pipe(cfg);
    pipe.set_ibus_surrounding_text("Hello Bastiat now", 17, 17);
    pipe.apply_dictate_harvest().await;

    let (screen, _title) = pipe.harvest_terms();
    assert!(
        screen.iter().any(|t| t.eq_ignore_ascii_case("Bastiat")),
        "expected Bastiat in harvest screen terms, got {screen:?}"
    );
}

#[tokio::test]
async fn harvest_disabled_clears_screen_terms() {
    let (_xdg, _xdg_guard) = XdgConfigHomeGuard::isolate_memory_config().await;
    let mut cfg = NaradConfig::default();
    cfg.context.harvest_enabled = false;
    let (_dir, pipe) = test_pipe(cfg);
    pipe.set_ibus_surrounding_text("Hello Bastiat now", 17, 17);
    pipe.apply_dictate_harvest().await;
    let (screen, title) = pipe.harvest_terms();
    assert!(screen.is_empty(), "disabled harvest must not inject terms: {screen:?}");
    assert!(title.is_empty());
}

#[tokio::test]
async fn harvest_respects_disk_harvest_enabled_without_rebuild() {
    let xdg = tempfile::tempdir().unwrap();
    let cfg_dir = xdg.path().join("narad");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_path = cfg_dir.join("config.toml");
    std::fs::write(
        &cfg_path,
        "\n[context]\nharvest_enabled = false\nproject_dirs = []\n",
    )
    .unwrap();
    let _xdg_guard = XdgConfigHomeGuard::lock_and_set(xdg.path()).await;

    let mut mem = NaradConfig::default();
    mem.context.harvest_enabled = true; // in-memory still ON
    mem.context.project_dirs.clear();
    mem.vocabulary.clear();
    let (_dir, pipe) = test_pipe(mem);
    // Surrounding must be present so in-memory=true would harvest; disk=false must win.
    pipe.set_ibus_surrounding_text("Hello Bastiat now", 17, 17);
    pipe.apply_dictate_harvest().await;
    let (screen, title) = pipe.harvest_terms();
    assert!(
        screen.is_empty(),
        "disk harvest_enabled=false must win: {screen:?}"
    );
    assert!(title.is_empty(), "title empty when harvest disabled: {title:?}");
}

#[tokio::test]
async fn harvest_respects_disk_harvest_enabled_true_over_memory_false() {
    let xdg = tempfile::tempdir().unwrap();
    let cfg_dir = xdg.path().join("narad");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    std::fs::write(
        cfg_dir.join("config.toml"),
        "\n[context]\nharvest_enabled = true\nproject_dirs = []\n",
    )
    .unwrap();
    let _xdg_guard = XdgConfigHomeGuard::lock_and_set(xdg.path()).await;

    let mut mem = NaradConfig::default();
    mem.context.harvest_enabled = false;
    mem.context.project_dirs.clear();
    mem.vocabulary.clear();
    let (_dir, pipe) = test_pipe(mem);
    pipe.set_ibus_surrounding_text("Hello Bastiat now", 17, 17);
    pipe.apply_dictate_harvest().await;
    let (screen, _title) = pipe.harvest_terms();
    assert!(
        screen.iter().any(|t| t.eq_ignore_ascii_case("Bastiat")),
        "disk harvest_enabled=true must win over memory false: {screen:?}"
    );
}

#[tokio::test]
async fn harvest_uses_disk_project_dirs_when_memory_dirs_empty() {
    let proj = tempfile::tempdir().unwrap();
    std::fs::write(
        proj.path().join("unique_mod.rs"),
        "fn ziggurat_harvest_token() {}\n",
    )
    .unwrap();

    let xdg = tempfile::tempdir().unwrap();
    let cfg_dir = xdg.path().join("narad");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let proj_path = proj.path().display().to_string();
    std::fs::write(
        cfg_dir.join("config.toml"),
        format!(
            "\n[context]\nharvest_enabled = true\nproject_dirs = [\"{}\"]\n",
            proj_path.replace('\\', "\\\\")
        ),
    )
    .unwrap();
    let _xdg_guard = XdgConfigHomeGuard::lock_and_set(xdg.path()).await;

    let mut mem = NaradConfig::default();
    mem.context.harvest_enabled = true;
    mem.context.project_dirs.clear(); // memory empty — disk must supply dir
    mem.vocabulary.clear();
    let (_dir, pipe) = test_pipe(mem);
    pipe.apply_dictate_harvest().await;
    let (screen, _title) = pipe.harvest_terms();
    assert!(
        screen
            .iter()
            .any(|t| t.contains("ziggurat_harvest_token") || t == "ziggurat_harvest_token"),
        "disk project_dirs must be scanned: {screen:?}"
    );
}

#[test]
fn set_harvest_window_name_for_test_filters_chrome_keeps_domain() {
    let mut cfg = NaradConfig::default();
    cfg.vocabulary.clear();
    let (_dir, pipe) = test_pipe(cfg);
    pipe.set_harvest_window_name_for_test("File — Bastiat.rs - Visual Studio Code");
    let (_screen, title) = pipe.harvest_terms();
    assert!(
        title.iter().any(|t| t == "Bastiat"),
        "expected Bastiat in title terms: {title:?}"
    );
    assert!(!title.iter().any(|t| t.eq_ignore_ascii_case("File")));
    assert!(!title.iter().any(|t| t.eq_ignore_ascii_case("Visual")));
    assert!(!title.iter().any(|t| t.eq_ignore_ascii_case("Studio")));
    assert!(!title.iter().any(|t| t.eq_ignore_ascii_case("Code")));
}

#[test]
fn commit_applies_surrounding_format_after_period_space() {
    let (_dir, pipe) = test_pipe(NaradConfig::default());
    // "Hello world. " → next clause must capitalize via format_surrounding_context.
    let surrounding = "Hello world. ";
    pipe.set_ibus_surrounding_text(surrounding, surrounding.len() as u32, surrounding.len() as u32);

    let committed = pipe.commit_text_start_dwell("this is next");
    assert_eq!(
        committed, "This is next",
        "IBus commit path must run format_surrounding_context"
    );
    assert_eq!(
        pipe.ibus_engine_state().committed_buffer,
        vec!["This is next".to_string()]
    );
}

#[tokio::test]
async fn commit_clause_uses_surrounding_format_when_plain() {
    let mut cfg = NaradConfig::default();
    cfg.general.active_mode = "plain".into();
    let (_dir, pipe) = test_pipe(cfg);
    pipe.force_listening_for_test();

    let surrounding = "The meeting adjourned. ";
    pipe.set_ibus_surrounding_text(surrounding, surrounding.len() as u32, surrounding.len() as u32);

    let raw = pipe
        .commit_clause("we should follow up")
        .await
        .expect("commit");
    // clausal_commits stores cleanup text (plain = unchanged); IBus buffer is formatted.
    assert_eq!(raw, "we should follow up");
    assert_eq!(
        pipe.ibus_engine_state().committed_buffer,
        vec!["We should follow up".to_string()]
    );
}
