//! Pipeline wiring for FR-CTX-3/4: harvest → trie on dictate; surrounding format on commit.
//!
//! No live AT-SPI required — surrounding + disabled harvest paths are offline.

use narad_core::store::HistoryStore;
use naradd::asr::{rebuild_context_trie, SCREEN_CONTEXT_BOOST};
use naradd::config::NaradConfig;
use naradd::pipeline::PipelineHandle;
use tempfile::TempDir;

fn test_pipe(cfg: NaradConfig) -> (TempDir, PipelineHandle) {
    let dir = TempDir::new().expect("tempdir");
    let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
    let pipe = PipelineHandle::new(cfg, store, None, dir.path().join("audio"));
    (dir, pipe)
}

#[test]
fn screen_terms_land_in_sherpa_hotwords() {
    let dir = TempDir::new().expect("tempdir");
    let store = HistoryStore::open(dir.path().join("t.db")).expect("open");
    let trie = rebuild_context_trie(&store, &["Bastiat".into()], &[]);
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

#[tokio::test]
async fn dictate_harvest_pulls_surrounding_into_screen_terms() {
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
    let mut cfg = NaradConfig::default();
    cfg.context.harvest_enabled = false;
    let (_dir, pipe) = test_pipe(cfg);
    pipe.set_ibus_surrounding_text("Hello Bastiat now", 17, 17);
    pipe.apply_dictate_harvest().await;
    let (screen, title) = pipe.harvest_terms();
    assert!(screen.is_empty(), "disabled harvest must not inject terms: {screen:?}");
    assert!(title.is_empty());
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
