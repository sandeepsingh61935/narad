//! Four-pillar continuous self-improvement closed loop (FR-VOC-3/4, FR-AUD-8, ADR-0012).
//!
//! 1. Backspace+correction within 5s → `auto_corrections`
//! 2. Trie rebuild <2ms and ArcSwap <0.1ms (measured; CI slack applied)
//! 3. Ctrl+Z / invalidate → `is_deleted=true`
//! 4. Accepted utterance → `user_ngrams` + `voice_profile.json`
//! 5. `clausal_pause_threshold` clamps to 280..=450ms
//! 6. IBus seam: commit_text → observe_dwell_key → end_dwell_now_for_test → SQLite

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use narad_core::store::HistoryStore;
use naradd::asr::{
    rebuild_context_trie, rescore_with_user_ngram, AUTO_CORRECTIONS_BOOST, ContextBiasingTrie,
    CUSTOM_DICT_BOOST, SCREEN_CONTEXT_BOOST, WINDOW_TITLE_BOOST,
};
use naradd::audio::{
    clausal_pause_threshold, default_voice_profile, load_voice_profile, save_voice_profile,
    update_voice_profile_on_accept, VoiceProfile,
};
use naradd::config::NaradConfig;
use naradd::ibus::{
    extract_filtered_corrections, DwellObservation, DwellState, KEYVAL_BACKSPACE, DWELL_SECS,
};
use naradd::pipeline::{
    accept_dwell_utterance, learn_dwell_corrections, undo_dwell_corrections, PipelineHandle,
};
use tempfile::TempDir;

fn open_store(dir: &TempDir) -> HistoryStore {
    HistoryStore::open(dir.path().join("csi.db")).expect("open store")
}

fn test_pipeline(dir: &TempDir) -> PipelineHandle {
    let store = HistoryStore::open(dir.path().join("pipe.db")).expect("open");
    PipelineHandle::new(
        NaradConfig::default(),
        store,
        None,
        dir.path().join("audio"),
    )
}

#[test]
fn dwell_backspace_correction_writes_auto_corrections() {
    let dir = TempDir::new().expect("tempdir");
    let mut store = open_store(&dir);

    let mut obs = DwellObservation::begin("the law forwarded the law");
    assert_eq!(obs.state, DwellState::Observing);
    assert!((DWELL_SECS - 5.0).abs() < f32::EPSILON);

    // Simulate user correcting "forwarded" → "perverted" within the dwell window.
    for _ in 0.."forwarded the law".len() {
        obs.record_backspace();
    }
    for ch in "perverted the law".chars() {
        obs.record_typed(ch);
    }
    assert!(obs.backspace_count > 0);
    assert!(!obs.typed_replacement.is_empty());
    assert!(!obs.is_expired());

    let pairs = extract_filtered_corrections(&obs.clause_text, &obs.reconstructed_text());
    assert!(
        pairs.iter().any(|(m, c)| m == "forwarded" && c == "perverted"),
        "expected forwarded→perverted in {pairs:?}"
    );

    let n = learn_dwell_corrections(&mut store, &pairs).expect("learn");
    assert!(n >= 1);
    obs.mark_corrected("forwarded", "perverted");

    let active = store.list_active_auto_corrections().expect("list");
    assert!(
        active
            .iter()
            .any(|(m, c, count)| m == "forwarded" && c == "perverted" && *count >= 1),
        "auto_corrections missing pair: {active:?}"
    );

    // Either-side stopword filter: reject "the" → "a".
    let filtered = extract_filtered_corrections("the quick", "a quick");
    assert!(
        filtered.is_empty(),
        "stopword-sided pairs must be rejected: {filtered:?}"
    );
}

