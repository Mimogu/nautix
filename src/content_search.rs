use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_MATCHES_PER_FILE: usize = 3;
const FALLBACK_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const FALLBACK_MAX_VISITED_ENTRIES: usize = 50_000;
const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_SNIPPET_CHARS: usize = 200;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentMatch {
    pub path: PathBuf,
    pub line_number: usize,
    pub snippet: String,
}

/// Searches file contents under `root` for `query` (case-insensitive fixed-string match).
/// Uses `rg` (ripgrep) when available, falling back to a pure-Rust implementation that skips
/// NUL-byte binaries and files larger than 2 MiB.
pub fn search_file_contents(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
) -> Vec<ContentMatch> {
    let query = query.trim();
    if query.is_empty() || max_results == 0 || !root.exists() {
        return Vec::new();
    }

    if let Some(matches) = search_with_rg(root, query, include_hidden, max_results) {
        return matches;
    }

    search_file_contents_fallback(root, query, include_hidden, max_results)
}

fn search_with_rg(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
) -> Option<Vec<ContentMatch>> {
    let mut cmd = Command::new("rg");
    cmd.args([
        "--no-heading",
        "--with-filename",
        "--line-number",
        "--color=never",
        "--max-count=3",
        "-i",
        "--fixed-strings",
    ]);
    if include_hidden {
        cmd.arg("--hidden");
    }
    cmd.arg("--").arg(query).arg(root);

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout = child.stdout.take()?;
    let mut reader = BufReader::new(stdout);
    let mut raw_line = Vec::new();
    let mut results = Vec::new();
    let mut hit_limit = false;

    loop {
        raw_line.clear();
        let Ok(n) = reader.read_until(b'\n', &mut raw_line) else {
            break;
        };
        if n == 0 {
            break;
        }
        if raw_line.last() == Some(&b'\n') {
            raw_line.pop();
        }
        if raw_line.last() == Some(&b'\r') {
            raw_line.pop();
        }
        let line = String::from_utf8_lossy(&raw_line);
        if let Some(m) = parse_rg_line(&line) {
            results.push(m);
            if results.len() >= max_results {
                hit_limit = true;
                break;
            }
        }
    }

    if hit_limit {
        let _ = child.kill();
        let _ = child.wait();
        return Some(results);
    }

    let status = child.wait().ok()?;
    // rg exit codes: 0 = matches found, 1 = no matches, 2 = partial/fatal error.
    // Preserve valid matches already collected on exit code 2 (e.g. one unreadable subdir).
    if status.code() == Some(2) && results.is_empty() {
        return None;
    }

    Some(results)
}

fn parse_rg_line(line: &str) -> Option<ContentMatch> {
    // Format: "<path>:<line_number>:<snippet>"
    // Scan colons left-to-right; handle paths that may contain colons by finding the first
    // ":<digits>:" boundary where `<path>` is non-empty.
    let bytes = line.as_bytes();
    for (idx, &b) in bytes.iter().enumerate() {
        if b != b':' || idx == 0 {
            continue;
        }
        let rest = &line[idx + 1..];
        let Some(second_colon) = rest.find(':') else {
            break;
        };
        let line_num_str = &rest[..second_colon];
        if !line_num_str.is_empty()
            && line_num_str.bytes().all(|c| c.is_ascii_digit())
            && let Ok(line_number) = line_num_str.parse::<usize>()
        {
            let path = PathBuf::from(&line[..idx]);
            let snippet = clean_snippet(&rest[second_colon + 1..]);
            return Some(ContentMatch {
                path,
                line_number,
                snippet,
            });
        }
    }
    None
}

fn search_file_contents_fallback(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
) -> Vec<ContentMatch> {
    let needle = query.to_lowercase();
    let mut results = Vec::new();
    if root.is_file() {
        search_single_file(root, &needle, max_results, &mut results);
        return results;
    }

    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        if results.len() >= max_results || visited >= FALLBACK_MAX_VISITED_ENTRIES {
            break;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = read_dir.flatten().map(|e| e.path()).collect();
        entries.sort();

        for path in entries {
            if results.len() >= max_results || visited >= FALLBACK_MAX_VISITED_ENTRIES {
                break;
            }
            visited += 1;
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(path);
            } else if meta.is_file() && meta.len() <= FALLBACK_MAX_FILE_BYTES {
                search_single_file(&path, &needle, max_results, &mut results);
            }
        }
    }

    results
}

