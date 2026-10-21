# TDT BPE Hotwords + Context Harvest Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Unblock real Tier-2 hotword encoding with a SentencePiece vocab for Parakeet TDT 0.6B v2, then ship FR-CTX-3/4 + ADR-0004 on-hotkey context harvest (AT-SPI + surrounding text + IDE symbols) into `ContextBiasingTrie`.

**Architecture:** Two sequential feature branches. Branch A ships `bpe.model` + `bpe.vocab` beside the TDT pack and fixes `apply_*_bpe_vocab` to point sherpa at **`bpe.vocab`** (not the `.model` file). Branch B adds a deep `context` module that harvests on dictate hotkey (≤100ms), rebuilds screen terms into the ArcSwap trie, wires surrounding-text casing via existing `format_surrounding_context`, and exposes Privacy toggles.

**Tech Stack:** Rust (`naradd`, dashboard Tauri config mirror), sherpa-onnx hotwords, SentencePiece extract script (Python/NeMo one-shot), AT-SPI2 via new `atspi` crate + existing `zbus`, IBus surrounding text, SQLite dictionary for out-of-dict filter, Svelte Privacy page.

## Global Constraints

- **Branches:** `feat/tdt-bpe` first (merge locally), then `feat/ctx-harvest`. Never commit on `main`. Never push. Never `--no-verify`.
- **One closed slice per commit** (naradd | dashboard | scripts/models | docs/spikes). Conventional `type(scope): subject`.
- **FRs / ADRs:** `FR-ASR-9`, `FR-CTX-3`, `FR-CTX-4`, ADR-0004, ADR-0008, ADR-0011 (post-DRIFT), ADR-0012 trie boosts.
- **Locked grill decisions (2026-10-21):** architecture completeness; build-only; local-only; bpe then CTX; extract real SP from `nvidia/parakeet-tdt-0.6b-v2`; ship both `bpe.model` + `bpe.vocab`; harvest on hotkey ≤100ms; full ADR-0004 sources; project dirs user-configured; master harvest toggle (default on) + allowlist; filters out-of-dict / len≥3 / cap≈64; soft-fail missing a11y; surrounding text → hotwords **and** casing/spacing; config+D-Bus+thin Privacy UI; exit = encode proof + biased `87.wav` remeasure (report; do not hard-block on &lt;10%).
- **New dependency:** `atspi` is allowed only in Branch B Task that introduces live AT-SPI (explicit in this plan). No other new crates.
- **Deep modules:** Prefer new `crates/naradd/src/context.rs` for harvest. Do not grow `asr.rs` / `pipeline.rs` with AT-SPI crawling. Fix BPE path helpers in `asr.rs` only.
- **Tests:** `cargo test -p naradd --offline`; `cargo test -p narad-core --offline` if store touched; dashboard `bun test` for privacy-settings helpers; spike `poc-comparative-asr` for WER remeasure.
- **Models path:** Prefer pack under `~/.local/share/narad/models/asr/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/` and mirror into `spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/` for the gate binary. Do not commit multi-hundred-MB ONNX weights; only the small SP artifacts.

---

## File map

| Path | Responsibility |
|------|----------------|
| `scripts/extract-parakeet-tdt-bpe.py` | One-shot NeMo/HF extract → `bpe.model` + `bpe.vocab` |
| `spikes/asr-bench/models/.../bpe.model`, `bpe.vocab` | Checked-in SP artifacts for gate |
| `crates/naradd/src/asr.rs` | `apply_*_bpe_vocab` prefers `bpe.vocab`; hotword encode path |
| `spikes/asr-bench/src/poc_comparative.rs` | Gate uses real `bpe.vocab` + hotwords |
| `spikes/asr-bench/RESULTS-two-tier.md` | Remeasure table |
| `crates/naradd/src/context.rs` | Harvest API: AT-SPI, surrounding tokens, IDE scan, filters |
| `crates/naradd/src/config.rs` | `ContextConfig { enabled, project_dirs }` |
| `crates/naradd/src/pipeline.rs` | On dictate start: harvest → trie rebuild; commit path uses surrounding format |
| `crates/naradd/src/lib.rs` | `mod context;` |
| `dashboard/src/lib/config.ts` + privacy settings | Mirror keys; thin Privacy toggles |
| `dashboard/src/routes/settings/privacy/+page.svelte` | Master toggle + project dirs list |

