//! Screen / IDE / surrounding harvest for ASR bias (FR-CTX-3/4).
//!
//! AT-SPI focused-window crawl soft-fails when `org.a11y.Bus` is missing.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use atspi::connection::set_session_accessibility;
use atspi::proxy::accessible::{AccessibleProxy, ObjectRefExt};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::{AccessibilityConnection, Role, State, StateSet};
use tracing::debug;

use crate::config::ContextConfig;

/// Minimum identifier length kept by harvest filters and the symbol scanner.
pub const HARVEST_MIN_LEN: usize = 3;
/// Cap on unique tokens returned by [`filter_harvest_tokens`].
pub const HARVEST_MAX_TOKENS: usize = 64;

/// Wall-clock budget for [`harvest_on_dictate`] (FR-CTX-4 / ADR-0011).
pub const HARVEST_TIMEOUT_MS: u64 = 100;

const SCAN_MAX_DEPTH: usize = 4;
const SCAN_MAX_FILES: usize = 200;

const AX_MAX_NODES: usize = 48;
const AX_MAX_DEPTH: usize = 5;
const AX_TEXT_MAX_CHARS: i32 = 512;

/// Result of a context harvest pass (AT-SPI + surrounding + IDE).
#[derive(Debug, Clone, Default)]
pub struct HarvestSnapshot {
    pub window_name: String,
    /// Per-source filtered tokens (debug / tests).
    pub ax_tokens: Vec<String>,
    pub surrounding_tokens: Vec<String>,
    pub ide_tokens: Vec<String>,
    /// Filtered union of ax+surrounding+ide, capped at [`HARVEST_MAX_TOKENS`] for the trie.
    pub screen_terms: Vec<String>,
    /// Soft-fail reason (missing a11y bus, timeout, crawl error). Never panics.
    pub error: Option<String>,
}

/// Collect AT-SPI labels/text from the focused (Active) window.
///
/// Never panics. On missing `org.a11y.Bus` (or any crawl failure) returns a
/// snapshot with `error=Some(...)` and empty `ax_tokens`.
pub async fn harvest_atspi_focused() -> HarvestSnapshot {
    match crawl_focused_window().await {
        Ok((window_name, raw)) => HarvestSnapshot {
            window_name,
            ax_tokens: raw,
            ..Default::default()
        },
        Err(e) => {
            debug!(error = %e, "AT-SPI harvest soft-fail");
            HarvestSnapshot {
                error: Some(e),
                ..Default::default()
            }
        }
    }
}

/// Orchestrate AT-SPI + surrounding + project-symbol harvest for dictate start.
///
/// 1. `!cfg.harvest_enabled` → empty snapshot, no bus calls.
/// 2. Else run AT-SPI + IDE under a shared [`HARVEST_TIMEOUT_MS`] deadline;
///    surrounding is sync-cheap and always collected.
/// 3. Concatenate raw sources, then one [`filter_harvest_tokens`] into
///    [`HarvestSnapshot::screen_terms`] (cap [`HARVEST_MAX_TOKENS`]).
///    Per-source fields keep separately filtered views for debug/tests.
///
/// IDE scan starts immediately on the blocking pool so a finished project-dir
/// walk is kept even when AT-SPI burns the whole budget.
pub async fn harvest_on_dictate(
    cfg: &ContextConfig,
    dictionary: &HashSet<String>,
    surrounding_text: &str,
) -> HarvestSnapshot {
    if !cfg.harvest_enabled {
        return HarvestSnapshot::default();
    }

    let dirs: Vec<PathBuf> = cfg.project_dirs.iter().map(PathBuf::from).collect();
    let deadline =
        tokio::time::Instant::now() + Duration::from_millis(HARVEST_TIMEOUT_MS);

    let ide_handle =
        tokio::task::spawn_blocking(move || scan_project_symbols(&dirs));

    let ax_snap = match tokio::time::timeout_at(deadline, harvest_atspi_focused()).await {
        Ok(snap) => snap,
        Err(_) => HarvestSnapshot {
            error: Some(format!(
                "harvest timed out after {HARVEST_TIMEOUT_MS}ms"
            )),
            ..Default::default()
        },
    };

    let surrounding_raw = tokens_from_surrounding(surrounding_text);
    // Already-complete JoinHandles resolve even if the deadline has passed.
    let ide_raw = match tokio::time::timeout_at(deadline, ide_handle).await {
        Ok(Ok(v)) => v,
        _ => Vec::new(),
    };

    let mut union = Vec::with_capacity(
        ax_snap.ax_tokens.len() + surrounding_raw.len() + ide_raw.len(),
    );
    union.extend(ax_snap.ax_tokens.iter().cloned());
    union.extend(surrounding_raw.iter().cloned());
    union.extend(ide_raw.iter().cloned());
    let screen_terms = filter_harvest_tokens(union, dictionary);

    HarvestSnapshot {
        window_name: ax_snap.window_name,
        ax_tokens: filter_harvest_tokens(ax_snap.ax_tokens, dictionary),
        surrounding_tokens: filter_harvest_tokens(surrounding_raw, dictionary),
        ide_tokens: filter_harvest_tokens(ide_raw, dictionary),
        screen_terms,
        error: ax_snap.error,
    }
}

