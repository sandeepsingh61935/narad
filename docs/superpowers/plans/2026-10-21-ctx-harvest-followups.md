# CTX Harvest Follow-ups Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the four locked CTX-harvest follow-ups: store-fail trie fallback with warn, disk reload tests (`harvest_enabled=true` + `project_dirs`), pipeline window-title inject assert, and Chrome+Vite Privacy Context smoke with a test-only mock invoke.

**Architecture:** One feature branch `feat/ctx-harvest-followups`. Extract `rebuild_context_trie_without_store` in `asr.rs` for the config/profile/harvest-only path; pump + `hot_swap_context_trie` warn and fall back to it when `with_store` fails. Extend `context_harvest_pipeline_test` for disk/title. Add `dashboard/scripts/privacy-context-smoke.mjs` that injects a mock Tauri invoke into Chrome against Vite (production Privacy page unchanged).

**Tech Stack:** Rust (`naradd`), existing boosts, `XdgConfigHomeGuard` test helper, Svelte Privacy page, Vite :1420, Google Chrome headless + CDP or `bunx playwright` one-shot (do **not** add playwright to `package.json`).

## Global Constraints

- Branch from local `main` @ current tip; never commit on `main`; never push; never `--no-verify`.
- One conventional commit per closed task.
- No new crates; no new `package.json` dependencies (bunx one-shot OK for smoke).
- Boost magnitudes unchanged (+3 / +2.5 / +1.5 / +1.0).
- Production `privacy/+page.svelte` unchanged (stub lives in smoke script only).
- Out of scope: corrupt-TOML test; pause/delete-all in smoke; `COMMON_UI_LABELS` edits; SAVED_NOTICE copy rewrite.
- Evidence = commands run this turn.

**Locked grill (2026-10-21):** all four; tight polish; pump+hot_swap warn+fallback A; title inject public test helper (integration-test visible); Privacy Chrome+mock invoke; disk true + project_dirs tests; finishing menu expect merge local no push.

---

### Task 1: Store-free trie rebuild + pump/hot_swap fallback

**Files:**
- Modify: `crates/naradd/src/asr.rs`
- Modify: `crates/naradd/src/pipeline.rs` (`rebuild_stream_context_trie`, `hot_swap_context_trie`)
- Test: unit test in `asr.rs` `#[cfg(test)]` and/or `crates/naradd/tests/context_harvest_pipeline_test.rs`

**Interfaces:**
- Consumes: existing `rebuild_context_trie`, `populate_context`, boost constants, `PipelineHandle::with_store`
- Produces:

```rust
/// Config vocabulary + app profile + screen/title only (no store CSI / dictionary).
pub fn rebuild_context_trie_without_store(
    config: &crate::config::NaradConfig,
    focused_app: Option<&str>,
    screen_terms: &[String],
    title_terms: &[String],
) -> ContextBiasingTrie
```

Insert order: `populate_context(app_prof, &vocab_phrases, None)` then screen (`SCREEN_CONTEXT_BOOST`) then title (`WINDOW_TITLE_BOOST`). No auto_corrections, no store dictionary.

`rebuild_stream_context_trie`: on `with_store` Err → `warn!(error = %err, "store lock failed; falling back to config/harvest trie")` → `Some(Arc::new(rebuild_context_trie_without_store(...)))`.

`hot_swap_context_trie`: on `with_store` Err → same warn + fallback + `set_online_context_trie` → `Ok(())` (still succeeds with fallback). Do not change the `Ok` path.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn rebuild_without_store_has_vocab_screen_title_not_auto_correction() {
    let mut cfg = NaradConfig::default();
    cfg.vocabulary.push(Replacement {
        spoken: "nar ad".into(),
        written: "Narad".into(),
    });
    // Even if a store has auto-corrections, without_store must ignore store — so don't pass store.
    let trie = rebuild_context_trie_without_store(
        &cfg,
        None,
        &["Bastiat".into()],
        &["TitleTermXyz".into()],
    );
    let phrases = trie.phrases();
    assert!(phrases.iter().any(|(p, _)| p == "Narad" || p == "nar ad"));
    assert!(phrases.iter().any(|(p, b)| p == "Bastiat" && *b == SCREEN_CONTEXT_BOOST));
    assert!(phrases.iter().any(|(p, b)| p == "TitleTermXyz" && *b == WINDOW_TITLE_BOOST));
    assert!(!phrases.iter().any(|(p, _)| p.eq_ignore_ascii_case("perverted")));
}
```

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p naradd --offline rebuild_without_store_has_vocab -- --nocapture`

