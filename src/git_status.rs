use std::collections::HashMap;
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
            .name("rust-fm-git-status".to_owned())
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
    cmd.env("LC_ALL", "C").arg("-C").arg(dir).args(args);
    crate::fs_ops::run_command_output_with_timeout(&mut cmd, timeout, MAX_GIT_STDOUT_BYTES)
}

/// Runs `git status --porcelain=v1 -b -unormal` synchronously for `dir`.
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

    let root_str = String::from_utf8_lossy(&toplevel_stdout).trim().to_owned();
    if root_str.is_empty() {
        return None;
    }
    let repo_root = PathBuf::from(&root_str);
    let canon_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());

    let status_stdout = run_git_output_with_timeout(
        git_bin,
        dir,
        &[
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "-b",
            "-unormal",
        ],
        timeout,
    )?;

    let stdout = String::from_utf8_lossy(&status_stdout);
    let (mut branch, parsed_entries) = parse_porcelain_v1(&stdout);

    if branch == "HEAD" || branch.starts_with("HEAD (") {
        if let Some(short_sha) = short_head_commit(git_bin, dir, timeout) {
            branch = format!("detached@{short_sha}");
        } else {
            branch = "HEAD (detached)".to_owned();
        }
    }

    let dirty_count = parsed_entries.len();
    let mut states: HashMap<PathBuf, GitFileState> = HashMap::new();

    for (rel_path, state) in parsed_entries {
        let full_canon = canon_root.join(&rel_path);

        // Map paths relative to the caller's `dir` (and propagate to parent subfolders inside `dir`).
        if let Ok(rel_in_dir) = full_canon.strip_prefix(&canon_dir) {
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

fn parse_porcelain_v1(output: &str) -> (String, Vec<(PathBuf, GitFileState)>) {
    let mut branch = String::new();
    let mut entries = Vec::new();

    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("## ") {
            branch = parse_branch_header(rest);
            continue;
        }
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let Some(state) = classify_xy(x, y) else {
            continue;
        };

        let raw_path = &line[3..];
        let path_str = if matches!(x, 'R' | 'C') || matches!(y, 'R' | 'C') {
            extract_rename_destination(raw_path)
        } else {
            unquote_git_path(raw_path)
        };

        let trimmed = path_str.trim_end_matches('/');
        if !trimmed.is_empty() {
            entries.push((PathBuf::from(trimmed), state));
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

fn extract_rename_destination(raw: &str) -> String {
    if let Some((_, dest)) = raw.rsplit_once(" -> ") {
        unquote_git_path(dest)
    } else {
        unquote_git_path(raw)
    }
}

fn unquote_git_path(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(c) = chars.next() {
            if c == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('t') => out.push('\t'),
                    Some('n') => out.push('\n'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    } else {
        s.to_owned()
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
            "rust-fm-git-test-{tag}-{}-{nanos}",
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
    fn parse_branch_headers_and_states() {
        assert_eq!(parse_branch_header("main...origin/main [ahead 2]"), "main");
        assert_eq!(parse_branch_header("No commits yet on dev"), "dev");
        assert_eq!(parse_branch_header("feature/ui"), "feature/ui");

        let sample = "\
## main...origin/main
 M src/app.rs
A  src/new.rs
?? docs/notes.txt
R  old.txt -> new.txt
UU conflict.rs
";
        let (branch, entries) = parse_porcelain_v1(sample);
        assert_eq!(branch, "main");
        assert_eq!(entries.len(), 5);
        assert_eq!(entries[0], (PathBuf::from("src/app.rs"), GitFileState::Modified));
        assert_eq!(entries[1], (PathBuf::from("src/new.rs"), GitFileState::Added));
        assert_eq!(entries[2], (PathBuf::from("docs/notes.txt"), GitFileState::Untracked));
        assert_eq!(entries[3], (PathBuf::from("new.txt"), GitFileState::Renamed));
        assert_eq!(entries[4], (PathBuf::from("conflict.rs"), GitFileState::Conflict));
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

        // Modify tracked file and add an untracked file.
        std::fs::write(&tracked, "v2\n").unwrap();
        let untracked = dir.join("scratch.txt");
        std::fs::write(&untracked, "hello\n").unwrap();

        let dirty = query_git_status(&dir).expect("should detect dirty git repo");
        assert_eq!(dirty.branch, "main");
        assert_eq!(dirty.dirty_count, 2);
        assert_eq!(dirty.states.get(&tracked), Some(&GitFileState::Modified));
        assert_eq!(dirty.states.get(&untracked), Some(&GitFileState::Untracked));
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
}