async fn crawl_focused_window() -> Result<(String, Vec<String>), String> {
    // Best-effort enable; ignore failure (bus may already be up, or absent).
    let _ = set_session_accessibility(true).await;

    let atspi = AccessibilityConnection::new()
        .await
        .map_err(|e| format!("org.a11y.Bus unavailable: {e}"))?;
    let conn = atspi.connection();

    let root = atspi
        .root_accessible_on_registry()
        .await
        .map_err(|e| format!("a11y registry root: {e}"))?;

    let apps = root
        .get_children()
        .await
        .map_err(|e| format!("a11y app list: {e}"))?;

    let mut active_frame: Option<AccessibleProxy<'_>> = None;
    let mut window_name = String::new();

    for app_ref in apps {
        if app_ref.is_null() {
            continue;
        }
        let app = match app_ref.into_accessible_proxy(conn).await {
            Ok(p) => p,
            Err(_) => continue,
        };
        let frames = match app.get_children().await {
            Ok(c) => c,
            Err(_) => continue,
        };
        for frame_ref in frames {
            if frame_ref.is_null() {
                continue;
            }
            let frame = match frame_ref.into_accessible_proxy(conn).await {
                Ok(p) => p,
                Err(_) => continue,
            };
            let state = match frame.get_state().await {
                Ok(s) => s,
                Err(_) => continue,
            };
            if state.contains(State::Active) {
                window_name = frame.name().await.unwrap_or_default();
                active_frame = Some(frame);
                break;
            }
        }
        if active_frame.is_some() {
            break;
        }
    }

    let Some(frame) = active_frame else {
        return Ok((window_name, Vec::new()));
    };

    let raw = crawl_ax_names(&frame).await;
    Ok((window_name, raw))
}

