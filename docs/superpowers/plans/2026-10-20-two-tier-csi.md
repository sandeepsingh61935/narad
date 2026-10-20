# Two-Tier Dictation + Continuous Self-Improvement Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Ship production Two-Tier Asynchronous Dictation (Zipformer pre-edit + Parakeet TDT 0.6B clausal commit), Minimalist 16-band HUD, and 4-Pillar Continuous Self-Improvement closed loop.

**Architecture:** HUD is a thin GNOME extension driven by D-Bus `Level`/`StateChanged`. Daemon owns audio, Tier 1 `OnlineRecognizer`, Tier 2 `OfflineRecognizer` clausal pool, IBus pre-edit/commit, and learning. SQLite in `narad-core` persists `auto_corrections` and `user_ngrams`; `ArcSwap<ContextBiasingTrie>` hot-swaps biases; `voice_profile.json` adapts pause thresholds.

**Tech Stack:** Rust (`naradd`, `narad-core`), sherpa-onnx, GJS extension, SQLite, IBus, PipeWire, bun tests for HUD parity.

## Global Constraints

- Branch: `feat/two-tier-csi` only. Never push. Never `--no-verify`. Never commit on `main`.
- One closed slice per commit (one of: extension | naradd | narad-core | docs/meta | spikes). Conventional `type(scope): subject`.
- Behaviour maps to FRs: `FR-DOT-1/2`, `FR-ASR-7`, `FR-INS-7`, `FR-VOC-3/4`, `FR-AUD-8`, `FR-CTX-4` and ADRs 0011/0012.
- Deep modules: existing seams only (`asr.rs`, `pipeline.rs`, `ibus.rs`, `audio.rs`, `narad-core/src/store/`). No new crates.
- Exact values: Tier 1 chunk **40ms**; clausal pause default **350ms** (adaptive **280–450ms**); dwell **5.0s**; boosts **+3.0 / +2.5 / +1.5 / +1.0 dB**; stop insertion **<250ms** gate (target **<200ms**); WER **≤14.5%** raw / **<10%** biased on `~/.local/share/narad/audio/87.wav`.
- Models: Tier 1 `sherpa-onnx-streaming-zipformer-en-2023-06-26-int8` (or 20M INT8); Tier 2 `sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8` (already under `spikes/asr-bench/models/` and/or `~/.local/share/narad/models/asr/`).
- Tests: `cargo test -p naradd --offline` for daemon binary; `cargo test -p narad-core --offline` for store; `bun test src/lib/hud-parity.test.ts` for HUD; no inventing requirements.
- Survey truth: `.agents/teamwork/explorer_asr_survey/report.md` and `spec_miner_self_improvement_survey/report.md` are HINT for gaps; code + ADRs win on conflict.
- M1 HUD WIP already exists uncommitted and passes 13/13 hud-parity tests — Task 1 verifies and commits it; do not rewrite from scratch.

---

### Task 1: Commit Minimalist 16-Band HUD (M1)

**Files:**
- Modify (already WIP): `extension/extension.js`, `extension/stylesheet.css`, `extension/metadata.json`, `extension/README.md`, `dashboard/src/lib/hud-parity.test.ts`
- Optional docs already WIP (defer docs-only files to Task 2): leave `docs/*` for Task 2

**Interfaces:**
- Consumes: D-Bus `Level(d)`, `StateChanged(s)` on `dev.narad.Daemon`
- Produces: 28px idle anchor; 140×36 listening capsule; exactly 16 Adwaita Blue (`#3584e4`) bars; zero stop/discard buttons; zero transcript/timer text on active HUD

- [ ] **Step 1: Verify parity suite**

Run: `cd dashboard && bun test src/lib/hud-parity.test.ts`
Expected: 13 pass, 0 fail

- [ ] **Step 2: Spot-check extension contracts in source**

Confirm in `extension/extension.js`:
- `NUM_WAVE_BARS = 16`
- no `#narad-stop-btn` / `#narad-discard-btn` creation
- `_onPartialTranscript` does not write HUD text
- listening hides primary/secondary timer labels

Confirm in `extension/stylesheet.css`:
- `.narad-hud` ~140×36; `.is-idle` 28×28; bar accent `#3584e4`

- [ ] **Step 3: Commit extension + HUD parity only**

```bash
git add extension/extension.js extension/stylesheet.css extension/metadata.json extension/README.md dashboard/src/lib/hud-parity.test.ts
git commit -m "$(cat <<'EOF'
feat(extension): minimalist 16-band frequency HUD (FR-DOT-1/2)

EOF
)"
```

---

### Task 2: Commit Accepted Specs (ADR-0011/0012 + FR bindings)