---

# Part A — Branch `feat/tdt-bpe`

> Task numbering for SDD: Tasks 1–3 = former A1–A3. Tasks 4–9 = former B1–B6 on `feat/ctx-harvest`.

### Task 1: Extract and check in SentencePiece artifacts

**Files:**
- Create: `scripts/extract-parakeet-tdt-bpe.py`
- Create: `scripts/README-parakeet-tdt-bpe.md` (run instructions; NeMo/HF deps)
- Create: `spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/bpe.model`
- Create: `spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/bpe.vocab`
- Optionally copy same two files into `~/.local/share/narad/models/asr/<tdt-id>/` (local only; do not commit home path)

**Interfaces:**
- Produces: `bpe.vocab` lines `piece<TAB>score` compatible with sherpa-onnx `bpe_vocab`; `bpe.model` binary SentencePiece model from `nvidia/parakeet-tdt-0.6b-v2`

- [ ] **Step 1: Write the extract script**

```python
#!/usr/bin/env python3
"""Extract SentencePiece from nvidia/parakeet-tdt-0.6b-v2 into sherpa bpe.model + bpe.vocab.

Requires: pip install 'nemo_toolkit[asr]' sentencepiece  (one-shot maintainer env)
Usage:
  python scripts/extract-parakeet-tdt-bpe.py \\
    --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8
"""
from __future__ import annotations
import argparse
from pathlib import Path

def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", type=Path, required=True)
    args = ap.parse_args()
    args.out.mkdir(parents=True, exist_ok=True)

    import nemo.collections.asr as nemo_asr
    asr = nemo_asr.models.ASRModel.from_pretrained(
        model_name="nvidia/parakeet-tdt-0.6b-v2"
    )
    sp = asr.tokenizer.tokenizer  # SentencePieceProcessor
    model_path = args.out / "bpe.model"
    # Persist the SP model binary (API varies by NeMo version; prefer serialized proto).
    sp_model_bytes = sp.serialized_model_proto()
    model_path.write_bytes(sp_model_bytes)

    vocab_path = args.out / "bpe.vocab"
    # sherpa expects: piece\\tscore per line (see k2-fsa sherpa-onnx hotwords docs)
    lines = []
    for i in range(int(sp.piece_size())):
        piece = sp.id_to_piece(i)
        lines.append(f"{piece}\\t-1.0")
    vocab_path.write_text("\\n".join(lines) + "\\n", encoding="utf-8")
    print(f"wrote {model_path} ({model_path.stat().st_size} bytes)")
    print(f"wrote {vocab_path} ({vocab_path.stat().st_size} bytes, {len(lines)} pieces)")

if __name__ == "__main__":
    main()
```

Adjust NeMo tokenizer attribute names if the installed NeMo version differs; do not invent a fake vocab — pieces must match `tokens.txt` piece set used by the ONNX pack.

- [ ] **Step 2: Run extract (maintainer machine)**

```bash
python3 scripts/extract-parakeet-tdt-bpe.py \
  --out spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8
```

Expected: `bpe.model` and `bpe.vocab` exist; `bpe.vocab` line count ≈ `tokens.txt` piece count (order may differ; piece strings must be encodable).

- [ ] **Step 3: Sanity-check vocab vs tokens.txt**

```bash
python3 - <<'PY'
from pathlib import Path
pack = Path("spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8")
tokens = {ln.split()[0] for ln in pack.joinpath("tokens.txt").read_text().splitlines() if ln.strip()}
vocab = {ln.split("\t")[0] for ln in pack.joinpath("bpe.vocab").read_text().splitlines() if ln.strip()}
# blank / specials may differ; require large overlap
print("tokens", len(tokens), "vocab", len(vocab), "overlap", len(tokens & vocab))
assert len(tokens & vocab) > 500
PY
```

- [ ] **Step 4: Commit artifacts + script**