Expected: FAIL (function missing)

- [ ] **Step 3: Implement `rebuild_context_trie_without_store` + wire fallbacks**

Refactor shared vocab/profile/screen/title inserts so `rebuild_context_trie` can call the without_store helper after store inserts (optional DRY) — or duplicate the three insert blocks; prefer calling without_store at the end of `rebuild_context_trie` after store layers to avoid drift.

Wire `rebuild_stream_context_trie` and `hot_swap_context_trie` as specified.

- [ ] **Step 4: Run tests**

```bash
cargo test -p naradd --offline rebuild_without_store -- --nocapture
cargo test -p naradd --offline --test context_harvest_pipeline_test -- --nocapture
cargo test -p naradd --offline --test self_improvement_closed_loop_test -- --nocapture
```

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/naradd/src/asr.rs crates/naradd/src/pipeline.rs crates/naradd/tests/
git commit -m "$(cat <<'EOF'
fix(naradd): warn and fall back to config/harvest trie when store lock fails

EOF
)"
```

---

### Task 2: Disk reload tests (re-enable + project_dirs)

**Files:**
- Modify: `crates/naradd/tests/context_harvest_pipeline_test.rs`
- Modify only if needed: `crates/naradd/src/pipeline.rs` / `context.rs` (should already honor `effective_context_config`)

**Interfaces:**
- Consumes: `XdgConfigHomeGuard`, `test_pipe`, `apply_dictate_harvest`, `set_ibus_surrounding_text`, `effective_context_config` behavior from prior work
- Produces: two new `#[tokio::test]` functions

- [ ] **Step 1: Write failing tests**

```rust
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
        screen.iter().any(|t| t.contains("ziggurat_harvest_token") || t == "ziggurat_harvest_token"),
        "disk project_dirs must be scanned: {screen:?}"
    );
}
```

Use TOML-safe path quoting (escape backslashes; prefer paths without quotes). Follow existing `XdgConfigHomeGuard` mutex pattern.

- [ ] **Step 2: Run tests — expect FAIL if wiring broken, else may PASS already**

Run: `cargo test -p naradd --offline harvest_respects_disk_harvest_enabled_true harvest_uses_disk_project_dirs -- --nocapture`

If they pass on first run (behavior already correct), keep the tests — that still closes the coverage gap. If fail, fix only `effective_context_config` / harvest wiring.

- [ ] **Step 3: Ensure pass; run full context_harvest suite**

```bash
cargo test -p naradd --offline --test context_harvest_pipeline_test -- --nocapture
```

- [ ] **Step 4: Commit**

```bash
git add crates/naradd/tests/context_harvest_pipeline_test.rs
git commit -m "$(cat <<'EOF'
test(naradd): cover disk harvest re-enable and project_dirs reload

EOF
)"
```

---

### Task 3: Pipeline window-title inject assert

**Files:**
- Modify: `crates/naradd/src/pipeline.rs` — add public test helper (same visibility pattern as `force_listening_for_test`; integration tests are a separate crate so `#[cfg(test)]` alone is **not** enough)
- Modify: `crates/naradd/tests/context_harvest_pipeline_test.rs`

**Interfaces:**
- Consumes: `context::tokens_from_window_title`, vocabulary-as-dict set used in harvest, `harvest_terms`
- Produces:

```rust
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
```

Do not require hot_swap for this task’s assert (title storage is the gap). Optional: call `hot_swap_context_trie` after set — not required for the test below.

- [ ] **Step 1: Write the failing test**

```rust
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
```

- [ ] **Step 2: Run — expect FAIL**

Run: `cargo test -p naradd --offline set_harvest_window_name_for_test_filters -- --nocapture`

- [ ] **Step 3: Implement helper; re-run**

- [ ] **Step 4: Commit**

