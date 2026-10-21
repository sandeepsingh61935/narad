# CTX Harvest Parked Follow-ups Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Close the five parked nits from the CTX harvest / TDT merge: baseline out-of-dict filter (even when user vocabulary is empty), filter window-title tokens the same way, unify the dual trie builders so the streaming pump cannot wipe CSI/store bias, make Privacy harvest toggles take effect on the next dictate without a daemon restart, and smoke the Privacy Context UI in a running dashboard.

**Architecture:** One feature branch `feat/ctx-harvest-parked`. Keep deep seams in `context.rs` (filters), `asr.rs` (`rebuild_context_trie` becomes the single builder), and `pipeline.rs` (disk-fresh `ContextConfig` on harvest; pump calls the unified builder). Privacy smoke uses Vite + HTTP fetch of `/settings/privacy` plus existing bun source tests; no full Privacy redesign.

**Tech Stack:** Rust (`naradd`, `narad-core`), existing `FUNCTIONAL_STOPWORDS`, Svelte Privacy page, bun tests, `vite dev` for browser-adjacent smoke.

## Global Constraints

- Branch from current local `main`; never commit on `main`; never push; never `--no-verify`.
- One conventional commit per closed task (crate or dashboard).
- Behaviour maps to FR-CTX-3/4 and ADR-0004 / ADR-0011 follow-ups; no new crates.
- Evidence over assertion: run the named test commands this turn before claiming pass.
- Do not reopen the hard &lt;10% WER gate; do not change boost magnitudes (+3 / +2.5 / +1.5 / +1.0).

---

### Task 1: Baseline out-of-dict + filtered title tokens

**Files:**
- Modify: `crates/naradd/src/context.rs` (`filter_harvest_tokens`, new helpers, tests)
- Modify: `crates/naradd/src/pipeline.rs` (`apply_dictate_harvest` title extraction)
- Test: `crates/naradd/src/context.rs` unit tests; `crates/naradd/tests/context_harvest_pipeline_test.rs` if title path covered there

**Interfaces:**
- Consumes: existing `filter_harvest_tokens(raw, dictionary)`, `HARVEST_MIN_LEN`, `ibus::FUNCTIONAL_STOPWORDS` / `is_functional_stopword`
- Produces:
  - `pub const COMMON_UI_LABELS: &[&str]` — chrome/menu words excluded case-insensitively
  - `pub fn is_baseline_excluded(token: &str) -> bool` — true for functional stopwords or COMMON_UI_LABELS
  - `pub fn tokens_from_window_title(title: &str, dictionary: &HashSet<String>) -> Vec<String>` — split like today’s title path, then `filter_harvest_tokens`
  - `filter_harvest_tokens` also drops `is_baseline_excluded` tokens **before** the user-dictionary check (so empty vocab still drops `File` / `the` / `Save`)

- [ ] **Step 1: Write the failing tests**

In `context.rs` tests, add:

```rust
#[test]
fn filter_drops_common_ui_when_dictionary_empty() {
    let dict = HashSet::new();
    let out = filter_harvest_tokens(
        [
            "File".into(),
            "Edit".into(),
            "Bastiat".into(),
            "the".into(),
            "Save".into(),
            "parakeetCtx".into(),
        ],
        &dict,
    );
    assert_eq!(out, vec!["Bastiat".to_string(), "parakeetCtx".to_string()]);
}

#[test]
fn tokens_from_window_title_filters_like_screen_terms() {
    let dict = HashSet::from([("code".into())]);
    let out = tokens_from_window_title("File — Bastiat.rs - Visual Studio Code", &dict);
    assert!(out.iter().any(|t| t == "Bastiat" || t == "Bastiat.rs" || t.contains("Bastiat")));
    assert!(!out.iter().any(|t| t.eq_ignore_ascii_case("File")));
    assert!(!out.iter().any(|t| t.eq_ignore_ascii_case("Code"))); // in dict or UI baseline
    assert!(!out.iter().any(|t| t.eq_ignore_ascii_case("Visual")));
    assert!(!out.iter().any(|t| t.eq_ignore_ascii_case("Studio")));
}
```

Adjust the title assertion to whatever `tokens_from_window_title` keeps after identifier-ish + baseline filter (e.g. `Bastiat`, `rs` dropped if len&lt;3, `Visual`/`Studio` in COMMON_UI or kept only if not listed — put `Visual` and `Studio` in COMMON_UI_LABELS).