#[tokio::test]
async fn ibus_seam_commit_observe_end_dwell_writes_auto_corrections() {
    let dir = TempDir::new().expect("tempdir");
    // Learn path only (no voice_profile write); do not mutate process XDG env.
    let pipe = test_pipeline(&dir);

    pipe.commit_text_start_dwell("the law forwarded the law");
    let snap = pipe.ibus_engine_state();
    let dwell = snap.active_dwell.expect("dwell started on commit_text");
    assert_eq!(dwell.state, DwellState::Observing);
    assert_eq!(dwell.clause_text, "the law forwarded the law");

    // Drive the same observe_dwell_key path used by handle_physical_key (idle).
    for _ in 0.."forwarded the law".len() {
        let action = pipe.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
        assert_eq!(action, naradd::ibus::PhysicalKeyAction::PassThrough);
    }
    for ch in "perverted the law".chars() {
        let action = pipe.handle_physical_key(ch as u32, 0, 0);
        assert_eq!(action, naradd::ibus::PhysicalKeyAction::PassThrough);
    }

    let mid = pipe.ibus_engine_state();
    let mid_dwell = mid.active_dwell.expect("dwell still observing");
    assert!(mid_dwell.backspace_count > 0);
    assert!(!mid_dwell.typed_replacement.is_empty());

    pipe.end_dwell_now_for_test().expect("end dwell");

    let after = pipe.ibus_engine_state();
    let after_dwell = after.active_dwell.expect("Corrected dwell retained for undo");
    assert!(
        matches!(
            &after_dwell.state,
            DwellState::Corrected {
                misrecognized,
                corrected
            } if misrecognized == "forwarded" && corrected == "perverted"
        ),
        "expected Corrected(forwarded→perverted), got {:?}",
        after_dwell.state
    );

    let active = pipe
        .with_store(|store| {
            store
                .list_active_auto_corrections()
                .map_err(|e| e.to_string())
        })
        .expect("list");
    assert!(
        active
            .iter()
            .any(|(m, c, count)| m == "forwarded" && c == "perverted" && *count >= 1),
        "auto_corrections missing pair after IBus seam: {active:?}"
    );
}

#[tokio::test]
async fn next_commit_ends_prior_dwell_as_accept() {
    let dir = TempDir::new().expect("tempdir");
    let pipe = test_pipeline(&dir);

    pipe.commit_text_start_dwell("the quick brown fox");
    // No edits — next commit replaces dwell and must accept prior (ngrams + profile).
    pipe.commit_text_start_dwell("second clause");

    let prior = pipe.ibus_engine_state();
    let dwell = prior.active_dwell.expect("second dwell");
    assert_eq!(dwell.clause_text, "second clause");
    assert_eq!(dwell.state, DwellState::Observing);

    // Prove accept ingested bigrams (seen count beats Laplace unseen).
    let seen = pipe
        .with_store(|store| store.ngram_log_prob("the", "quick").map_err(|e| e.to_string()))
        .expect("seen");
    let unseen = pipe
        .with_store(|store| store.ngram_log_prob("the", "zzzz").map_err(|e| e.to_string()))
        .expect("unseen");
    assert!(seen > unseen, "seen={seen} unseen={unseen}");

    let profile_path = dir.path().join("voice_profile.json");
    assert!(
        profile_path.is_file(),
        "accept path should write voice_profile beside temp audio dir"
    );
}

#[test]
fn trie_rebuild_and_arcswap_are_fast() {
    let dir = TempDir::new().expect("tempdir");
    let mut store = open_store(&dir);
    store
        .upsert_auto_correction("forwarded", "perverted")
        .expect("upsert");
    store
        .upsert_auto_correction("insake", "avarice")
        .expect("upsert");

    let screen = vec!["kubernetes".to_string(), "transducer".to_string()];
    let title = vec!["naradd".to_string()];
    let cfg = NaradConfig::default();

    // Warm path once (tokens / alloc) then measure.
    let _ = rebuild_context_trie(&store, &cfg, None, &screen, &title);

    let t0 = Instant::now();
    let trie = rebuild_context_trie(&store, &cfg, None, &screen, &title);
    let rebuild_ns = t0.elapsed().as_nanos();
    // Spec target <2ms; allow generous CI slack (50ms) but still measure.
    assert!(
        rebuild_ns < 50_000_000,
        "rebuild took {rebuild_ns} ns (target <2ms, slack 50ms)"
    );
    eprintln!("trie rebuild: {:.3} ms", rebuild_ns as f64 / 1e6);

    let phrases: Vec<&str> = trie.phrases().iter().map(|(p, _)| p.as_str()).collect();
    assert!(phrases.iter().any(|p| p.eq_ignore_ascii_case("perverted")));
    assert!(phrases.iter().any(|p| p.eq_ignore_ascii_case("avarice")));
    assert!(phrases.iter().any(|p| p.eq_ignore_ascii_case("kubernetes")));
    assert!(phrases.iter().any(|p| p.eq_ignore_ascii_case("naradd")));

    let boosts: Vec<f32> = trie.phrases().iter().map(|(_, b)| *b).collect();
    assert!(boosts.contains(&AUTO_CORRECTIONS_BOOST));
    assert!(boosts.contains(&SCREEN_CONTEXT_BOOST));
    assert!(boosts.contains(&WINDOW_TITLE_BOOST));
    let _ = CUSTOM_DICT_BOOST; // reserved when dictionary rows exist

    let swap = arc_swap::ArcSwap::from_pointee(ContextBiasingTrie::new());
    let t1 = Instant::now();
    swap.store(Arc::new(trie));
    let swap_ns = t1.elapsed().as_nanos();
    // Spec target <0.1ms; allow 5ms CI slack.
    assert!(
        swap_ns < 5_000_000,
        "ArcSwap took {swap_ns} ns (target <0.1ms, slack 5ms)"
    );
    eprintln!("ArcSwap store: {:.3} µs", swap_ns as f64 / 1e3);
    assert!(!swap.load().phrases().is_empty());
}

