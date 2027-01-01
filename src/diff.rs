use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};

const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_MYERS_EDIT_DISTANCE: usize = 512;

/// Default per-file read cap (2 MiB) so diffing huge files never exhausts RAM or freezes the UI.
pub const DEFAULT_MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffTag {
    Equal,
    Removed,
    Added,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffRow {
    pub left_line: Option<usize>,
    pub left_text: String,
    pub right_line: Option<usize>,
    pub right_text: String,
    pub tag: DiffTag,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffSummary {
    pub left_path: PathBuf,
    pub right_path: PathBuf,
    pub rows: Vec<DiffRow>,
    pub added: usize,
    pub removed: usize,
    pub unchanged: usize,
    /// True when either side was truncated by line cap or byte cap.
    pub truncated: bool,
    /// True when either side hit `max_lines`.
    pub truncated_by_lines: bool,
    /// True when either side hit `max_bytes`.
    pub truncated_by_bytes: bool,
    /// True when the left file was detected as binary (NUL bytes or invalid UTF-8).
    pub left_is_binary: bool,
    /// True when the right file was detected as binary (NUL bytes or invalid UTF-8).
    pub right_is_binary: bool,
    /// Total file size in bytes reported by filesystem metadata.
    pub left_total_bytes: u64,
    /// Total file size in bytes reported by filesystem metadata.
    pub right_total_bytes: u64,
    /// Human-readable banner explaining binary detection or truncation, if applicable.
    pub truncation_reason: Option<String>,
}

impl DiffSummary {
    pub fn is_binary(&self) -> bool {
        self.left_is_binary || self.right_is_binary
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditOp {
    Equal(usize, usize),
    Remove(usize),
    Add(usize),
}

struct BoundedFileRead {
    lines: Vec<String>,
    total_bytes: u64,
    is_binary: bool,
    truncated_by_lines: bool,
    truncated_by_bytes: bool,
}

/// Configuration options for [`compute_file_diff_with_options`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffOptions {
    pub max_lines: usize,
    pub max_bytes: usize,
    /// When `true`, banner sizes use SI decimal units (`KB`/`MB`); otherwise IEC (`KiB`/`MiB`).
    pub size_decimal: bool,
    /// When `true`, refuses to read GVFS FUSE mount paths directly.
    pub block_gvfs: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            max_lines: 2000,
            max_bytes: DEFAULT_MAX_DIFF_BYTES,
            size_decimal: false,
            block_gvfs: true,
        }
    }
}

/// Computes a bounded line-by-line side-by-side diff using explicit [`DiffOptions`]
/// (including `size_decimal` formatting and optional GVFS protection).
pub fn compute_file_diff_with_options(
    left: &Path,
    right: &Path,
    opts: DiffOptions,
) -> Result<DiffSummary, String> {
    if opts.block_gvfs
        && (crate::fs_ops::is_gvfs_path(left) || crate::fs_ops::is_gvfs_path(right))
    {
        return Err(
            "Cannot diff files directly on a GVFS remote mount; copy locally first".to_owned(),
        );
    }

    let left_read = read_bounded_text_lines(left, opts.max_lines, opts.max_bytes)?;
    let right_read = read_bounded_text_lines(right, opts.max_lines, opts.max_bytes)?;

    if left_read.is_binary || right_read.is_binary {
        let side_desc = match (left_read.is_binary, right_read.is_binary) {
            (true, true) => "Both files appear to be binary",
            (true, false) => "Left file appears to be binary",
            (false, true) => "Right file appears to be binary",
            (false, false) => unreachable!(),
        };
        let reason = format!(
            "{side_desc} ({} vs {}) — text diff skipped",
            crate::fs_ops::format_size_with_format(left_read.total_bytes, opts.size_decimal),
            crate::fs_ops::format_size_with_format(right_read.total_bytes, opts.size_decimal),
        );
        return Ok(DiffSummary {
            left_path: left.to_path_buf(),
            right_path: right.to_path_buf(),
            rows: Vec::new(),
            added: 0,
            removed: 0,
            unchanged: 0,
            truncated: false,
            truncated_by_lines: false,
            truncated_by_bytes: false,
            left_is_binary: left_read.is_binary,
            right_is_binary: right_read.is_binary,
            left_total_bytes: left_read.total_bytes,
            right_total_bytes: right_read.total_bytes,
            truncation_reason: Some(reason),
        });
    }

    let truncated_by_lines = left_read.truncated_by_lines || right_read.truncated_by_lines;
    let truncated_by_bytes = left_read.truncated_by_bytes || right_read.truncated_by_bytes;
    let truncated = truncated_by_lines || truncated_by_bytes;

    let truncation_reason = if truncated {
        let mut reasons = Vec::new();
        if truncated_by_bytes {
            reasons.push(format!(
                "{} read cap",
                crate::fs_ops::format_size_with_format(opts.max_bytes as u64, opts.size_decimal)
            ));
        }
        if truncated_by_lines {
            reasons.push(format!("{}-line limit", opts.max_lines));
        }
        Some(format!("Truncated at {}", reasons.join(" and ")))
    } else {
        None
    };

    let ops = compute_diff_ops(&left_read.lines, &right_read.lines);

    let mut rows = Vec::with_capacity(ops.len());
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut unchanged = 0usize;

    for op in ops {
        match op {
            EditOp::Equal(li, ri) => {
                unchanged += 1;
                rows.push(DiffRow {
                    left_line: Some(li + 1),
                    left_text: left_read.lines[li].clone(),
                    right_line: Some(ri + 1),
                    right_text: right_read.lines[ri].clone(),
                    tag: DiffTag::Equal,
                });
            }
            EditOp::Remove(li) => {
                removed += 1;
                rows.push(DiffRow {
                    left_line: Some(li + 1),
                    left_text: left_read.lines[li].clone(),
                    right_line: None,
                    right_text: String::new(),
                    tag: DiffTag::Removed,
                });
            }
            EditOp::Add(ri) => {
                added += 1;
                rows.push(DiffRow {
                    left_line: None,
                    left_text: String::new(),
                    right_line: Some(ri + 1),
                    right_text: right_read.lines[ri].clone(),
                    tag: DiffTag::Added,
                });
            }
        }
    }

    Ok(DiffSummary {
        left_path: left.to_path_buf(),
        right_path: right.to_path_buf(),
        rows,
        added,
        removed,
        unchanged,
        truncated,
        truncated_by_lines,
        truncated_by_bytes,
        left_is_binary: false,
        right_is_binary: false,
        left_total_bytes: left_read.total_bytes,
        right_total_bytes: right_read.total_bytes,
        truncation_reason,
    })
}

fn read_bounded_text_lines(
    path: &Path,
    max_lines: usize,
    max_bytes: usize,
) -> Result<BoundedFileRead, String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("Failed to inspect {}: {e}", path.display()))?;
    if meta.is_dir() {
        return Err(format!("Cannot diff directory: {}", path.display()));
    }
    if !meta.is_file() {
        return Err(format!("Cannot diff non-regular file: {}", path.display()));
    }
    let total_bytes = meta.len();

    let file = File::open(path).map_err(|e| format!("Failed to open {}: {e}", path.display()))?;

    // Fast binary sniff on the first BINARY_SNIFF_BYTES before reading more.
    let sniff_limit = BINARY_SNIFF_BYTES.min(max_bytes.max(1));
    let mut sniff_buf = Vec::with_capacity((total_bytes as usize).min(sniff_limit));
    let mut reader = BufReader::new(file);
    let mut sniff_taken = 0usize;
    while sniff_taken < sniff_limit {
        let mut chunk = [0u8; 4096];
        let to_read = (sniff_limit - sniff_taken).min(chunk.len());
        let n = match reader.read(&mut chunk[..to_read]) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("Failed to read {}: {e}", path.display())),
        };
        if n == 0 {
            break;
        }
        sniff_buf.extend_from_slice(&chunk[..n]);
        sniff_taken += n;
    }

    let more_after_sniff = sniff_buf.len() == sniff_limit;
    if is_binary_chunk(&sniff_buf, more_after_sniff) {
        return Ok(BoundedFileRead {
            lines: Vec::new(),
            total_bytes,
            is_binary: true,
            truncated_by_lines: false,
            truncated_by_bytes: false,
        });
    }

    // Stream lines from the sniffed prefix chained with the bounded remainder of the file,
    // stopping immediately once either `max_lines` or `max_bytes` is reached.
    let remaining_budget = max_bytes.saturating_sub(sniff_buf.len()) as u64;
    let chained =
        std::io::Cursor::new(sniff_buf).chain(reader.take(remaining_budget.saturating_add(1)));
    let mut line_reader = BufReader::new(chained);

    let mut lines = Vec::new();
    let mut raw_line = Vec::new();
    let mut bytes_consumed = 0usize;
    let mut truncated_by_lines = false;
    let mut truncated_by_bytes = false;

    loop {
        raw_line.clear();
        let n = line_reader
            .read_until(b'\n', &mut raw_line)
            .map_err(|e| format!("Failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }

        // Check whether this line crosses the byte cap.
        let mut slice = raw_line.as_slice();
        let mut hit_byte_cap_here = false;
        if bytes_consumed.saturating_add(slice.len()) > max_bytes {
            let allowed = max_bytes.saturating_sub(bytes_consumed);
            slice = &slice[..allowed];
            hit_byte_cap_here = true;
            truncated_by_bytes = true;
        }
        bytes_consumed = bytes_consumed.saturating_add(slice.len());

        if slice.is_empty() {
            if hit_byte_cap_here {
                break;
            }
            continue;
        }

        if is_binary_chunk(slice, hit_byte_cap_here) {
            return Ok(BoundedFileRead {
                lines: Vec::new(),
                total_bytes,
                is_binary: true,
                truncated_by_lines: false,
                truncated_by_bytes: false,
            });
        }

        if lines.len() >= max_lines {
            truncated_by_lines = true;
            break;
        }

        let valid_slice = trim_incomplete_utf8_tail(slice, hit_byte_cap_here);
        let text = match std::str::from_utf8(valid_slice) {
            Ok(s) => s,
            Err(_) => {
                return Ok(BoundedFileRead {
                    lines: Vec::new(),
                    total_bytes,
                    is_binary: true,
                    truncated_by_lines: false,
                    truncated_by_bytes: false,
                });
            }
        };

        if !valid_slice.is_empty() || !hit_byte_cap_here {
            let trimmed = text.strip_suffix('\n').unwrap_or(text);
            let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
            lines.push(trimmed.to_owned());
        }

        if hit_byte_cap_here {
            break;
        }
    }

    // If metadata indicates the file is strictly larger than `max_bytes` and we hit the byte limit
    // right on a line boundary, flag byte truncation as well.
    if !truncated_by_lines && !truncated_by_bytes && total_bytes > max_bytes as u64 {
        truncated_by_bytes = true;
    }

    Ok(BoundedFileRead {
        lines,
        total_bytes,
        is_binary: false,
        truncated_by_lines,
        truncated_by_bytes,
    })
}

/// Returns `true` if `bytes` contains NUL bytes or invalid UTF-8 sequences.
/// When `allow_trailing_incomplete_utf8` is true (because the buffer ended at an arbitrary byte
/// cap), an incomplete multi-byte UTF-8 sequence at the very end is tolerated.
fn is_binary_chunk(bytes: &[u8], allow_trailing_incomplete_utf8: bool) -> bool {
    if bytes.contains(&0) {
        return true;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => false,
        Err(err) => !(allow_trailing_incomplete_utf8 && err.error_len().is_none()),
    }
}

fn trim_incomplete_utf8_tail(bytes: &[u8], may_be_cut: bool) -> &[u8] {
    if !may_be_cut {
        return bytes;
    }
    match std::str::from_utf8(bytes) {
        Ok(_) => bytes,
        Err(err) if err.error_len().is_none() => &bytes[..err.valid_up_to()],
        Err(_) => bytes,
    }
}

fn compute_diff_ops(left: &[String], right: &[String]) -> Vec<EditOp> {
    let n = left.len();
    let m = right.len();

    // Trim common prefix.
    let mut prefix = 0;
    while prefix < n && prefix < m && left[prefix] == right[prefix] {
        prefix += 1;
    }

    // Trim common suffix.
    let mut suffix = 0;
    while suffix < (n - prefix)
        && suffix < (m - prefix)
        && left[n - 1 - suffix] == right[m - 1 - suffix]
    {
        suffix += 1;
    }

    let mut ops = Vec::with_capacity(n.max(m));
    for i in 0..prefix {
        ops.push(EditOp::Equal(i, i));
    }

    let a = &left[prefix..n - suffix];
    let b = &right[prefix..m - suffix];

    if a.is_empty() {
        for j in 0..b.len() {
            ops.push(EditOp::Add(prefix + j));
        }
    } else if b.is_empty() {
        for i in 0..a.len() {
            ops.push(EditOp::Remove(prefix + i));
        }
    } else if let Some(mid_ops) = myers_diff(a, b, prefix, prefix) {
        ops.extend(mid_ops);
    } else {
        // Bounded fallback when edit distance exceeds MAX_MYERS_EDIT_DISTANCE.
        for i in 0..a.len() {
            ops.push(EditOp::Remove(prefix + i));
        }
        for j in 0..b.len() {
            ops.push(EditOp::Add(prefix + j));
        }
    }

    for k in 0..suffix {
        ops.push(EditOp::Equal(n - suffix + k, m - suffix + k));
    }

    ops
}

fn myers_diff(
    a: &[String],
    b: &[String],
    a_offset: usize,
    b_offset: usize,
) -> Option<Vec<EditOp>> {
    let n = a.len() as isize;
    let m = b.len() as isize;
    let max_d = ((n + m) as usize).min(MAX_MYERS_EDIT_DISTANCE);
    let offset = max_d as isize;

    let mut v = vec![0isize; 2 * max_d + 1];
    let mut trace: Vec<Vec<isize>> = Vec::new();

    for d in 0..=max_d {
        let d_i = d as isize;
        trace.push(v.clone());

        let mut k = -d_i;
        while k <= d_i {
            let mut x = if k == -d_i
                || (k != d_i && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
            {
                v[(k + 1 + offset) as usize]
            } else {
                v[(k - 1 + offset) as usize] + 1
            };
            let mut y = x - k;

            while x < n && y < m && a[x as usize] == b[y as usize] {
                x += 1;
                y += 1;
            }

            v[(k + offset) as usize] = x;

            if x >= n && y >= m {
                return Some(backtrack_myers(&trace, n, m, offset, a_offset, b_offset));
            }
            k += 2;
        }
    }

    None
}

fn backtrack_myers(
    trace: &[Vec<isize>],
    mut x: isize,
    mut y: isize,
    offset: isize,
    a_offset: usize,
    b_offset: usize,
) -> Vec<EditOp> {
    let mut rev_ops = Vec::new();

    for d in (0..trace.len()).rev() {
        let v = &trace[d];
        let d_i = d as isize;
        let k = x - y;

        let prev_k = if d == 0 {
            0
        } else if k == -d_i
            || (k != d_i && v[(k - 1 + offset) as usize] < v[(k + 1 + offset) as usize])
        {
            k + 1
        } else {
            k - 1
        };

        let prev_x = if d == 0 {
            0
        } else {
            v[(prev_k + offset) as usize]
        };
        let prev_y = prev_x - prev_k;

        while x > prev_x && y > prev_y {
            x -= 1;
            y -= 1;
            rev_ops.push(EditOp::Equal(a_offset + x as usize, b_offset + y as usize));
        }

        if d > 0 {
            if x == prev_x {
                y -= 1;
                rev_ops.push(EditOp::Add(b_offset + y as usize));
            } else {
                x -= 1;
                rev_ops.push(EditOp::Remove(a_offset + x as usize));
            }
        }
    }

    rev_ops.reverse();
    rev_ops
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nautix_diff_{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn diff_identical_files() {
        let dir = unique_temp_dir("identical");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, "line 1\nline 2\nline 3\n").unwrap();
        fs::write(&b, "line 1\nline 2\nline 3\n").unwrap();

        let summary = compute_file_diff_with_options(
            &a,
            &b,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("diff should succeed");
        assert_eq!(summary.added, 0);
        assert_eq!(summary.removed, 0);
        assert_eq!(summary.unchanged, 3);
        assert!(!summary.truncated);
        assert!(!summary.truncated_by_lines);
        assert!(!summary.truncated_by_bytes);
        assert!(!summary.is_binary());
        assert!(summary.truncation_reason.is_none());
        assert_eq!(summary.rows.len(), 3);
        assert!(summary.rows.iter().all(|r| r.tag == DiffTag::Equal));
        assert_eq!(summary.rows[0].left_line, Some(1));
        assert_eq!(summary.rows[2].right_line, Some(3));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_added_removed_and_modified_lines() {
        let dir = unique_temp_dir("modified");
        let a = dir.join("old.rs");
        let b = dir.join("new.rs");
        fs::write(&a, "fn main() {\n    let x = 1;\n    println!(\"old\");\n}\n").unwrap();
        fs::write(
            &b,
            "fn main() {\n    let x = 1;\n    println!(\"new\");\n    println!(\"extra\");\n}\n",
        )
        .unwrap();

        let summary = compute_file_diff_with_options(
            &a,
            &b,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("diff should succeed");
        assert_eq!(summary.unchanged, 3);
        assert_eq!(summary.removed, 1);
        assert_eq!(summary.added, 2);
        assert!(!summary.truncated);
        assert!(!summary.is_binary());

        assert!(summary
            .rows
            .iter()
            .any(|r| r.tag == DiffTag::Removed && r.left_text.contains("old") && r.left_line == Some(3)));
        assert!(summary
            .rows
            .iter()
            .any(|r| r.tag == DiffTag::Added && r.right_text.contains("new") && r.right_line == Some(3)));
        assert!(summary
            .rows
            .iter()
            .any(|r| r.tag == DiffTag::Added && r.right_text.contains("extra") && r.right_line == Some(4)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_detects_nul_and_non_utf8_binary_files_gracefully() {
        let dir = unique_temp_dir("binary");
        let nul_bin = dir.join("a.bin");
        let non_utf8 = dir.join("latin1.bin");
        let text = dir.join("b.txt");
        fs::write(&nul_bin, [0x89, b'P', b'N', b'G', 0x00, 0x01]).unwrap();
        fs::write(&non_utf8, [0xFF, 0xFE, 0xFD, 0x80, 0x81, b'\n']).unwrap();
        fs::write(&text, "plain text\n").unwrap();

        let left_bin = compute_file_diff_with_options(
            &nul_bin,
            &text,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("binary diff returns summary");
        assert!(left_bin.is_binary());
        assert!(left_bin.left_is_binary);
        assert!(!left_bin.right_is_binary);
        assert!(left_bin.rows.is_empty());
        assert_eq!(left_bin.left_total_bytes, 6);
        assert!(
            left_bin
                .truncation_reason
                .as_deref()
                .is_some_and(|s| s.to_lowercase().contains("binary"))
        );

        let right_bin = compute_file_diff_with_options(
            &text,
            &non_utf8,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("non-utf8 returns summary");
        assert!(right_bin.is_binary());
        assert!(!right_bin.left_is_binary);
        assert!(right_bin.right_is_binary);
        assert!(right_bin.rows.is_empty());

        let both_bin = compute_file_diff_with_options(
            &nul_bin,
            &non_utf8,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("both binary returns summary");
        assert!(both_bin.left_is_binary && both_bin.right_is_binary);
        assert!(
            both_bin
                .truncation_reason
                .as_deref()
                .is_some_and(|s| s.contains("Both files"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_respects_max_lines_and_max_bytes_truncation_without_loading_full_file() {
        let dir = unique_temp_dir("truncate");
        let a = dir.join("big_a.txt");
        let b = dir.join("big_b.txt");
        let content_a: String = (0..100).map(|i| format!("line {i}\n")).collect();
        let content_b: String = (0..100).map(|i| format!("line {i}\n")).collect();
        fs::write(&a, content_a).unwrap();
        fs::write(&b, content_b).unwrap();

        let summary = compute_file_diff_with_options(
            &a,
            &b,
            DiffOptions {
                max_lines: 25,
                ..DiffOptions::default()
            },
        )
        .expect("diff should succeed");
        assert!(summary.truncated);
        assert!(summary.truncated_by_lines);
        assert!(!summary.truncated_by_bytes);
        assert_eq!(summary.unchanged, 25);
        assert_eq!(summary.rows.len(), 25);
        assert!(summary.truncation_reason.as_deref().unwrap().contains("25-line"));

        // Large file exceeding byte cap with multi-byte UTF-8 characters near boundary
        let huge_a = dir.join("huge_a.txt");
        let huge_b = dir.join("huge_b.txt");
        let chunk = "héllo world 日本語 0123456789abcdef\n";
        let big_payload = chunk.repeat(500);
        fs::write(&huge_a, &big_payload).unwrap();
        fs::write(&huge_b, format!("changed header\n{big_payload}")).unwrap();

        // Tiny byte cap (1000 bytes) must truncate by bytes without flagging valid UTF-8 as binary.
        let byte_capped = compute_file_diff_with_options(
            &huge_a,
            &huge_b,
            DiffOptions {
                max_lines: 5000,
                max_bytes: 1000,
                ..DiffOptions::default()
            },
        )
        .expect("byte-capped diff");
        assert!(!byte_capped.is_binary());
        assert!(byte_capped.truncated);
        assert!(byte_capped.truncated_by_bytes);
        assert!(byte_capped.left_total_bytes > 10_000);
        assert!(byte_capped.added >= 1);
        assert!(
            byte_capped
                .truncation_reason
                .as_deref()
                .is_some_and(|s| s.contains("read cap"))
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_rejects_fifo_without_blocking() {
        let dir = unique_temp_dir("fifo");
        let fifo = dir.join("pipe.fifo");
        let regular = dir.join("regular.txt");
        fs::write(&regular, "hello\n").unwrap();

        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            let err = compute_file_diff_with_options(
                &fifo,
                &regular,
                DiffOptions {
                    max_lines: 100,
                    ..DiffOptions::default()
                },
            )
            .unwrap_err();
            assert!(err.contains("non-regular"), "unexpected error: {err}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn more_after_sniff_tolerates_utf8_straddling_8k_and_supports_decimal_and_gvfs_guard() {
        let dir = unique_temp_dir("sniff-utf8");
        let a = dir.join("straddle_a.txt");
        let b = dir.join("straddle_b.txt");

        // Place a 3-byte UTF-8 character ('日' = E6 97 A5) straddling byte index 8192.
        let mut payload = vec![b'a'; BINARY_SNIFF_BYTES - 1];
        payload.extend_from_slice("日\nsecond line\n".as_bytes());
        fs::write(&a, &payload).unwrap();
        let mut payload_b = payload.clone();
        payload_b.extend_from_slice(b"third line\n");
        fs::write(&b, &payload_b).unwrap();

        let summary = compute_file_diff_with_options(
            &a,
            &b,
            DiffOptions {
                max_lines: 2000,
                ..DiffOptions::default()
            },
        )
        .expect("straddling UTF-8 must diff cleanly");
        assert!(!summary.is_binary(), "valid UTF-8 straddling 8 KiB must not be flagged binary");
        assert_eq!(summary.added, 1);

        // Directly verify that `more_after_sniff` uses `sniff_buf.len() == sniff_limit` logic:
        // a buffer ending with incomplete UTF-8 at exact sniff limit is tolerated, while a shorter
        // buffer (true EOF) is rejected as binary.
        let partial_at_limit = &payload[..BINARY_SNIFF_BYTES];
        assert!(!is_binary_chunk(partial_at_limit, partial_at_limit.len() == BINARY_SNIFF_BYTES));
        assert!(is_binary_chunk(partial_at_limit, false));

        // Decimal size formatting option formats binary/truncation banner in KB instead of KiB.
        let bin = dir.join("bin.dat");
        fs::write(&bin, vec![0u8; 2048]).unwrap();
        let dec_bin = compute_file_diff_with_options(
            &bin,
            &a,
            DiffOptions {
                size_decimal: true,
                ..DiffOptions::default()
            },
        )
        .unwrap();
        assert!(dec_bin.is_binary());
        assert!(
            dec_bin
                .truncation_reason
                .as_deref()
                .is_some_and(|s| s.contains("KB")),
            "expected decimal KB unit in banner: {:?}",
            dec_bin.truncation_reason
        );

        // GVFS guard blocks remote FUSE paths cleanly.
        let gvfs = Path::new("/run/user/1000/gvfs/sftp:host=example/file.txt");
        let gvfs_err = compute_file_diff_with_options(
            gvfs,
            &a,
            DiffOptions {
                max_lines: 100,
                ..DiffOptions::default()
            },
        )
        .unwrap_err();
        assert!(gvfs_err.contains("GVFS"), "unexpected GVFS error: {gvfs_err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn byte_cap_cutting_multibyte_char_at_line_start_does_not_push_empty_line() {
        let dir = unique_temp_dir("utf8-line-start-cap");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        // Line 1 is "ab\n" (3 bytes). Line 2 starts with 3-byte '日' (E6 97 A5).
        // With max_bytes = 4, only the first byte of '日' fits in line 2, trimming to empty.
        fs::write(&a, "ab\n日\n").unwrap();
        fs::write(&b, "ab\n日\n").unwrap();

        let summary = compute_file_diff_with_options(
            &a,
            &b,
            DiffOptions {
                max_lines: 100,
                max_bytes: 4,
                ..DiffOptions::default()
            },
        )
        .expect("diff should truncate cleanly without spurious empty line");
        assert!(summary.truncated_by_bytes);
        assert!(!summary.is_binary());
        assert_eq!(summary.rows.len(), 1);
        assert_eq!(summary.rows[0].left_text, "ab");

        let _ = fs::remove_dir_all(&dir);
    }
}