```bash
git add crates/naradd/src/pipeline.rs crates/naradd/tests/context_harvest_pipeline_test.rs
git commit -m "$(cat <<'EOF'
test(naradd): assert window-title harvest filter via test inject helper

EOF
)"
```

---

### Task 4: Privacy Context Chrome smoke with mock invoke

**Files:**
- Create: `dashboard/scripts/privacy-context-smoke.mjs`
- Create (optional): `dashboard/scripts/README-privacy-context-smoke.md` — one short how-to
- Do **not** modify `dashboard/src/routes/settings/privacy/+page.svelte`

**Interfaces:**
- Consumes: Vite on `http://127.0.0.1:1420/settings/privacy`, Google Chrome or `bunx playwright`
- Produces: exit 0 when stub `save_config` observed `harvest_enabled: false` and at least one absolute `project_dirs` entry after UI actions; exit ≠0 otherwise

**Mock invoke contract** (inject before page scripts run):

```js
// Intercept @tauri-apps/api/core invoke used by the Privacy page.
window.__NARAD_SMOKE_SAVES__ = [];
window.__TAURI_INTERNALS__ = {
  invoke: async (cmd, args) => {
    if (cmd === "load_config") {
      return {
        // minimal DashboardConfig shape — mirror defaultConfig() fields the page reads
        general: { active_mode: "plain" },
        history: { retain_audio: false, text_retention_days: null, audio_retention_days: null },
        context: { harvest_enabled: true, project_dirs: [] },
        // ...any other keys defaultConfig() requires so the page doesn't throw
      };
    }
    if (cmd === "session_status") return { paused: false };
    if (cmd === "save_config") {
      window.__NARAD_SMOKE_SAVES__.push(args?.config ?? args);
      return null;
    }
    if (cmd === "set_paused") return null;
    if (cmd === "delete_all_history") return null;
    throw new Error(`unexpected invoke: ${cmd}`);
  },
};
```

Inspect how `@tauri-apps/api/core` resolves invoke in this dashboard’s Tauri version — if it uses `window.__TAURI__.invoke` or `window.__TAURI_INTERNALS__.invoke`, match that. Read `node_modules/@tauri-apps/api` briefly and bind the stub to the real hook the page uses.

**UI actions:**
1. Open `/settings/privacy`; wait until harvest switch is **enabled** (`aria-checked` present and not `disabled`).
2. Click harvest switch → expect save with `context.harvest_enabled === false`.
3. Click Add project folder (or equivalent), fill an absolute path `/tmp/narad-smoke-proj`, blur/commit → expect a save whose `context.project_dirs` includes that path.

Prefer Playwright via `bunx playwright` (Chromium) with `addInitScript` for the stub — **do not** add playwright to `package.json`. If bunx is unavailable, use Chrome CDP with an equivalent init script.

- [ ] **Step 1: Write the smoke script + assert logic**

- [ ] **Step 2: Start Vite, run smoke, stop Vite**

```bash
cd dashboard && bun run dev -- --host 127.0.0.1
# other terminal:
node dashboard/scripts/privacy-context-smoke.mjs
# or: bun dashboard/scripts/privacy-context-smoke.mjs
```

Expected: script prints `OK` / exits 0; evidence of two save payloads.

- [ ] **Step 3: Commit script (+ optional README)**

```bash
git add dashboard/scripts/privacy-context-smoke.mjs dashboard/scripts/README-privacy-context-smoke.md
git commit -m "$(cat <<'EOF'
test(dashboard): Privacy context Chrome smoke with mock Tauri invoke

EOF
)"
```

---

## Self-review

1. **Spec coverage:** Q3–Q15 locked items → Tasks 1–4.  
2. **Placeholders:** none.  
3. **Types:** `rebuild_context_trie_without_store` signature shared by pump + hot_swap; title helper name `set_harvest_window_name_for_test`.  
4. **Integration-test visibility:** title helper is `pub` (not only `cfg(test)`), matching `force_listening_for_test`.

## Execution

Branch: `feat/ctx-harvest-followups`.  
SDD ledger: `.superpowers/sdd/2026-10-21-ctx-harvest-followups/progress.md`.  
After Task 4: finishing-a-development-branch (expect merge local, no push).