```bash
git add scripts/extract-parakeet-tdt-bpe.py scripts/README-parakeet-tdt-bpe.md \
  spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/bpe.model \
  spikes/asr-bench/models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8/bpe.vocab
git commit -m "$(cat <<'EOF'
chore(models): add Parakeet TDT v2 SentencePiece bpe.model + bpe.vocab

EOF
)"
```

---

### Task 2: Fix `apply_*_bpe_vocab` to prefer `bpe.vocab`

**Files:**
- Modify: `crates/naradd/src/asr.rs` (`apply_online_bpe_vocab`, `apply_offline_bpe_vocab`, unit tests ~L2423+)
- Test: same file `#[cfg(test)]`

**Interfaces:**
- Consumes: `model_dir/bpe.vocab` (preferred), fallback only if sherpa build accepts `.model` (do **not** pass `.model` as `bpe_vocab` — sherpa wants vocab text)
- Produces: `config.model_config.bpe_vocab = Some(path_to_bpe_vocab)`; `modeling_unit = Some("bpe")`

**Bug being fixed:** current helpers set `bpe_vocab` to the path of `bpe.model`. Sherpa-onnx hotword encoder expects a **`bpe.vocab`** file.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn apply_offline_bpe_vocab_prefers_bpe_vocab_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bpe.model"), b"not-used-as-vocab").unwrap();
    std::fs::write(dir.path().join("bpe.vocab"), "▁the\t-1.0\n").unwrap();
    let mut config = OfflineRecognizerConfig::default();
    apply_offline_bpe_vocab(&mut config, dir.path());
    let path = config.model_config.bpe_vocab.expect("bpe_vocab set");
    assert!(path.ends_with("bpe.vocab"), "got {path}");
    assert_eq!(config.model_config.modeling_unit.as_deref(), Some("bpe"));
}

#[test]
fn apply_offline_bpe_vocab_noop_without_vocab() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("bpe.model"), b"orphan-model").unwrap();
    let mut config = OfflineRecognizerConfig::default();
    apply_offline_bpe_vocab(&mut config, dir.path());
    assert!(config.model_config.bpe_vocab.is_none());
}
```

Update the existing `apply_online_bpe_vocab_sets_fields_when_bpe_model_present` test to write `bpe.vocab` instead of only `bpe.model`.

- [ ] **Step 2: Run test to verify it fails**

```bash
cargo test -p naradd --offline apply_offline_bpe_vocab_prefers_bpe_vocab_file -- --nocapture
```

Expected: FAIL (helper still points at `bpe.model` or ignores `bpe.vocab`).

- [ ] **Step 3: Minimal implementation**

```rust
pub fn apply_offline_bpe_vocab(config: &mut OfflineRecognizerConfig, model_dir: &Path) {
    let vocab = model_dir.join("bpe.vocab");
    if vocab.is_file() {
        config.model_config.bpe_vocab = Some(vocab.display().to_string());
        config.model_config.modeling_unit = Some("bpe".into());
    }
}

pub fn apply_online_bpe_vocab(config: &mut OnlineRecognizerConfig, model_dir: &Path) {
    let vocab = model_dir.join("bpe.vocab");
    if vocab.is_file() {
        config.model_config.bpe_vocab = Some(vocab.display().to_string());
        config.model_config.modeling_unit = Some("bpe".into());
    }
}
```

- [ ] **Step 4: Run tests**

```bash
cargo test -p naradd --offline apply_offline_bpe_vocab_ -- --nocapture
cargo test -p naradd --offline apply_online_bpe_vocab_ -- --nocapture
```

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add crates/naradd/src/asr.rs
git commit -m "$(cat <<'EOF'
fix(naradd): point sherpa bpe_vocab at bpe.vocab not bpe.model

EOF
)"
```

---

### Task 3: Prove hotword encode + remeasure `87.wav` biased WER

**Files:**
- Modify: `spikes/asr-bench/src/poc_comparative.rs` (biased path must load `bpe.vocab` and pass real hotwords)
- Modify: `spikes/asr-bench/RESULTS-two-tier.md` (new dated remasure section)
- Optional: copy `bpe.*` into runtime model dir used by the binary