**Files:**
- Create: `docs/adr/0011-two-tier-asynchronous-dictation-engine.md`, `docs/adr/0012-continuous-self-improvement-engine.md`, `PROJECT.md`, `TEST_INFRA.md`
- Modify: `docs/REQUIREMENTS.md`, `docs/ARCHITECTURE.md`, `docs/ROADMAP.md`, `GLOSSARY.md`, `PRODUCT.md`
- Create: `docs/superpowers/plans/2026-10-20-two-tier-csi.md` (this plan)

**Interfaces:**
- Produces: Normative Decision #1 Two-Tier; FR-ASR-7, FR-VOC-3/4, FR-AUD-8, FR-CTX-4, FR-DOT-2 wording; schemas `auto_corrections` / `user_ngrams`

- [ ] **Step 1: Stage docs only (no code)**

```bash
git add docs/adr/0011-two-tier-asynchronous-dictation-engine.md \
  docs/adr/0012-continuous-self-improvement-engine.md \
  docs/REQUIREMENTS.md docs/ARCHITECTURE.md docs/ROADMAP.md \
  docs/superpowers/plans/2026-10-20-two-tier-csi.md \
  GLOSSARY.md PRODUCT.md PROJECT.md TEST_INFRA.md
git commit -m "$(cat <<'EOF'
docs(spec): accept ADR-0011/0012 two-tier engine and CSI pillars

EOF
)"
```

Do not add `.agents/`, `prototypes/`, or spike WIP unless required for compile.

---

### Task 3: SQLite store migrations for CSI (M3 foundation)

**Files:**
- Modify: `crates/narad-core/src/store/mod.rs` (`migrate` ~L724+)
- Test: same file `#[cfg(test)]` module or new tests in `mod.rs`

**Interfaces:**
- Produces:
  - `auto_corrections(id INTEGER PRIMARY KEY, misrecognized_text TEXT NOT NULL, corrected_text TEXT NOT NULL, count INTEGER NOT NULL, last_used INTEGER NOT NULL, is_deleted INTEGER NOT NULL DEFAULT 0)`
  - `user_ngrams(prefix_token TEXT NOT NULL, next_token TEXT NOT NULL, count INTEGER NOT NULL, PRIMARY KEY(prefix_token, next_token))`
  - `dictionary` table if missing: `(id INTEGER PRIMARY KEY, kind TEXT NOT NULL, spoken TEXT NOT NULL, written TEXT NOT NULL)`
- API (add methods on `HistoryStore` or sibling store type already used by daemon):
  - `upsert_auto_correction(misrecognized: &str, corrected: &str) -> Result<()>`
  - `invalidate_auto_correction(misrecognized: &str, corrected: &str) -> Result<()>`  // sets `is_deleted=1`, `count=0`
  - `list_active_auto_corrections() -> Result<Vec<(String,String,i64)>>`
  - `increment_ngrams(tokens: &[&str]) -> Result<()>`  // bigrams+trigrams
  - `ngram_log_prob(prefix: &str, next: &str) -> Result<f32>`  // Laplace α=0.01

- [ ] **Step 1: Write failing tests** for migrate creates tables; upsert increments count; invalidate soft-deletes; ngram increments.

- [ ] **Step 2: Run** `cargo test -p narad-core --offline auto_correction -- --nocapture` (and ngram test name) — expect FAIL.

- [ ] **Step 3: Implement migrate + methods.**

- [ ] **Step 4: Run tests — expect PASS.**

- [ ] **Step 5: Commit**

```bash
git add crates/narad-core/src/store/
git commit -m "$(cat <<'EOF'
feat(core): SQLite auto_corrections and user_ngrams (FR-VOC-3/4)

EOF
)"
```

---

### Task 4: TwoTierAsrEngine + true Tier-2 clausal audio commit (M2 core)

**Files:**
- Modify: `crates/naradd/src/asr.rs` (add `TwoTierAsrEngine`), `crates/naradd/src/pipeline.rs` (`spawn_streaming_pump` ~L878–1088, `commit_clause` ~L397)
- Test: `crates/naradd/src/pipeline.rs` existing `clausal_pause_*` tests + new unit tests; extend `crates/naradd/tests/keystroke_collision_test.rs` only if IBus surface changes