- [ ] **Step 2: Run tests to verify they fail**

Run: `cargo test -p naradd --offline filter_drops_common_ui_when_dictionary_empty tokens_from_window_title_filters_like_screen_terms -- --nocapture`

Expected: FAIL (helpers missing / File still kept)

- [ ] **Step 3: Minimal implementation**

Add to `context.rs`:

```rust
/// Common window-chrome / menu labels excluded even when user vocabulary is empty.
pub const COMMON_UI_LABELS: &[&str] = &[
    "file", "edit", "view", "window", "help", "save", "open", "close", "cancel",
    "apply", "settings", "preferences", "options", "search", "find", "replace",
    "copy", "paste", "cut", "undo", "redo", "delete", "new", "print", "share",
    "menu", "toolbar", "sidebar", "panel", "dialog", "button", "label", "tab",
    "home", "back", "next", "previous", "submit", "reset", "clear", "select",
    "yes", "exit", "quit", "about", "tools", "extensions", "plugins", "account",
    "profile", "login", "logout", "password", "email", "status", "loading",
    "visual", "studio", "code", "chrome", "firefox", "terminal", "documents",
    "downloads", "desktop", "bookmarks", "history", "favorites",
];

pub fn is_baseline_excluded(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    crate::ibus::is_functional_stopword(&lower)
        || COMMON_UI_LABELS.iter().any(|w| *w == lower.as_str())
}
```

In `filter_harvest_tokens`, after identifier-ish check:

```rust
if is_baseline_excluded(&token) {
    continue;
}
```

Add:

```rust
/// Split a window title into harvest tokens (same filters as screen terms).
pub fn tokens_from_window_title(title: &str, dictionary: &HashSet<String>) -> Vec<String> {
    let raw: Vec<String> = title
        .split(|c: char| !c.is_alphanumeric() && c != '_')
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(|s| s.to_string())
        .collect();
    filter_harvest_tokens(raw, dictionary)
}
```

In `pipeline.rs` `apply_dictate_harvest`, replace the raw title split with:

```rust
let title = context::tokens_from_window_title(&snap.window_name, &dict_set);
```

Note: `"code"` in COMMON_UI means VS Code title tokens like `Code` drop — intended for chrome noise; domain tokens from AT-SPI/IDE still enter via screen_terms.

- [ ] **Step 4: Run tests to verify they pass**

Run: `cargo test -p naradd --offline filter_drops_common_ui tokens_from_window_title -- --nocapture`

Expected: PASS

Also: `cargo test -p naradd --offline --test context_harvest_pipeline_test -- --nocapture`

- [ ] **Step 5: Commit**

```bash
git add crates/naradd/src/context.rs crates/naradd/src/pipeline.rs crates/naradd/tests/context_harvest_pipeline_test.rs
git commit -m "$(cat <<'EOF'
fix(naradd): baseline out-of-dict UI filter; filter title harvest tokens

EOF
)"
```

---

### Task 2: Unify dual trie builders

**Files:**
- Modify: `crates/naradd/src/asr.rs` (`rebuild_context_trie` signature + body)
- Modify: `crates/naradd/src/pipeline.rs` (delete or thin `build_context_trie`; pump + `hot_swap_context_trie` call unified builder)
- Modify: `crates/naradd/tests/self_improvement_closed_loop_test.rs`
- Modify: `crates/naradd/tests/context_harvest_pipeline_test.rs`

**Interfaces:**
- Consumes: `HistoryStore`, `NaradConfig`, focused app id, screen/title term slices
- Produces: single public builder:

```rust
pub fn rebuild_context_trie(
    store: &narad_core::store::HistoryStore,
    config: &crate::config::NaradConfig,
    focused_app: Option<&str>,
    screen_terms: &[String],
    title_terms: &[String],
) -> ContextBiasingTrie
```

Insert order / boosts (unchanged magnitudes):
1. active `auto_corrections` → `AUTO_CORRECTIONS_BOOST` (3.0)
2. store dictionary phrases + config `vocabulary` spoken/written → `CUSTOM_DICT_BOOST` (2.5)
3. `config.find_profile(focused_app)` via existing `populate_context` app-profile branch OR inline same logic → `APP_PROFILE_BOOST` (1.5)
4. `screen_terms` → `SCREEN_CONTEXT_BOOST` (1.5)
5. `title_terms` → `WINDOW_TITLE_BOOST` (1.0)