**Interfaces:**
- Consumes: Task A1 artifacts; Bastiat context lexicon already in `poc_comparative.rs`
- Produces: JSON gate output showing hotwords encode (no "Encode hotwords failed, skipping"); new WER numbers recorded

- [ ] **Step 1: Ensure biased path configures vocab**

In `poc_comparative.rs`, when building the biased OfflineRecognizer:

```rust
let vocab = model_dir.join("bpe.vocab");
assert!(vocab.is_file(), "missing bpe.vocab — run Task A1");
config.model_config.modeling_unit = Some("bpe".into());
config.model_config.bpe_vocab = Some(vocab.display().to_string());
config.decoding_method = Some("modified_beam_search".into());
config.hotwords_score = 2.0;
// create_stream_with_hotwords(lexicon) must not log encode-skip
```

- [ ] **Step 2: Run the comparative gate**

```bash
cargo build -p spike-asr-bench --release --bin poc-comparative-asr
BENCH_JSON_OUT=/tmp/narad-two-tier-gate-bpe.json ./target/release/poc-comparative-asr
```

Expected: process completes; logs show hotwords accepted (no encode-skip for the lexicon terms); JSON written. Biased WER may still be ≥10% — **do not fail the branch on that**. Fail the task only if encode still skips or recognizer fails to create with `bpe.vocab`.

- [ ] **Step 3: Append RESULTS**

Add a section to `RESULTS-two-tier.md`:

```markdown
## Remeasure with real bpe.vocab (YYYY-MM-DD)

| Gate | Threshold | Measured | Result |
|------|-----------|----------|--------|
| Hotword encode | no skip | … | PASS/FAIL |
| WER biased | report only (&lt;10% aspirational) | X.X% | REPORTED |
| Stop tail | &lt;250 ms | … | … |
```

- [ ] **Step 4: Commit**

```bash
git add spikes/asr-bench/src/poc_comparative.rs spikes/asr-bench/RESULTS-two-tier.md
git commit -m "$(cat <<'EOF'
test(asr-bench): remeasure 87.wav biased WER with real TDT bpe.vocab

EOF
)"
```

- [ ] **Step 5: Merge Branch A locally**

```bash
git checkout main
git merge --ff-only feat/tdt-bpe
git branch -d feat/tdt-bpe
# do not push
```

Only after human says merge (same as prior Two-Tier close).

---

# Part B — Branch `feat/ctx-harvest`

Start from updated `main` after Part A merge.

### Task 4: `ContextConfig` + Privacy mirror

