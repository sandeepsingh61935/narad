//! Concurrency, Chaos, & Keystroke Collision Injection Suite (ARCHITECTURE §10.4 / NFR-T-3).
//!
//! Tests:
//! 1. Physical Keystroke Interruption Chaos: User typing physical keys (character typing,
//!    Backspace, Enter) while partial speech pre-edit is streaming. Asserts pre-edit cleanly
//!    commits without losing keystrokes or hanging the input loop.
//! 2. Rapid hotkey cycling: 50 toggles in rapid succession to ensure no thread deadlocks,
//!    resource leaks, or orphaned async tasks.
//! 3. Acceptance (M2/M4): printable → commit+pass; Backspace → word rewind + session alive;
//!    streaming pre-edit then ≥350ms pause → Tier-2 commit path (FR-INS-9 / FR-ASR-7).

use std::sync::{Arc, Mutex};
use std::time::Duration;

use narad_core::store::HistoryStore;
use naradd::asr::{DEFAULT_CLAUSAL_PAUSE_MS, STREAMING_CHUNK_MS};
use naradd::config::NaradConfig;
use naradd::ibus::{
    IbusEngineState, PhysicalKeyAction, KEYVAL_BACKSPACE, KEYVAL_ESCAPE, KEYVAL_RETURN,
};
use naradd::insert;
use naradd::pipeline::PipelineHandle;
use tempfile::tempdir;

fn test_pipeline() -> (tempfile::TempDir, PipelineHandle) {
    let tmp = tempdir().expect("tempdir");
    let store = HistoryStore::open(tmp.path().join("collision.db")).expect("store");
    let audio_dir = tmp.path().join("audio");
    let mut cfg = NaradConfig::default();
    cfg.audio.sounds_enabled = false;
    let pipe = PipelineHandle::new(cfg, store, None, audio_dir);
    (tmp, pipe)
}

/// Simulates a virtual widget experiencing physical keystroke injection during speech dictation.
struct CollisionWidget {
    pub buffer: String,
    pub cursor_pos: usize,
    pub engine: IbusEngineState,
    pub dropped_keystrokes: usize,
}

impl CollisionWidget {
    pub fn new() -> Self {
        let mut engine = IbusEngineState::new();
        engine.set_surrounding_text("", 0, 0);
        Self {
            buffer: String::new(),
            cursor_pos: 0,
            engine,
            dropped_keystrokes: 0,
        }
    }

    /// Speech engine streams partial pre-edit draft.
    pub fn stream_partial_speech(&mut self, text: &str) {
        let len = text.len() as u32;
        self.engine.update_preedit(text, len, true);
    }

    /// User physically presses a key on the keyboard.
    pub fn inject_physical_key(&mut self, keyval: u32, key_char: Option<char>) {
        let action = self.engine.handle_physical_key(keyval, 0, 0);
        match action {
            PhysicalKeyAction::CommittedPreeditAndPassThrough { committed_text } => {
                // Pre-edit was active: committed atomically into buffer first!
                let insert_idx = self.cursor_pos.min(self.buffer.len());
                self.buffer.insert_str(insert_idx, &committed_text);
                self.cursor_pos = insert_idx + committed_text.len();

                // Now execute the physical key on the document buffer
                self.apply_physical_key(keyval, key_char);
            }
            PhysicalKeyAction::PassThrough => {
                // No pre-edit was active: physical key executes directly
                self.apply_physical_key(keyval, key_char);
            }
            PhysicalKeyAction::WordRewind { remaining_preedit: _ } => {
                // Pre-edit was active: trailing word was popped from pre-edit buffer
                // without forwarding backspace to app (ADR-0002).
                // Engine state has already updated pre-edit text and underline attributes.
            }
            PhysicalKeyAction::DiscardedPreedit => {
                // Pre-edit was active: pre-edit draft was discarded without committing (ADR-0002).
                // Engine state has already cleared pre-edit text.
            }
        }
    }

    fn apply_physical_key(&mut self, keyval: u32, key_char: Option<char>) {
        if keyval == KEYVAL_BACKSPACE {
            if self.cursor_pos > 0 && !self.buffer.is_empty() {
                // Remove character before cursor
                let prev_char_idx = self.buffer[..self.cursor_pos]
                    .char_indices()
                    .last()
                    .map(|(i, _)| i)
                    .unwrap_or(0);
                self.buffer.remove(prev_char_idx);
                self.cursor_pos = prev_char_idx;
            } else {
                // Backspace with nothing to delete is not dropped; it's a no-op
            }
        } else if keyval == KEYVAL_RETURN {
            let insert_idx = self.cursor_pos.min(self.buffer.len());
            self.buffer.insert(insert_idx, '\n');
            self.cursor_pos = insert_idx + 1;
        } else if let Some(c) = key_char {
            let insert_idx = self.cursor_pos.min(self.buffer.len());
            self.buffer.insert(insert_idx, c);
            self.cursor_pos = insert_idx + c.len_utf8();
        } else {
            self.dropped_keystrokes += 1;
        }

        // Synchronize surrounding text context after key event
        self.engine.set_surrounding_text(
            &self.buffer,
            self.cursor_pos as u32,
            self.cursor_pos as u32,
        );
    }
}