/// BFS the focused frame for accessible names + Text interface content.
async fn crawl_ax_names(root: &AccessibleProxy<'_>) -> Vec<String> {
    let conn = root.inner().connection().clone();
    let mut out = Vec::new();
    let mut queue: VecDeque<(AccessibleProxy<'_>, usize)> = VecDeque::new();

    collect_node_strings(root, &mut out).await;
    enqueue_children(root, 0, &conn, &mut queue).await;

    let mut visited = 1usize;
    while let Some((node, depth)) = queue.pop_front() {
        if visited >= AX_MAX_NODES {
            break;
        }
        visited += 1;
        collect_node_strings(&node, &mut out).await;
        if depth < AX_MAX_DEPTH {
            enqueue_children(&node, depth, &conn, &mut queue).await;
        }
    }
    out
}

async fn collect_node_strings(node: &AccessibleProxy<'_>, out: &mut Vec<String>) {
    let role = node.get_role().await.ok();
    if let Some(r) = role {
        let states = node.get_state().await.unwrap_or_else(|_| StateSet::empty());
        if should_skip_ax_node(r, states) {
            return;
        }
    }
    if !role.is_some_and(is_chrome_label_role) {
        if let Ok(name) = node.name().await {
            out.extend(extract_identifiers(&name));
        }
    }
    if let Ok(proxies) = node.proxies().await {
        if let Ok(text) = proxies.text().await {
            if let Ok(count) = text.character_count().await {
                let end = count.min(AX_TEXT_MAX_CHARS);
                if end > 0 {
                    if let Ok(t) = text.get_text(0, end).await {
                        out.extend(extract_identifiers(&t));
                    }
                }
            }
        }
    }
}

/// AT-SPI widget/chrome roles whose own label is UI chrome (`"Editor"`, `"Save"`, `"Open"`),
/// not user domain content.
pub fn is_chrome_label_role(role: Role) -> bool {
    matches!(
        role,
        Role::Button
            | Role::ToggleButton
            | Role::PushButtonMenu
            | Role::MenuItem
            | Role::CheckMenuItem
            | Role::RadioMenuItem
            | Role::TearoffMenuItem
            | Role::Menu
            | Role::MenuBar
            | Role::ToolBar
            | Role::Header
            | Role::StatusBar
            | Role::ScrollBar
            | Role::ToolTip
            | Role::CheckBox
            | Role::RadioButton
            | Role::ComboBox
            | Role::PageTab
            | Role::Separator
            | Role::Frame
            | Role::Window
    )
}

/// Whether an AT-SPI node must be excluded from harvest text collection.
///
/// Skips [`Role::PasswordText`]. atspi 0.30 has no `Protected` state;
/// [`State::Sensitive`] means "enabled for interaction", not secret — ignored.
pub fn should_skip_ax_node(role: Role, _states: StateSet) -> bool {
    matches!(role, Role::PasswordText)
}

async fn enqueue_children<'a>(
    node: &AccessibleProxy<'_>,
    depth: usize,
    conn: &'a zbus::Connection,
    queue: &mut VecDeque<(AccessibleProxy<'a>, usize)>,
) {
    let children = match node.get_children().await {
        Ok(c) => c,
        Err(_) => return,
    };
    for child_ref in children {
        if queue.len() >= AX_MAX_NODES {
            break;
        }
        if child_ref.is_null() {
            continue;
        }
        if let Ok(child) = child_ref.into_accessible_proxy(conn).await {
            queue.push_back((child, depth + 1));
        }
    }
}

const SCAN_EXTENSIONS: &[&str] = &["rs", "ts", "tsx", "js", "py", "go", "md"];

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
    "editor", "text", "untitled", "document", "unsaved", "markdown", "plain",
    "workspace", "explorer", "outline", "breadcrumbs", "headerbar", "gnome",
    "gtk", "adwaita", "buffer", "insert", "normal",
    // Narad HUD / shell chrome — short unigrams loop the beam when used as hotwords
    // (see spikes/asr-bench/RESULTS-two-tier.md score-2.0 loop; Cases HUD/mic/Desk).
    "hud", "mic", "microphone", "micro", "desk", "browser", "privacy", "narad",
    "listening", "recording", "dictate", "dictation", "volume", "level", "waveform",
    "idle", "processing", "inserted", "cancelled", "dashboard", "stats", "models",
    // Hotkey / portal chrome (dictate is Super+D; HUD often shows Super / Supervisor).
    "super", "supervisor", "shift", "control", "ctrl", "alt", "meta", "win", "windows",
];

/// True if `token` is a functional stopword or common UI chrome label.
pub fn is_baseline_excluded(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    crate::ibus::is_functional_stopword(&lower)
        || COMMON_UI_LABELS.iter().any(|w| *w == lower.as_str())
}

/// Filter raw strings into out-of-dictionary screen terms.
///
/// Drops tokens shorter than [`HARVEST_MIN_LEN`], non-identifier-ish strings,
/// baseline UI/stopword noise, and lowercased lemmas present in `dictionary`.
/// Keeps first-seen casing; unique, stable order; capped at [`HARVEST_MAX_TOKENS`].
pub fn filter_harvest_tokens(
    raw: impl IntoIterator<Item = String>,
    dictionary: &HashSet<String>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for token in raw {
        if token.len() < HARVEST_MIN_LEN {
            continue;
        }
        if !is_identifier_ish(&token) {
            continue;
        }
        if is_baseline_excluded(&token) {
            continue;
        }
        let lower = token.to_ascii_lowercase();
        if dictionary.contains(&lower) {
            continue;
        }
        if !seen.insert(token.clone()) {
            continue;
        }
        out.push(token);
        if out.len() >= HARVEST_MAX_TOKENS {
            break;
        }
    }
    out
}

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

/// Split surrounding text into candidate tokens for the trie.
pub fn tokens_from_surrounding(text: &str) -> Vec<String> {
    extract_identifiers(text)
}

/// Walk `project_dirs` for identifier-like tokens (cap files/depth).
///
/// Soft-skips unreadable directories. Extensions: `.rs,.ts,.tsx,.js,.py,.go,.md`.
/// Max depth 4, max 200 files. Returns unique identifiers (len ≥ 3) in first-seen order.
pub fn scan_project_symbols(project_dirs: &[PathBuf]) -> Vec<String> {
    scan_project_symbols_limited(project_dirs, SCAN_MAX_DEPTH, SCAN_MAX_FILES)
}

