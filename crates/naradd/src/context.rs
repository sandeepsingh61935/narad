//! Pure harvest filters and IDE project-symbol scan (FR-CTX-3/4).
//!
//! No AT-SPI here — focused-window crawl lands in a later task.

use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

/// Minimum identifier length kept by harvest filters and the symbol scanner.
pub const HARVEST_MIN_LEN: usize = 3;
/// Cap on unique tokens returned by [`filter_harvest_tokens`].
pub const HARVEST_MAX_TOKENS: usize = 64;

const SCAN_MAX_DEPTH: usize = 4;
const SCAN_MAX_FILES: usize = 200;

const SCAN_EXTENSIONS: &[&str] = &["rs", "ts", "tsx", "js", "py", "go", "md"];

/// Filter raw strings into out-of-dictionary screen terms.
///
/// Drops tokens shorter than [`HARVEST_MIN_LEN`], non-identifier-ish strings,
/// and lowercased lemmas present in `dictionary`. Keeps first-seen casing;
/// unique, stable order; capped at [`HARVEST_MAX_TOKENS`].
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
}