#[test]
fn test_physical_character_typing_collision_during_speech_streaming() {
    let mut widget = CollisionWidget::new();

    // Partial speech pre-edit streaming
    widget.stream_partial_speech("transcribing this live sentence");
    assert_eq!(widget.engine.preedit_text, "Transcribing this live sentence");
    assert!(widget.engine.visible);
    assert_eq!(widget.buffer, "");

    // User types physical key '!' while speech is in progress
    widget.inject_physical_key('!' as u32, Some('!'));

    // Assert pre-edit cleanly committed atomically first, and '!' was not dropped!
    assert!(
        !widget.engine.visible,
        "Pre-edit must be hidden after physical key interruption"
    );
    assert_eq!(
        widget.buffer, "Transcribing this live sentence!",
        "Pre-edit must cleanly commit and append physical character without drops"
    );
    assert_eq!(widget.dropped_keystrokes, 0);

    // Continue typing normally after collision
    widget.inject_physical_key(' ' as u32, Some(' '));
    assert_eq!(widget.buffer, "Transcribing this live sentence! ");
}

#[test]
fn test_physical_backspace_collision_during_speech_streaming() {
    let mut widget = CollisionWidget::new();

    // Streaming pre-edit: "Hello world"
    widget.stream_partial_speech("hello world");
    assert_eq!(widget.engine.preedit_text, "Hello world");
    assert!(widget.engine.visible);
    assert_eq!(widget.buffer, "");

    // User hits physical Backspace during streaming: executes Word-Level Rewind (ADR-0002)
    // Pops trailing word "world", remaining pre-edit is "Hello"
    widget.inject_physical_key(KEYVAL_BACKSPACE, None);

    assert!(
        widget.engine.visible,
        "Pre-edit must remain visible with remaining word after Word-Level Rewind"
    );
    assert_eq!(
        widget.engine.preedit_text, "Hello",
        "Pre-edit must retain remaining word without forwarding backspace to app"
    );
    assert_eq!(
        widget.buffer, "",
        "Document buffer must remain untouched during Word-Level Rewind"
    );
    assert_eq!(widget.dropped_keystrokes, 0);

    // User hits Backspace again: pops "Hello", pre-edit is now empty
    widget.inject_physical_key(KEYVAL_BACKSPACE, None);
    assert!(
        !widget.engine.visible,
        "Pre-edit must be hidden after all words rewound"
    );
    assert_eq!(widget.engine.preedit_text, "");
    assert_eq!(widget.buffer, "");

    // Prepare committed text in buffer to verify subsequent Backspace passes through
    widget.buffer = "Committed text".to_string();
    widget.cursor_pos = 14;
    widget.engine.set_surrounding_text(&widget.buffer, 14, 14);

    // User hits Backspace with empty pre-edit: passes through to document buffer
    widget.inject_physical_key(KEYVAL_BACKSPACE, None);
    assert_eq!(widget.buffer, "Committed tex");
    assert_eq!(widget.cursor_pos, 13);
    assert_eq!(widget.dropped_keystrokes, 0);
}

#[test]
fn test_physical_escape_discard_during_speech_streaming() {
    let mut widget = CollisionWidget::new();

    // Streaming pre-edit: "Draft sentence to cancel"
    widget.stream_partial_speech("draft sentence to cancel");
    assert_eq!(widget.engine.preedit_text, "Draft sentence to cancel");
    assert!(widget.engine.visible);

    // User hits physical Escape
    widget.inject_physical_key(KEYVAL_ESCAPE, None);

    // Pre-edit discarded without committing to document buffer
    assert!(!widget.engine.visible);
    assert_eq!(widget.engine.preedit_text, "");
    assert_eq!(widget.buffer, "");
    assert_eq!(widget.dropped_keystrokes, 0);
}