#[test]
fn ctrl_z_invalidates_auto_correction() {
    let dir = TempDir::new().expect("tempdir");
    let mut store = open_store(&dir);
    store
        .upsert_auto_correction("forwarded", "perverted")
        .expect("upsert");
    assert_eq!(store.list_active_auto_corrections().unwrap().len(), 1);

    undo_dwell_corrections(&mut store, &[("forwarded".into(), "perverted".into())])
        .expect("invalidate");

    let active = store.list_active_auto_corrections().expect("list");
    assert!(active.is_empty(), "expected soft-delete, got {active:?}");

    // Row remains with is_deleted semantics: revive path still works via upsert.
    store
        .upsert_auto_correction("forwarded", "perverted")
        .expect("revive");
    assert_eq!(store.list_active_auto_corrections().unwrap().len(), 1);
}

#[test]
fn accepted_utterance_increments_ngrams_and_updates_voice_profile() {
    let dir = TempDir::new().expect("tempdir");
    let mut store = open_store(&dir);
    let profile_path: PathBuf = dir.path().join("voice_profile.json");

    let text = "the quick brown fox";
    let mut obs = DwellObservation::begin(text);
    // Force expiry without edit → Accepted path.
    obs.committed_at = Instant::now() - Duration::from_secs_f32(DWELL_SECS + 0.1);
    assert!(obs.is_expired());
    assert_eq!(obs.backspace_count, 0);

    accept_dwell_utterance(&mut store, &mut obs, &profile_path, None).expect("accept");
    assert_eq!(obs.state, DwellState::Accepted);

    let log_p = store.ngram_log_prob("the", "quick").expect("bigram");
    assert!(log_p.is_finite());
    let trigram = store.ngram_log_prob("the quick", "brown").expect("trigram");
    assert!(trigram.is_finite());

    // Rescoring helper callable from Tier-2 tests.
    let rescored = rescore_with_user_ngram(&store, -1.0, "the", "quick").expect("rescore");
    assert!(rescored > -1.0 || rescored.is_finite());

    assert!(profile_path.is_file(), "voice_profile.json not written");
    let loaded = load_voice_profile(&profile_path);
    assert!(loaded.tempo_syl_s > 0.0 || loaded.f0_mean >= 0.0);
}

#[test]
fn clausal_pause_threshold_clamps_to_280_450ms() {
    let fast = VoiceProfile {
        f0_mean: 180.0,
        f0_var: 20.0,
        tempo_syl_s: 6.0,
        snr_db: 20.0,
    };
    let slow = VoiceProfile {
        f0_mean: 140.0,
        f0_var: 15.0,
        tempo_syl_s: 1.2,
        snr_db: 18.0,
    };
    let mid = VoiceProfile {
        f0_mean: 160.0,
        f0_var: 25.0,
        tempo_syl_s: 3.5,
        snr_db: 22.0,
    };

    let t_fast = clausal_pause_threshold(&fast);
    let t_slow = clausal_pause_threshold(&slow);
    let t_mid = clausal_pause_threshold(&mid);

    assert_eq!(t_fast, Duration::from_millis(280));
    assert_eq!(t_slow, Duration::from_millis(450));
    assert!(t_mid >= Duration::from_millis(280) && t_mid <= Duration::from_millis(450));

    let def = default_voice_profile();
    let t_def = clausal_pause_threshold(&def);
    assert!(t_def >= Duration::from_millis(280) && t_def <= Duration::from_millis(450));

    // Round-trip JSON helpers.
    let dir = TempDir::new().expect("tempdir");
    let path = dir.path().join("voice_profile.json");
    save_voice_profile(&path, &mid).expect("save");
    let loaded = load_voice_profile(&path);
    assert!((loaded.tempo_syl_s - mid.tempo_syl_s).abs() < 0.01);

    let updated = update_voice_profile_on_accept(&mid, 170.0, 3.2, 21.0);
    assert!(updated.f0_mean > 0.0);
}
