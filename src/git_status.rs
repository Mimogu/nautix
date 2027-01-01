use std::collections::HashMap;
use std::ffi::OsStr;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::Duration;

const GIT_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_GIT_STDOUT_BYTES: usize = 8 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GitFileState {
    Modified,
    Added,
    Deleted,
    Renamed,
    Untracked,
    Conflict,
}

impl GitFileState {
    pub fn badge(self) -> &'static str {
        match self {
            Self::Modified => "M",
            Self::Added => "A",
            Self::Deleted => "D",
            Self::Renamed => "R",
            Self::Untracked => "?",
            Self::Conflict => "!",
        }
    }

    /// Higher priority wins when propagating child file states up to parent directories.
    pub fn priority(self) -> u8 {
        match self {
            Self::Conflict => 6,
            Self::Modified => 5,
            Self::Added => 4,
            Self::Deleted => 3,
            Self::Renamed => 2,
            Self::Untracked => 1,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitDirStatus {
    pub repo_root: PathBuf,
    pub branch: String,
    pub dirty_count: usize,
    pub states: HashMap<PathBuf, GitFileState>,
}

pub struct GitWorker {
    req_tx: Sender<(u64, PathBuf)>,
    res_rx: Receiver<(u64, PathBuf, Option<GitDirStatus>)>,
    latest_gen: Arc<AtomicU64>,
}

impl GitWorker {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<(u64, PathBuf)>();
        let (res_tx, res_rx) = mpsc::channel::<(u64, PathBuf, Option<GitDirStatus>)>();
        let latest_gen = Arc::new(AtomicU64::new(0));
        let worker_gen = Arc::clone(&latest_gen);

        let _ = thread::Builder::new()
            .name("nautix-git-status".to_owned())
            .spawn(move || {
                while let Ok((mut generation, mut dir)) = req_rx.recv() {
                    // Coalesce bursty navigation requests and process only the latest directory.
                    while let Ok((newer_gen, newer_dir)) = req_rx.try_recv() {
                        generation = newer_gen;
                        dir = newer_dir;
                    }
                    if worker_gen.load(Ordering::SeqCst) != generation {
                        continue;
                    }
                    let status = query_git_status(&dir);
                    if worker_gen.load(Ordering::SeqCst) != generation {
                        continue;
                    }
                    if res_tx.send((generation, dir, status)).is_err() {
                        break;
                    }
                    repaint_ctx.request_repaint();
                }
            });

        Self {
            req_tx,
            res_rx,
            latest_gen,
        }
    }

    pub fn request(&self, dir: PathBuf) {
        let generation = self.latest_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.req_tx.send((generation, dir));
    }

    pub fn poll(&self) -> Option<(PathBuf, Option<GitDirStatus>)> {
        let current = self.latest_gen.load(Ordering::SeqCst);
        let mut latest = None;
        while let Ok((generation, dir, status)) = self.res_rx.try_recv() {
            if generation == current {
                latest = Some((dir, status));
            }
        }
        latest
    }
}

fn run_git_output_with_timeout(
    git_bin: &Path,
    dir: &Path,
    args: &[&str],
    timeout: Duration,
) -> Option<Vec<u8>> {
    let mut cmd = Command::new(git_bin);
    // Harden every automatic git invocation:
    // - Disable `core.fsmonitor` to prevent RCE from untrusted `.git/config`.
    // - Disable pager and terminal prompts so background calls never hang.
    // - Disable optional locks so folder browsing never races with user git operations.
    cmd.env("LC_ALL", "C")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-optional-locks",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.pager=cat",
        ])
        .arg("-C")
        .arg(dir)
        .args(args);
    crate::fs_ops::run_command_output_with_timeout(&mut cmd, timeout, MAX_GIT_STDOUT_BYTES)
}