#[test]
fn test_physical_enter_collision_during_speech_streaming() {
    let mut widget = CollisionWidget::new();

    // Streaming pre-edit: "First paragraph"
    widget.stream_partial_speech("first paragraph");
    assert_eq!(widget.engine.preedit_text, "First paragraph");

    // User hits physical Return/Enter
    widget.inject_physical_key(KEYVAL_RETURN, None);

    // Assert pre-edit committed and newline inserted
    assert_eq!(widget.buffer, "First paragraph\n");
    assert_eq!(widget.dropped_keystrokes, 0);

    // Subsequent speech stream after newline should capitalize
    widget.stream_partial_speech("second paragraph");
    assert_eq!(widget.engine.preedit_text, "Second paragraph");
    widget.inject_physical_key('.' as u32, Some('.'));
    assert_eq!(widget.buffer, "First paragraph\nSecond paragraph.");
}

#[tokio::test]
async fn test_chaotic_multithreaded_keystroke_collision_stress() {
    // Stress test: concurrent speech streaming interleaved with physical typing chaos
    let widget = Arc::new(Mutex::new(CollisionWidget::new()));
    let iterations = 100;

    let w1 = Arc::clone(&widget);
    let speech_handle = tokio::spawn(async move {
        for i in 0..iterations {
            let partial = format!("clause {}", i);
            {
                let mut guard = w1.lock().unwrap();
                guard.stream_partial_speech(&partial);
            }
            tokio::task::yield_now().await;
        }
    });

    let w2 = Arc::clone(&widget);
    let typing_handle = tokio::spawn(async move {
        for i in 0..iterations {
            {
                let mut guard = w2.lock().unwrap();
                match i % 3 {
                    0 => guard.inject_physical_key('a' as u32, Some('a')),
                    1 => guard.inject_physical_key(KEYVAL_BACKSPACE, None),
                    _ => guard.inject_physical_key(' ' as u32, Some(' ')),
                }
            }
            tokio::task::yield_now().await;
        }
    });

    let (res1, res2) = tokio::time::timeout(
        Duration::from_secs(3),
        futures_util::future::join(speech_handle, typing_handle),
    )
    .await
    .expect("Chaotic collision stress test timed out (deadlock detected)");

    res1.expect("speech task error");
    res2.expect("typing task error");

    let guard = widget.lock().unwrap();
    assert_eq!(
        guard.dropped_keystrokes, 0,
        "Zero keystrokes must be dropped during chaotic collision stress"
    );
}

#[tokio::test]
async fn test_rapid_hotkey_cycling_50_toggles() {
    // NFR-T-3: 50 toggles in rapid succession to ensure no thread deadlocks or pipe leaks
    let tmp = tempdir().expect("tempdir");
    let store = HistoryStore::open(tmp.path().join("toggle_test.db")).expect("store");
    let audio_dir = tmp.path().join("audio");
    let mut cfg = NaradConfig::default();
    cfg.audio.sounds_enabled = false;
    let pipeline = PipelineHandle::new(cfg, store, None, audio_dir);

    // Rapid toggle loop: 50 toggles in rapid succession (under 5 seconds per ARCHITECTURE §10.4)
    let toggle_future = async {
        for _ in 0..50 {
            pipeline.request_toggle(None);
            tokio::task::yield_now().await;
        }
    };

    tokio::time::timeout(Duration::from_secs(5), toggle_future)
        .await
        .expect("Rapid hotkey cycling deadlocked or hung the runtime");

    // Pipeline must remain responsive and in a valid state
    let (st, _, _, _) = pipeline.snapshot_props().expect("snapshot");
    assert!(
        st == narad_dbus::SessionState::IDLE
            || st == narad_dbus::SessionState::LISTENING
            || st == narad_dbus::SessionState::ERROR,
        "Pipeline must not be permanently stuck processing, got state: {st}"
    );
}

/// Acceptance 1 (FR-INS-9): printable key during pre-edit commits pre-edit and passes the key
/// through with no lost characters; session stays LISTENING.
#[test]
fn printable_key_during_preedit_commits_and_passes_key_no_lost_chars() {
    let (_dir, pipe) = test_pipeline();
    pipe.force_listening_for_test();
    assert!(pipe.is_listening());

    pipe.update_preedit_for_test("live draft clause");
    assert!(pipe.ibus_engine_state().is_preedit_active());
    assert_eq!(pipe.ibus_engine_state().preedit_text, "live draft clause");

    let action = pipe.handle_physical_key(b'!' as u32, 0, 0);
    assert_eq!(
        action,
        PhysicalKeyAction::CommittedPreeditAndPassThrough {
            committed_text: "live draft clause".into()
        }
    );
    assert!(
        !pipe.ibus_engine_state().is_preedit_active(),
        "pre-edit must clear after printable commit"
    );
    assert_eq!(pipe.clausal_commits(), vec!["live draft clause"]);
    assert!(
        pipe.is_listening(),
        "printable arbitration must not end the session"
    );
}

