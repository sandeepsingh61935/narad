# Project: Narad Production Dictation & Self-Improvement System

## Architecture
Narad is a local voice-to-text stack comprising:
1. **Desktop Layer (`extension/`)**: GNOME Shell extension floating HUD adhering to the Libadwaita dark visual system. Renders a ~28px circular anchor transitioning into an ultra-minimalist ~140px × 36px 16-band vocal frequency response capsule driven by 30 Hz Level D-Bus signals, with zero textual clutter.
2. **Core Daemon (`crates/naradd/`)**:
   - `audio.rs`: Real-time PipeWire audio capture and YIN $F_0$ / tempo / SNR prosody tracking.
   - `asr/`: Trait-split Two-Tier ASR subsystem (`traits.rs`, `sherpa.rs`, `models.rs`, `bias.rs`, `prosody.rs`, `agreement.rs`, `mod.rs`) unifying Tier 1 (Streaming Zipformer via `OnlineRecognizer`) for sub-10ms pre-edit tokens and Tier 2 (Parakeet TDT 0.6B via `OfflineRecognizer`) for high-accuracy clausal commits, plus `ContextBiasingTrie` logit biasing and `.ort`/`.onnx`/`.nnef` format-agnostic pack discovery.
   - `itn.rs` & `vad.rs`: Deterministic Inverse Text Normalization (`itn.rs`) and Silero VAD (`VadGate` implementing `VadBackend`, `TURN_PAUSE_THRESHOLD_MS = 700`) with incomplete-clause pause grace.
   - `pipeline.rs`: Audio dispatch pipeline detecting 350ms prosodic pauses, slicing raw audio clauses to a background worker pool, managing tail decoding (<1.5s) on stop for <200ms insertion latency, and synchronizing rewind suppression.
   - `ibus.rs`: Dual-buffer IME keystroke arbitration (printable keys commit pre-edit and pass through, Backspace triggers word-level rewind), plus 5.0s Dwell Observation Window monitoring deletions for Myers diff learning.
3. **Storage & Data Schemas (`crates/narad-core/src/store/`)**:
   - SQLite migrations for `auto_corrections`, `user_ngrams`, and `dictionary`.
   - `voice_profile.json` in `~/.local/share/narad/` for persistent acoustic centroid tracking.

## Feature Inventory
| # | Feature | Description | Milestone | Source |
|---|---------|-------------|-----------|--------|
| 1 | 16-Band Waveform Capsule | ~28px idle circular anchor expanding into ~140px × 36px 16-band vocal formant EQ capsule | M1 | ORIGINAL_REQUEST §R1 |
| 2 | Pure Frequency Visualizer | Audio visualizer responding to ~30 Hz D-Bus Level signals with Adwaita Blue (`#3584e4`) | M1 | ORIGINAL_REQUEST §R1 |
| 3 | Zero HUD Clutter | Zero transcription text, zero elapsed time, zero buttons in active HUD; pre-edit at cursor | M1 | ORIGINAL_REQUEST §R1 |
| 4 | State & Outcome Animations | Visual transitions for `idle`, `listening`, `processing`, and transient outcome pulse | M1 | ORIGINAL_REQUEST §R1 |
| 5 | Tier 1 Streaming Cursor Pre-Edit | Ingestion of 40ms chunks into `OnlineRecognizer` Zipformer emitting `UpdatePreeditText` | M2 | ORIGINAL_REQUEST §R2 |
| 6 | Tier 2 Clausal Concurrent Commit | 350ms pause detection slices audio to background pool via Parakeet TDT 0.6B and commits text | M2 | ORIGINAL_REQUEST §R2 |
| 7 | Low Stop Latency (<200ms) | Decode only remaining audio tail (<1.5s) on stop; remove blocking sleep in capture stop | M2 | ORIGINAL_REQUEST §R2 |
| 8 | Dual-Buffer Keystroke Arbitration | Character key commits pre-edit & passes key; physical Backspace triggers Word Rewind | M2 | ORIGINAL_REQUEST §R2 |
| 9 | Pillar 1: Passive Diff-Match | 5.0s Dwell Window in `ibus.rs`, Myers diff, transactional `auto_corrections`, `Ctrl+Z` undo | M3 | ORIGINAL_REQUEST §R3 |
| 10 | Pillar 2: Prefix Trie Biasing | `ContextBiasingTrie` (+3.0dB auto-corrections, +2.5dB dict, +1.5dB screen) with `ArcSwap` | M3 | ORIGINAL_REQUEST §R3 |
| 11 | Pillar 3: Personalized N-Gram Prior | Accepted utterances (>5s) ingested into SQLite `user_ngrams`; rescore Tier 2 clausal beam | M3 | ORIGINAL_REQUEST §R3 |
| 12 | Pillar 4: Adaptive Voice Profile | `voice_profile.json` tracking $F_0$, tempo, SNR; dynamic clausal pause scaling (280–450ms) | M3 | ORIGINAL_REQUEST §R3 |
| 13 | SQLite Store Migrations | Database schema migrations in `narad-core` for `auto_corrections`, `user_ngrams`, `dictionary` | M3 | ORIGINAL_REQUEST §R3 |
| 14 | E2E Tests & Verification Gates | 100% E2E test pass (Tiers 1-4), benchmark gate on `87.wav` (<250ms, WER <=14.5%), zero warnings | M4 | ORIGINAL_REQUEST Acceptance Criteria |