Do **not** pass raw window title string into `populate_context` (title already filtered as terms). Either:
- call `populate_context(app_prof, &vocab_phrases, None)` then insert screen/title, after auto_corrections; or
- fold profile+vocab into `rebuild_context_trie` and stop using `populate_context` from the pipeline path.

`PipelineHandle::build_context_trie` must go away or become a one-line wrapper around `rebuild_context_trie` **with store** so the streaming pump never drops CSI entries.

`hot_swap_context_trie`:

```rust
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
    let trie = handle.with_store(|store| {
        Ok(asr::rebuild_context_trie(
            store,
            &handle.inner.config,
            focused.as_deref(),
            screen_terms,
            title_terms,
        ))
    })?;
    let shared = Arc::new(trie);
    handle.set_online_context_trie(Arc::clone(&shared));
    Ok(())
}
```

Pump focus-change / initial trie setup must call `hot_swap_context_trie` (or the same rebuild) instead of `build_context_trie`.

- [ ] **Step 1: Write the failing test**

In `context_harvest_pipeline_test.rs` or `asr.rs` tests:

```rust
#[test]
fn rebuild_includes_auto_correction_and_config_vocab_and_screen() {
    let dir = tempfile::tempdir().unwrap();
    let store = HistoryStore::open(dir.path().join("t.db")).unwrap();
    store.upsert_auto_correction("avarice", "avarice", 1).unwrap(); // use real store API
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
    assert!(trie.boost_for("avarice") >= AUTO_CORRECTIONS_BOOST - 0.01
        || trie.contains("avarice")); // use whatever probe API exists (score/lookup)
    assert!(trie.contains("Narad") || trie.contains("nar ad"));
    assert!(trie.contains("Bastiat"));
    assert!(trie.contains("TitleTermXyz"));
}
```

Adapt assertions to the real `ContextBiasingTrie` probe helpers already used in CSI tests (`score`, `lookup`, or iterate). If upsert API names differ, copy the pattern from `self_improvement_closed_loop_test.rs`.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p naradd --offline rebuild_includes_auto_correction -- --nocapture`

Expected: FAIL (signature still old / vocab missing from rebuild)

- [ ] **Step 3: Implement unified builder; update all call sites**

Update every `rebuild_context_trie(&store, &screen, &title)` call to pass `&config` and `focused_app`.

Remove `PipelineHandle::build_context_trie` body usages in the streaming pump (both initial and focus-change).

- [ ] **Step 4: Run tests**

Run:
```bash
cargo test -p naradd --offline --test self_improvement_closed_loop_test -- --nocapture
cargo test -p naradd --offline --test context_harvest_pipeline_test -- --nocapture
cargo test -p naradd --offline rebuild_context_trie populate_context -- --nocapture
```

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/naradd/src/asr.rs crates/naradd/src/pipeline.rs crates/naradd/tests/
git commit -m "$(cat <<'EOF'
refactor(naradd): unify context trie builder for pump and CSI hot-swap

EOF
)"
```

---

### Task 3: Live Privacy context config without daemon restart

**Files:**
- Modify: `crates/naradd/src/pipeline.rs` (`apply_dictate_harvest` / small helper)
- Modify: `crates/naradd/src/config.rs` only if a tiny `load_context_from_disk` helper helps
- Create or modify: `crates/naradd/tests/context_harvest_pipeline_test.rs`

**Interfaces:**
- Consumes: `config::resolve_config_path`, `config::load`
- Produces:

```rust
/// Context section for the next harvest: prefer on-disk config.toml, else in-memory.
fn effective_context_config(in_memory: &NaradConfig) -> crate::config::ContextConfig {
    match crate::config::resolve_config_path() {
        Some(path) if path.is_file() => crate::config::load(&path)
            .map(|c| c.context)
            .unwrap_or_else(|_| in_memory.context.clone()),
        _ => in_memory.context.clone(),
    }
}
```

`apply_dictate_harvest` must use `effective_context_config(&self.inner.config)` instead of `&self.inner.config.context`.

Scope: **context section only** (`harvest_enabled`, `project_dirs`). Do not Mutex-wrap all of `NaradConfig` in this task.

- [ ] **Step 1: Write the failing integration test**