**Interfaces:**
- Consumes: `OnlineAsrEngine`, `AsrEngine`, `ProsodyTracker`, audio ring buffer sample index
- Produces:
```rust
pub struct TwoTierAsrEngine {
    pub tier1: OnlineAsrEngine,           // Zipformer streaming
    pub tier2: Arc<AsrEngine>,            // Parakeet TDT 0.6B resident
    pub trie: arc_swap::ArcSwap<ContextBiasingTrie>,
}
impl TwoTierAsrEngine {
    pub fn feed_chunk(&self, stream: &mut OnlineAsrStream, chunk: &[f32]) -> Result<Option<String>>;
    pub fn transcribe_clause(&self, clause_samples: &[f32]) -> Result<String>;
}
```
- Pipeline changes (exact):
  - Tick interval **40ms** (was 50ms).
  - Clausal pause threshold **350ms** default (was 2000ms), reading adaptive threshold when voice profile exists.
  - On clausal pause: slice PCM from `clause_start_sample..current_sample`, dispatch `transcribe_clause` on blocking pool, `CommitText` with Tier-2 text, clear matching pre-edit. Do **not** commit Tier-1 hypothesis as final.
  - Track `clause_start_sample: usize` advanced after each successful clause commit.
  - Soft ceiling (ADR-0009) may remain but final commit text must come from Tier-2 when Tier-2 is loaded.
