use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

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
    req_tx: Sender<PathBuf>,
    res_rx: Receiver<(PathBuf, Option<GitDirStatus>)>,
}

impl GitWorker {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<PathBuf>();
        let (res_tx, res_rx) = mpsc::channel::<(PathBuf, Option<GitDirStatus>)>();

        let _ = thread::Builder::new()
            .name("rust-fm-git-status".to_owned())
            .spawn(move || {
                while let Ok(mut dir) = req_rx.recv() {
                    // Coalesce bursty navigation requests and process only the latest directory.
                    while let Ok(newer) = req_rx.try_recv() {
                        dir = newer;
                    }
                    let status = query_git_status(&dir);
                    if res_tx.send((dir, status)).is_err() {
                        break;
                    }
                    repaint_ctx.request_repaint();
                }
            });

        Self { req_tx, res_rx }
    }

    pub fn request(&self, dir: PathBuf) {
        let _ = self.req_tx.send(dir);
    }

    pub fn poll(&self) -> Option<(PathBuf, Option<GitDirStatus>)> {
        let mut latest = None;
        while let Ok(item) = self.res_rx.try_recv() {
            latest = Some(item);
        }
        latest
    }
}

/// Runs `git status --porcelain=v1 -b -uall` synchronously for `dir`.
/// Returns `None` if `dir` is not inside a git repository or `git` cannot be executed.
pub fn query_git_status(dir: &Path) -> Option<GitDirStatus> {
    if !dir.exists() {
        return None;
    }

    let toplevel_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    if !toplevel_out.status.success() {
        return None;
    }

    let root_str = String::from_utf8_lossy(&toplevel_out.stdout)
        .trim()
        .to_owned();
    if root_str.is_empty() {
        return None;
    }
    let repo_root = PathBuf::from(&root_str);
    let canon_root = std::fs::canonicalize(&repo_root).unwrap_or_else(|_| repo_root.clone());
    let canon_dir = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());

    let status_out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args([
            "-c",
            "core.quotepath=false",
            "status",
            "--porcelain=v1",
            "-b",
            "-uall",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;

    if !status_out.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&status_out.stdout);
    let (mut branch, parsed_entries) = parse_porcelain_v1(&stdout);

    if branch == "HEAD" || branch.starts_with("HEAD (") {
        if let Some(short_sha) = short_head_commit(dir) {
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

fn short_head_commit(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--short", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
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
            .stdin(Stdio::null())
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
}