```rust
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
    std::env::set_var("XDG_CONFIG_HOME", xdg.path());

    let mut mem = NaradConfig::default();
    mem.context.harvest_enabled = true; // in-memory still ON
    let dir = tempfile::tempdir().unwrap();
    let store = HistoryStore::open(dir.path().join("t.db")).unwrap();
    let pipe = PipelineHandle::new(mem, store, None, dir.path().join("audio"));
    pipe.apply_dictate_harvest().await;
    let (screen, title) = pipe.harvest_terms();
    assert!(screen.is_empty(), "disk harvest_enabled=false must win: {screen:?}");
    assert!(title.is_empty(), "title empty when harvest disabled: {title:?}");
    std::env::remove_var("XDG_CONFIG_HOME");
}
```

If other tests share process env, prefer a `serial_test` attribute or restore env in a guard Drop. If `PipelineHandle` tests already set env, follow that pattern.

- [ ] **Step 2: Run test to verify it fails**

Run: `cargo test -p naradd --offline harvest_respects_disk_harvest_enabled -- --nocapture`

Expected: FAIL (in-memory true still harvests / non-empty when surrounding injected — ensure test injects surrounding via ibus state if needed; if harvest_enabled short-circuits before surrounding, empty is enough)

- [ ] **Step 3: Implement `effective_context_config` and wire harvest**

- [ ] **Step 4: Run tests**

```bash
cargo test -p naradd --offline harvest_respects_disk -- --nocapture
cargo test -p naradd --offline --test context_harvest_pipeline_test -- --nocapture
```

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add crates/naradd/src/pipeline.rs crates/naradd/src/config.rs crates/naradd/tests/context_harvest_pipeline_test.rs
git commit -m "$(cat <<'EOF'
fix(naradd): honor on-disk context harvest toggle without daemon restart

EOF
)"
```

---

### Task 4: Privacy Context UI browser smoke

**Files:**
- Modify: `dashboard/src/lib/privacy-settings.test.ts` (extend assertions if gaps)
- No production UI redesign unless smoke finds a real bug (then fix minimally)

**Interfaces:**
- Consumes: existing Privacy page at `dashboard/src/routes/settings/privacy/+page.svelte`
- Produces: evidence that the Context section renders harvest switch + project folders in a running Vite app

- [ ] **Step 1: Confirm unit/source coverage still green**

Run:
```bash
cd dashboard && bun test src/lib/privacy-settings.test.ts
```

Expected: PASS (harvest_enabled / project_dirs already asserted)

- [ ] **Step 2: Start Vite and fetch the Privacy route**

```bash
cd dashboard && bun run dev -- --port 5173 --host 127.0.0.1
```

In another command, once ready:
```bash
curl -sS -o /tmp/narad-privacy.html -w "%{http_code}" http://127.0.0.1:5173/settings/privacy
```

Or use the agent `open_page` tool on `http://127.0.0.1:5173/settings/privacy`.

Assert HTML/source contains:
- `Harvest on-screen context`
- `Project folders`
- `aria-label="Harvest on-screen context"` (or equivalent from compiled output)

If SvelteKit streams a shell without those strings, open the page via `open_page` / Chrome headless dump of rendered content:

```bash
google-chrome --headless --disable-gpu --dump-dom http://127.0.0.1:5173/settings/privacy > /tmp/narad-privacy-dom.html
```

Grep the dump for the same strings.

Toggle interaction: without Tauri `invoke`, live save cannot round-trip; document that limit. Smoke = **render + controls present**. If a control is missing, fix the page and re-fetch.

- [ ] **Step 3: Stop the Vite server; record evidence in the commit message body if any UI fix landed**

- [ ] **Step 4: Commit only if code changed**

If only verification:
- no commit (note evidence in the SDD progress ledger)

If a bugfix:
```bash
git add dashboard/src/routes/settings/privacy/+page.svelte dashboard/src/lib/privacy-settings.test.ts
git commit -m "$(cat <<'EOF'
fix(dashboard): Privacy context controls smoke fixes

EOF
)"
```

---

## Self-review

1. **Spec coverage:** All five parked items map to Tasks 1–4 (title + out-of-dict share Task 1).
2. **Placeholders:** None — signatures and commands are concrete.
3. **Type consistency:** Unified `rebuild_context_trie(store, config, focused_app, screen, title)` used by hot-swap and pump.
4. **Out of scope:** push/PR; full config Mutex hot-reload for non-context keys; Privacy page redesign; WER gate.

## Execution

Branch: `feat/ctx-harvest-parked` from local `main`.  
SDD ledger: `.superpowers/sdd/2026-10-21-ctx-harvest-parked/progress.md`.  
After Task 4: run finishing-a-development-branch and **ask** before merging to main.