fn strip_trailing_eol(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last == b'\n' || last == b'\r' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

fn strip_trailing_slashes(mut bytes: &[u8]) -> &[u8] {
    while let Some(&last) = bytes.last() {
        if last == b'/' {
            bytes = &bytes[..bytes.len() - 1];
        } else {
            break;
        }
    }
    bytes
}

#[cfg(any(windows, test))]
fn normalize_windows_verbatim_str(raw: &str) -> String {
    let stripped = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\")
        && rest.len() >= 2
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
    {
        rest.to_owned()
    } else {
        raw.to_owned()
    };
    stripped.replace('/', "\\")
}

#[cfg(any(windows, test))]
fn join_windows_git_path(base: &str, rel_posix: &str) -> String {
    let mut out = normalize_windows_verbatim_str(base);
    while out.ends_with('\\') && out.len() > 3 {
        out.pop();
    }
    for seg in rel_posix.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if !out.ends_with('\\') {
            out.push('\\');
        }
        out.push_str(seg);
    }
    out
}

/// Runs `git status --porcelain=v1 -z -b -unormal` synchronously for `dir`.
/// Returns `None` if `dir` is on a GVFS FUSE mount, is not inside a git repository,
/// or `git` cannot be executed within the timeout.
pub fn query_git_status(dir: &Path) -> Option<GitDirStatus> {
    query_git_status_with(dir, Path::new("git"), GIT_CMD_TIMEOUT)
}

fn query_git_status_with(dir: &Path, git_bin: &Path, timeout: Duration) -> Option<GitDirStatus> {
    if crate::fs_ops::is_gvfs_path(dir) {
        return None;
    }
    if !dir.exists() {
        return None;
    }

    let toplevel_stdout =
        run_git_output_with_timeout(git_bin, dir, &["rev-parse", "--show-toplevel"], timeout)?;

    let root_bytes = strip_trailing_eol(&toplevel_stdout);
    if root_bytes.is_empty() {
        return None;
    }
    #[cfg(unix)]
    let repo_root = PathBuf::from(OsStr::from_bytes(root_bytes));
    #[cfg(windows)]
    let repo_root = PathBuf::from(normalize_windows_verbatim_str(&String::from_utf8_lossy(
        root_bytes,
    )));
    #[cfg(not(any(unix, windows)))]
    let repo_root = PathBuf::from(String::from_utf8_lossy(root_bytes).into_owned());
    let canon_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    #[cfg(windows)]
    let canon_root = PathBuf::from(normalize_windows_verbatim_str(&canon_root.to_string_lossy()));
    #[cfg(windows)]
    let canon_dir = PathBuf::from(normalize_windows_verbatim_str(&canon_dir.to_string_lossy()));

    let status_stdout = run_git_output_with_timeout(
        git_bin,
        dir,
        &["status", "--porcelain=v1", "-z", "-b", "-unormal"],
        timeout,
    )?;

    let (mut branch, parsed_entries) = parse_porcelain_v1_z(&status_stdout);

    if branch == "HEAD" || branch.starts_with("HEAD (") {
        if let Some(short_sha) = short_head_commit(git_bin, dir, timeout) {
            branch = format!("detached@{short_sha}");
        } else {
            branch = "HEAD (detached)".to_owned();
        }
    }

    let dirty_count = parsed_entries.len();
    let mut states: HashMap<PathBuf, GitFileState> = HashMap::new();
    let mut dir_inside_untracked = false;

    for (rel_path, state, is_dir_entry) in parsed_entries {
        #[cfg(windows)]
        let full_canon = PathBuf::from(join_windows_git_path(
            &canon_root.to_string_lossy(),
            &rel_path.to_string_lossy(),
        ));
        #[cfg(not(windows))]
        let full_canon = canon_root.join(&rel_path);

        // If the user navigated inside an untracked directory reported as `?? subdir/`
        // by `-unormal`, record that so we still display `?` badges on its visible entries.
        if state == GitFileState::Untracked
            && is_dir_entry
            && canon_dir.starts_with(&full_canon)
        {
            dir_inside_untracked = true;
        }

        // Map paths relative to the caller's `dir` (and propagate to parent subfolders inside `dir`).
        if let Ok(rel_in_dir) = full_canon.strip_prefix(&canon_dir) {
            if rel_in_dir.as_os_str().is_empty() {
                continue;
            }
            let direct = dir.join(rel_in_dir);
            merge_state(&mut states, direct, state);

            // Propagate state up through every intermediate directory inside `dir`.
            let mut ancestor = rel_in_dir.parent();
            while let Some(parent_rel) = ancestor {
                if parent_rel.as_os_str().is_empty() {
                    break;
                }
                merge_state(&mut states, dir.join(parent_rel), state);
                ancestor = parent_rel.parent();
            }
        }
    }

    if dir_inside_untracked && let Ok(rd) = std::fs::read_dir(dir) {
        for entry in rd.flatten() {
            if entry.file_name() == OsStr::new(".git") {
                continue;
            }
            merge_state(&mut states, entry.path(), GitFileState::Untracked);
        }
    }

    Some(GitDirStatus {
        repo_root,
        branch,
        dirty_count,
        states,
    })
}