**Files:**
- Modify: `crates/naradd/src/config.rs`
- Modify: `dashboard/src/lib/config.ts`
- Create or modify: `dashboard/src/lib/privacy-settings.ts` (validation helpers)
- Test: `crates/naradd/src/config.rs` unit tests; `dashboard` bun test for validators

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ContextConfig {
    /// Master switch for AT-SPI / IDE / surrounding-token harvest (FR-CTX-3/4).
    pub harvest_enabled: bool,
    /// Absolute directories scanned for identifiers when harvest runs.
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
```

Add `pub context: ContextConfig` to `NaradConfig` with `#[serde(default)]`.

Mirror in `DashboardConfig`:

```ts
context: {
  harvest_enabled: boolean;
  project_dirs: string[];
};
```

- [ ] **Step 1: Failing config round-trip test**

```rust
#[test]
fn context_config_defaults_and_round_trips() {
    let raw = r#"
        [general]
        active_mode = "plain"
        [context]
        harvest_enabled = false
        project_dirs = ["/home/u/proj"]
    "#;
    // parse via toml into NaradConfig — exact helper used by existing tests
    let cfg: NaradConfig = toml::from_str(raw).unwrap();
    assert!(!cfg.context.harvest_enabled);
    assert_eq!(cfg.context.project_dirs, vec!["/home/u/proj".to_string()]);
}
```

- [ ] **Step 2: Implement + pass + commit**

```bash
git add crates/naradd/src/config.rs dashboard/src/lib/config.ts dashboard/src/lib/privacy-settings.ts
git commit -m "$(cat <<'EOF'
feat(config): context harvest toggle and project_dirs allowlist

EOF
)"
```

---

### Task 5: Pure harvest filters + IDE symbol scanner (no AT-SPI yet)

**Files:**
- Create: `crates/naradd/src/context.rs`
- Modify: `crates/naradd/src/lib.rs` (`mod context; pub use …`)
- Test: `context.rs` `#[cfg(test)]`

**Interfaces:**
- Produces:

```rust
pub const HARVEST_MIN_LEN: usize = 3;
pub const HARVEST_MAX_TOKENS: usize = 64;

/// Filter raw strings into out-of-dictionary screen terms.
pub fn filter_harvest_tokens(
    raw: impl IntoIterator<Item = String>,
    dictionary: &std::collections::HashSet<String>, // lowercased lemmas
) -> Vec<String>;

/// Walk `project_dirs` for identifier-like tokens (cap files/depth).
pub fn scan_project_symbols(project_dirs: &[PathBuf]) -> Vec<String>;

/// Split surrounding text into candidate tokens for the trie.
pub fn tokens_from_surrounding(text: &str) -> Vec<String>;
```

Filter rules (locked): drop if `len < 3`; drop if lowercased token ∈ dictionary; prefer identifier-ish (`[A-Za-z][A-Za-z0-9_]*` / CamelCase / snake_case); cap at 64 unique, stable order.

IDE scan caps (plan defaults — keep small): max depth 4, max files 200, extensions `.rs,.ts,.tsx,.js,.py,.go,.md`; regex identifiers length ≥3; soft-skip unreadable dirs.

- [ ] **Step 1: Failing unit tests for filters**

```rust
#[test]
fn filter_drops_short_and_dictionary_words() {
    let dict = HashSet::from([("the".into()), ("law".into())]);
    let out = filter_harvest_tokens(
        ["the".into(), "ab".into(), "Bastiat".into(), "avarice".into()],
        &dict,
    );
    assert_eq!(out, vec!["Bastiat".to_string(), "avarice".to_string()]);
}

#[test]
fn filter_caps_at_64() {
    let dict = HashSet::new();
    let raw: Vec<_> = (0..80).map(|i| format!("Term{i}xyz")).collect();
    assert_eq!(filter_harvest_tokens(raw, &dict).len(), 64);
}
```

- [ ] **Step 2: Implement filters + scanner + tests pass**

- [ ] **Step 3: Commit**

```bash
git add crates/naradd/src/context.rs crates/naradd/src/lib.rs
git commit -m "$(cat <<'EOF'
feat(naradd): context harvest filters and project symbol scan

EOF
)"
```

---

### Task 6: AT-SPI active-window harvest (soft-fail)

**Files:**
- Modify: `crates/naradd/Cargo.toml` (add `atspi` workspace dep if needed)
- Modify: `crates/naradd/src/context.rs`
- Test: mockable seam + offline unit test with injected text nodes (no live bus required in CI)

**Interfaces:**
- Produces:

```rust
#[derive(Debug, Clone, Default)]
pub struct HarvestSnapshot {
    pub window_name: String,
    pub ax_tokens: Vec<String>,
    pub surrounding_tokens: Vec<String>,
    pub ide_tokens: Vec<String>,
    pub error: Option<String>, // soft-fail reason
}

/// Collect AT-SPI labels/text from the focused window. Never panics; on missing
/// `org.a11y.Bus` returns snapshot with `error=Some(...)` and empty ax_tokens.
pub async fn harvest_atspi_focused() -> HarvestSnapshot;

pub async fn harvest_on_dictate(
    cfg: &ContextConfig,
    dictionary: &HashSet<String>,
    surrounding_text: &str,
) -> HarvestSnapshot;
```

`harvest_on_dictate` orchestration:
1. If `!cfg.harvest_enabled` → empty snapshot, no bus calls.
2. Else join: AT-SPI focused crawl || surrounding `tokens_from_surrounding` || `scan_project_symbols`.
3. `filter_harvest_tokens` on the union; fill `HarvestSnapshot`.
4. Wall time target ≤100ms typical; do not block dictate start beyond that — if crawl still running, return partial (best-effort) rather than stalling audio. Implementation: `tokio::time::timeout(Duration::from_millis(100), …)`.

- [ ] **Step 1: Add dependency (workspace)**

Pin a current `atspi` version already used in Fedora/crate ecosystem; feature flags as required for tokio. Document in commit body.

- [ ] **Step 2: Injected-tree unit test (no live bus)**

```rust
#[test]
fn harvest_filters_injected_ax_names() {
    let dict = HashSet::from([("file".into())]);
    let raw = vec!["File".into(), "parakeetTdt".into(), "ok".into()];
    let tokens = filter_harvest_tokens(raw, &dict);
    assert_eq!(tokens, vec!["parakeetTdt".to_string()]);
}
```

Live bus smoke is manual / optional `#[ignore]` test:

```rust
#[tokio::test]
#[ignore = "requires session a11y bus"]
async fn live_atspi_smoke() {
    let snap = harvest_atspi_focused().await;
    // soft-fail OK in headless CI
    let _ = snap;
}
```

- [ ] **Step 3: Commit**

```bash
git add crates/naradd/Cargo.toml Cargo.toml crates/naradd/src/context.rs
git commit -m "$(cat <<'EOF'
feat(naradd): AT-SPI focused-window harvest with soft-fail (FR-CTX-4)

EOF
)"
```

---

### Task 7: Wire harvest → trie on dictate + surrounding format on commit

**Files:**
- Modify: `crates/naradd/src/pipeline.rs` (dictate start / stop commit paths)
- Modify: `crates/naradd/src/asr.rs` only if `rebuild_context_trie` needs a screen-terms argument (prefer extending existing rebuild helper)
- Test: `crates/naradd/tests/` new `context_harvest_pipeline_test.rs` with fakes (no live AT-SPI)

**Interfaces:**
- Consumes: `harvest_on_dictate`, `ContextBiasingTrie` / `rebuild_context_trie`, `SCREEN_CONTEXT_BOOST` (1.5), `format_surrounding_context`
- Produces: On dictate start, screen terms inserted at `SCREEN_CONTEXT_BOOST` and ArcSwap-swapped; on commit, outgoing text passed through `format_surrounding_context(before, after, text)` using IBus surrounding buffer already tracked on the engine

Find existing `rebuild_context_trie` signature and extend:

```rust
pub fn rebuild_context_trie(
    /* existing auto_corrections, dictionary, … */
    screen_terms: &[String],
) -> ContextBiasingTrie;
```

Each `screen_terms` entry gets `SCREEN_CONTEXT_BOOST` (already defined).

Pipeline dictate-start pseudocode:

```rust
let surrounding = ibus.surrounding_text.clone(); // already on engine
let dict_set = /* from config.vocabulary written forms */;
let snap = if self.config.context.harvest_enabled {
    context::harvest_on_dictate(&self.config.context, &dict_set, &surrounding).await
} else {
    HarvestSnapshot::default()
};
let mut screen = snap.ax_tokens;
screen.extend(snap.surrounding_tokens);
screen.extend(snap.ide_tokens);
let trie = rebuild_context_trie(/*…*/, &screen);
self.bias_trie.store(Arc::new(trie));
```

Commit path: before `CommitText`, apply:

```rust
let (before, after) = split_surrounding(&ibus.surrounding_text, ibus.surrounding_cursor_pos);
let text = format_surrounding_context(before, after, &text);
```

- [ ] **Step 1: Integration test with fake harvest**

Inject a test-only hook or call `rebuild_context_trie` directly asserting screen terms appear in `to_sherpa_hotwords()`.

```rust
#[test]
fn screen_terms_land_in_sherpa_hotwords() {
    let trie = rebuild_context_trie(/* empty learning */, &["Bastiat".into()]);
    let hw = trie.to_sherpa_hotwords();
    assert!(hw.to_uppercase().contains("BASTIAT") || hw.contains("Bastiat"));
}
```

- [ ] **Step 2: Surrounding format already has tests in `wayland_widget_harness.rs` — add one pipeline-level test that commit uses it when surrounding ends with `". "`**

- [ ] **Step 3: `cargo test -p naradd --offline` relevant packages pass**

- [ ] **Step 4: Commit**

```bash
git add crates/naradd/src/pipeline.rs crates/naradd/src/asr.rs crates/naradd/tests/context_harvest_pipeline_test.rs
git commit -m "$(cat <<'EOF'
feat(naradd): harvest on dictate into trie; surrounding format on commit

EOF
)"
```

---

### Task 8: Thin Privacy UI

**Files:**
- Modify: `dashboard/src/routes/settings/privacy/+page.svelte`
- Modify: `dashboard/src/lib/privacy-settings.ts` (+ tests)
- Modify: Tauri `DashboardConfig` Rust mirror if separate from naradd config (locate `dashboard/src-tauri` config type and keep in sync)

**Interfaces:**
- UI labels (exact):
  - Toggle: `Harvest on-screen context`
  - Help: `Uses accessibility text and project folders to improve recognition. Nothing leaves this machine.`
  - List editor: `Project folders` with Add / Remove
- Saves via existing `saveDashboardConfig` / `load_config` path; apply immediately (product rule).

- [ ] **Step 1: Validator unit tests (bun)**

```ts
test("rejects relative project dir", () => {
  expect(validateProjectDirs(["relative/path"]).ok).toBe(false);
});
test("accepts absolute dirs", () => {
  expect(validateProjectDirs(["/home/u/src"]).ok).toBe(true);
});
```

- [ ] **Step 2: Wire controls; `bun test` + `bun run check`**

- [ ] **Step 3: Commit**

```bash
git add dashboard/src/routes/settings/privacy/+page.svelte \
  dashboard/src/lib/privacy-settings.ts \
  dashboard/src/lib/privacy-settings.test.ts \
  dashboard/src-tauri
git commit -m "$(cat <<'EOF'
feat(dashboard): privacy toggles for context harvest and project dirs

EOF
)"
```

---

### Task 9: Docs DRIFT + Branch B merge

**Files:**
- Modify: `docs/adr/0011-two-tier-asynchronous-dictation-engine.md` (follow-ups: mark BPE done if A merged; CTX status)
- Modify: `docs/ARCHITECTURE.md` only if a factual line is now wrong (stale WER claim on ADR-0011 link line) — prefer minimal DRIFT note, not a narrative rewrite
- Modify: `spikes/asr-bench/RESULTS-two-tier.md` if harvest fixture note needed

- [ ] **Step 1: Doc commit**

```bash
git add docs/adr/0011-two-tier-asynchronous-dictation-engine.md docs/ARCHITECTURE.md
git commit -m "$(cat <<'EOF'
docs(adr): note TDT bpe.vocab shipped and CTX harvest seams

EOF
)"
```

- [ ] **Step 2: Full verify**

```bash
cargo test -p naradd --offline
cargo test -p narad-core --offline
cd dashboard && bun test src/lib/privacy-settings.test.ts && bun run check
```

- [ ] **Step 3: Merge Branch B locally when human approves**

```bash
git checkout main
git merge --ff-only feat/ctx-harvest
git branch -d feat/ctx-harvest
# do not push
```

---

## Self-review (plan author)

1. **Spec coverage:** BPE extract + vocab wire + encode proof + WER remeasure (A1–A3). Harvest on hotkey, AT-SPI, surrounding hotwords+casing, IDE dirs, filters, privacy toggle, soft-fail (B1–B5). Docs (B6). Matches locked grill.
2. **Placeholders:** None intentional; NeMo attribute names may need one adjust at extract time — called out in A1.
3. **Types:** `ContextConfig`, `HarvestSnapshot`, `filter_harvest_tokens`, `harvest_on_dictate`, `rebuild_context_trie(..., screen_terms)` used consistently.
4. **Risk:** `apply_*` currently mis-points at `bpe.model` — A2 is load-bearing. New `atspi` dep only in B3. Surrounding casing helper already exists — B4 wires it.

---

## Execution handoff

Plan saved to `docs/superpowers/plans/2026-10-21-tdt-bpe-ctx-harvest.md`.

**Two execution options:**

1. **Subagent-Driven (recommended)** — fresh subagent per task, review between tasks; start with `feat/tdt-bpe` Task A1
2. **Inline Execution** — execute tasks in this session with checkpoints

**Which approach?** Also confirm: commit this plan file on `feat/tdt-bpe` as the first docs commit, or leave it untracked until Branch A starts?