## Milestones
| # | Name | Scope | Dependencies | Status |
|---|------|-------|-------------|--------|
| 1 | Minimalist 16-Band Floating HUD | `extension/` (extension.js, stylesheet.css, metadata.json, hud-parity.test.ts) | none | PLANNED |
| 2 | Two-Tier Asynchronous Dictation Engine | `crates/naradd/src/asr/`, `pipeline.rs`, `audio.rs`, `ibus.rs`, `itn.rs` | none | PLANNED |
| 3 | Continuous Self-Improvement Engine (4 Pillars) | `crates/narad-core/src/store/`, `crates/naradd/src/{ibus.rs, asr/, audio.rs}` | M2 | PLANNED |
| 4 | Final E2E Suite, Benchmarks & Hardening | Full workspace validation, benchmark on `87.wav`, Tier 1-5 tests, zero warnings | M1, M2, M3 | PLANNED |

## Interface Contracts

### M1 (HUD) ↔ Daemon (`naradd`)
- D-Bus Service: `org.freedesktop.IBus` / `org.narad.Daemon`
- Signal `Level(rms: f64)` emitted at ~30 Hz.
- Signal `StateChanged(state: &str)` with states `idle`, `listening`, `processing`, `inserted`, `copied`, `cancelled`, `error`.
- Zero text payload on active HUD; text delivered via IBus.

### M2 (ASR Engine) ↔ Pipeline & IBus
- `TwoTierAsrEngine`:
  - `feed_chunk(&mut self, chunk: &[f32]) -> Result<Option<String>>` (Tier 1 streaming, returns pre-edit tokens).
  - `transcribe_clause(&self, clause_samples: Vec<f32>) -> Result<String>` (Tier 2 clausal commit via Parakeet TDT).
- Clausal pause: `ProsodyTracker` silence duration $\ge \text{clausal\_threshold}$ (default 350ms, scaled by voice profile 280–450ms).
- Stop path: Drain audio tail $(< 1.5\text{ s})$ and run `transcribe_clause`; zero blocking thread sleeps.
- Keystroke Arbitration:
  - Printable key during pre-edit: `commit_preedit()` followed by key pass-through.
  - Backspace during pre-edit: pop trailing word from pre-edit buffer, notify streaming pump to suppress rewound token.

### M3 (Self-Improvement) ↔ Storage & Engine
- SQLite Tables (`narad-core`):
  - `auto_corrections(id INTEGER PRIMARY KEY, misrecognized_text TEXT NOT NULL, corrected_text TEXT NOT NULL, count INTEGER NOT NULL, last_used INTEGER NOT NULL, is_deleted INTEGER NOT NULL DEFAULT 0)`
  - `user_ngrams(prefix_token TEXT NOT NULL, next_token TEXT NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(prefix_token, next_token))`
  - `dictionary(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, spoken TEXT NOT NULL, written TEXT NOT NULL)`
- Lock-free Biasing:
  - `ArcSwap<ContextBiasingTrie>` accessed during beam search.
  - Boosts: `AUTO_CORRECTIONS_BOOST = 3.0`, `CUSTOM_DICT_BOOST = 2.5`, `APP_PROFILE_BOOST = 1.5`, `WINDOW_TITLE_BOOST = 1.0`.
- Observation & Invalidation:
  - 5.0s dwell window after `CommitText` records user edits via Myers diff.
  - `UndoLast` (`Ctrl+Z`) invalidates learned rule (`is_deleted = 1`, `count = 0`).
- Voice Profile (`~/.local/share/narad/voice_profile.json`):
  - Rolling mean/variance of $F_0$, syllables/sec tempo, SNR.
  - Function `clausal_pause_threshold(profile: &VoiceProfile) -> Duration` returning $280\text{ ms} \dots 450\text{ ms}$.

## Code Layout
- `extension/`: GNOME Shell extension (`extension.js`, `stylesheet.css`, `metadata.json`).
- `crates/narad-core/src/store/`: Database schema migrations and SQLite queries.
- `crates/naradd/src/`:
  - `audio.rs`: Audio capture, YIN pitch tracking, voice profile persistence.
  - `asr/`: `TwoTierAsrEngine`, `OfflineAsrBackend`, `StreamingAsrBackend`, `SherpaOfflineBackend`, `ContextBiasingTrie`, `ProsodicPunctuationTrigger`, format-agnostic pack discovery (`.ort`/`.onnx`/`.nnef`).
  - `itn.rs` & `vad.rs`: Deterministic ITN rules and Silero `VadGate` (`VadBackend`).
  - `pipeline.rs`: Audio chunk pump, clausal pause detection & slicing, tail decoding on stop.
  - `ibus.rs`: IBus engine state, dual-buffer keystroke arbitration, 5.0s dwell observation.
- `spikes/asr-bench/`: Comparative benchmark harness and `87.wav` fixture evaluation.