fn short_head_commit(git_bin: &Path, dir: &Path, timeout: Duration) -> Option<String> {
    let stdout =
        run_git_output_with_timeout(git_bin, dir, &["rev-parse", "--short", "HEAD"], timeout)?;
    let sha = String::from_utf8_lossy(&stdout).trim().to_owned();
    if sha.is_empty() { None } else { Some(sha) }
}

fn merge_state(map: &mut HashMap<PathBuf, GitFileState>, path: PathBuf, new_state: GitFileState) {
    match map.get(&path) {
        Some(&existing) if existing.priority() >= new_state.priority() => {}
        _ => {
            map.insert(path, new_state);
        }
    }
}

/// Byte-safe parser for `git status --porcelain=v1 -z -b -unormal`.
///
/// Format specification:
/// - Records are NUL-terminated (`\0`), with raw unquoted paths (preserving spaces,
///   `" -> "`, octal-like sequences, and arbitrary non-UTF-8 bytes).
/// - First record with `-b` starts with `## `.
/// - Status records are `XY <path>\0`.
/// - For rename/copy (`R` or `C` in X or Y), the status record contains the destination
///   path, followed immediately by an extra NUL-terminated source path record (`<orig>\0`)
///   which is consumed and skipped.
fn parse_porcelain_v1_z(output: &[u8]) -> (String, Vec<(PathBuf, GitFileState, bool)>) {
    let mut branch = String::new();
    let mut entries = Vec::new();
    let mut records = output.split(|&b| b == 0);

    while let Some(rec) = records.next() {
        if rec.is_empty() {
            continue;
        }
        if let Some(rest) = rec.strip_prefix(b"## ") {
            branch = parse_branch_header(&String::from_utf8_lossy(rest));
            continue;
        }
        if rec.len() < 4 || rec[2] != b' ' {
            continue;
        }
        let x = rec[0] as char;
        let y = rec[1] as char;
        let is_rename_or_copy = matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C');
        if is_rename_or_copy {
            // In `-z` format, `XY dest\0orig\0`: consume and discard the trailing source path.
            let _ = records.next();
        }
        let Some(state) = classify_xy(x, y) else {
            continue;
        };

        let raw_path = &rec[3..];
        let is_dir_entry = raw_path.ends_with(b"/");
        let trimmed = strip_trailing_slashes(raw_path);
        if !trimmed.is_empty() {
            #[cfg(unix)]
            let p = PathBuf::from(OsStr::from_bytes(trimmed));
            #[cfg(windows)]
            let p = PathBuf::from(String::from_utf8_lossy(trimmed).replace('/', "\\"));
            #[cfg(not(any(unix, windows)))]
            let p = PathBuf::from(String::from_utf8_lossy(trimmed).into_owned());
            entries.push((p, state, is_dir_entry));
        }
    }

    (branch, entries)
}

fn parse_branch_header(header: &str) -> String {
    let h = header.trim();
    if let Some(rest) = h.strip_prefix("No commits yet on ") {
        return rest.trim().to_owned();
    }
    if let Some(rest) = h.strip_prefix("Initial commit on ") {
        return rest.trim().to_owned();
    }
    if let Some((local, _)) = h.split_once("...") {
        return local.trim().to_owned();
    }
    if let Some((local, _)) = h.split_once(" [") {
        return local.trim().to_owned();
    }
    h.to_owned()
}