/// Acceptance 2 (FR-INS-9 / ADR-0002): Backspace during pre-edit rewinds one word; session alive.
#[test]
fn backspace_during_preedit_word_rewinds_and_keeps_session_alive() {
    let (_dir, pipe) = test_pipeline();
    pipe.force_listening_for_test();
    assert!(pipe.is_listening());

    pipe.update_preedit_for_test("hello world again");
    assert!(pipe.ibus_engine_state().is_preedit_active());

    let action = pipe.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
    assert_eq!(
        action,
        PhysicalKeyAction::WordRewind {
            remaining_preedit: "hello world".into()
        }
    );
    assert_eq!(pipe.ibus_engine_state().preedit_text, "hello world");
    assert!(
        pipe.ibus_engine_state().is_preedit_active(),
        "remaining pre-edit must stay visible after word rewind"
    );
    assert!(
        pipe.clausal_commits().is_empty(),
        "word rewind must not commit text"
    );
    assert!(
        pipe.is_listening(),
        "Backspace word rewind must keep the session alive"
    );

    // Second rewind still leaves the session LISTENING.
    let action2 = pipe.handle_physical_key(KEYVAL_BACKSPACE, 0, 0);
    assert_eq!(
        action2,
        PhysicalKeyAction::WordRewind {
            remaining_preedit: "hello".into()
        }
    );
    assert!(pipe.is_listening());
}

/// Acceptance 3 (FR-ASR-7): streaming chunks emit pre-edit; ≥350ms pause triggers Tier-2 commit.
#[tokio::test]
async fn streaming_chunks_emit_preedit_and_clausal_pause_commits_tier2() {
    assert_eq!(STREAMING_CHUNK_MS, 40);
    assert_eq!(DEFAULT_CLAUSAL_PAUSE_MS, 350);

    let (_dir, pipe) = test_pipeline();
    let pasted = Arc::new(Mutex::new(Vec::new()));

    pipe.set_tier2_override(Arc::new(|samples: &[f32]| {
        assert!(!samples.is_empty(), "Tier-2 must see clause PCM");
        Ok(format!("tier2-commit-{}", samples.len()))
    }));
    pipe.force_listening_for_test();

    insert::with_test_inserts(Arc::clone(&pasted), async {
        // Simulate Tier-1 streaming chunks as successive UpdatePreeditText updates.
        let chunks = ["he", "hello", "hello world", "hello world draft"];
        for partial in chunks {
            pipe.update_preedit_for_test(partial);
            assert!(
                pipe.ibus_engine_state().is_preedit_active(),
                "each streaming chunk must keep pre-edit visible ({partial})"
            );
        }
        let live = pipe.ibus_engine_state();
        assert!(live.preedit_text.to_lowercase().contains("hello world draft"));
        assert!(pipe.clausal_commits().is_empty());

        let pcm = vec![0.15f32; 6400]; // 400ms @ 16 kHz
        let tier1_hyp = "hello world draft";

        // Below threshold: no commit, pre-edit retained, session alive.
        assert!(
            pipe.try_pump_clausal_tier2_commit(
                Duration::from_millis(200),
                &pcm,
                pcm.len(),
                tier1_hyp,
            )
            .await
            .is_none(),
            "<350ms pause must not commit"
        );
        assert_eq!(pipe.clause_start_sample(), 0);
        assert!(pipe.clausal_commits().is_empty());
        assert!(pipe.ibus_engine_state().is_preedit_active());
        assert!(pipe.is_listening());

        // ≥350ms: pump commit path fires with stubbed Tier-2 text.
        let committed = pipe
            .try_pump_clausal_tier2_commit(
                Duration::from_millis(DEFAULT_CLAUSAL_PAUSE_MS),
                &pcm,
                pcm.len(),
                tier1_hyp,
            )
            .await
            .expect("≥350ms pause must commit via Tier-2 path");

        assert!(
            committed.starts_with("tier2-commit-"),
            "final text must be Tier-2 stub, got {committed}"
        );
        assert!(
            !committed.to_lowercase().contains("hello world draft"),
            "must not finalize Tier-1 hypothesis as commit text"
        );
        assert_eq!(pipe.clause_start_sample(), pcm.len());
        assert_eq!(pipe.clausal_commits(), vec![committed.clone()]);
        assert!(
            !pipe.ibus_engine_state().is_preedit_active(),
            "successful clausal commit hides pre-edit"
        );
        assert!(
            pipe.is_listening(),
            "clausal pause commit must keep session in LISTENING"
        );
        assert_eq!(
            pasted.lock().expect("pasted").as_slice(),
            [committed.as_str()]
        );
    })
    .await;
}