fn search_single_file(
    path: &Path,
    needle_lower: &str,
    max_results: usize,
    results: &mut Vec<ContentMatch>,
) {
    let Ok(mut file) = File::open(path) else {
        return;
    };

    // Sniff initial bytes first so binary files are skipped without reading up to 2 MiB.
    let mut sniff = [0u8; BINARY_SNIFF_BYTES];
    let mut sniff_len = 0usize;
    while sniff_len < sniff.len() {
        match file.read(&mut sniff[sniff_len..]) {
            Ok(0) => break,
            Ok(n) => sniff_len += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    if sniff[..sniff_len].contains(&0u8) {
        return;
    }

    let remaining = FALLBACK_MAX_FILE_BYTES.saturating_sub(sniff_len as u64);
    let mut buf = Vec::with_capacity(sniff_len);
    buf.extend_from_slice(&sniff[..sniff_len]);
    if file.take(remaining).read_to_end(&mut buf).is_err() {
        return;
    }

    let text = String::from_utf8_lossy(&buf);
    let mut file_matches = 0usize;
    for (idx, line) in text.lines().enumerate() {
        if results.len() >= max_results || file_matches >= MAX_MATCHES_PER_FILE {
            break;
        }
        if crate::fs_ops::contains_ignore_case(line, needle_lower) {
            results.push(ContentMatch {
                path: path.to_path_buf(),
                line_number: idx + 1,
                snippet: clean_snippet(line),
            });
            file_matches += 1;
        }
    }
}

fn clean_snippet(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= MAX_SNIPPET_CHARS {
        trimmed.to_owned()
    } else {
        let mut s: String = trimmed.chars().take(MAX_SNIPPET_CHARS).collect();
        s.push('…');
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-search-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn searches_contents_with_rg_and_fallback() {
        let dir = unique_temp_dir("contents");
        let sub = dir.join("sub");
        std::fs::create_dir_all(&sub).unwrap();

        let f1 = dir.join("notes.txt");
        std::fs::write(
            &f1,
            "first line\nNeedle in a haystack\nanother NEEDLE\nthird needle\nfourth needle\n",
        )
        .unwrap();

        let f2 = sub.join("code.rs");
        std::fs::write(&f2, "fn find_needle() {}\n").unwrap();

        // Hidden file should be excluded unless include_hidden is true.
        let hidden = dir.join(".secret.txt");
        std::fs::write(&hidden, "hidden needle\n").unwrap();

        // Binary file with NUL byte should be skipped.
        let bin = dir.join("blob.bin");
        std::fs::write(&bin, b"\x00\x01needle\x00\x02").unwrap();

        // Public API (uses rg when installed, otherwise fallback).
        let matches = search_file_contents(&dir, "needle", false, 50);
        assert!(matches.iter().any(|m| m.path == f1 && m.line_number == 2));
        assert!(matches.iter().any(|m| m.path == f2 && m.line_number == 1));
        assert!(!matches.iter().any(|m| m.path == hidden));
        assert!(!matches.iter().any(|m| m.path == bin));
        // At most 3 matches per file.
        assert_eq!(matches.iter().filter(|m| m.path == f1).count(), 3);

        // Pure-Rust fallback directly tested for parity.
        let fb_no_hidden = search_file_contents_fallback(&dir, "needle", false, 50);
        assert_eq!(fb_no_hidden.iter().filter(|m| m.path == f1).count(), 3);
        assert!(fb_no_hidden.iter().any(|m| m.path == f2));
        assert!(!fb_no_hidden.iter().any(|m| m.path == hidden));
        assert!(!fb_no_hidden.iter().any(|m| m.path == bin));

        let fb_hidden = search_file_contents_fallback(&dir, "needle", true, 50);
        assert!(fb_hidden.iter().any(|m| m.path == hidden));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_query_returns_empty() {
        let dir = unique_temp_dir("empty");
        assert!(search_file_contents(&dir, "   ", false, 10).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_respects_max_results_and_bounded_single_file_read() {
        let dir = unique_temp_dir("bounded");
        let big = dir.join("big.log");
        // Write > 2 MiB with a needle only past the 2 MiB fallback cap.
        let mut payload = vec![b'a'; (FALLBACK_MAX_FILE_BYTES as usize) + 1024];
        payload.extend_from_slice(b"\ntrailing_needle_past_cap\n");
        std::fs::write(&big, payload).unwrap();

        let hits = search_file_contents_fallback(&big, "trailing_needle_past_cap", false, 10);
        assert!(hits.is_empty(), "fallback single-file read must stay bounded");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_utf8_lines_do_not_abort_search_matches() {
        let dir = unique_temp_dir("nonutf8");
        let f1 = dir.join("01_latin.txt");
        let f2 = dir.join("02_clean.txt");
        std::fs::write(&f1, b"prefix \xff\xfe needle_token suffix\n").unwrap();
        std::fs::write(&f2, b"clean needle_token line\n").unwrap();

        let matches = search_file_contents(&dir, "needle_token", false, 20);
        assert!(
            matches.iter().any(|m| m.path == f2),
            "subsequent UTF-8 file match must not be aborted by non-UTF-8 line: {matches:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