fn scan_project_symbols_limited(
    project_dirs: &[PathBuf],
    max_depth: usize,
    max_files: usize,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let mut files_read = 0usize;

    for root in project_dirs {
        if files_read >= max_files {
            break;
        }
        walk_project_dir(
            root,
            max_depth,
            max_files,
            &mut out,
            &mut seen,
            &mut files_read,
        );
    }
    out
}

fn walk_project_dir(
    root: &Path,
    max_depth: usize,
    max_files: usize,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    files_read: &mut usize,
) {
    let Ok(meta) = fs::metadata(root) else {
        return;
    };
    if !meta.is_dir() {
        if meta.is_file() {
            maybe_scan_file(root, max_files, out, seen, files_read);
        }
        return;
    }

    // BFS: (dir, depth from root). Root contents are depth 0.
    let mut queue: VecDeque<(PathBuf, usize)> = VecDeque::new();
    queue.push_back((root.to_path_buf(), 0));

    while let Some((dir, depth)) = queue.pop_front() {
        if *files_read >= max_files {
            break;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => continue, // soft-skip unreadable
        };
        for entry in entries.flatten() {
            if *files_read >= max_files {
                break;
            }
            let path = entry.path();
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                if depth < max_depth {
                    queue.push_back((path, depth + 1));
                }
            } else if ft.is_file() {
                maybe_scan_file(&path, max_files, out, seen, files_read);
            }
        }
    }
}

fn maybe_scan_file(
    path: &Path,
    max_files: usize,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
    files_read: &mut usize,
) {
    if *files_read >= max_files {
        return;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase());
    let Some(ext) = ext else {
        return;
    };
    if !SCAN_EXTENSIONS.iter().any(|s| *s == ext) {
        return;
    }
    let Ok(content) = fs::read_to_string(path) else {
        return;
    };
    *files_read += 1;
    for ident in extract_identifiers(&content) {
        if seen.insert(ident.clone()) {
            out.push(ident);
        }
    }
}

