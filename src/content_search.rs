#[cfg(unix)]
use std::collections::HashSet;
#[cfg(unix)]
use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Cursor, Read};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Child;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::mpsc;
use std::time::{Duration, Instant};

const MAX_MATCHES_PER_FILE: usize = 3;
const FALLBACK_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
const FALLBACK_MAX_VISITED_ENTRIES: usize = 50_000;
const BINARY_SNIFF_BYTES: usize = 8192;
const MAX_SNIPPET_CHARS: usize = 200;
const MAX_LINE_BYTES: usize = 64 * 1024;
const RG_SEARCH_TIMEOUT: Duration = Duration::from_secs(15);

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
    search_file_contents_with_cancel(
        root,
        query,
        include_hidden,
        max_results,
        &AtomicBool::new(false),
    )
}

/// Cancellable variant of [`search_file_contents`].
/// Guards GVFS paths, bounds line buffers to prevent OOM on minified single-line files,
/// isolates `rg` in its own process group (`process_group(0)`), and kills the process group
/// on cancellation, timeout, result limit, or drop.
pub fn search_file_contents_with_cancel(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    cancel: &AtomicBool,
) -> Vec<ContentMatch> {
    let query = query.trim();
    if query.is_empty()
        || max_results == 0
        || cancel.load(Ordering::Relaxed)
        || crate::fs_ops::is_gvfs_path(root)
        || !root.exists()
    {
        return Vec::new();
    }

    if let Some(matches) = search_with_rg_bin(
        Path::new("rg"),
        root,
        query,
        include_hidden,
        max_results,
        cancel,
        RG_SEARCH_TIMEOUT,
    ) {
        return matches;
    }

    search_file_contents_fallback_with_cancel(root, query, include_hidden, max_results, cancel)
}

#[cfg(unix)]
struct ChildProcessGroupGuard {
    child: Option<Child>,
}

#[cfg(unix)]
impl ChildProcessGroupGuard {
    fn new(child: Child) -> Self {
        Self { child: Some(child) }
    }

    fn kill_and_wait(&mut self) {
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as libc::pid_t;
            if pid > 0 {
                // SAFETY: child was spawned with `process_group(0)`, so its PGID equals its PID.
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        }
    }

    fn wait_clean(&mut self) -> Option<std::process::ExitStatus> {
        self.child.take().and_then(|mut c| c.wait().ok())
    }
}

#[cfg(unix)]
impl Drop for ChildProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_and_wait();
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: libc::c_int) -> bool {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 {
            return false;
        }
        libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    }
}

#[cfg(unix)]
enum BoundedReadOutcome {
    Line,
    Eof,
    CancelledOrTimedOut,
    Error,
}

fn build_rg_command(rg_bin: &Path, root: &Path, query: &str, include_hidden: bool) -> Command {
    let mut cmd = Command::new(rg_bin);
    cmd.args([
        "--null",
        "--no-heading",
        "--with-filename",
        "--line-number",
        "--color=never",
        "--max-count=3",
        "--max-columns=400",
        "--max-columns-preview",
        "-i",
        "--fixed-strings",
    ]);
    if include_hidden {
        cmd.arg("--hidden");
    }
    cmd.arg("--").arg(query).arg(root);
    cmd
}