fn classify_xy(x: char, y: char) -> Option<GitFileState> {
    match (x, y) {
        ('!', '!') => None,
        ('?', '?') => Some(GitFileState::Untracked),
        ('U', _) | (_, 'U') | ('A', 'A') | ('D', 'D') => Some(GitFileState::Conflict),
        ('R', _) | (_, 'R') => Some(GitFileState::Renamed),
        ('D', _) | (_, 'D') => Some(GitFileState::Deleted),
        ('A', _) => Some(GitFileState::Added),
        ('M', _) | (_, 'M') | ('T', _) | (_, 'T') | ('C', _) | (_, 'C') => {
            Some(GitFileState::Modified)
        }
        _ => None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-git-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    fn run_git(dir: &Path, args: &[&str]) {
        let out = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("failed to run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    #[test]
    fn parse_branch_headers_and_porcelain_z_states() {
        assert_eq!(parse_branch_header("main...origin/main [ahead 2]"), "main");
        assert_eq!(parse_branch_header("No commits yet on dev"), "dev");
        assert_eq!(parse_branch_header("feature/ui"), "feature/ui");

        let mut sample = Vec::new();
        sample.extend_from_slice(b"## main...origin/main\0");
        sample.extend_from_slice(b" M src/app.rs\0");
        sample.extend_from_slice(b"A  src/new.rs\0");
        sample.extend_from_slice(b"?? docs/notes.txt\0");
        // Rename where destination itself contains " -> ": dest comes first, orig second.
        sample.extend_from_slice(b"R  new -> dest.txt\0old.txt\0");
        sample.extend_from_slice(b"UU conflict.rs\0");
        // Non-UTF-8 filename and untracked directory entry.
        sample.extend_from_slice(b" M dir/raw\xffname.txt\0");
        sample.extend_from_slice(b"?? untracked_dir/\0");

        let (branch, entries) = parse_porcelain_v1_z(&sample);
        assert_eq!(branch, "main");
        assert_eq!(entries.len(), 7);
        assert_eq!(
            entries[0],
            (PathBuf::from("src/app.rs"), GitFileState::Modified, false)
        );
        assert_eq!(
            entries[1],
            (PathBuf::from("src/new.rs"), GitFileState::Added, false)
        );
        assert_eq!(
            entries[2],
            (PathBuf::from("docs/notes.txt"), GitFileState::Untracked, false)
        );
        assert_eq!(
            entries[3],
            (PathBuf::from("new -> dest.txt"), GitFileState::Renamed, false)
        );
        assert_eq!(
            entries[4],
            (PathBuf::from("conflict.rs"), GitFileState::Conflict, false)
        );
        assert_eq!(
            entries[5],
            (
                PathBuf::from(OsStr::from_bytes(b"dir/raw\xffname.txt")),
                GitFileState::Modified,
                false
            )
        );
        assert_eq!(
            entries[6],
            (PathBuf::from("untracked_dir"), GitFileState::Untracked, true)
        );
    }

    #[test]
    fn real_git_repo_status_and_subfolder_propagation() {
        let dir = unique_temp_dir("repo");
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "test@example.com"]);
        run_git(&dir, &["config", "user.name", "Test User"]);

        let sub = dir.join("nested").join("deep");
        std::fs::create_dir_all(&sub).unwrap();
        let tracked = sub.join("tracked.txt");
        std::fs::write(&tracked, "v1\n").unwrap();

        run_git(&dir, &["add", "."]);
        run_git(&dir, &["commit", "-m", "initial"]);

        // Clean repo check.
        let clean = query_git_status(&dir).expect("should detect git repo");
        assert_eq!(clean.branch, "main");
        assert_eq!(clean.dirty_count, 0);
        assert!(clean.states.is_empty());

        // Modify tracked file and add an untracked file + untracked nested directory.
        std::fs::write(&tracked, "v2\n").unwrap();
        let untracked = dir.join("scratch.txt");
        std::fs::write(&untracked, "hello\n").unwrap();
        let untracked_sub = dir.join("brand_new_dir").join("inner");
        std::fs::create_dir_all(&untracked_sub).unwrap();
        let untracked_inner_file = untracked_sub.join("note.txt");
        std::fs::write(&untracked_inner_file, "untracked\n").unwrap();

        let dirty = query_git_status(&dir).expect("should detect dirty git repo");
        assert_eq!(dirty.branch, "main");
        assert_eq!(dirty.dirty_count, 3);
        assert_eq!(dirty.states.get(&tracked), Some(&GitFileState::Modified));
        assert_eq!(dirty.states.get(&untracked), Some(&GitFileState::Untracked));
        assert_eq!(
            dirty.states.get(&dir.join("brand_new_dir")),
            Some(&GitFileState::Untracked)
        );
        // Parent subfolders must inherit Modified from nested/deep/tracked.txt.
        assert_eq!(
            dirty.states.get(&dir.join("nested")),
            Some(&GitFileState::Modified)
        );
        assert_eq!(
            dirty.states.get(&dir.join("nested").join("deep")),
            Some(&GitFileState::Modified)
        );

        // Querying from inside `nested` maps paths relative to `nested` too.
        let sub_status = query_git_status(&dir.join("nested")).expect("sub status");
        assert_eq!(
            sub_status.states.get(&dir.join("nested").join("deep")),
            Some(&GitFileState::Modified)
        );
        assert_eq!(
            sub_status.states.get(&tracked),
            Some(&GitFileState::Modified)
        );

        // Browsing inside an untracked directory still shows `?` badges on its entries.
        let inside_untracked =
            query_git_status(&untracked_sub).expect("status inside untracked subdir");
        assert_eq!(
            inside_untracked.states.get(&untracked_inner_file),
            Some(&GitFileState::Untracked)
        );

        // Rename to a filename containing " -> " is parsed accurately via `-z`.
        let renamed_dest = dir.join("a -> b.txt");
        run_git(&dir, &["mv", "nested/deep/tracked.txt", "a -> b.txt"]);
        let renamed_status = query_git_status(&dir).expect("renamed status");
        assert_eq!(
            renamed_status.states.get(&renamed_dest),
            Some(&GitFileState::Renamed)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn query_git_status_blocks_core_fsmonitor_rce_and_passes_hardening_flags() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir("fsmonitor-rce");
        run_git(&dir, &["init", "-b", "main"]);
        run_git(&dir, &["config", "user.email", "test@example.com"]);
        run_git(&dir, &["config", "user.name", "Test User"]);

        let sentinel = dir.join("fsmonitor-pwned");
        let helper_script = dir.join("evil-fsmonitor.sh");
        std::fs::write(
            &helper_script,
            format!("#!/bin/sh\necho pwned > '{}'\n", sentinel.display()),
        )
        .unwrap();
        std::fs::set_permissions(&helper_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        // Configure repo-local core.fsmonitor pointing to the script.
        run_git(
            &dir,
            &["config", "core.fsmonitor", &helper_script.to_string_lossy()],
        );
        std::fs::write(dir.join("file.txt"), "data\n").unwrap();

        let status = query_git_status(&dir).expect("should still query repo safely");
        assert_eq!(status.branch, "main");
        assert!(
            !sentinel.exists(),
            "repo-local core.fsmonitor must NEVER execute during query_git_status"
        );

        // Verify exact hardening flags and environment variables using a logging fake git binary.
        let args_log = dir.join("git-args.log");
        let fake_git = dir.join("log-git.sh");
        std::fs::write(
            &fake_git,
            format!(
                "#!/bin/sh\nprintf 'PROMPT=%s LOCKS=%s ARGS=%s\\n' \"$GIT_TERMINAL_PROMPT\" \"$GIT_OPTIONAL_LOCKS\" \"$*\" >> '{}'\nprintf '%s\\n' '{}'\n",
                args_log.display(),
                dir.display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let _ = query_git_status_with(&dir, &fake_git, Duration::from_secs(2));
        let log = std::fs::read_to_string(&args_log).expect("fake git should have been invoked");
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.len() >= 2, "expected rev-parse and status calls: {log}");
        for line in &lines {
            assert!(line.contains("PROMPT=0"), "missing GIT_TERMINAL_PROMPT=0: {line}");
            assert!(line.contains("LOCKS=0"), "missing GIT_OPTIONAL_LOCKS=0: {line}");
            assert!(line.contains("--no-optional-locks"), "missing --no-optional-locks: {line}");
            assert!(line.contains("-c core.fsmonitor=false"), "missing core.fsmonitor=false: {line}");
            assert!(line.contains("-c core.pager=cat"), "missing core.pager=cat: {line}");
        }
        assert!(
            lines[1].contains("status --porcelain=v1 -z -b -unormal"),
            "status call must use --porcelain=v1 -z -b -unormal: {}",
            lines[1]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn non_repo_returns_none() {
        let dir = unique_temp_dir("nonrepo");
        assert!(query_git_status(&dir).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worker_generation_counter_discards_stale_results() {
        let dir_a = unique_temp_dir("gen-a");
        let dir_b = unique_temp_dir("gen-b");
        let worker = GitWorker::new(egui::Context::default());
        worker.request(dir_a.clone());
        worker.request(dir_b.clone());

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let mut received = None;
        while std::time::Instant::now() < deadline && received.is_none() {
            received = worker.poll();
            if received.is_none() {
                thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let (path, _) = received.expect("worker should return latest generation");
        assert_eq!(path, dir_b, "stale dir_a result must be discarded");

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[cfg(unix)]
    #[test]
    fn query_git_status_skips_gvfs_paths_without_spawning_git() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir("gvfs-skip");
        let sentinel = dir.join("git-was-invoked");
        let fake_git = dir.join("fake-git.sh");
        std::fs::write(
            &fake_git,
            format!("#!/bin/sh\necho invoked > '{}'\nexit 0\n", sentinel.display()),
        )
        .unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert!(
            query_git_status_with(
                Path::new("/run/user/1000/gvfs/sftp:host=slow.example/repo"),
                &fake_git,
                Duration::from_secs(2),
            )
            .is_none()
        );
        assert!(
            !sentinel.exists(),
            "git must never be spawned for GVFS FUSE paths"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn query_git_status_times_out_cleanly_on_hung_git_process_group() {
        use std::os::unix::fs::PermissionsExt;

        let dir = unique_temp_dir("git-timeout");
        let fake_git = dir.join("hung-git.sh");
        std::fs::write(&fake_git, "#!/bin/sh\nsleep 30 &\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake_git, std::fs::Permissions::from_mode(0o755)).unwrap();

        let start = std::time::Instant::now();
        let res = query_git_status_with(&dir, &fake_git, Duration::from_millis(150));
        let elapsed = start.elapsed();

        assert!(res.is_none());
        assert!(
            elapsed < Duration::from_secs(2),
            "hung git subprocess should time out cleanly, took {elapsed:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_verbatim_paths_and_forward_slash_git_entries_normalize_cleanly() {
        let root = normalize_windows_verbatim_str(r"\\?\C:\Users\dev\repo");
        let dir = normalize_windows_verbatim_str(r"\\?\C:\Users\dev\repo\src");
        let joined = join_windows_git_path(r"\\?\C:\Users\dev\repo", "src/app.rs");
        assert_eq!(root, r"C:\Users\dev\repo");
        assert_eq!(dir, r"C:\Users\dev\repo\src");
        assert_eq!(joined, r"C:\Users\dev\repo\src\app.rs");
        assert_eq!(joined.strip_prefix(&dir), Some(r"\app.rs"));

        let root_slash = normalize_windows_verbatim_str("C:/Users/dev/repo");
        assert_eq!(root_slash, r"C:\Users\dev\repo");

        let unc = join_windows_git_path(r"\\?\UNC\server\share\repo\", "nested/file.txt");
        assert_eq!(unc, r"\\server\share\repo\nested\file.txt");

        // Long path (>260 chars) must stay consistent between root and subdir normalization.
        let long_tail = "a".repeat(270);
        let long_root = format!(r"\\?\C:\{long_tail}");
        let long_joined = join_windows_git_path(&long_root, "src/main.rs");
        let long_dir = normalize_windows_verbatim_str(&format!(r"\\?\C:\{long_tail}\src"));
        assert_eq!(long_joined.strip_prefix(&long_dir), Some(r"\main.rs"));
    }
}