- Set `bpe_vocab` / `modeling_unit = "bpe"` on OnlineRecognizer when `bpe.model` exists (explorer_asr_survey defect #1).
- For Parakeet TDT offline load set `model_type = Some("nemo_transducer".into())` when architecture is transducer TDT.

- [ ] **Step 1: Failing test** — clausal pause (≥350ms) commits Tier-2 path (mock/injectable recognizer or feature-gated fake) and advances clause cursor; Tier-1 text alone is insufficient.

- [ ] **Step 2: Implement TwoTierAsrEngine + pipeline slice/dispatch.**

- [ ] **Step 3: Run** `cargo test -p naradd --offline clausal_ -- --nocapture` and related asr tests.

- [ ] **Step 4: Commit**

```bash
git add crates/naradd/src/asr.rs crates/naradd/src/pipeline.rs
git commit -m "$(cat <<'EOF'
feat(naradd): two-tier clausal ASR commit with 40ms/350ms seams (FR-ASR-7)

EOF
)"
```

---

### Task 5: Stop-latency path (<200ms target) (M2)

**Files:**
- Modify: `crates/naradd/src/audio.rs` `CaptureHandle::stop` (~L91–100), `crates/naradd/src/pipeline.rs` `begin_stop` path
- Test: unit test that streaming stop does not sleep 250ms; optional bench hook in `spikes/asr-bench/src/poc_comparative.rs`

**Interfaces:**
- On streaming path: **remove** unconditional `thread::sleep(Duration::from_millis(250))` in `stop()` (keep fast_drain for tests). Prefer non-blocking drain of already-piped frames.
- On stop: decode **only** remaining clause tail (`clause_start_sample..`) via Tier-2 (`<1.5s` audio), not full-buffer monolithic transcribe when clauses already committed.
- Acceptance evidence later in Task 8; this task’s unit test proves no 250ms sleep and tail-only decode selection.

- [ ] **Step 1: Failing test** asserting stop path uses tail slice and `stop()` returns without 250ms sleep when `NARAD_STREAMING=1` or equivalent existing streaming flag/session state.

- [ ] **Step 2: Implement.**

- [ ] **Step 3: `cargo test -p naradd --offline` focused tests PASS.**

- [ ] **Step 4: Commit**

```bash
git add crates/naradd/src/audio.rs crates/naradd/src/pipeline.rs
git commit -m "$(cat <<'EOF'
fix(naradd): streaming stop drains clause tail without 250ms sleep

EOF
)"
```

---

### Task 6: Pillars 1–4 closed loop (M3)

**Files:**
- Modify: `crates/naradd/src/ibus.rs` (dwell window), `crates/naradd/src/pipeline.rs` (post-commit observe / undo invalidate), `crates/naradd/src/asr.rs` (trie rebuild from store + ArcSwap), `crates/naradd/src/audio.rs` (`VoiceProfile` JSON)
- Create: `crates/naradd/tests/self_improvement_closed_loop_test.rs`
- Consumes Task 3 store APIs

**Interfaces:**
```rust
// ibus.rs / pipeline
pub struct DwellObservation { /* clause_text, committed_at, backspace_count, typed_replacement, state */ }
const DWELL_SECS: f32 = 5.0;
// On CommitText -> start dwell
// Within dwell: backspaces + typed chars -> Myers word diff -> filter stopwords -> upsert_auto_correction
// UndoLast / Ctrl+Z -> invalidate_auto_correction + rebuild trie
// Dwell expiry without edit -> increment_ngrams + voice_profile update

// audio.rs
pub struct VoiceProfile { pub f0_mean: f32, pub f0_var: f32, pub tempo_syl_s: f32, pub snr_db: f32 }
pub fn clausal_pause_threshold(profile: &VoiceProfile) -> Duration; // clamp 280..=450ms
pub fn load_voice_profile(path: &Path) -> VoiceProfile;
pub fn save_voice_profile(path: &Path, profile: &VoiceProfile) -> Result<()>;

// asr.rs
pub fn rebuild_context_trie(store: &HistoryStore, screen_terms: &[String], title_terms: &[String]) -> ContextBiasingTrie;
// boosts: auto +3.0, dict +2.5, screen +1.5, title +1.0
// hot-swap: engine.trie.store(Arc::new(trie)) in <0.1ms
```

- [ ] **Step 1: Write** `self_improvement_closed_loop_test.rs` covering:
  1. backspace+correction within 5s writes `auto_corrections`
  2. trie rebuild <2ms and ArcSwap <0.1ms (timing asserts with generous CI slack if needed, but measure)
  3. Ctrl+Z sets `is_deleted=true`
  4. accepted utterance increments `user_ngrams` and updates `voice_profile.json`
  5. `clausal_pause_threshold` clamps to 280..=450ms

- [ ] **Step 2: Implement pillars at existing seams.**

- [ ] **Step 3: Run** `cargo test -p naradd --offline --test self_improvement_closed_loop_test -- --nocapture`

- [ ] **Step 4: Commit** (one commit for naradd CSI wiring; if store-only leftovers, keep them in naradd commit body note — prefer single crate)

```bash
git add crates/naradd/src/ibus.rs crates/naradd/src/pipeline.rs crates/naradd/src/asr.rs crates/naradd/src/audio.rs crates/naradd/tests/self_improvement_closed_loop_test.rs
git commit -m "$(cat <<'EOF'
feat(naradd): four-pillar continuous self-improvement loop (FR-VOC-3/4, FR-AUD-8)

EOF
)"
```

---

### Task 7: Dual-buffer arbitration regression + pre-edit/commit integration tests (M2/M4)

**Files:**
- Modify/extend: `crates/naradd/tests/keystroke_collision_test.rs`
- Optional: small pipeline synthetic test for `UpdatePreeditText` then pause `CommitText` sequence with injectable clocks

**Interfaces:**
- Printable key during pre-edit → commit pre-edit + pass key (no lost chars)
- Backspace during pre-edit → word rewind, session stays alive
- Streaming chunks emit pre-edit; ≥350ms pause triggers commit path (can stub Tier-2)

- [ ] **Step 1: Extend tests for the three acceptance bullets above.**

- [ ] **Step 2: Run** `cargo test -p naradd --offline --test keystroke_collision_test -- --nocapture`

- [ ] **Step 3: Commit**

```bash
git add crates/naradd/tests/keystroke_collision_test.rs
git commit -m "$(cat <<'EOF'
test(naradd): IBus pre-edit commit and keystroke arbitration gates

EOF
)"
```

---

### Task 8: Empirical benchmark gate + workspace green (M4)

**Files:**
- Modify: `spikes/asr-bench/src/poc_comparative.rs`, `spikes/asr-bench/Cargo.toml` as needed
- Verify only: workspace `cargo check` / `cargo test`

**Interfaces / Gates:**
- Fixture: `~/.local/share/narad/audio/87.wav` (49.34s)
- Assert (or print machine-checkable JSON summary consumed by a `#[test]` / binary exit code):
  - stop insertion latency **<250ms**
  - WER **≤14.5%** raw; biased terms path **<10%** when hotwords provided
  - RSS flat across ≥2 repeated runs (second RSS ≤ first × 1.15 or absolute delta documented)
- Final: `cargo check --workspace` and `cargo test --workspace` with **zero warnings** (`RUSTFLAGS="-D warnings"` if project already uses it; otherwise fix warnings introduced by this branch)

- [ ] **Step 1: Wire comparative/two-tier bench path; run against 87.wav; capture numbers in report file under `/tmp` then summarize in commit body or `spikes/asr-bench/RESULTS-two-tier.md`.**

- [ ] **Step 2: Fix failures until gates hold or document BLOCKED with measured numbers if model/hardware cannot meet WER (do not fake WER).**

- [ ] **Step 3: Workspace check/test green.**

- [ ] **Step 4: Commit**

```bash
git add spikes/asr-bench/
git commit -m "$(cat <<'EOF'
test(asr-bench): two-tier stop-latency and WER gates on 87.wav

EOF
)"
```

---

## Spec coverage checklist

| Requirement | Task |
|-------------|------|
| R1 HUD 16-band / zero clutter / states | 1 |
| ADR-0011/0012 + FR bindings in docs | 2 |
| R3 store schemas | 3 |
| R2 Tier1/Tier2 + 40ms/350ms clausal | 4 |
| R2 stop latency | 5 |
| R3 pillars 1–4 | 6 |
| IBus keystroke + pre-edit/commit tests | 7 |
| Empirical + workspace gates | 8 |