#[cfg(unix)]
fn read_bounded_until_nonblocking<R: BufRead>(
    reader: &mut R,
    fd: libc::c_int,
    delim: u8,
    out: &mut Vec<u8>,
    max_bytes: usize,
    cancel: &AtomicBool,
    deadline: Instant,
) -> (BoundedReadOutcome, bool) {
    out.clear();
    let mut total_read = 0usize;
    let mut truncated = false;

    loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            return (BoundedReadOutcome::CancelledOrTimedOut, truncated);
        }

        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                let now = Instant::now();
                if now >= deadline || cancel.load(Ordering::Relaxed) {
                    return (BoundedReadOutcome::CancelledOrTimedOut, truncated);
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(50) as libc::c_int;
                let mut pfd = libc::pollfd {
                    fd,
                    events: libc::POLLIN,
                    revents: 0,
                };
                let _ = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
                continue;
            }
            Err(_) => return (BoundedReadOutcome::Error, truncated),
        };

        if buf.is_empty() {
            return if total_read == 0 {
                (BoundedReadOutcome::Eof, truncated)
            } else {
                (BoundedReadOutcome::Line, truncated)
            };
        }

        if let Some(pos) = buf.iter().position(|&b| b == delim) {
            if pos > 0 {
                if out.len() < max_bytes {
                    let allowed = (max_bytes - out.len()).min(pos);
                    out.extend_from_slice(&buf[..allowed]);
                    if allowed < pos {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            reader.consume(pos + 1);
            return (BoundedReadOutcome::Line, truncated);
        }

        let avail = buf.len();
        if out.len() < max_bytes {
            let allowed = (max_bytes - out.len()).min(avail);
            out.extend_from_slice(&buf[..allowed]);
            if allowed < avail {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        reader.consume(avail);
        total_read = total_read.saturating_add(avail);
    }
}

#[cfg(any(windows, test))]
fn read_bounded_until<R: BufRead>(
    reader: &mut R,
    delim: u8,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(usize, bool)> {
    out.clear();
    let mut total_read = 0usize;
    let mut truncated = false;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok((total_read, truncated));
        }
        if let Some(pos) = buf.iter().position(|&b| b == delim) {
            if pos > 0 {
                if out.len() < max_bytes {
                    let allowed = (max_bytes - out.len()).min(pos);
                    out.extend_from_slice(&buf[..allowed]);
                    if allowed < pos {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            reader.consume(pos + 1);
            total_read = total_read.saturating_add(pos + 1);
            return Ok((total_read, truncated));
        }
        let avail = buf.len();
        if out.len() < max_bytes {
            let allowed = (max_bytes - out.len()).min(avail);
            out.extend_from_slice(&buf[..allowed]);
            if allowed < avail {
                truncated = true;
            }
        } else {
            truncated = true;
        }
        reader.consume(avail);
        total_read = total_read.saturating_add(avail);
    }
}

#[cfg(any(windows, test))]
fn read_next_rg_nul_record<R: BufRead>(
    reader: &mut R,
    path_buf: &mut Vec<u8>,
    line_buf: &mut Vec<u8>,
) -> io::Result<Option<Option<ContentMatch>>> {
    let (pn, path_truncated) = read_bounded_until(reader, 0, path_buf, MAX_LINE_BYTES)?;
    if pn == 0 {
        return Ok(None);
    }
    let (ln, _) = read_bounded_until(reader, b'\n', line_buf, MAX_LINE_BYTES)?;
    if ln == 0 {
        return Ok(None);
    }
    if path_truncated {
        return Ok(Some(None));
    }
    Ok(Some(parse_rg_nul_record(path_buf, line_buf)))
}

fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<usize> {
    out.clear();
    let mut total_read = 0usize;
    loop {
        let buf = match reader.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if buf.is_empty() {
            return Ok(total_read);
        }
        if let Some(nl_pos) = buf.iter().position(|&b| b == b'\n') {
            let take_len = nl_pos + 1;
            if out.len() < max_bytes {
                let allowed = (max_bytes - out.len()).min(take_len);
                out.extend_from_slice(&buf[..allowed]);
            }
            reader.consume(take_len);
            total_read = total_read.saturating_add(take_len);
            return Ok(total_read);
        }
        let avail = buf.len();
        if out.len() < max_bytes {
            let allowed = (max_bytes - out.len()).min(avail);
            out.extend_from_slice(&buf[..allowed]);
        }
        reader.consume(avail);
        total_read = total_read.saturating_add(avail);
    }
}

#[cfg(unix)]
fn search_with_rg_bin(
    rg_bin: &Path,
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Option<Vec<ContentMatch>> {
    let mut cmd = build_rg_command(rg_bin, root, query, include_hidden);
    cmd.process_group(0);

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let stdout = child.stdout.take()?;
    let stdout_fd = stdout.as_raw_fd();
    let _ = set_nonblocking(stdout_fd);
    let mut guard = ChildProcessGroupGuard::new(child);

    let mut reader = BufReader::new(stdout);
    let mut path_buf = Vec::with_capacity(256);
    let mut line_buf = Vec::with_capacity(512);
    let mut results = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut stop_early = false;

    loop {
        // Two-phase NUL-safe framing: read raw path bytes up to `\0` first (preserving `\n`
        // inside filenames), then read `<line_number>:<snippet>` up to `\n`.
        let (path_outcome, path_truncated) = read_bounded_until_nonblocking(
            &mut reader,
            stdout_fd,
            0,
            &mut path_buf,
            MAX_LINE_BYTES,
            cancel,
            deadline,
        );
        match path_outcome {
            BoundedReadOutcome::Line => {}
            BoundedReadOutcome::Eof => break,
            BoundedReadOutcome::CancelledOrTimedOut | BoundedReadOutcome::Error => {
                stop_early = true;
                break;
            }
        }
        let (line_outcome, _) = read_bounded_until_nonblocking(
            &mut reader,
            stdout_fd,
            b'\n',
            &mut line_buf,
            MAX_LINE_BYTES,
            cancel,
            deadline,
        );
        match line_outcome {
            BoundedReadOutcome::Line => {
                if !path_truncated
                    && let Some(m) = parse_rg_nul_record(&path_buf, &line_buf)
                {
                    results.push(m);
                    if results.len() >= max_results {
                        stop_early = true;
                        break;
                    }
                }
            }
            BoundedReadOutcome::Eof => break,
            BoundedReadOutcome::CancelledOrTimedOut | BoundedReadOutcome::Error => {
                stop_early = true;
                break;
            }
        }
    }

    if stop_early {
        guard.kill_and_wait();
        if cancel.load(Ordering::Relaxed) {
            return Some(Vec::new());
        }
        return Some(results);
    }

    // rg exit codes: 0 = matches found, 1 = no matches, 2 = partial/fatal error (e.g. unreadable
    // subdir). Do NOT fall back to a redundant full pure-Rust walk when rg itself ran.
    let _ = guard.wait_clean();
    Some(results)
}

fn parse_rg_nul_record(path_bytes: &[u8], mut line_rest: &[u8]) -> Option<ContentMatch> {
    if path_bytes.is_empty() {
        return None;
    }
    if line_rest.last() == Some(&b'\n') {
        line_rest = &line_rest[..line_rest.len() - 1];
    }
    if line_rest.last() == Some(&b'\r') {
        line_rest = &line_rest[..line_rest.len() - 1];
    }
    let colon_idx = line_rest.iter().position(|&b| b == b':')?;
    if colon_idx == 0 {
        return None;
    }
    let line_num_bytes = &line_rest[..colon_idx];
    if !line_num_bytes.iter().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let line_number = std::str::from_utf8(line_num_bytes).ok()?.parse::<usize>().ok()?;
    #[cfg(unix)]
    let path = PathBuf::from(OsStr::from_bytes(path_bytes));
    #[cfg(not(unix))]
    let path = PathBuf::from(String::from_utf8_lossy(path_bytes).into_owned());
    let snippet_raw = String::from_utf8_lossy(&line_rest[colon_idx + 1..]);
    let snippet = clean_snippet(&snippet_raw);
    Some(ContentMatch {
        path,
        line_number,
        snippet,
    })
}

#[cfg(all(test, unix))]
fn parse_rg_nul_line(raw: &[u8]) -> Option<ContentMatch> {
    let nul_idx = raw.iter().position(|&b| b == 0)?;
    parse_rg_nul_record(&raw[..nul_idx], &raw[nul_idx + 1..])
}

fn is_pseudo_fs_path(path: &Path) -> bool {
    path == Path::new("/proc")
        || path.starts_with("/proc/")
        || path == Path::new("/sys")
        || path.starts_with("/sys/")
        || path == Path::new("/dev")
        || path.starts_with("/dev/")
}

fn search_file_contents_fallback_with_cancel(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    cancel: &AtomicBool,
) -> Vec<ContentMatch> {
    if cancel.load(Ordering::Relaxed)
        || crate::fs_ops::is_gvfs_path(root)
        || is_pseudo_fs_path(root)
    {
        return Vec::new();
    }

    let needle = query.to_lowercase();
    let mut results = Vec::new();
    if root.is_file() {
        search_single_file(root, &needle, max_results, cancel, &mut results);
        return results;
    }

    #[cfg(unix)]
    let mut seen_dir_inodes: HashSet<(u64, u64)> = HashSet::new();
    #[cfg(unix)]
    if let Ok(root_meta) = std::fs::metadata(root) {
        seen_dir_inodes.insert((root_meta.dev(), root_meta.ino()));
    }

    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed)
            || results.len() >= max_results
            || visited >= FALLBACK_MAX_VISITED_ENTRIES
        {
            break;
        }
        if crate::fs_ops::is_gvfs_path(&dir) || is_pseudo_fs_path(&dir) {
            continue;
        }
        let Ok(read_dir) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut entries: Vec<PathBuf> = Vec::new();
        for entry in read_dir {
            if cancel.load(Ordering::Relaxed)
                || visited.saturating_add(entries.len()) >= FALLBACK_MAX_VISITED_ENTRIES
            {
                break;
            }
            if let Ok(e) = entry {
                entries.push(e.path());
            }
        }
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        entries.sort();

        for path in entries {
            if cancel.load(Ordering::Relaxed)
                || results.len() >= max_results
                || visited >= FALLBACK_MAX_VISITED_ENTRIES
            {
                break;
            }
            visited += 1;
            #[cfg(unix)]
            let (is_git, is_hidden) = {
                let Some(name_bytes) = path.file_name().map(|n| n.as_bytes()) else {
                    continue;
                };
                (name_bytes == b".git", name_bytes.starts_with(b"."))
            };
            #[cfg(not(unix))]
            let (is_git, is_hidden) = {
                let Some(name_s) = path.file_name().map(|n| n.to_string_lossy()) else {
                    continue;
                };
                (name_s == ".git", name_s.starts_with('.'))
            };
            if is_git {
                continue;
            }
            if !include_hidden && is_hidden {
                continue;
            }
            if crate::fs_ops::is_gvfs_path(&path) || is_pseudo_fs_path(&path) {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                #[cfg(unix)]
                if !seen_dir_inodes.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                stack.push(path);
            } else if meta.is_file() && meta.len() <= FALLBACK_MAX_FILE_BYTES {
                search_single_file(&path, &needle, max_results, cancel, &mut results);
            }
        }
    }

    results
}

fn search_single_file(
    path: &Path,
    needle_lower: &str,
    max_results: usize,
    cancel: &AtomicBool,
    results: &mut Vec<ContentMatch>,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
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
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return,
        }
    }
    if sniff[..sniff_len].contains(&0u8) {
        return;
    }

    let remaining = FALLBACK_MAX_FILE_BYTES.saturating_sub(sniff_len as u64);
    let chained = Cursor::new(sniff[..sniff_len].to_vec()).chain(file.take(remaining));
    let mut reader = BufReader::new(chained);
    let mut raw_line = Vec::with_capacity(512);
    let mut line_idx = 0usize;
    let mut file_matches = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed)
            || results.len() >= max_results
            || file_matches >= MAX_MATCHES_PER_FILE
        {
            break;
        }
        let Ok(n) = read_bounded_line(&mut reader, &mut raw_line, MAX_LINE_BYTES) else {
            break;
        };
        if n == 0 {
            break;
        }
        line_idx += 1;
        if raw_line.last() == Some(&b'\n') {
            raw_line.pop();
        }
        if raw_line.last() == Some(&b'\r') {
            raw_line.pop();
        }
        let line = String::from_utf8_lossy(&raw_line);
        if crate::fs_ops::contains_ignore_case(&line, needle_lower) {
            results.push(ContentMatch {
                path: path.to_path_buf(),
                line_number: line_idx,
                snippet: clean_snippet(&line),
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

#[cfg(windows)]
fn search_with_rg_bin(
    rg_bin: &Path,
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    cancel: &AtomicBool,
    timeout: Duration,
) -> Option<Vec<ContentMatch>> {
    use std::os::windows::process::CommandExt;

    let mut cmd = build_rg_command(rg_bin, root, query, include_hidden);
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;

    let (tx, rx) = mpsc::sync_channel::<ContentMatch>(max_results.clamp(1, 1024));
    let _reader = std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut path_buf = Vec::with_capacity(256);
        let mut line_buf = Vec::with_capacity(512);
        while let Ok(Some(maybe_match)) =
            read_next_rg_nul_record(&mut reader, &mut path_buf, &mut line_buf)
        {
            if let Some(m) = maybe_match
                && tx.send(m).is_err()
            {
                break;
            }
        }
    });

    let mut results = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut eof = false;

    loop {
        if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
            break;
        }
        match rx.recv_timeout(Duration::from_millis(25)) {
            Ok(m) => {
                results.push(m);
                if results.len() >= max_results {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                eof = true;
                break;
            }
        }
    }

    drop(rx);
    if !eof {
        let _ = child.kill();
        let _ = child.wait();
        if cancel.load(Ordering::Relaxed) {
            return Some(Vec::new());
        }
        return Some(results);
    }

    let _ = child.wait();
    Some(results)
}

#[cfg(not(any(unix, windows)))]
fn search_with_rg_bin(
    _rg_bin: &Path,
    _root: &Path,
    _query: &str,
    _include_hidden: bool,
    _max_results: usize,
    _cancel: &AtomicBool,
    _timeout: Duration,
) -> Option<Vec<ContentMatch>> {
    None
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn search_file_contents_fallback(
        root: &Path,
        query: &str,
        include_hidden: bool,
        max_results: usize,
    ) -> Vec<ContentMatch> {
        search_file_contents_fallback_with_cancel(
            root,
            query,
            include_hidden,
            max_results,
            &AtomicBool::new(false),
        )
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-search-test-{tag}-{}-{nanos}",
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

    #[test]
    fn parses_paths_with_colon_digits_and_non_utf8_filenames() {
        let dir = unique_temp_dir("colon-nonutf8");
        let ts_dir = dir.join("backup_12:30:45");
        std::fs::create_dir_all(&ts_dir).unwrap();
        let colon_file = ts_dir.join("a.txt");
        std::fs::write(&colon_file, "line1\nline2\nline3\nline4\ntarget_colon_hit\n").unwrap();

        let non_utf8_file = dir.join(OsStr::from_bytes(b"doc_\xff_test.txt"));
        std::fs::write(&non_utf8_file, "nonutf8_target_hit\n").unwrap();

        // Direct NUL parser check for colon-digits + non-UTF-8 path bytes.
        let mut raw = b"backup_12:30:45/a.txt".to_vec();
        raw.push(0);
        raw.extend_from_slice(b"5:target_colon_hit");
        let parsed = parse_rg_nul_line(&raw).expect("must parse NUL-delimited rg output");
        assert_eq!(parsed.path, PathBuf::from("backup_12:30:45/a.txt"));
        assert_eq!(parsed.line_number, 5);
        assert_eq!(parsed.snippet, "target_colon_hit");

        // End-to-end with rg (and fallback) on timestamped dir + non-UTF-8 path.
        let hits = search_file_contents(&dir, "target_colon_hit", false, 20);
        assert_eq!(hits.len(), 1, "colon path must match cleanly: {hits:?}");
        assert_eq!(hits[0].path, colon_file);
        assert_eq!(hits[0].line_number, 5);

        let non_utf8_hits = search_file_contents(&dir, "nonutf8_target_hit", false, 20);
        assert_eq!(non_utf8_hits.len(), 1);
        assert_eq!(non_utf8_hits[0].path, non_utf8_file);

        let fb_non_utf8 =
            search_file_contents_fallback(&dir, "nonutf8_target_hit", false, 20);
        assert_eq!(fb_non_utf8.len(), 1);
        assert_eq!(fb_non_utf8[0].path, non_utf8_file);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bounds_huge_minified_lines_and_handles_rg_exit_code_2_without_fallback() {
        use std::os::unix::fs::PermissionsExt;

        // 1. read_bounded_line caps buffer size and drains remainder to newline.
        let mut huge = vec![b'x'; MAX_LINE_BYTES * 4];
        huge.push(b'\n');
        huge.extend_from_slice(b"second_line\n");
        let mut reader = BufReader::new(Cursor::new(huge));
        let mut buf = Vec::new();
        let read1 = read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES).unwrap();
        assert_eq!(read1, MAX_LINE_BYTES * 4 + 1);
        assert_eq!(buf.len(), MAX_LINE_BYTES);
        let read2 = read_bounded_line(&mut reader, &mut buf, MAX_LINE_BYTES).unwrap();
        assert_eq!(read2, b"second_line\n".len());
        assert_eq!(buf, b"second_line\n");

        // 2. rg exit code 2 with 0 matches returns Some(vec![]) instead of None (no fallback).
        let dir = unique_temp_dir("rg-exit2");
        let fake_rg = dir.join("fake_rg.sh");
        std::fs::write(&fake_rg, "#!/bin/sh\nexit 2\n").unwrap();
        std::fs::set_permissions(&fake_rg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let res = search_with_rg_bin(
            &fake_rg,
            &dir,
            "anything",
            false,
            20,
            &AtomicBool::new(false),
            Duration::from_secs(5),
        );
        assert_eq!(
            res,
            Some(Vec::new()),
            "rg exit code 2 must return Some(empty) rather than triggering redundant fallback"
        );

        // 3. Cancellation stops a slow rg process cleanly and returns promptly.
        let slow_rg = dir.join("slow_rg.sh");
        std::fs::write(&slow_rg, "#!/bin/sh\nsleep 30\n").unwrap();
        std::fs::set_permissions(&slow_rg, std::fs::Permissions::from_mode(0o755)).unwrap();

        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_bg = Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            cancel_bg.store(true, Ordering::Relaxed);
        });
        let started = Instant::now();
        let cancelled = search_with_rg_bin(
            &slow_rg,
            &dir,
            "anything",
            false,
            20,
            &cancel,
            Duration::from_secs(10),
        );
        let _ = trigger.join();
        assert_eq!(cancelled, Some(Vec::new()));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "cancelled rg must be killed promptly, elapsed: {:?}",
            started.elapsed()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rg_nul_framing_preserves_newlines_inside_filenames() {
        let stream = b"dir/line1\nline2.txt\x0012:needle inside\nother.txt\x003:second hit\n";
        let mut reader = BufReader::new(Cursor::new(&stream[..]));
        let mut path_buf = Vec::new();
        let mut line_buf = Vec::new();

        let first = read_next_rg_nul_record(&mut reader, &mut path_buf, &mut line_buf)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(first.path, PathBuf::from("dir/line1\nline2.txt"));
        assert_eq!(first.line_number, 12);
        assert_eq!(first.snippet, "needle inside");

        let second = read_next_rg_nul_record(&mut reader, &mut path_buf, &mut line_buf)
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(second.path, PathBuf::from("other.txt"));
        assert_eq!(second.line_number, 3);
        assert_eq!(second.snippet, "second hit");

        assert!(
            read_next_rg_nul_record(&mut reader, &mut path_buf, &mut line_buf)
                .unwrap()
                .is_none()
        );

        let dir = unique_temp_dir("rg-newline-name");
        let nl_file = dir.join("has\nnewline.txt");
        std::fs::write(&nl_file, "alpha\nunique_nl_token\n").unwrap();
        let hits = search_file_contents(&dir, "unique_nl_token", false, 10);
        assert_eq!(hits.len(), 1, "newline filename must match cleanly: {hits:?}");
        assert_eq!(hits[0].path, nl_file);
        assert_eq!(hits[0].line_number, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