/// `[A-Za-z][A-Za-z0-9_]*` runs with length ≥ [`HARVEST_MIN_LEN`].
fn extract_identifiers(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_alphabetic() {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            if i - start >= HARVEST_MIN_LEN {
                // ASCII-only scan → valid UTF-8 slice
                out.push(text[start..i].to_string());
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_identifier_ish(s: &str) -> bool {
    let mut chars = s.chars();
    match chars.next() {
        Some(c) if c.is_ascii_alphabetic() => {
            chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::io::Write;
    use tempfile::tempdir;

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
    fn filter_drops_narad_hud_chrome_that_looped_beam() {
        let dict = HashSet::new();
        let out = filter_harvest_tokens(
            [
                "HUD".into(),
                "mic".into(),
                "Desk".into(),
                "microphone".into(),
                "Privacy".into(),
                "browser".into(),
                "Super".into(),
                "Supervisor".into(),
                "Bastiat".into(),
            ],
            &dict,
        );
        assert_eq!(out, vec!["Bastiat".to_string()]);
        for chrome in [
            "HUD",
            "mic",
            "Desk",
            "microphone",
            "Privacy",
            "browser",
            "Super",
            "Supervisor",
        ] {
            assert!(
                is_baseline_excluded(chrome),
                "{chrome} must be baseline-excluded"
            );
        }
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

    #[test]
    fn filter_drops_editor_text_and_gnome_chrome() {
        let dict = HashSet::new();
        let title_out = tokens_from_window_title("Untitled Document — Text Editor", &dict);
        assert!(title_out.is_empty(), "expected chrome-only title filtered, got {title_out:?}");
        let screen_out = filter_harvest_tokens(
            [
                "Editor".into(),
                "Text".into(),
                "Document".into(),
                "HeaderBar".into(),
                "SessionCommitLedger".into(),
                "parakeet_tdt".into(),
            ],
            &dict,
        );
        assert_eq!(
            screen_out,
            vec!["SessionCommitLedger".to_string(), "parakeet_tdt".to_string()]
        );
        assert!(is_chrome_label_role(Role::Button));
        assert!(is_chrome_label_role(Role::MenuItem));
        assert!(!is_chrome_label_role(Role::DocumentFrame));
    }

    #[test]
    fn filter_caps_at_64() {
        let dict = HashSet::new();
        let raw: Vec<_> = (0..80).map(|i| format!("Term{i}xyz")).collect();
        assert_eq!(filter_harvest_tokens(raw, &dict).len(), 64);
    }

    #[test]
    fn filter_drops_non_identifier_and_dedupes() {
        let dict = HashSet::new();
        let out = filter_harvest_tokens(
            [
                "foo_bar".into(),
                "foo_bar".into(),
                "has-dash".into(),
                "CamelCase".into(),
                "9starts".into(),
            ],
            &dict,
        );
        assert_eq!(
            out,
            vec!["foo_bar".to_string(), "CamelCase".to_string()]
        );
    }

    #[test]
    fn tokens_from_surrounding_extracts_identifiers() {
        let tokens = tokens_from_surrounding("Hello Bastiat, call foo_bar() ab now.");
        assert!(tokens.contains(&"Hello".to_string()));
        assert!(tokens.contains(&"Bastiat".to_string()));
        assert!(tokens.contains(&"foo_bar".to_string()));
        assert!(tokens.contains(&"now".to_string()));
        assert!(!tokens.iter().any(|t| t == "ab"));
        assert!(!tokens.iter().any(|t| t.len() < HARVEST_MIN_LEN));
    }

    #[test]
    fn scan_project_symbols_finds_idents_respects_ext_and_soft_skip() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("main.rs"), "fn harvest_token() { let avarice = 1; }\n").unwrap();
        fs::write(root.join("notes.md"), "# Bastiat\n").unwrap();
        fs::write(root.join("skip.txt"), "ShouldNotAppearXYZ\n").unwrap();

        let nested = root.join("a").join("b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("deep.ts"), " constextra = 1;\n").unwrap();

        // Unreadable dir (best-effort; may no-op if running as root)
        let blocked = root.join("blocked");
        fs::create_dir(&blocked).unwrap();
        let _ = fs::set_permissions(
            &blocked,
            {
                use std::os::unix::fs::PermissionsExt;
                fs::Permissions::from_mode(0o000)
            },
        );

        let symbols = scan_project_symbols(&[root.to_path_buf()]);
        let _ = fs::set_permissions(
            &blocked,
            {
                use std::os::unix::fs::PermissionsExt;
                fs::Permissions::from_mode(0o755)
            },
        );

        assert!(symbols.contains(&"harvest_token".to_string()));
        assert!(symbols.contains(&"avarice".to_string()));
        assert!(symbols.contains(&"Bastiat".to_string()));
        assert!(symbols.contains(&"constextra".to_string()));
        assert!(!symbols.iter().any(|s| s == "ShouldNotAppearXYZ"));
    }

    #[test]
    fn scan_project_symbols_caps_files() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        const TOTAL: usize = 5;
        const CAP: usize = 3;
        for i in 0..TOTAL {
            let mut f = fs::File::create(root.join(format!("f{i}.rs"))).unwrap();
            writeln!(f, "fn unique_sym_{i}() {{}}").unwrap();
        }
        let symbols = scan_project_symbols_limited(&[root.to_path_buf()], SCAN_MAX_DEPTH, CAP);
        let found: Vec<_> = symbols
            .iter()
            .filter(|s| s.starts_with("unique_sym_"))
            .cloned()
            .collect();
        assert_eq!(
            found.len(),
            CAP,
            "expected exactly {CAP} file-unique symbols, got {found:?}"
        );
        let missing = (0..TOTAL)
            .filter(|i| !found.iter().any(|s| s == &format!("unique_sym_{i}")))
            .count();
        assert_eq!(missing, TOTAL - CAP);
    }

    #[test]
    fn scan_project_symbols_respects_depth_boundary() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        // depth 0
        fs::write(root.join("root.rs"), "fn sym_depth0() {}\n").unwrap();
        // depth 4 (a/b/c/d)
        let d4 = root.join("a").join("b").join("c").join("d");
        fs::create_dir_all(&d4).unwrap();
        fs::write(d4.join("d4.rs"), "fn sym_depth4() {}\n").unwrap();
        // depth 5 (a/b/c/d/e) — beyond SCAN_MAX_DEPTH
        let d5 = d4.join("e");
        fs::create_dir_all(&d5).unwrap();
        fs::write(d5.join("d5.rs"), "fn sym_depth5() {}\n").unwrap();

        let symbols =
            scan_project_symbols_limited(&[root.to_path_buf()], SCAN_MAX_DEPTH, SCAN_MAX_FILES);
        assert!(symbols.contains(&"sym_depth0".to_string()));
        assert!(symbols.contains(&"sym_depth4".to_string()));
        assert!(
            !symbols.iter().any(|s| s == "sym_depth5"),
            "depth-5 file must be skipped at max_depth={SCAN_MAX_DEPTH}"
        );
    }

    #[test]
    fn harvest_filters_injected_ax_names() {
        let dict = HashSet::from([("file".into())]);
        let raw = vec!["File".into(), "parakeetTdt".into(), "ok".into()];
        let tokens = filter_harvest_tokens(raw, &dict);
        assert_eq!(tokens, vec!["parakeetTdt".to_string()]);
    }

    #[test]
    fn should_skip_password_text_role() {
        assert!(should_skip_ax_node(Role::PasswordText, StateSet::empty()));
        assert!(!should_skip_ax_node(Role::Text, StateSet::empty()));
        assert!(!should_skip_ax_node(Role::Entry, StateSet::empty()));
        // State::Sensitive means enabled-for-input, not secret.
        assert!(!should_skip_ax_node(
            Role::Entry,
            StateSet::new(State::Sensitive)
        ));
    }

    #[tokio::test]
    async fn harvest_disabled_skips_bus() {
        let cfg = ContextConfig {
            harvest_enabled: false,
            project_dirs: vec![],
        };
        let dict = HashSet::new();
        let snap = harvest_on_dictate(&cfg, &dict, "Hello Bastiat now").await;
        assert!(snap.ax_tokens.is_empty());
        assert!(snap.surrounding_tokens.is_empty());
        assert!(snap.ide_tokens.is_empty());
        assert!(snap.screen_terms.is_empty());
        assert!(snap.error.is_none());
        assert!(snap.window_name.is_empty());
    }

    #[tokio::test]
    async fn harvest_on_dictate_filters_surrounding_offline() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "fn parakeetTdt() {}\n").unwrap();
        let cfg = ContextConfig {
            harvest_enabled: true,
            project_dirs: vec![dir.path().to_string_lossy().into_owned()],
        };
        let dict = HashSet::from([("hello".into()), ("file".into())]);
        let snap = harvest_on_dictate(&cfg, &dict, "Hello File parakeetCtx").await;
        // Surrounding + IDE filtered; AT-SPI soft-fails OK without a11y bus.
        assert!(snap.surrounding_tokens.contains(&"parakeetCtx".to_string()));
        assert!(!snap.surrounding_tokens.iter().any(|t| t == "Hello"));
        assert!(!snap.surrounding_tokens.iter().any(|t| t == "File"));
        assert!(snap.ide_tokens.contains(&"parakeetTdt".to_string()));
        assert!(snap.screen_terms.contains(&"parakeetCtx".to_string()));
        assert!(snap.screen_terms.contains(&"parakeetTdt".to_string()));
        // ax may be empty with error=Some when bus missing — never panic
        let _ = snap.error;
    }

    #[tokio::test]
    async fn harvest_union_caps_screen_terms_at_64() {
        let dir = tempdir().unwrap();
        // 50 IDE symbols
        let mut ide_src = String::new();
        for i in 0..50 {
            ide_src.push_str(&format!("fn IdeSym{i}xyz() {{}}\n"));
        }
        fs::write(dir.path().join("main.rs"), &ide_src).unwrap();
        // 50 surrounding tokens (distinct from IDE)
        let surrounding: String = (0..50)
            .map(|i| format!("SurrTok{i}xyz"))
            .collect::<Vec<_>>()
            .join(" ");
        let cfg = ContextConfig {
            harvest_enabled: true,
            project_dirs: vec![dir.path().to_string_lossy().into_owned()],
        };
        let dict = HashSet::new();
        let snap = harvest_on_dictate(&cfg, &dict, &surrounding).await;
        let raw_count = snap.surrounding_tokens.len() + snap.ide_tokens.len() + snap.ax_tokens.len();
        assert!(
            raw_count >= 80,
            "need 80+ per-source tokens to stress union cap, got {raw_count}"
        );
        assert!(
            snap.screen_terms.len() <= HARVEST_MAX_TOKENS,
            "union must be ≤{HARVEST_MAX_TOKENS}, got {}",
            snap.screen_terms.len()
        );
        assert_eq!(snap.screen_terms.len(), HARVEST_MAX_TOKENS);
    }

    #[tokio::test]
    #[ignore = "requires session a11y bus"]
    async fn live_atspi_smoke() {
        let snap = harvest_atspi_focused().await;
        // soft-fail OK in headless CI
        let _ = snap;
    }
}
