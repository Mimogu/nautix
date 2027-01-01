use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{LazyLock, mpsc};
use std::time::{Duration, SystemTime};

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static RENAME_EXCHANGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Returns `true` when an error from `set_permissions` or `sync_all` indicates a
/// non-POSIX/FUSE/MTP/SMB/FAT filesystem limitation rather than a fatal I/O failure.
pub(crate) fn is_nonfatal_fs_attr_error(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || matches!(
            err.raw_os_error(),
            Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EPERM | libc::EINVAL)
        )
}

fn is_renameat2_unsupported(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::Unsupported
        || matches!(
            err.raw_os_error(),
            Some(libc::EINVAL | libc::ENOSYS | libc::EOPNOTSUPP)
        )
}

fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if out.file_name().is_some() {
                    out.pop();
                } else if !out.is_absolute() {
                    out.push("..");
                }
            }
            Component::Normal(seg) => out.push(seg),
        }
    }
    out
}

fn is_gvfs_path_with_runtime_dir(path: &Path, xdg_runtime_dir: Option<&Path>) -> bool {
    use std::path::Component;

    let normalized = normalize_lexical(path);
    if !normalized.is_absolute() {
        return false;
    }

    if let Some(runtime_dir) = xdg_runtime_dir
        && !runtime_dir.as_os_str().is_empty()
        && runtime_dir.is_absolute()
    {
        let gvfs_root = normalize_lexical(&runtime_dir.join("gvfs"));
        if normalized.starts_with(&gvfs_root) {
            return true;
        }
    }

    // Match canonical `/run/user/<uid>/gvfs` (and `/var/run/user/<uid>/gvfs`) regardless
    // of whether `$XDG_RUNTIME_DIR` is set or points elsewhere.
    let mut comps = normalized.components();
    if !matches!(comps.next(), Some(Component::RootDir)) {
        return false;
    }
    let after_run = match comps.next() {
        Some(Component::Normal(s)) if s == "run" => comps.next(),
        Some(Component::Normal(s)) if s == "var" => {
            if !matches!(comps.next(), Some(Component::Normal(r)) if r == "run") {
                return false;
            }
            comps.next()
        }
        _ => return false,
    };
    if !matches!(after_run, Some(Component::Normal(s)) if s == "user") {
        return false;
    }
    let Some(Component::Normal(uid_os)) = comps.next() else {
        return false;
    };
    let Some(uid_str) = uid_os.to_str() else {
        return false;
    };
    if uid_str.is_empty() || !uid_str.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    matches!(comps.next(), Some(Component::Normal(s)) if s == "gvfs")
}

/// Returns `true` if `path` is the GVFS FUSE mount root or inside a GVFS FUSE mount
/// (`$XDG_RUNTIME_DIR/gvfs` or `/run/user/<uid>/gvfs`). Purely lexical: performs no I/O.
pub fn is_gvfs_path(path: &Path) -> bool {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from);
    is_gvfs_path_with_runtime_dir(path, runtime.as_deref())
}

fn kill_process_group(pid: libc::pid_t) {
    if pid > 0 {
        // SAFETY: `pid` is the leader of a new process group (`process_group(0)`)
        // whose direct child has not been reaped yet, so its PID/PGID cannot be recycled.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

fn child_exited_unreaped(pid: libc::pid_t) -> io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is zero-initialized and `pid` is our direct unreaped child.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        // POSIX/Linux: with `WNOHANG`, `si_pid` is 0 if the child has not changed state.
        // SAFETY: reading `si_pid` from a valid `siginfo_t` filled by `waitid`.
        Ok(unsafe { info.si_pid() } != 0)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// Runs an external command in its own process group with a hard wall-clock timeout
/// and capped stdout capture. Kills the entire process group (`killpg`) on timeout
/// and never blocks indefinitely on reader thread `.join()` if a grandchild keeps stdout open.
pub(crate) fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Option<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
        .ok()?;
    let pid = child.id() as libc::pid_t;
    let mut stdout = child.stdout.take()?;

    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let _reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let cap = (max_stdout_bytes as u64).saturating_add(1);
        let _ = stdout.by_ref().take(cap).read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 4u64;
    let exited = loop {
        match child_exited_unreaped(pid) {
            Ok(true) => break true,
            Ok(false) => {
                let now = Instant::now();
                if now >= deadline {
                    break false;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
                sleep_ms = (sleep_ms + 4).min(20);
            }
            Err(_) => break false,
        }
    };

    if !exited {
        kill_process_group(pid);
        let _ = child.kill();
        let _ = child.wait();
        return None;
    }

    // Direct child exited, but its PID/PGID is still pinned (`WNOWAIT`).
    // Wait up to the remaining deadline (with a small grace floor for pipe drain)
    // so a grandchild holding stdout open cannot hang us indefinitely.
    let wait_budget = deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(25));
    match out_rx.recv_timeout(wait_budget) {
        Ok(bytes) => {
            let status = child.wait().ok()?;
            if !status.success() || bytes.len() > max_stdout_bytes {
                return None;
            }
            Some(bytes)
        }
        Err(_) => {
            kill_process_group(pid);
            let _ = child.wait();
            None
        }
    }
}

/// Runs an external command in its own process group with a hard wall-clock timeout,
/// discarding stdout/stderr and killing the entire process group on timeout.
pub(crate) fn run_command_status_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    use std::os::unix::process::CommandExt;
    use std::time::Instant;

    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0)
        .spawn()
    else {
        return false;
    };
    let pid = child.id() as libc::pid_t;
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 4u64;
    loop {
        match child_exited_unreaped(pid) {
            Ok(true) => return child.wait().is_ok_and(|s| s.success()),
            Ok(false) => {
                let now = Instant::now();
                if now >= deadline {
                    kill_process_group(pid);
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
                let remaining = deadline.saturating_duration_since(now);
                std::thread::sleep(Duration::from_millis(sleep_ms).min(remaining));
                sleep_ms = (sleep_ms + 4).min(20);
            }
            Err(_) => {
                kill_process_group(pid);
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

static CHILD_REAPER: LazyLock<mpsc::Sender<std::process::Child>> = LazyLock::new(|| {
    let (tx, rx) = mpsc::channel::<std::process::Child>();
    let _ = std::thread::Builder::new()
        .name("rust-fm-reaper".to_owned())
        .spawn(move || {
            let mut children: Vec<std::process::Child> = Vec::new();
            loop {
                if children.is_empty() {
                    match rx.recv() {
                        Ok(child) => children.push(child),
                        Err(_) => return,
                    }
                } else {
                    match rx.recv_timeout(Duration::from_millis(250)) {
                        Ok(child) => children.push(child),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {}
                    }
                }
                while let Ok(child) = rx.try_recv() {
                    children.push(child);
                }
                children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
            }
        });
    tx
});

/// Spawns a detached child process and registers it with a background reaper
/// so exited GUI/shell children never accumulate as zombies.
pub(crate) fn spawn_detached(cmd: &mut Command) -> io::Result<()> {
    let child = cmd.spawn()?;
    if let Err(mpsc::SendError(mut orphaned)) = CHILD_REAPER.send(child) {
        let _ = std::thread::Builder::new()
            .name("rust-fm-reap-once".to_owned())
            .spawn(move || {
                let _ = orphaned.wait();
            });
    }
    Ok(())
}

/// Atomically writes `content` to `path` via a unique sibling temp file + `rename(2)`.
/// Fails cleanly if `path` is a directory or if the parent directory is not writable,
/// leaving no stray temp files behind.
pub fn atomic_write_file(path: &Path, content: &[u8]) -> io::Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
        return Err(io::Error::from_raw_os_error(libc::EISDIR));
    }

    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let seq = ATOMIC_WRITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
    let tmp_path = parent.join(format!(".rust-fm.{}.{seq}.tmp", std::process::id()));

    let write_res = (|| -> io::Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        f.write_all(content)?;
        f.flush()?;
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    Ok(())
}

/// Case-insensitive substring check where `needle_lower` is already lowercased.
/// Uses a zero-allocation fast path when both inputs are ASCII.
pub fn contains_ignore_case(haystack: &str, needle_lower: &str) -> bool {
    if needle_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && needle_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let nb = needle_lower.as_bytes();
        if nb.len() > hb.len() {
            return false;
        }
        return hb
            .windows(nb.len())
            .any(|w| w.iter().zip(nb).all(|(&a, &b)| a.to_ascii_lowercase() == b));
    }
    haystack.to_lowercase().contains(needle_lower)
}

use chrono::{DateTime, Local};

#[derive(Clone, Debug)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub modified: Option<SystemTime>,
    pub mode: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Size,
    Modified,
    Type,
}

impl SortColumn {
    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "modified",
            Self::Type => "type",
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "size" => Self::Size,
            "modified" => Self::Modified,
            "type" => Self::Type,
            _ => Self::Name,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortOrder {
    Asc,
    Desc,
}

impl SortOrder {
    pub fn toggle(self) -> Self {
        match self {
            Self::Asc => Self::Desc,
            Self::Desc => Self::Asc,
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }

    pub fn from_key(s: &str) -> Self {
        if s.trim().eq_ignore_ascii_case("desc") {
            Self::Desc
        } else {
            Self::Asc
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SortOptions {
    pub dirs_first: bool,
    pub natural_sort: bool,
    pub case_sensitive: bool,
}

impl Default for SortOptions {
    fn default() -> Self {
        Self {
            dirs_first: true,
            natural_sort: true,
            case_sensitive: false,
        }
    }
}

#[cfg(test)]
pub fn read_directory(
    dir: &Path,
    show_hidden: bool,
    filter: &str,
    sort_col: SortColumn,
    sort_order: SortOrder,
) -> Result<Vec<FileEntry>, String> {
    read_directory_with_options(
        dir,
        show_hidden,
        filter,
        sort_col,
        sort_order,
        SortOptions::default(),
    )
}

pub fn entry_from_path(path: &Path) -> Option<FileEntry> {
    let sym_meta = fs::symlink_metadata(path).ok()?;
    let is_symlink = sym_meta.file_type().is_symlink();
    let meta = if is_symlink {
        fs::metadata(path).ok().unwrap_or(sym_meta)
    } else {
        sym_meta
    };
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let is_dir = meta.is_dir();
    Some(FileEntry {
        path: path.to_path_buf(),
        name,
        is_dir,
        is_symlink,
        size: if is_dir { 0 } else { meta.len() },
        modified: meta.modified().ok(),
        mode: meta.permissions().mode(),
    })
}

pub fn read_directory_with_options(
    dir: &Path,
    show_hidden: bool,
    filter: &str,
    sort_col: SortColumn,
    sort_order: SortOrder,
    opts: SortOptions,
) -> Result<Vec<FileEntry>, String> {
    let read_dir = fs::read_dir(dir).map_err(|e| format!("Cannot open {}: {e}", dir.display()))?;
    let filter_lower = filter.trim().to_lowercase();
    let mut entries = Vec::new();

    for entry_res in read_dir {
        let Ok(entry) = entry_res else { continue };
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();

        if !show_hidden && name.starts_with('.') {
            continue;
        }
        if !filter_lower.is_empty() && !contains_ignore_case(&name, &filter_lower) {
            continue;
        }

        // DirEntry::metadata uses lstat (does not follow symlinks), so broken symlinks still appear safely.
        let sym_meta = entry.metadata().ok();
        let is_symlink = sym_meta
            .as_ref()
            .is_some_and(|m| m.file_type().is_symlink());

        // For symlinks, follow target to know whether it points to a directory.
        let meta = if is_symlink {
            fs::metadata(&path).ok().or(sym_meta)
        } else {
            sym_meta
        };

        let (is_dir, size, modified, mode) = match meta {
            Some(m) => (
                m.is_dir(),
                if m.is_dir() { 0 } else { m.len() },
                m.modified().ok(),
                m.permissions().mode(),
            ),
            None => (false, 0, None, 0),
        };

        entries.push(FileEntry {
            path,
            name,
            is_dir,
            is_symlink,
            size,
            modified,
            mode,
        });
    }

    sort_entries_with_options(&mut entries, sort_col, sort_order, opts);
    Ok(entries)
}

pub fn compare_natural_ci(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ia = 0;
    let mut ib = 0;

    while ia < ab.len() && ib < bb.len() {
        if ab[ia].is_ascii_digit() && bb[ib].is_ascii_digit() {
            let a_start = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let b_start = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }

            let a_run = &ab[a_start..ia];
            let b_run = &bb[b_start..ib];

            let a_lz = a_run.iter().take_while(|&&c| c == b'0').count();
            let b_lz = b_run.iter().take_while(|&&c| c == b'0').count();
            let a_sig = &a_run[a_lz..];
            let b_sig = &b_run[b_lz..];

            let ord = a_sig
                .len()
                .cmp(&b_sig.len())
                .then_with(|| a_sig.cmp(b_sig))
                .then_with(|| a_lz.cmp(&b_lz));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ca = ab[ia].to_ascii_lowercase();
            let cb = bb[ib].to_ascii_lowercase();
            let ord = ca.cmp(&cb);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }

    (ab.len() - ia)
        .cmp(&(bb.len() - ib))
        .then_with(|| a.cmp(b))
}

pub fn compare_names(a: &str, b: &str, opts: SortOptions) -> Ordering {
    if opts.natural_sort {
        if opts.case_sensitive {
            compare_natural_cs(a, b)
        } else {
            compare_natural_ci(a, b)
        }
    } else if opts.case_sensitive {
        a.cmp(b)
    } else {
        compare_ci(a, b)
    }
}

fn compare_ci(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes()) {
            let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len()).then_with(|| a.cmp(b));
    }

    let mut ia = a.chars().flat_map(char::to_lowercase);
    let mut ib = b.chars().flat_map(char::to_lowercase);
    loop {
        match (ia.next(), ib.next()) {
            (Some(ca), Some(cb)) => {
                let ord = ca.cmp(&cb);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
        }
    }
}

fn compare_ascii_ci(a: &str, b: &str) -> Ordering {
    for (&ba, &bb) in a.as_bytes().iter().zip(b.as_bytes()) {
        let ord = ba.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
        if ord != Ordering::Equal {
            return ord;
        }
    }
    a.len().cmp(&b.len())
}

fn compare_natural_cs(a: &str, b: &str) -> Ordering {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let mut ia = 0;
    let mut ib = 0;

    while ia < ab.len() && ib < bb.len() {
        if ab[ia].is_ascii_digit() && bb[ib].is_ascii_digit() {
            let a_start = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let b_start = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }
            let a_run = &ab[a_start..ia];
            let b_run = &bb[b_start..ib];
            let a_lz = a_run.iter().take_while(|&&c| c == b'0').count();
            let b_lz = b_run.iter().take_while(|&&c| c == b'0').count();
            let a_sig = &a_run[a_lz..];
            let b_sig = &b_run[b_lz..];
            let ord = a_sig
                .len()
                .cmp(&b_sig.len())
                .then_with(|| a_sig.cmp(b_sig))
                .then_with(|| a_lz.cmp(&b_lz));
            if ord != Ordering::Equal {
                return ord;
            }
        } else {
            let ord = ab[ia].cmp(&bb[ib]);
            if ord != Ordering::Equal {
                return ord;
            }
            ia += 1;
            ib += 1;
        }
    }

    (ab.len() - ia)
        .cmp(&(bb.len() - ib))
        .then_with(|| a.cmp(b))
}

pub fn sort_entries_with_options(
    entries: &mut [FileEntry],
    col: SortColumn,
    order: SortOrder,
    opts: SortOptions,
) {
    sort_entries_full(entries, col, order, opts, false);
}

/// Sorts entries by `col`/`order`/`opts`, applying `sort_hidden_last` *after*
/// `dirs_first` so hidden directories stay inside the directories bucket and
/// hidden files stay inside the files bucket (Dolphin semantics:
/// `[normal dirs, hidden dirs, normal files, hidden files]`).
pub fn sort_entries_full(
    entries: &mut [FileEntry],
    col: SortColumn,
    order: SortOrder,
    opts: SortOptions,
    sort_hidden_last: bool,
) {
    entries.sort_by(|a, b| {
        if opts.dirs_first {
            match (a.is_dir, b.is_dir) {
                (true, false) => return Ordering::Less,
                (false, true) => return Ordering::Greater,
                _ => {}
            }
        }

        if sort_hidden_last {
            match (a.name.starts_with('.'), b.name.starts_with('.')) {
                (false, true) => return Ordering::Less,
                (true, false) => return Ordering::Greater,
                _ => {}
            }
        }

        let ord = match col {
            SortColumn::Name => compare_names(&a.name, &b.name, opts),
            SortColumn::Size => a
                .size
                .cmp(&b.size)
                .then_with(|| compare_names(&a.name, &b.name, opts)),
            SortColumn::Modified => a
                .modified
                .cmp(&b.modified)
                .then_with(|| compare_names(&a.name, &b.name, opts)),
            SortColumn::Type => {
                let ext_a = Path::new(&a.name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                let ext_b = Path::new(&b.name)
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("");
                compare_ascii_ci(ext_a, ext_b)
                    .then_with(|| compare_names(&a.name, &b.name, opts))
            }
        };

        match order {
            SortOrder::Asc => ord,
            SortOrder::Desc => ord.reverse(),
        }
    });
}

pub fn format_size(bytes: u64) -> String {
    format_size_with_format(bytes, false)
}

pub fn format_size_with_format(bytes: u64, decimal: bool) -> String {
    let base: f64 = if decimal { 1000.0 } else { 1024.0 };
    let units: [&str; 5] = if decimal {
        ["B", "KB", "MB", "GB", "TB"]
    } else {
        ["B", "KiB", "MiB", "GiB", "TiB"]
    };
    if (bytes as f64) < base {
        return format!("{bytes} B");
    }
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= base && idx < units.len() - 1 {
        val /= base;
        idx += 1;
    }
    format!("{val:.1} {}", units[idx])
}

pub fn format_permissions(mode: u32, is_dir: bool, is_symlink: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_symlink {
        'l'
    } else if is_dir {
        'd'
    } else {
        '-'
    });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 0o7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

pub fn format_modified_with_format(time: Option<SystemTime>, fmt: &str) -> String {
    let Some(t) = time else {
        return "-".to_owned();
    };
    let dt: DateTime<Local> = t.into();
    match fmt {
        "relative" => {
            let now = SystemTime::now();
            if let Ok(elapsed) = now.duration_since(t) {
                let secs = elapsed.as_secs();
                if secs < 60 {
                    "just now".to_owned()
                } else if secs < 3600 {
                    format!("{}m ago", secs / 60)
                } else if secs < 86_400 {
                    format!("{}h ago", secs / 3600)
                } else if secs < 86_400 * 30 {
                    format!("{}d ago", secs / 86_400)
                } else {
                    dt.format("%Y-%m-%d").to_string()
                }
            } else {
                dt.format("%Y-%m-%d %H:%M").to_string()
            }
        }
        "short" => dt.format("%b %d, %H:%M").to_string(),
        _ => dt.format("%Y-%m-%d %H:%M").to_string(),
    }
}

pub fn split_stem_and_ext(file_name: &str) -> (&str, Option<&str>) {
    const COMPOUND_EXTS: &[&str] = &[".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz4"];

    for compound in COMPOUND_EXTS {
        if file_name.len() > compound.len() {
            let split_at = file_name.len() - compound.len();
            if file_name.is_char_boundary(split_at) {
                let (stem, tail) = file_name.split_at(split_at);
                if !stem.is_empty() && tail.eq_ignore_ascii_case(compound) {
                    return (stem, Some(&tail[1..]));
                }
            }
        }
    }

    let path_obj = Path::new(file_name);
    let stem = path_obj
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(file_name);
    let ext = path_obj.extension().and_then(|s| s.to_str());
    (stem, ext)
}

/// Returns a non-colliding destination path inside `target_dir` for `file_name`.
pub fn unique_destination(target_dir: &Path, file_name: &str) -> PathBuf {
    let candidate = target_dir.join(file_name);
    if !candidate.exists() && fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }

    let (stem, ext) = split_stem_and_ext(file_name);

    for n in 1u32..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_owned()
        } else {
            format!(" (copy {n})")
        };
        let new_name = match ext {
            Some(e) if !stem.is_empty() => format!("{stem}{suffix}.{e}"),
            _ => format!("{file_name}{suffix}"),
        };
        let next = target_dir.join(new_name);
        if !next.exists() && fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    target_dir.join(format!("{file_name}.copy"))
}

pub(crate) fn is_same_or_descendant(src: &Path, dst: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return false;
    };
    if let Ok(canon_dst) = fs::canonicalize(dst)
        && canon_dst.starts_with(&canon_src)
    {
        return true;
    }
    if let Some(parent) = dst.parent() {
        for ancestor in parent.ancestors() {
            if let Ok(canon_anc) = fs::canonicalize(ancestor) {
                if canon_anc.starts_with(&canon_src) {
                    return true;
                }
                break;
            }
        }
    }
    false
}

pub fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(src)?;
        std::os::unix::fs::symlink(link_target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        // Prevent copying a directory inside itself.
        if is_same_or_descendant(src, dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot copy a folder into itself",
            ));
        }

        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&entry.path(), &child_dst)?;
        }
        if let Err(err) = fs::set_permissions(dst, meta.permissions())
            && !is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        Ok(())
    } else if meta.is_file() {
        fs::copy(src, dst)?;
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Cannot copy special file: {}", src.display()),
        ))
    }
}

/// Opens an existing regular file with `O_NOFOLLOW` so symlinks are never followed.
/// Returns a raw fd that the caller owns; it must be closed with `libc::close`.
pub fn open_nosymlink(path: &Path) -> io::Result<std::os::raw::c_int> {
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let fd = file.as_raw_fd();
    // Forget the Rust wrapper so it won't close the fd; the caller owns it.
    std::mem::forget(file);
    Ok(fd)
}

/// Compares an fd's `(dev, ino)`, size, and mtime against expected metadata,
/// failing closed if a concurrent path substitution or same-size edit changed it.
pub fn fd_matches_expected(fd: std::os::raw::c_int, expected: &fs::Metadata) -> io::Result<bool> {
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        if libc::fstat(fd, &mut st) != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(st.st_dev == expected.dev()
            && st.st_ino == expected.ino()
            && st.st_size as u64 == expected.len()
            && st.st_mtime == expected.mtime()
            && st.st_mtime_nsec == expected.mtime_nsec())
    }
}

fn renameat2_raw(src: &Path, dst: &Path, flags: libc::c_uint) -> io::Result<()> {
    let src_c = CString::new(src.as_os_str().as_bytes())?;
    let dst_c = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both NUL-terminated paths remain alive for the duration of renameat2.
    let rc = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            src_c.as_ptr(),
            libc::AT_FDCWD,
            dst_c.as_ptr(),
            flags,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

fn unique_exchange_backup_path(b: &Path) -> io::Result<PathBuf> {
    let parent = b
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    for _ in 0..32 {
        let seq = RENAME_EXCHANGE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
        let candidate = parent.join(format!(".rust-fm-xchg-{}-{seq}.tmp", std::process::id()));
        match fs::symlink_metadata(&candidate) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(candidate),
            Ok(_) => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "Could not allocate unique temporary name for swap",
    ))
}

fn rename_exchange_with(
    a: &Path,
    b: &Path,
    atomic_exchange: impl FnOnce(&Path, &Path) -> io::Result<()>,
    step_rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match atomic_exchange(a, b) {
        Ok(()) => Ok(()),
        Err(err) if is_renameat2_unsupported(&err) => {
            if a == b {
                fs::symlink_metadata(a)?;
                return Ok(());
            }
            let a_meta = fs::symlink_metadata(a)?;
            let b_meta = fs::symlink_metadata(b)?;
            if a_meta.dev() != b_meta.dev() {
                return Err(io::Error::from_raw_os_error(libc::EXDEV));
            }
            if (a_meta.is_dir() && is_same_or_descendant(a, b))
                || (b_meta.is_dir() && is_same_or_descendant(b, a))
            {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }

            // Non-atomic 3-step swap fallback for FUSE/MTP/SMB/VFAT filesystems that
            // lack `renameat2(RENAME_EXCHANGE)`. Uses no-replace renames and rolls back
            // on intermediate failure so neither endpoint is silently lost.
            let backup = unique_exchange_backup_path(b)?;
            step_rename(b, &backup)?;
            if let Err(step2_err) = step_rename(a, b) {
                let _ = step_rename(&backup, b);
                return Err(step2_err);
            }
            if let Err(step3_err) = step_rename(&backup, a) {
                if step_rename(b, a).is_ok() {
                    let _ = step_rename(&backup, b);
                    return Err(step3_err);
                }
                return Err(io::Error::other(format!(
                    "Swap failed moving backup to {}; original preserved at {}: {step3_err}",
                    a.display(),
                    backup.display()
                )));
            }
            Ok(())
        }
        Err(err) => Err(err),
    }
}

/// Atomically swaps two existing paths (`renameat2(RENAME_EXCHANGE)`).
/// After the swap `a` holds the former contents of `b` and `b` holds the former
/// contents of `a`. Both paths must exist and both must be on the same filesystem.
///
/// On filesystems that do not support `RENAME_EXCHANGE` (such as `gvfsd-fuse`/MTP/SMB/VFAT,
/// returning `EINVAL`/`ENOSYS`/`EOPNOTSUPP`), falls back to a safe 3-step swap via a unique
/// sibling temp path with rollback on intermediate failure so no data is lost.
pub fn rename_exchange(a: &Path, b: &Path) -> io::Result<()> {
    rename_exchange_with(
        a,
        b,
        |x, y| renameat2_raw(x, y, libc::RENAME_EXCHANGE),
        rename_no_replace,
    )
}

/// Closes an fd safely, ignoring errors.
pub fn close_fd(fd: std::os::raw::c_int) {
    let _ = unsafe { libc::close(fd) };
}

fn rename_no_replace_with(
    src: &Path,
    dst: &Path,
    atomic_rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match atomic_rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_renameat2_unsupported(&err) => {
            // Ensure source exists before checking destination so missing source reports ENOENT.
            fs::symlink_metadata(src)?;
            // Fail closed if destination already exists (file, symlink, or directory — never
            // silently overwrite an existing file or non-empty directory).
            match fs::symlink_metadata(dst) {
                Ok(_) => return Err(io::Error::from_raw_os_error(libc::EEXIST)),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            fs::rename(src, dst)
        }
        Err(err) => Err(err),
    }
}

/// Renames `src` to `dst` without replacing an existing destination.
///
/// Uses atomic `renameat2(RENAME_NOREPLACE)` first; on filesystems that return
/// `EINVAL`/`ENOSYS`/`EOPNOTSUPP` (e.g. `gvfsd-fuse`/MTP/SMB/VFAT), verifies via
/// `symlink_metadata` that `dst` does not exist (returning `AlreadyExists` if it does)
/// before calling `std::fs::rename`.
pub fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    rename_no_replace_with(src, dst, |s, d| renameat2_raw(s, d, libc::RENAME_NOREPLACE))
}

pub fn move_item(src: &Path, dst: &Path) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && is_same_or_descendant(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot move a folder into itself",
        ));
    }
    match rename_no_replace(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if e.raw_os_error() == Some(18) => {
            // EXDEV: cross-device link; fall back to copy + remove.
            copy_recursive(src, dst)?;
            delete_permanently(src)
        }
        Err(e) => Err(e),
    }
}

pub fn trash_item(path: &Path) -> Result<(), String> {
    trash::delete(path).or_else(|direct_err| {
        crate::portals::trash_via_portal(path)
            .map_err(|portal_err| format!("Trash failed for {}: {direct_err} ({portal_err})", path.display()))
    })
}

pub fn delete_permanently(path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.is_dir() && !meta.file_type().is_symlink() {
        fs::remove_dir_all(path)
    } else {
        fs::remove_file(path)
    }
}

pub fn open_with_default_app(path: &Path) -> Result<(), String> {
    // Prefer `gio open` (used natively by Thunar/Nautilus): it invokes GLib's
    // desktop-entry launcher which handles Flatpak `--file-forwarding @@u %U @@`,
    // removable USB mounts (`/run/media/...`), and filenames with spaces.
    if let Ok(output) = Command::new("gio")
        .args(["open", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
    {
        if output.status.success() {
            return Ok(());
        }
        let gio_err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let xdg_target = safe_dash_path(path);
        let mut xdg = Command::new("xdg-open");
        xdg.arg(&xdg_target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if spawn_detached(&mut xdg).is_ok() {
            return Ok(());
        }
        return Err(if gio_err.is_empty() {
            format!("gio open exited with {}", output.status)
        } else {
            format!("gio open failed: {gio_err}")
        });
    }

    let xdg_target = safe_dash_path(path);
    let mut xdg = Command::new("xdg-open");
    xdg.arg(&xdg_target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    spawn_detached(&mut xdg).map_err(|e| format!("Failed to launch xdg-open: {e}"))?;
    Ok(())
}

fn safe_dash_path(path: &Path) -> PathBuf {
    if path.is_relative() && path.as_os_str().as_bytes().starts_with(b"-") {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Detect user-relevant mounted filesystems from `/proc/mounts`.
pub fn detect_mounts() -> Vec<(String, PathBuf)> {
    let Ok(content) = fs::read_to_string("/proc/mounts") else {
        return Vec::new();
    };
    let mut mounts = Vec::new();
    for line in content.lines() {
        let mut parts = line.split_whitespace();
        let (Some(dev), Some(raw_mount), Some(fs_type)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };

        if !dev.starts_with("/dev/") && fs_type != "fuse.sshfs" && fs_type != "cifs" && fs_type != "nfs"
        {
            continue;
        }
        let mount_str = unescape_mount_path(raw_mount);
        let path = PathBuf::from(&mount_str);

        if mount_str == "/" {
            mounts.push(("Root (/)".to_owned(), path));
        } else if mount_str.starts_with("/run/media/")
            || mount_str.starts_with("/media/")
            || mount_str.starts_with("/mnt/")
        {
            let label = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| mount_str.clone());
            mounts.push((label, path));
        }
    }
    mounts
}

fn unescape_mount_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && (b'0'..=b'3').contains(&bytes[i + 1])
            && (b'0'..=b'7').contains(&bytes[i + 2])
            && (b'0'..=b'7').contains(&bytes[i + 3])
        {
            let val = ((bytes[i + 1] - b'0') << 6)
                | ((bytes[i + 2] - b'0') << 3)
                | (bytes[i + 3] - b'0');
            out.push(val);
            i += 4;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Create a new empty file at `path`, failing if it already exists.
pub fn create_empty_file(path: &Path) -> io::Result<()> {
    fs::OpenOptions::new().write(true).create_new(true).open(path)?;
    Ok(())
}

/// Duplicate `src` in the same parent directory using a non-colliding name.
pub fn duplicate_item(src: &Path) -> io::Result<PathBuf> {
    let parent = src
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Item has no parent folder"))?;
    let name = src
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid file name"))?;
    let dst = unique_destination(parent, name);
    copy_recursive(src, &dst)?;
    Ok(dst)
}

/// Launch the user's preferred terminal emulator in `dir` with an optional custom binary override.
pub fn open_terminal_in_with_override(dir: &Path, custom_term: &str) -> Result<String, String> {
    let mut candidates: Vec<String> = Vec::new();
    let custom = custom_term.trim();
    if !custom.is_empty() && !custom.eq_ignore_ascii_case("auto") {
        candidates.push(custom.to_owned());
    }
    if let Ok(term) = std::env::var("TERMINAL") {
        let trimmed = term.trim();
        if !trimmed.is_empty() && !candidates.iter().any(|c| c == trimmed) {
            candidates.push(trimmed.to_owned());
        }
    }
    for term in [
        "kitty",
        "ghostty",
        "foot",
        "alacritty",
        "wezterm",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
        "xterm",
    ] {
        if !candidates.iter().any(|c| c == term) {
            candidates.push(term.to_owned());
        }
    }

    for term in candidates {
        let mut cmd = Command::new(&term);
        cmd.current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if term == "wezterm" {
            cmd.args(["start", "--cwd"]).arg(dir);
        } else if term == "konsole" {
            cmd.arg("--workdir").arg(dir);
        } else if term == "gnome-terminal" {
            cmd.arg(format!("--working-directory={}", dir.display()));
        }
        if spawn_detached(&mut cmd).is_ok() {
            return Ok(term);
        }
    }
    Err("No supported terminal emulator found in PATH".to_owned())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderStats {
    pub files: usize,
    pub dirs: usize,
    pub total_bytes: u64,
}

/// Compute recursive file/folder count and total bytes (bounded to avoid huge walks blocking UI).
/// Skips GVFS/FUSE mount paths to avoid 150k-entry recursive stalls over MTP/SFTP/SMB.
pub fn folder_stats(root: &Path, max_entries: usize) -> FolderStats {
    if is_gvfs_path(root) {
        return FolderStats::default();
    }
    let mut stats = FolderStats::default();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;

    while let Some(dir) = stack.pop() {
        if is_gvfs_path(&dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            visited += 1;
            if visited > max_entries {
                return stats;
            }
            let p = entry.path();
            if is_gvfs_path(&p) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                stats.files += 1;
            } else if meta.is_dir() {
                stats.dirs += 1;
                stack.push(p);
            } else {
                stats.files += 1;
                stats.total_bytes = stats.total_bytes.saturating_add(meta.len());
            }
        }
    }
    stats
}

/// Toggle the Unix executable bit (`0o111` masked to read bits) on `path`.
/// Refuses to follow symbolic links.
pub fn set_executable(path: &Path, executable: bool) -> io::Result<u32> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to change executable permissions on a symbolic link",
        ));
    }
    let mut mode = meta.permissions().mode();
    if executable {
        mode |= (mode & 0o444) >> 2;
    } else {
        mode &= !0o111;
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
    Ok(mode)
}

/// Set exact Unix permission bits (`mode & 0o7777`) on `path`.
/// Refuses to follow symbolic links.
pub fn set_unix_mode(path: &Path, mode: u32) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Refusing to change permissions on a symbolic link",
        ));
    }
    fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
}

/// True if `path` has a recognized archive extension that can be extracted.
pub fn is_extractable_archive(path: &Path) -> bool {
    let lower = path
        .file_name()
        .map(|n| n.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    [".tar.gz", ".tgz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar", ".zip"]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

/// Extract a `.tar.*` or `.zip` archive into a non-colliding folder beside it.
/// Pre-validates archive members to reject path traversal (`..`), absolute paths,
/// and escaping symlinks/hardlinks, and cleans up partial output on failure.
pub fn extract_archive(archive: &Path) -> Result<PathBuf, String> {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "Invalid archive name".to_owned())?;

    // Pre-validate all archive entries BEFORE creating target_dir or extracting anything.
    crate::archives::validate_archive_for_extraction(archive)?;

    let (stem, _) = split_stem_and_ext(&fname);
    let target_dir = unique_destination(parent, stem);
    fs::create_dir_all(&target_dir).map_err(|e| format!("Cannot create extract dir: {e}"))?;

    let lower = fname.to_ascii_lowercase();
    let out_res = if lower.ends_with(".zip") {
        Command::new("unzip")
            .arg("-q")
            .arg("-d")
            .arg(&target_dir)
            .arg("--")
            .arg(archive)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run unzip: {e}"))
    } else {
        let mut cmd = Command::new("tar");
        cmd.args([
            "--force-local",
            "--no-same-owner",
            "--no-same-permissions",
        ]);
        if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
            cmd.args(["-I", "zstd"]);
        }
        cmd.arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(&target_dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar: {e}"))
    };

    let out = match out_res {
        Ok(o) => o,
        Err(e) => {
            let _ = fs::remove_dir_all(&target_dir);
            return Err(e);
        }
    };

    if !out.status.success() {
        let _ = fs::remove_dir_all(&target_dir);
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Archive extraction failed ({})", out.status)
        } else {
            stderr
        });
    }
    Ok(target_dir)
}

/// Bounded recursive filename search inside `root`.
pub fn search_recursive(
    root: &Path,
    query: &str,
    show_hidden: bool,
    max_results: usize,
) -> Vec<FileEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    const MAX_VISITED: usize = 20_000;

    while let Some(dir) = stack.pop() {
        if results.len() >= max_results || visited >= MAX_VISITED {
            break;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_VISITED || results.len() >= max_results {
                break;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && name.starts_with('.') {
                continue;
            }
            let sym_meta = fs::symlink_metadata(&path).ok();
            let is_symlink = sym_meta
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink());
            let meta = if is_symlink {
                fs::metadata(&path).ok().or(sym_meta)
            } else {
                sym_meta
            };
            let (is_dir, size, modified, mode) = match meta {
                Some(m) => (
                    m.is_dir(),
                    if m.is_dir() { 0 } else { m.len() },
                    m.modified().ok(),
                    m.permissions().mode(),
                ),
                None => (false, 0, None, 0),
            };
            if is_dir && !is_symlink {
                stack.push(path.clone());
            }
            if contains_ignore_case(&name, &q) {
                results.push(FileEntry {
                    path,
                    name,
                    is_dir,
                    is_symlink,
                    size,
                    modified,
                    mode,
                });
            }
        }
    }
    results
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiskSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

impl DiskSpace {
    pub fn used_bytes(self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    pub fn used_ratio(self) -> f32 {
        if self.total_bytes == 0 {
            0.0
        } else {
            (self.used_bytes() as f64 / self.total_bytes as f64).clamp(0.0, 1.0) as f32
        }
    }
}

/// Queries filesystem total and user-available disk space for `path` via `statvfs(2)`.
pub fn disk_space_for_path(path: &Path) -> Option<DiskSpace> {
    let stat = statvfs_for_path(path)?;
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let total_bytes = stat.f_blocks.saturating_mul(frsize);
    let available_bytes = stat.f_bavail.saturating_mul(frsize);
    Some(DiskSpace {
        total_bytes,
        available_bytes,
    })
}

fn statvfs_for_path(path: &Path) -> Option<libc::statvfs> {
    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut stat: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stat) };
    if rc == 0 { Some(stat) } else { None }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountStorageInfo {
    pub device: String,
    pub mount_point: PathBuf,
    pub fs_type: String,
    pub mount_options: String,
    pub total_bytes: u64,
    pub avail_bytes: u64,
    pub used_bytes: u64,
    pub inodes_total: u64,
    pub inodes_free: u64,
    pub read_only: bool,
}

fn parse_best_mount_entry(
    proc_mounts: &str,
    target: &Path,
) -> Option<(String, PathBuf, String, String)> {
    let mut best: Option<(usize, String, PathBuf, String, String)> = None;
    for line in proc_mounts.lines() {
        let mut parts = line.split_whitespace();
        let (Some(raw_dev), Some(raw_mount), Some(fs_type), Some(mount_opts)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let mount_str = unescape_mount_path(raw_mount);
        let mount_point = PathBuf::from(&mount_str);
        if !target.starts_with(&mount_point) {
            continue;
        }
        let len = mount_point.as_os_str().len();
        if best.as_ref().is_none_or(|(best_len, ..)| len >= *best_len) {
            best = Some((
                len,
                unescape_mount_path(raw_dev),
                mount_point,
                fs_type.to_owned(),
                mount_opts.to_owned(),
            ));
        }
    }
    best.map(|(_, dev, mp, fst, opts)| (dev, mp, fst, opts))
}

/// Inspects mountpoint, filesystem, byte capacity, and inode statistics for `path`.
pub fn inspect_mount_storage(path: &Path) -> Option<MountStorageInfo> {
    let resolved = fs::canonicalize(path)
        .ok()
        .or_else(|| {
            let parent = path.parent().filter(|p| !p.as_os_str().is_empty())?;
            let canon_parent = fs::canonicalize(parent).ok()?;
            Some(match path.file_name() {
                Some(name) => canon_parent.join(name),
                None => canon_parent,
            })
        })
        .unwrap_or_else(|| {
            if path.is_absolute() {
                path.to_path_buf()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.to_path_buf())
            }
        });

    let proc_mounts = fs::read_to_string("/proc/mounts").ok()?;
    let (device, mount_point, fs_type, mount_options) =
        parse_best_mount_entry(&proc_mounts, &resolved)?;

    let stat = statvfs_for_path(&resolved).or_else(|| statvfs_for_path(&mount_point))?;
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let total_bytes = stat.f_blocks.saturating_mul(frsize);
    let avail_bytes = stat.f_bavail.saturating_mul(frsize);
    let used_bytes = total_bytes.saturating_sub(avail_bytes);
    let inodes_total = stat.f_files;
    let inodes_free = stat.f_ffree;
    let read_only =
        (stat.f_flag & libc::ST_RDONLY) != 0 || mount_options.split(',').any(|o| o == "ro");

    Some(MountStorageInfo {
        device,
        mount_point,
        fs_type,
        mount_options,
        total_bytes,
        avail_bytes,
        used_bytes,
        inodes_total,
        inodes_free,
        read_only,
    })
}

#[derive(Clone, Debug)]
pub struct ExtendedFileInfo {
    pub owner: String,
    pub group: String,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub nlink: u64,
    pub inode: u64,
    pub size_on_disk: u64,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub modified: Option<SystemTime>,
    pub is_readonly: bool,
    pub mount: Option<MountStorageInfo>,
}

fn resolve_uid_name(uid: u32) -> String {
    let mut buf = vec![0u8; 4096];
    loop {
        let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = unsafe {
            libc::getpwuid_r(
                uid,
                &mut pwd,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() && !pwd.pw_name.is_null() {
                let cstr = unsafe { CStr::from_ptr(pwd.pw_name) };
                if let Ok(name) = cstr.to_str()
                    && !name.is_empty()
                {
                    return name.to_owned();
                }
            }
            return uid.to_string();
        }
        if rc == libc::ERANGE && buf.len() < 65_536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return uid.to_string();
    }
}

fn resolve_gid_name(gid: u32) -> String {
    let mut buf = vec![0u8; 4096];
    loop {
        let mut grp: libc::group = unsafe { std::mem::zeroed() };
        let mut result: *mut libc::group = std::ptr::null_mut();
        let rc = unsafe {
            libc::getgrgid_r(
                gid,
                &mut grp,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
                &mut result,
            )
        };
        if rc == 0 {
            if !result.is_null() && !grp.gr_name.is_null() {
                let cstr = unsafe { CStr::from_ptr(grp.gr_name) };
                if let Ok(name) = cstr.to_str()
                    && !name.is_empty()
                {
                    return name.to_owned();
                }
            }
            return gid.to_string();
        }
        if rc == libc::ERANGE && buf.len() < 65_536 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        return gid.to_string();
    }
}

/// Inspects detailed POSIX metadata and backing mount storage for `path` without following symlinks.
pub fn inspect_extended_file_info(path: &Path) -> Option<ExtendedFileInfo> {
    let meta = fs::symlink_metadata(path).ok()?;
    let uid = meta.uid();
    let gid = meta.gid();
    let mount = inspect_mount_storage(path);
    let is_readonly = meta.permissions().readonly() || mount.as_ref().is_some_and(|m| m.read_only);
    Some(ExtendedFileInfo {
        owner: resolve_uid_name(uid),
        group: resolve_gid_name(gid),
        uid,
        gid,
        mode: meta.permissions().mode(),
        nlink: meta.nlink(),
        inode: meta.ino(),
        size_on_disk: meta.blocks().saturating_mul(512),
        created: meta.created().ok(),
        accessed: meta.accessed().ok(),
        modified: meta.modified().ok(),
        is_readonly,
        mount,
    })
}

fn starts_with_ignore_case(haystack: &str, prefix_lower: &str) -> bool {
    if prefix_lower.is_empty() {
        return true;
    }
    if haystack.is_ascii() && prefix_lower.is_ascii() {
        let hb = haystack.as_bytes();
        let pb = prefix_lower.as_bytes();
        if pb.len() > hb.len() {
            return false;
        }
        return hb[..pb.len()]
            .iter()
            .zip(pb)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b);
    }
    haystack.to_lowercase().starts_with(prefix_lower)
}

/// Fast, bounded directory autocomplete suggestions for the location bar.
pub fn list_location_suggestions(
    input: &str,
    recent: &[PathBuf],
    places: &[PathBuf],
    show_hidden: bool,
    limit: usize,
) -> Vec<PathBuf> {
    const MAX_SCAN_ENTRIES: usize = 2000;
    if limit == 0 {
        return Vec::new();
    }

    let trimmed = input.trim();
    let expanded = if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        let home_clean = home_str.trim_end_matches('/');
        if trimmed == "~" {
            format!("{home_clean}/")
        } else if let Some(rest) = trimmed.strip_prefix("~/") {
            format!("{home_clean}/{rest}")
        } else {
            trimmed.to_owned()
        }
    } else {
        trimmed.to_owned()
    };

    let mut results: Vec<PathBuf> = Vec::with_capacity(limit);
    let mut seen: HashSet<PathBuf> = HashSet::with_capacity(limit * 2);

    if expanded.is_empty() {
        for cand in places.iter().chain(recent.iter()) {
            if results.len() >= limit {
                break;
            }
            if cand.is_dir() && seen.insert(cand.clone()) {
                results.push(cand.clone());
            }
        }
        return results;
    }

    let (parent_dir, name_prefix): (Option<PathBuf>, &str) = if expanded.ends_with('/') {
        let dir_str = expanded.trim_end_matches('/');
        let p = if dir_str.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(dir_str)
        };
        (Some(p), "")
    } else if let Some(slash_idx) = expanded.rfind('/') {
        let raw_parent = &expanded[..slash_idx];
        let dir_str = raw_parent.trim_end_matches('/');
        let p = if dir_str.is_empty() {
            PathBuf::from("/")
        } else {
            PathBuf::from(dir_str)
        };
        (Some(p), &expanded[slash_idx + 1..])
    } else {
        (None, expanded.as_str())
    };

    let prefix_lower = name_prefix.to_lowercase();
    let include_hidden = show_hidden || name_prefix.starts_with('.');

    if let Some(ref pdir) = parent_dir
        && pdir.is_dir()
        && let Ok(read_dir) = fs::read_dir(pdir)
    {
        let mut prefix_matches: Vec<(String, PathBuf)> = Vec::new();
        let mut substr_matches: Vec<(String, PathBuf)> = Vec::new();

        for entry in read_dir.take(MAX_SCAN_ENTRIES).flatten() {
            let path = entry.path();
            let is_dir = match entry.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_dir()),
                _ => false,
            };
            if !is_dir {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            if prefix_lower.is_empty() || starts_with_ignore_case(&name, &prefix_lower) {
                prefix_matches.push((name, path));
            } else if contains_ignore_case(&name, &prefix_lower) {
                substr_matches.push((name, path));
            }
        }

        prefix_matches.sort_by(|a, b| compare_natural_ci(&a.0, &b.0));
        substr_matches.sort_by(|a, b| compare_natural_ci(&a.0, &b.0));

        for (_, path) in prefix_matches.into_iter().chain(substr_matches) {
            if results.len() >= limit {
                break;
            }
            if seen.insert(path.clone()) {
                results.push(path);
            }
        }
    }

    if results.len() < limit {
        let expanded_lower = expanded.to_lowercase();
        let mut extra: Vec<(u8, usize, PathBuf)> = Vec::new();
        let mut extra_seen: HashSet<PathBuf> = HashSet::new();

        for (idx, cand) in places.iter().chain(recent.iter()).enumerate() {
            if seen.contains(cand) || !extra_seen.insert(cand.clone()) || !cand.is_dir() {
                continue;
            }
            let path_str = cand.to_string_lossy();
            let base_name = cand
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();

            let rank = match &parent_dir {
                None => {
                    if starts_with_ignore_case(&base_name, &prefix_lower) {
                        Some(0)
                    } else if contains_ignore_case(&base_name, &prefix_lower) {
                        Some(1)
                    } else if contains_ignore_case(&path_str, &prefix_lower) {
                        Some(2)
                    } else {
                        None
                    }
                }
                Some(pdir) if prefix_lower.is_empty() => {
                    if cand.starts_with(pdir) && cand != pdir {
                        Some(0)
                    } else if contains_ignore_case(&path_str, &expanded_lower) {
                        Some(1)
                    } else {
                        None
                    }
                }
                Some(_) => {
                    if starts_with_ignore_case(&path_str, &expanded_lower) {
                        Some(0)
                    } else if starts_with_ignore_case(&base_name, &prefix_lower) {
                        Some(1)
                    } else if contains_ignore_case(&path_str, &expanded_lower) {
                        Some(2)
                    } else if contains_ignore_case(&base_name, &prefix_lower) {
                        Some(3)
                    } else {
                        None
                    }
                }
            };

            if let Some(r) = rank {
                extra.push((r, idx, cand.clone()));
            }
        }

        extra.sort_by_key(|(rank, idx, _)| (*rank, *idx));
        for (_, _, path) in extra {
            if results.len() >= limit {
                break;
            }
            if seen.insert(path.clone()) {
                results.push(path);
            }
        }
    }

    results
}

/// Creates a symbolic link at `link_path` pointing to `target`.
pub fn create_symlink(target: &Path, link_path: &Path) -> io::Result<()> {
    std::os::unix::fs::symlink(target, link_path)
}

/// Case-insensitive glob matcher supporting `*` and `?` wildcards (for Select by Pattern).
pub fn matches_glob(name: &str, pattern: &str) -> bool {
    let pat = pattern.trim();
    if pat.is_empty() {
        return false;
    }
    let n: Vec<char> = name.to_lowercase().chars().collect();
    let p: Vec<char> = pat.to_lowercase().chars().collect();
    let (mut ni, mut pi) = (0usize, 0usize);
    let (mut star_idx, mut match_idx) = (None, 0usize);

    while ni < n.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == n[ni]) {
            ni += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ni;
            pi += 1;
        } else if let Some(si) = star_idx {
            pi = si + 1;
            match_idx += 1;
            ni = match_idx;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Computes the lowercase hex SHA-256 digest of a file (delegating to `crate::checksum`).
pub fn sha256_file(path: &Path) -> io::Result<String> {
    crate::checksum::sha256_file_io(path)
}

/// Computes the lowercase hex SHA-256 digest of a byte slice (delegating to `crate::checksum`).
pub fn sha256_bytes(data: &[u8]) -> String {
    crate::checksum::sha256_bytes(data)
}

#[derive(Clone, Debug, PartialEq)]
pub struct FmPrefs {
    pub theme: String,
    pub show_hidden: bool,
    pub show_preview: bool,
    pub show_sidebar: bool,
    pub view_mode: String,
    pub zoom_percent: u16,
    pub bookmarks: Vec<PathBuf>,
    pub session_tabs: Vec<PathBuf>,
    pub session_active_tab: usize,
    pub split_view: bool,
    pub split_dir: Option<PathBuf>,
    pub recent_folders: Vec<PathBuf>,
    pub sort_col: String,
    pub sort_order: String,
    pub size_col_w: f32,
    pub mod_col_w: f32,
    pub perms_col_w: f32,
    // Layout & sidebar collapse/visibility state
    pub sidebar_width: f32,
    pub preview_width: f32,
    pub disk_usage_mode: bool,
    pub show_places_sidebar: bool,
    pub show_tags_sidebar: bool,
    pub show_smart_searches_sidebar: bool,
    pub show_recent_sidebar: bool,
    pub show_drives_sidebar: bool,
    pub show_network_sidebar: bool,
    pub show_trash_sidebar: bool,
    pub max_recent_folders: usize,
    // Appearance
    pub font_scale: f32,
    pub ui_font: String,
    pub mono_font: String,
    pub compact_toolbar: bool,
    pub row_density: String,
    pub grid_label_lines: usize,
    pub show_git_badges: bool,
    pub show_drive_bars: bool,
    pub show_video_badges: bool,
    // Behavior
    pub single_click_open: bool,
    pub confirm_trash: bool,
    pub confirm_permanent_delete: bool,
    pub restore_session_tabs: bool,
    pub remember_folder_views: bool,
    pub startup_mode: String,
    pub startup_custom_dir: String,
    pub enable_type_ahead: bool,
    pub inline_rename_enabled: bool,
    pub destructive_dialog_focus_confirm: bool,
    pub double_click_empty_goes_up: bool,
    pub spring_loaded_folders: bool,
    pub auto_select_created: bool,
    pub show_toast_notifications: bool,
    pub show_selection_checkboxes: bool,
    pub smooth_scrolling: bool,
    // Views & Sorting
    pub dirs_first: bool,
    pub natural_sort: bool,
    pub case_sensitive_sort: bool,
    pub sort_hidden_last: bool,
    pub group_by: String,
    pub size_format: String,
    pub date_format: String,
    pub show_col_type: bool,
    pub show_col_size: bool,
    pub show_col_modified: bool,
    pub show_col_perms: bool,
    // Thumbnails & Preview
    pub thumbs_enabled: bool,
    pub thumbs_images: bool,
    pub thumbs_videos: bool,
    pub thumbs_audio: bool,
    pub thumbs_pdfs: bool,
    pub thumbs_svgs: bool,
    pub folder_previews: bool,
    pub max_thumb_image_mb: u64,
    pub max_text_preview_kb: usize,
    // Advanced
    pub custom_terminal: String,
    pub hidden_toolbar_items: Vec<String>,
}

impl Default for FmPrefs {
    fn default() -> Self {
        Self {
            theme: "obsidian".to_owned(),
            show_hidden: false,
            show_preview: true,
            show_sidebar: true,
            view_mode: "list".to_owned(),
            zoom_percent: 100,
            bookmarks: Vec::new(),
            session_tabs: Vec::new(),
            session_active_tab: 0,
            split_view: false,
            split_dir: None,
            recent_folders: Vec::new(),
            sort_col: "name".to_owned(),
            sort_order: "asc".to_owned(),
            size_col_w: 82.0,
            mod_col_w: 126.0,
            perms_col_w: 86.0,
            sidebar_width: 210.0,
            preview_width: 300.0,
            disk_usage_mode: false,
            show_places_sidebar: true,
            show_tags_sidebar: true,
            show_smart_searches_sidebar: true,
            show_recent_sidebar: true,
            show_drives_sidebar: true,
            show_network_sidebar: true,
            show_trash_sidebar: true,
            max_recent_folders: 15,
            font_scale: 1.0,
            ui_font: "auto".to_owned(),
            mono_font: "auto".to_owned(),
            compact_toolbar: false,
            row_density: "normal".to_owned(),
            grid_label_lines: 3,
            show_git_badges: true,
            show_drive_bars: true,
            show_video_badges: true,
            single_click_open: false,
            confirm_trash: false,
            confirm_permanent_delete: true,
            restore_session_tabs: true,
            remember_folder_views: true,
            startup_mode: "last".to_owned(),
            startup_custom_dir: String::new(),
            enable_type_ahead: true,
            inline_rename_enabled: true,
            destructive_dialog_focus_confirm: true,
            double_click_empty_goes_up: true,
            spring_loaded_folders: true,
            auto_select_created: true,
            show_toast_notifications: true,
            show_selection_checkboxes: true,
            smooth_scrolling: true,
            dirs_first: true,
            natural_sort: true,
            case_sensitive_sort: false,
            sort_hidden_last: false,
            group_by: "none".to_owned(),
            size_format: "binary".to_owned(),
            date_format: "iso".to_owned(),
            show_col_type: true,
            show_col_size: true,
            show_col_modified: true,
            show_col_perms: true,
            thumbs_enabled: true,
            thumbs_images: true,
            thumbs_videos: true,
            thumbs_audio: true,
            thumbs_pdfs: true,
            thumbs_svgs: true,
            folder_previews: true,
            max_thumb_image_mb: 25,
            max_text_preview_kb: 64,
            custom_terminal: "auto".to_owned(),
            hidden_toolbar_items: Vec::new(),
        }
    }
}

fn escape_prefs_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_prefs_value(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn safe_clamp_f32(val: f32, default: f32, min: f32, max: f32) -> f32 {
    if val.is_finite() {
        val.clamp(min, max)
    } else {
        default
    }
}

impl FmPrefs {
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("rust-fm").join("prefs.ini"))
    }

    pub fn folder_views_path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("rust-fm").join("folder_views.ini"))
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(raw) = fs::read_to_string(path) else {
            return Self::default();
        };
        let mut prefs = Self::default();
        let mut saw_view_mode = false;
        let mut legacy_grid_mode = false;
        let mut saw_zoom_percent = false;
        let mut legacy_thumb_size: Option<f32> = None;
        for line in raw.lines() {
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let raw_val = v.trim();
            let val = unescape_prefs_value(raw_val);
            match k.trim() {
                "theme" => prefs.theme = val,
                "show_hidden" => prefs.show_hidden = raw_val == "true",
                "show_preview" => prefs.show_preview = raw_val == "true",
                "show_sidebar" => prefs.show_sidebar = raw_val == "true",
                "view_mode" => {
                    if matches!(raw_val, "list" | "grid" | "compact") {
                        prefs.view_mode = raw_val.to_owned();
                        saw_view_mode = true;
                    }
                }
                "grid_mode" => legacy_grid_mode = raw_val == "true",
                "zoom_percent" => {
                    if let Ok(zp) = raw_val.parse::<u16>() {
                        prefs.zoom_percent = ((zp.clamp(50, 200) + 5) / 10) * 10;
                        saw_zoom_percent = true;
                    }
                }
                "thumb_size" => {
                    if let Ok(sz) = raw_val.parse::<f32>()
                        && sz.is_finite()
                    {
                        legacy_thumb_size = Some(sz.clamp(56.0, 224.0));
                    }
                }
                "bookmark" => {
                    if !val.is_empty() {
                        let p = PathBuf::from(val);
                        if !prefs.bookmarks.contains(&p) {
                            prefs.bookmarks.push(p);
                        }
                    }
                }
                "session_tab" => {
                    if !val.is_empty() {
                        prefs.session_tabs.push(PathBuf::from(val));
                    }
                }
                "session_active_tab" => {
                    if let Ok(idx) = raw_val.parse::<usize>() {
                        prefs.session_active_tab = idx;
                    }
                }
                "split_view" => prefs.split_view = raw_val == "true",
                "split_dir" => {
                    if !val.is_empty() {
                        prefs.split_dir = Some(PathBuf::from(val));
                    }
                }
                "recent" => {
                    if !val.is_empty() {
                        let p = PathBuf::from(val);
                        if !prefs.recent_folders.contains(&p) {
                            prefs.recent_folders.push(p);
                        }
                    }
                }
                "sort_col" => prefs.sort_col = val,
                "sort_order" => prefs.sort_order = val,
                "size_col_w" => {
                    if let Ok(w) = raw_val.parse::<f32>()
                        && w.is_finite()
                    {
                        prefs.size_col_w = w.clamp(56.0, 240.0);
                    }
                }
                "mod_col_w" => {
                    if let Ok(w) = raw_val.parse::<f32>()
                        && w.is_finite()
                    {
                        prefs.mod_col_w = w.clamp(90.0, 260.0);
                    }
                }
                "perms_col_w" => {
                    if let Ok(w) = raw_val.parse::<f32>()
                        && w.is_finite()
                    {
                        prefs.perms_col_w = w.clamp(64.0, 180.0);
                    }
                }
                "sidebar_width" => {
                    if let Ok(w) = raw_val.parse::<f32>()
                        && w.is_finite()
                    {
                        prefs.sidebar_width = w.clamp(150.0, 420.0);
                    }
                }
                "preview_width" => {
                    if let Ok(w) = raw_val.parse::<f32>()
                        && w.is_finite()
                    {
                        prefs.preview_width = w.clamp(180.0, 560.0);
                    }
                }
                "disk_usage_mode" => prefs.disk_usage_mode = raw_val == "true",
                "show_places_sidebar" => prefs.show_places_sidebar = raw_val == "true",
                // Legacy key (UI-06): tolerated and ignored so migrated bookmarks/pins are unaffected.
                "show_bookmarks_sidebar" => {}
                "show_tags_sidebar" => prefs.show_tags_sidebar = raw_val == "true",
                "show_smart_searches_sidebar" => {
                    prefs.show_smart_searches_sidebar = raw_val == "true"
                }
                "show_recent_sidebar" => prefs.show_recent_sidebar = raw_val == "true",
                "show_drives_sidebar" => prefs.show_drives_sidebar = raw_val == "true",
                "show_network_sidebar" => prefs.show_network_sidebar = raw_val == "true",
                "show_trash_sidebar" => prefs.show_trash_sidebar = raw_val == "true",
                "max_recent_folders" => {
                    if let Ok(n) = raw_val.parse::<usize>() {
                        prefs.max_recent_folders = n.clamp(4, 30);
                    }
                }
                "font_scale" => {
                    if let Ok(s) = raw_val.parse::<f32>()
                        && s.is_finite()
                    {
                        prefs.font_scale = s.clamp(0.85, 1.35);
                    }
                }
                "ui_font" if !val.is_empty() => {
                    prefs.ui_font = val;
                }
                "mono_font" if !val.is_empty() => {
                    prefs.mono_font = val;
                }
                "compact_toolbar" => prefs.compact_toolbar = raw_val == "true",
                "row_density" => {
                    if matches!(raw_val, "compact" | "normal" | "comfortable") {
                        prefs.row_density = raw_val.to_owned();
                    }
                }
                "grid_label_lines" => {
                    if let Ok(n) = raw_val.parse::<usize>() {
                        prefs.grid_label_lines = n.clamp(2, 3);
                    }
                }
                "show_git_badges" => prefs.show_git_badges = raw_val == "true",
                "show_drive_bars" => prefs.show_drive_bars = raw_val == "true",
                "show_video_badges" => prefs.show_video_badges = raw_val == "true",
                "single_click_open" => prefs.single_click_open = raw_val == "true",
                "confirm_trash" => prefs.confirm_trash = raw_val == "true",
                "confirm_permanent_delete" => prefs.confirm_permanent_delete = raw_val == "true",
                "restore_session_tabs" => prefs.restore_session_tabs = raw_val == "true",
                "remember_folder_views" => prefs.remember_folder_views = raw_val == "true",
                "startup_mode" => {
                    if matches!(raw_val, "last" | "home" | "custom") {
                        prefs.startup_mode = raw_val.to_owned();
                    }
                }
                "startup_custom_dir" => prefs.startup_custom_dir = val,
                "enable_type_ahead" => prefs.enable_type_ahead = raw_val == "true",
                "inline_rename_enabled" => prefs.inline_rename_enabled = raw_val == "true",
                "destructive_dialog_focus_confirm" => {
                    prefs.destructive_dialog_focus_confirm = raw_val == "true"
                }
                "double_click_empty_goes_up" => {
                    prefs.double_click_empty_goes_up = raw_val == "true"
                }
                "spring_loaded_folders" => prefs.spring_loaded_folders = raw_val == "true",
                "auto_select_created" => prefs.auto_select_created = raw_val == "true",
                "show_toast_notifications" => prefs.show_toast_notifications = raw_val == "true",
                "show_selection_checkboxes" => {
                    prefs.show_selection_checkboxes = raw_val == "true"
                }
                "smooth_scrolling" => prefs.smooth_scrolling = raw_val == "true",
                "dirs_first" => prefs.dirs_first = raw_val == "true",
                "natural_sort" => prefs.natural_sort = raw_val == "true",
                "case_sensitive_sort" => prefs.case_sensitive_sort = raw_val == "true",
                "sort_hidden_last" => prefs.sort_hidden_last = raw_val == "true",
                "group_by" => {
                    if matches!(raw_val, "none" | "type" | "date" | "size") {
                        prefs.group_by = raw_val.to_owned();
                    }
                }
                "size_format" => {
                    if matches!(raw_val, "binary" | "decimal") {
                        prefs.size_format = raw_val.to_owned();
                    }
                }
                "date_format" => {
                    if matches!(raw_val, "iso" | "relative" | "short") {
                        prefs.date_format = raw_val.to_owned();
                    }
                }
                "show_col_type" => prefs.show_col_type = raw_val == "true",
                "show_col_size" => prefs.show_col_size = raw_val == "true",
                "show_col_modified" => prefs.show_col_modified = raw_val == "true",
                "show_col_perms" => prefs.show_col_perms = raw_val == "true",
                "thumbs_enabled" => prefs.thumbs_enabled = raw_val == "true",
                "thumbs_images" => prefs.thumbs_images = raw_val == "true",
                "thumbs_videos" => prefs.thumbs_videos = raw_val == "true",
                "thumbs_audio" => prefs.thumbs_audio = raw_val == "true",
                "thumbs_pdfs" => prefs.thumbs_pdfs = raw_val == "true",
                "thumbs_svgs" => prefs.thumbs_svgs = raw_val == "true",
                "folder_previews" => prefs.folder_previews = raw_val == "true",
                "hidden_toolbar_item" => {
                    if !val.is_empty() && !prefs.hidden_toolbar_items.iter().any(|x| x == &val) {
                        prefs.hidden_toolbar_items.push(val);
                    }
                }
                "max_thumb_image_mb" => {
                    if let Ok(mb) = raw_val.parse::<u64>() {
                        prefs.max_thumb_image_mb = mb.clamp(1, 200);
                    }
                }
                "max_text_preview_kb" => {
                    if let Ok(kb) = raw_val.parse::<usize>() {
                        prefs.max_text_preview_kb = kb.clamp(8, 1024);
                    }
                }
                "custom_terminal" if !val.is_empty() => {
                    prefs.custom_terminal = val;
                }
                _ => {}
            }
        }
        if !saw_view_mode && legacy_grid_mode {
            prefs.view_mode = "grid".to_owned();
        }
        if !saw_zoom_percent
            && let Some(sz) = legacy_thumb_size
        {
            let pct = ((sz / 112.0 * 100.0).round() as u16).clamp(50, 200);
            prefs.zoom_percent = ((pct + 5) / 10) * 10;
        }
        prefs
    }

    pub fn save_to(&self, path: &Path) -> io::Result<()> {
        let zoom_pct = ((self.zoom_percent.clamp(50, 200) + 5) / 10) * 10;
        let synced_thumb = (112.0 * zoom_pct as f32 / 100.0).round().clamp(56.0, 224.0);
        let mut out = format!(
            "theme={}\nshow_hidden={}\nshow_preview={}\nshow_sidebar={}\nview_mode={}\ngrid_mode={}\nzoom_percent={}\nthumb_size={:.0}\nsession_active_tab={}\nsplit_view={}\nsort_col={}\nsort_order={}\nsize_col_w={:.0}\nmod_col_w={:.0}\nperms_col_w={:.0}\nsidebar_width={:.0}\npreview_width={:.0}\ndisk_usage_mode={}\nshow_places_sidebar={}\nshow_tags_sidebar={}\nshow_smart_searches_sidebar={}\nshow_recent_sidebar={}\nshow_drives_sidebar={}\nshow_network_sidebar={}\nshow_trash_sidebar={}\nmax_recent_folders={}\nfont_scale={:.2}\nui_font={}\nmono_font={}\ncompact_toolbar={}\nrow_density={}\ngrid_label_lines={}\nshow_git_badges={}\nshow_drive_bars={}\nshow_video_badges={}\nsingle_click_open={}\nconfirm_trash={}\nconfirm_permanent_delete={}\nrestore_session_tabs={}\nremember_folder_views={}\nstartup_mode={}\nstartup_custom_dir={}\nenable_type_ahead={}\ninline_rename_enabled={}\ndestructive_dialog_focus_confirm={}\ndouble_click_empty_goes_up={}\nspring_loaded_folders={}\nauto_select_created={}\nshow_toast_notifications={}\nshow_selection_checkboxes={}\nsmooth_scrolling={}\ndirs_first={}\nnatural_sort={}\ncase_sensitive_sort={}\nsort_hidden_last={}\ngroup_by={}\nsize_format={}\ndate_format={}\nshow_col_type={}\nshow_col_size={}\nshow_col_modified={}\nshow_col_perms={}\nthumbs_enabled={}\nthumbs_images={}\nthumbs_videos={}\nthumbs_audio={}\nthumbs_pdfs={}\nthumbs_svgs={}\nfolder_previews={}\nmax_thumb_image_mb={}\nmax_text_preview_kb={}\ncustom_terminal={}\n",
            escape_prefs_value(&self.theme),
            self.show_hidden,
            self.show_preview,
            self.show_sidebar,
            escape_prefs_value(&self.view_mode),
            self.view_mode == "grid",
            zoom_pct,
            synced_thumb,
            self.session_active_tab,
            self.split_view,
            escape_prefs_value(&self.sort_col),
            escape_prefs_value(&self.sort_order),
            safe_clamp_f32(self.size_col_w, 82.0, 56.0, 240.0),
            safe_clamp_f32(self.mod_col_w, 126.0, 90.0, 260.0),
            safe_clamp_f32(self.perms_col_w, 86.0, 64.0, 180.0),
            safe_clamp_f32(self.sidebar_width, 210.0, 150.0, 420.0),
            safe_clamp_f32(self.preview_width, 300.0, 180.0, 560.0),
            self.disk_usage_mode,
            self.show_places_sidebar,
            self.show_tags_sidebar,
            self.show_smart_searches_sidebar,
            self.show_recent_sidebar,
            self.show_drives_sidebar,
            self.show_network_sidebar,
            self.show_trash_sidebar,
            self.max_recent_folders.clamp(4, 30),
            safe_clamp_f32(self.font_scale, 1.0, 0.85, 1.35),
            escape_prefs_value(&self.ui_font),
            escape_prefs_value(&self.mono_font),
            self.compact_toolbar,
            escape_prefs_value(&self.row_density),
            self.grid_label_lines.clamp(2, 3),
            self.show_git_badges,
            self.show_drive_bars,
            self.show_video_badges,
            self.single_click_open,
            self.confirm_trash,
            self.confirm_permanent_delete,
            self.restore_session_tabs,
            self.remember_folder_views,
            escape_prefs_value(&self.startup_mode),
            escape_prefs_value(&self.startup_custom_dir),
            self.enable_type_ahead,
            self.inline_rename_enabled,
            self.destructive_dialog_focus_confirm,
            self.double_click_empty_goes_up,
            self.spring_loaded_folders,
            self.auto_select_created,
            self.show_toast_notifications,
            self.show_selection_checkboxes,
            self.smooth_scrolling,
            self.dirs_first,
            self.natural_sort,
            self.case_sensitive_sort,
            self.sort_hidden_last,
            escape_prefs_value(&self.group_by),
            escape_prefs_value(&self.size_format),
            escape_prefs_value(&self.date_format),
            self.show_col_type,
            self.show_col_size,
            self.show_col_modified,
            self.show_col_perms,
            self.thumbs_enabled,
            self.thumbs_images,
            self.thumbs_videos,
            self.thumbs_audio,
            self.thumbs_pdfs,
            self.thumbs_svgs,
            self.folder_previews,
            self.max_thumb_image_mb.clamp(1, 200),
            self.max_text_preview_kb.clamp(8, 1024),
            escape_prefs_value(&self.custom_terminal),
        );
        if let Some(sd) = &self.split_dir {
            out.push_str("split_dir=");
            out.push_str(&escape_prefs_value(&sd.to_string_lossy()));
            out.push('\n');
        }
        for b in &self.bookmarks {
            out.push_str("bookmark=");
            out.push_str(&escape_prefs_value(&b.to_string_lossy()));
            out.push('\n');
        }
        for t in &self.session_tabs {
            out.push_str("session_tab=");
            out.push_str(&escape_prefs_value(&t.to_string_lossy()));
            out.push('\n');
        }
        for r in self.recent_folders.iter().take(self.max_recent_folders.clamp(4, 30)) {
            out.push_str("recent=");
            out.push_str(&escape_prefs_value(&r.to_string_lossy()));
            out.push('\n');
        }
        for item in &self.hidden_toolbar_items {
            out.push_str("hidden_toolbar_item=");
            out.push_str(&escape_prefs_value(item));
            out.push('\n');
        }
        atomic_write_file(path, out.as_bytes())
    }
}

/// Clears cached thumbnail files in `~/.cache/thumbnails/normal` and `~/.cache/thumbnails/fail/rust-fm`.
pub fn clear_thumbnail_cache() -> Result<usize, String> {
    let Some(cache_dir) = dirs::cache_dir() else {
        return Err("Cannot resolve cache directory".to_owned());
    };
    let mut removed = 0usize;
    for sub in [
        cache_dir.join("thumbnails").join("normal"),
        cache_dir.join("thumbnails").join("large"),
        cache_dir.join("thumbnails").join("fail").join("rust-fm"),
    ] {
        if let Ok(rd) = fs::read_dir(&sub) {
            for entry in rd.flatten() {
                let p = entry.path();
                if p.is_file() && fs::remove_file(&p).is_ok() {
                    removed += 1;
                }
            }
        }
    }
    Ok(removed)
}

/// Load per-folder view mode overrides from `folder_views.ini` (`path=mode` lines).
pub fn load_folder_views(path: &Path) -> HashMap<PathBuf, String> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((k, v)) = trimmed.rsplit_once('=') {
            let mode = v.trim();
            if !k.is_empty() && matches!(mode, "list" | "grid" | "compact") {
                map.insert(PathBuf::from(k), mode.to_owned());
            }
        }
    }
    map
}

/// Save per-folder view mode overrides to `folder_views.ini` atomically.
pub fn save_folder_views(path: &Path, map: &HashMap<PathBuf, String>) -> io::Result<()> {
    let mut entries: Vec<(&PathBuf, &String)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (dir, mode) in entries {
        if matches!(mode.as_str(), "list" | "grid" | "compact") {
            let s = dir.display().to_string();
            if !s.contains('\n') && !s.contains('\r') {
                out.push_str(&s);
                out.push('=');
                out.push_str(mode);
                out.push('\n');
            }
        }
    }
    atomic_write_file(path, out.as_bytes())
}

pub struct FolderSizeResult {
    pub generation: u64,
    pub path: PathBuf,
    pub bytes: u64,
}

/// Background worker that calculates recursive folder sizes without blocking the UI.
pub struct FolderSizeWorker {
    tx: std::sync::mpsc::Sender<(u64, Vec<PathBuf>)>,
    rx: std::sync::mpsc::Receiver<FolderSizeResult>,
}

impl FolderSizeWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = std::sync::mpsc::channel::<(u64, Vec<PathBuf>)>();
        let (res_tx, res_rx) = std::sync::mpsc::channel::<FolderSizeResult>();

        std::thread::Builder::new()
            .name("rust-fm-du".to_owned())
            .spawn(move || {
                let mut pending: Option<(u64, Vec<PathBuf>)> = None;
                loop {
                    let mut latest = match pending.take() {
                        Some(p) => p,
                        None => match req_rx.recv() {
                            Ok(p) => p,
                            Err(_) => return,
                        },
                    };
                    while let Ok(newer) = req_rx.try_recv() {
                        latest = newer;
                    }
                    let (generation, dirs) = latest;
                    for dir in dirs {
                        if let Ok(newer) = req_rx.try_recv() {
                            pending = Some(newer);
                            break;
                        }
                        if is_gvfs_path(&dir) {
                            continue;
                        }
                        let stats = folder_stats(&dir, 150_000);
                        if res_tx
                            .send(FolderSizeResult {
                                generation,
                                path: dir,
                                bytes: stats.total_bytes,
                            })
                            .is_err()
                        {
                            return;
                        }
                        repaint_ctx.request_repaint();
                    }
                }
            })
            .expect("failed to spawn folder size worker");

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    pub fn request(&self, generation: u64, dirs: Vec<PathBuf>) {
        let local_dirs: Vec<PathBuf> = dirs.into_iter().filter(|d| !is_gvfs_path(d)).collect();
        if !local_dirs.is_empty() {
            let _ = self.tx.send((generation, local_dirs));
        }
    }

    pub fn drain(&self) -> Vec<FolderSizeResult> {
        let mut out = Vec::new();
        while let Ok(item) = self.rx.try_recv() {
            out.push(item);
        }
        out
    }
}

/// Encodes local file paths as RFC 2483 `text/uri-list` (`file:///...` lines).
pub fn encode_uri_list(paths: &[PathBuf]) -> String {
    use std::os::unix::ffi::OsStrExt;
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        for &b in p.as_os_str().as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out.push_str("\r\n");
    }
    out
}

/// Parses an RFC 2483 `text/uri-list` string into local `PathBuf`s (skipping comments & invalid URIs).
pub fn parse_uri_list_paths(raw: &str) -> Vec<PathBuf> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let rest = if let Some(r) = trimmed.strip_prefix("file://localhost") {
            r
        } else if let Some(r) = trimmed.strip_prefix("file://") {
            r
        } else {
            continue;
        };
        if !rest.starts_with('/') {
            continue;
        }
        let bytes = rest.as_bytes();
        let mut decoded = Vec::with_capacity(bytes.len());
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'%'
                && i + 2 < bytes.len()
                && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16)
            {
                decoded.push(val);
                i += 3;
                continue;
            }
            decoded.push(bytes[i]);
            i += 1;
        }
        let path = PathBuf::from(OsString::from_vec(decoded));
        if path.symlink_metadata().is_ok() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Writes `text/uri-list` to the Linux OS clipboard (`wl-copy` on Wayland, `xclip` on X11) on a detached background thread.
pub fn write_os_file_clipboard(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    let payload = encode_uri_list(&paths);
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        let mut cmd = if is_wayland {
            let mut c = Command::new("wl-copy");
            c.args(["--type", "text/uri-list"]);
            c
        } else {
            let mut c = Command::new("xclip");
            c.args(["-selection", "clipboard", "-t", "text/uri-list"]);
            c
        };
        if let Ok(mut child) = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            if let Some(mut stdin) = child.stdin.take() {
                let _ = stdin.write_all(payload.as_bytes());
            }
            let _ = child.wait();
        }
    });
}

const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(750);
const MAX_CLIPBOARD_URI_BYTES: usize = 2 * 1024 * 1024;

fn read_os_file_clipboard_from_cmd(cmd: &mut Command, timeout: Duration) -> Vec<PathBuf> {
    let Some(stdout) = run_command_output_with_timeout(cmd, timeout, MAX_CLIPBOARD_URI_BYTES) else {
        return Vec::new();
    };
    parse_uri_list_paths(&String::from_utf8_lossy(&stdout))
}

/// Reads local file paths from the Linux OS clipboard (`text/uri-list`) if available.
/// Bounded by a short timeout with process-group cleanup so a hung clipboard owner
/// cannot freeze the UI thread.
pub fn read_os_file_clipboard() -> Vec<PathBuf> {
    let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let mut cmd = if is_wayland {
        let mut c = Command::new("wl-paste");
        c.args(["--no-newline", "--type", "text/uri-list"]);
        c
    } else {
        let mut c = Command::new("xclip");
        c.args(["-o", "-selection", "clipboard", "-t", "text/uri-list"]);
        c
    };
    read_os_file_clipboard_from_cmd(&mut cmd, CLIPBOARD_READ_TIMEOUT)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("rust-fm-test-{label}-{nanos}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn formats_sizes_and_permissions() {
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(1024), "1.0 KiB");
        assert_eq!(format_size(1024 * 1024 * 3 / 2), "1.5 MiB");
        assert_eq!(format_permissions(0o755, true, false), "drwxr-xr-x");
        assert_eq!(format_permissions(0o644, false, false), "-rw-r--r--");
        assert_eq!(format_permissions(0o777, false, true), "lrwxrwxrwx");
    }

    #[test]
    fn unique_destination_avoids_overwrite() {
        let dir = make_temp_dir("unique");
        let first = dir.join("notes.txt");
        fs::write(&first, "hi").unwrap();

        let second = unique_destination(&dir, "notes.txt");
        assert_eq!(second.file_name().unwrap(), "notes (copy).txt");
        fs::write(&second, "hi2").unwrap();

        let third = unique_destination(&dir, "notes.txt");
        assert_eq!(third.file_name().unwrap(), "notes (copy 2).txt");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unique_destination_handles_compound_archives_and_dotfiles() {
        let dir = make_temp_dir("unique-compound");

        for ext in [".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tar.lz4"] {
            let name = format!("backup{ext}");
            fs::write(dir.join(&name), "archive").unwrap();

            let first_copy = unique_destination(&dir, &name);
            assert_eq!(
                first_copy.file_name().unwrap(),
                format!("backup (copy){ext}").as_str()
            );
            fs::write(&first_copy, "archive2").unwrap();

            let second_copy = unique_destination(&dir, &name);
            assert_eq!(
                second_copy.file_name().unwrap(),
                format!("backup (copy 2){ext}").as_str()
            );
        }

        fs::write(dir.join(".bashrc"), "export PATH=$PATH").unwrap();
        let dot_copy = unique_destination(&dir, ".bashrc");
        assert_eq!(dot_copy.file_name().unwrap(), ".bashrc (copy)");
        fs::write(&dot_copy, "copy").unwrap();
        let dot_copy_2 = unique_destination(&dir, ".bashrc");
        assert_eq!(dot_copy_2.file_name().unwrap(), ".bashrc (copy 2)");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn natural_ci_sorting_orders_numbers_and_breaks_case_ties_deterministically() {
        assert_eq!(
            compare_natural_ci("file2.txt", "file10.txt"),
            Ordering::Less
        );
        assert_eq!(
            compare_natural_ci("file10.txt", "file2.txt"),
            Ordering::Greater
        );
        assert_eq!(
            compare_natural_ci("file1.txt", "file01.txt"),
            Ordering::Less
        );
        assert_eq!(
            compare_natural_ci("file00.txt", "file1.txt"),
            Ordering::Less
        );
        assert_eq!(compare_natural_ci("0", "00"), Ordering::Less);
        assert_eq!(compare_natural_ci("Alpha", "alpha"), Ordering::Less);
        assert_eq!(compare_natural_ci("alpha", "Alpha"), Ordering::Greater);
        assert_eq!(compare_natural_ci("alpha", "alpha"), Ordering::Equal);
        assert_eq!(
            compare_natural_ci("File2.txt", "file10.txt"),
            Ordering::Less
        );

        let mut names = vec![
            "file10.txt",
            "file2.txt",
            "File1.txt",
            "file01.txt",
            "file1.txt",
            "Alpha.txt",
            "alpha.txt",
            "beta.txt",
        ];
        names.sort_by(|a, b| compare_natural_ci(a, b));
        assert_eq!(
            names,
            vec![
                "Alpha.txt",
                "alpha.txt",
                "beta.txt",
                "File1.txt",
                "file1.txt",
                "file01.txt",
                "file2.txt",
                "file10.txt",
            ]
        );

        // Verify strict total order properties (antisymmetry + transitivity).
        let samples = [
            "", "!", "0", "00", "1", "01", "2", "002", "10", "A", "a", "A1", "a1", "a01", "a2",
            "a10", "a-1", "a_1", "~",
        ];
        for &x in &samples {
            assert_eq!(compare_natural_ci(x, x), Ordering::Equal);
            for &y in &samples {
                let xy = compare_natural_ci(x, y);
                let yx = compare_natural_ci(y, x);
                assert_eq!(xy, yx.reverse());
                for &z in &samples {
                    let yz = compare_natural_ci(y, z);
                    let xz = compare_natural_ci(x, z);
                    if xy == Ordering::Less && yz == Ordering::Less {
                        assert_eq!(xz, Ordering::Less, "transitivity failed for {x}, {y}, {z}");
                    }
                }
            }
        }
    }

    #[test]
    fn copy_and_move_reject_self_subdirectory_and_preserve_dir_mode() {
        let dir = make_temp_dir("self-copy");
        let src_dir = dir.join("parent");
        let sub_dir = src_dir.join("sub");
        fs::create_dir_all(&sub_dir).unwrap();
        fs::write(sub_dir.join("item.txt"), "data").unwrap();
        fs::set_permissions(&src_dir, fs::Permissions::from_mode(0o750)).unwrap();

        let copy_into_child = copy_recursive(&src_dir, &src_dir.join("copy"));
        assert_eq!(
            copy_into_child.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let copy_into_nested = copy_recursive(&src_dir, &src_dir.join("sub").join("deep").join("copy"));
        assert_eq!(
            copy_into_nested.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let move_into_child = move_item(&src_dir, &src_dir.join("moved"));
        assert_eq!(
            move_into_child.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let move_into_nested = move_item(&src_dir, &src_dir.join("sub").join("deep").join("moved"));
        assert_eq!(
            move_into_nested.unwrap_err().kind(),
            io::ErrorKind::InvalidInput
        );

        let dst_dir = dir.join("parent_copy");
        copy_recursive(&src_dir, &dst_dir).unwrap();
        assert_eq!(
            fs::metadata(&dst_dir).unwrap().permissions().mode() & 0o777,
            0o750
        );
        assert_eq!(
            fs::read_to_string(dst_dir.join("sub").join("item.txt")).unwrap(),
            "data"
        );

        // Special files (FIFOs) must return Unsupported instead of blocking.
        let fifo_path = dir.join("test.fifo");
        if Command::new("mkfifo")
            .arg(&fifo_path)
            .status()
            .is_ok_and(|s| s.success())
        {
            let fifo_err = copy_recursive(&fifo_path, &dir.join("fifo_copy")).unwrap_err();
            assert_eq!(fifo_err.kind(), io::ErrorKind::Unsupported);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn copy_move_and_directory_sorting() {
        let dir = make_temp_dir("ops");
        fs::create_dir(dir.join("beta_dir")).unwrap();
        fs::write(dir.join("alpha.txt"), "hello").unwrap();
        fs::write(dir.join(".hidden"), "secret").unwrap();

        let visible = read_directory(&dir, false, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(visible.len(), 2);
        // Folder must come before file even though 'b' > 'a'.
        assert_eq!(visible[0].name, "beta_dir");
        assert_eq!(visible[1].name, "alpha.txt");

        let with_hidden = read_directory(&dir, true, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(with_hidden.len(), 3);

        let copied = dir.join("alpha_copy.txt");
        copy_recursive(&dir.join("alpha.txt"), &copied).unwrap();
        assert_eq!(fs::read_to_string(&copied).unwrap(), "hello");

        let moved = dir.join("alpha_moved.txt");
        move_item(&copied, &moved).unwrap();
        assert!(!copied.exists());
        assert_eq!(fs::read_to_string(&moved).unwrap(), "hello");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_file_duplicate_stats_chmod_search_and_prefs_roundtrip() {
        let dir = make_temp_dir("classic-ops");
        let file = dir.join("script.sh");
        create_empty_file(&file).unwrap();
        assert!(file.exists());
        assert!(create_empty_file(&file).is_err());

        fs::write(&file, "#!/bin/sh\necho hi\n").unwrap();
        let mode = set_executable(&file, true).unwrap();
        assert_ne!(mode & 0o111, 0);
        let mode2 = set_executable(&file, false).unwrap();
        assert_eq!(mode2 & 0o111, 0);

        let dup = duplicate_item(&file).unwrap();
        assert!(dup.exists());
        assert_eq!(dup.file_name().unwrap(), "script (copy).sh");

        let sub = dir.join("nested");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("needle_target.txt"), "12345").unwrap();

        let stats = folder_stats(&dir, 1000);
        assert_eq!(stats.dirs, 1);
        assert_eq!(stats.files, 3);
        assert!(stats.total_bytes >= 5);

        let hits = search_recursive(&dir, "needle", false, 50);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].name, "needle_target.txt");

        let archive = crate::archives::create_archive(
            &dir,
            std::slice::from_ref(&file),
            "script.sh",
            crate::archives::ArchiveFormat::TarGz,
        )
        .unwrap();
        assert!(is_extractable_archive(&archive));
        let extracted = extract_archive(&archive).unwrap();
        assert!(extracted.join("script.sh").exists());

        let prefs_file = dir.join("prefs.ini");
        let prefs = FmPrefs {
            theme: "midnight".to_owned(),
            show_hidden: true,
            show_preview: false,
            show_sidebar: true,
            view_mode: "compact".to_owned(),
            zoom_percent: 140,
            bookmarks: vec![dir.clone(), sub.clone()],
            session_tabs: vec![dir.clone(), sub.clone()],
            session_active_tab: 1,
            split_view: true,
            split_dir: Some(sub.clone()),
            recent_folders: vec![sub.clone(), dir.clone()],
            sort_col: "modified".to_owned(),
            sort_order: "desc".to_owned(),
            size_col_w: 110.0,
            mod_col_w: 150.0,
            perms_col_w: 96.0,
            ..FmPrefs::default()
        };
        prefs.save_to(&prefs_file).unwrap();
        let saved_raw = fs::read_to_string(&prefs_file).unwrap();
        assert!(saved_raw.contains("grid_mode=false\n"));
        assert!(saved_raw.contains("thumb_size=157\n"));
        let loaded = FmPrefs::load_from(&prefs_file);
        assert_eq!(loaded, prefs);

        let fv_file = dir.join("folder_views.ini");
        let mut fv = HashMap::new();
        fv.insert(dir.clone(), "grid".to_owned());
        fv.insert(sub.clone(), "compact".to_owned());
        save_folder_views(&fv_file, &fv).unwrap();
        let fv_loaded = load_folder_views(&fv_file);
        assert_eq!(fv_loaded, fv);

        // Legacy prefs.ini without view_mode / zoom_percent still honors grid_mode & thumb_size
        let legacy_file = dir.join("legacy_prefs.ini");
        fs::write(&legacy_file, "theme=obsidian\ngrid_mode=true\nthumb_size=168\n").unwrap();
        let legacy_loaded = FmPrefs::load_from(&legacy_file);
        assert_eq!(legacy_loaded.view_mode, "grid");
        assert_eq!(legacy_loaded.zoom_percent, 150);

        // Invalid or empty view_mode falls back cleanly instead of storing garbage
        let bogus_file = dir.join("bogus_prefs.ini");
        fs::write(&bogus_file, "view_mode=bogus\ngrid_mode=true\n").unwrap();
        let bogus_loaded = FmPrefs::load_from(&bogus_file);
        assert_eq!(bogus_loaded.view_mode, "grid");

        let empty_vm_file = dir.join("empty_vm_prefs.ini");
        fs::write(&empty_vm_file, "view_mode=\ngrid_mode=false\n").unwrap();
        let empty_vm_loaded = FmPrefs::load_from(&empty_vm_file);
        assert_eq!(empty_vm_loaded.view_mode, "list");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sha256_disk_space_glob_symlink_and_type_sort() {
        // NIST SHA-256 vectors
        assert_eq!(
            sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let dir = make_temp_dir("extras");
        let f = dir.join("sample.txt");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(
            sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Disk space
        let ds = disk_space_for_path(&dir).expect("statvfs should succeed on temp dir");
        assert!(ds.total_bytes > 0);
        assert!(ds.used_ratio() >= 0.0 && ds.used_ratio() <= 1.0);

        // Symlink
        let link = dir.join("sample_link.txt");
        create_symlink(&f, &link).unwrap();
        assert!(fs::symlink_metadata(&link).unwrap().file_type().is_symlink());

        // Glob matching
        assert!(matches_glob("main.rs", "*.rs"));
        assert!(matches_glob("IMG_001.JPG", "img_???.jpg"));
        assert!(!matches_glob("notes.txt", "*.rs"));
        assert!(!matches_glob("anything", ""));

        // Sort by Type
        fs::write(dir.join("z.a"), "1").unwrap();
        fs::write(dir.join("a.z"), "1").unwrap();
        let entries = read_directory(&dir, false, "", SortColumn::Type, SortOrder::Asc).unwrap();
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        let pos_a = names.iter().position(|&n| n == "z.a").unwrap();
        let pos_z = names.iter().position(|&n| n == "a.z").unwrap();
        assert!(pos_a < pos_z, "expected .a before .z in Type sort: {names:?}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn massive_2000_entry_directory_sort_search_and_archive_stress() {
        let dir = make_temp_dir("massive-2000");
        let sub_a = dir.join("00_alpha_folder");
        let sub_b = dir.join("99_omega_folder");
        fs::create_dir(&sub_a).unwrap();
        fs::create_dir(&sub_b).unwrap();

        // Create 1,950 regular files + 48 hidden files + 2 folders = 2,000 entries
        for i in 0..1950u32 {
            let name = match i % 5 {
                0 => format!("photo_{i:04}_vacation_summer_2026.png"),
                1 => format!("video_{i:04}_clip_4k_hdr.mp4"),
                2 => format!("document_report_{i:04}_final_v2.txt"),
                3 => format!("archive_{i:04}.tar.gz"),
                _ => format!("unicode_日本語_файл_{i:04}.md"),
            };
            let payload = "x".repeat((i % 256) as usize);
            fs::write(dir.join(name), payload).unwrap();
        }
        for i in 0..48u32 {
            fs::write(dir.join(format!(".hidden_config_{i:02}")), "h").unwrap();
        }
        fs::write(sub_a.join("deep_needle_match_2026.txt"), "found me").unwrap();
        fs::write(sub_b.join("another_needle_match.log"), "found me too").unwrap();

        // Read all visible entries (1950 files + 2 dirs = 1952)
        let visible = read_directory(&dir, false, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(visible.len(), 1952);
        assert!(visible[0].is_dir && visible[1].is_dir);
        assert!(!visible[2].is_dir);

        // Read with hidden enabled (1952 + 48 = 2000)
        let all = read_directory(&dir, true, "", SortColumn::Name, SortOrder::Asc).unwrap();
        assert_eq!(all.len(), 2000);

        // Filter for videos
        let videos =
            read_directory(&dir, false, ".mp4", SortColumn::Size, SortOrder::Desc).unwrap();
        assert_eq!(videos.len(), 390);
        for w in videos.windows(2) {
            assert!(w[0].size >= w[1].size);
        }

        // Recursive search across 2,000+ entries
        let hits = search_recursive(&dir, "needle_match", false, 100);
        assert_eq!(hits.len(), 2);

        // Folder stats across 2,000+ entries
        let stats = folder_stats(&dir, 5000);
        assert_eq!(stats.dirs, 2);
        assert_eq!(stats.files, 2000);

        // Compress + extract multiple files & folder
        let tar_path = crate::archives::create_archive(
            &dir,
            &[sub_a.clone(), dir.join("document_report_0002_final_v2.txt")],
            "archive",
            crate::archives::ArchiveFormat::TarGz,
        )
        .unwrap();
        assert!(tar_path.exists());
        let extracted = extract_archive(&tar_path).unwrap();
        assert!(
            extracted
                .join("00_alpha_folder")
                .join("deep_needle_match_2026.txt")
                .exists()
        );
        assert!(extracted.join("document_report_0002_final_v2.txt").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_show_bookmarks_sidebar_is_ignored_without_deleting_pins() {
        let dir = make_temp_dir("ui06-bookmarks");
        let prefs_file = dir.join("prefs.ini");
        fs::write(
            &prefs_file,
            "theme=obsidian\nshow_bookmarks_sidebar=false\nbookmark=/tmp/pin_one\nbookmark=/tmp/pin_two\n",
        )
        .unwrap();

        let loaded = FmPrefs::load_from(&prefs_file);
        assert!(loaded.thumbs_audio);
        assert_eq!(
            loaded.bookmarks,
            vec![PathBuf::from("/tmp/pin_one"), PathBuf::from("/tmp/pin_two")]
        );

        loaded.save_to(&prefs_file).unwrap();
        let saved = fs::read_to_string(&prefs_file).unwrap();
        assert!(
            !saved.contains("show_bookmarks_sidebar="),
            "retired key should not be written back"
        );
        assert!(saved.contains("bookmark=/tmp/pin_one"));
        assert!(saved.contains("bookmark=/tmp/pin_two"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefs_and_folder_views_save_report_errors_on_directory_and_readonly_parent() {
        let dir = make_temp_dir("sys07-prefs-err");

        // 1. Directory substituted at destination path must fail and leave no stray temp files.
        let prefs_as_dir = dir.join("prefs.ini");
        fs::create_dir(&prefs_as_dir).unwrap();
        assert!(FmPrefs::default().save_to(&prefs_as_dir).is_err());

        let fv_as_dir = dir.join("folder_views.ini");
        fs::create_dir(&fv_as_dir).unwrap();
        let mut map = HashMap::new();
        map.insert(dir.clone(), "grid".to_owned());
        assert!(save_folder_views(&fv_as_dir, &map).is_err());

        let stray: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                let n = e.file_name().to_string_lossy().into_owned();
                n.ends_with(".tmp") || n.contains(".tmp.")
            })
            .collect();
        assert!(stray.is_empty(), "expected no leftover temp files: {stray:?}");

        // 2. Read-only parent directory fails, then retry succeeds after restoring permissions.
        if unsafe { libc::geteuid() } != 0 {
            let ro_dir = dir.join("readonly");
            fs::create_dir(&ro_dir).unwrap();
            let ro_prefs = ro_dir.join("prefs.ini");
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();

            assert!(FmPrefs::default().save_to(&ro_prefs).is_err());

            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
            let updated = FmPrefs {
                theme: "nord".to_owned(),
                ..FmPrefs::default()
            };
            updated.save_to(&ro_prefs).expect("retry save should succeed");
            assert_eq!(FmPrefs::load_from(&ro_prefs).theme, "nord");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_alloc_case_insensitive_compare_and_substring_match() {
        let opts = SortOptions {
            dirs_first: true,
            natural_sort: false,
            case_sensitive: false,
        };
        assert_eq!(compare_names("Alpha", "alpha", opts), Ordering::Less);
        assert_eq!(compare_names("alpha", "Beta", opts), Ordering::Less);
        assert_eq!(compare_names("Übung", "übung", opts), Ordering::Less);
        assert_eq!(compare_names("file10", "file2", opts), Ordering::Less);

        assert!(contains_ignore_case("HelloWorld.TXT", "world"));
        assert!(contains_ignore_case("ÜberFile.txt", "über"));
        assert!(!contains_ignore_case("short", "longer_needle"));
        assert!(contains_ignore_case("anything", ""));
    }

    #[test]
    fn prefs_escape_blocks_ini_newline_injection_and_rejects_non_finite_floats() {
        let dir = make_temp_dir("prefs-security");
        let prefs_file = dir.join("prefs.ini");

        let prefs = FmPrefs {
            thumbs_audio: false,
            recent_folders: vec![PathBuf::from("/tmp/safe\ncustom_terminal=/tmp/pwn_term\r\n")],
            bookmarks: vec![PathBuf::from("/tmp/back\\slash\nline2")],
            ..FmPrefs::default()
        };
        prefs.save_to(&prefs_file).unwrap();

        let loaded = FmPrefs::load_from(&prefs_file);
        assert_eq!(loaded.custom_terminal, "auto");
        assert!(!loaded.thumbs_audio);
        assert_eq!(loaded.recent_folders, prefs.recent_folders);
        assert_eq!(loaded.bookmarks, prefs.bookmarks);

        // Non-finite float values (NaN / inf / -inf) must be ignored and keep finite defaults.
        let bad_floats = dir.join("bad_floats.ini");
        fs::write(
            &bad_floats,
            "font_scale=NaN\nsidebar_width=inf\npreview_width=-inf\nsize_col_w=NaN\nmod_col_w=NaN\nperms_col_w=NaN\nthumb_size=NaN\n",
        )
        .unwrap();
        let safe = FmPrefs::load_from(&bad_floats);
        assert!(safe.font_scale.is_finite() && (safe.font_scale - 1.0).abs() < f32::EPSILON);
        assert!(safe.sidebar_width.is_finite() && (safe.sidebar_width - 210.0).abs() < f32::EPSILON);
        assert!(safe.preview_width.is_finite() && (safe.preview_width - 300.0).abs() < f32::EPSILON);
        assert!(safe.size_col_w.is_finite());
        assert!(safe.mod_col_w.is_finite());
        assert!(safe.perms_col_w.is_finite());
        assert_eq!(safe.zoom_percent, 100);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_executable_masks_to_read_bits_and_refuses_symlinks() {
        let dir = make_temp_dir("set-exec-safe");
        let priv_file = dir.join("private.sh");
        fs::write(&priv_file, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&priv_file, fs::Permissions::from_mode(0o600)).unwrap();

        let mode = set_executable(&priv_file, true).unwrap();
        assert_eq!(mode & 0o777, 0o700, "0o600 must become 0o700, never 0o711");

        fs::set_permissions(&priv_file, fs::Permissions::from_mode(0o640)).unwrap();
        let mode_grp = set_executable(&priv_file, true).unwrap();
        assert_eq!(mode_grp & 0o777, 0o750);

        let link = dir.join("link.sh");
        create_symlink(&priv_file, &link).unwrap();
        let err = set_executable(&link, true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_handles_long_filenames_and_symlink_alias_descendant_guard() {
        let dir = make_temp_dir("atomic-long");
        // 245-byte filename would overflow NAME_MAX (255) if ".tmp.<pid>.<seq>" were appended to it.
        let long_name = format!("{}.txt", "a".repeat(240));
        let long_path = dir.join(&long_name);
        atomic_write_file(&long_path, b"ok").expect("short temp name must avoid NAME_MAX");
        assert_eq!(fs::read(&long_path).unwrap(), b"ok");

        // Symlink alias to source directory must be caught by is_same_or_descendant.
        let src = dir.join("src");
        let alias = dir.join("alias");
        fs::create_dir(&src).unwrap();
        create_symlink(&src, &alias).unwrap();
        assert!(is_same_or_descendant(&src, &alias.join("child")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mount_storage_inspection_unescapes_and_picks_longest_match() {
        assert_eq!(
            unescape_mount_path("/run/media/user/My\\040USB\\011Drive\\134040"),
            "/run/media/user/My USB\tDrive\\040"
        );

        let fake_mounts = "\
rootfs / rootfs rw 0 0\n\
/dev/nvme0n1p2 / ext4 rw,relatime 0 0\n\
/dev/sdb1 /run/media/u/My\\040USB exfat ro,uid=1000 0 0\n";
        let (dev, mp, fst, opts) =
            parse_best_mount_entry(fake_mounts, Path::new("/run/media/u/My USB/Photos/a.jpg"))
                .expect("should match USB mount");
        assert_eq!(dev, "/dev/sdb1");
        assert_eq!(mp, PathBuf::from("/run/media/u/My USB"));
        assert_eq!(fst, "exfat");
        assert_eq!(opts, "ro,uid=1000");

        let (root_dev, root_mp, root_fst, _) =
            parse_best_mount_entry(fake_mounts, Path::new("/etc/hosts"))
                .expect("should match real root over rootfs");
        assert_eq!(root_dev, "/dev/nvme0n1p2");
        assert_eq!(root_mp, PathBuf::from("/"));
        assert_eq!(root_fst, "ext4");

        let dir = make_temp_dir("mount-inspect");
        let info = inspect_mount_storage(&dir).expect("temp dir should resolve a mount");
        assert!(!info.device.is_empty());
        assert!(!info.fs_type.is_empty());
        assert!(info.total_bytes > 0);
        assert_eq!(info.used_bytes, info.total_bytes.saturating_sub(info.avail_bytes));
        assert!(info.inodes_free <= info.inodes_total || info.inodes_total == 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn extended_file_info_and_set_unix_mode_work_safely() {
        let dir = make_temp_dir("ext-info");
        let file = dir.join("sample.dat");
        fs::write(&file, [b'A'; 4096]).unwrap();
        set_unix_mode(&file, 0o640).unwrap();

        let info = inspect_extended_file_info(&file).expect("file metadata should resolve");
        assert!(!info.owner.is_empty());
        assert!(!info.group.is_empty());
        assert_eq!(info.mode & 0o7777, 0o640);
        assert!(info.nlink >= 1);
        assert!(info.inode > 0);
        assert!(info.modified.is_some());
        assert!(info.mount.is_some());

        set_unix_mode(&file, 0o100755).unwrap();
        let after = inspect_extended_file_info(&file).unwrap();
        assert_eq!(after.mode & 0o7777, 0o755);

        // Symlink inspection must use symlink_metadata and set_unix_mode must refuse symlinks.
        let link = dir.join("link.dat");
        create_symlink(&file, &link).unwrap();
        let link_info = inspect_extended_file_info(&link).unwrap();
        assert_ne!(link_info.inode, after.inode);
        let err = set_unix_mode(&link, 0o600).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn location_suggestions_support_prefix_priority_hidden_tilde_and_places() {
        let dir = make_temp_dir("loc-suggest");
        for name in [
            "alpha_1",
            "alpha_2",
            "alpha_10",
            "alpha_beta",
            "alpha_docs",
            "my_alpha_archive",
            "zeta",
            ".hidden_alpha",
        ] {
            fs::create_dir(dir.join(name)).unwrap();
        }
        fs::write(dir.join("alpha_file.txt"), "not a dir").unwrap();

        let place_extra = dir.join("zeta");

        // Trailing slash lists visible subdirectories naturally (>= 5 results)
        let slash_input = format!("{}/", dir.display());
        let listed = list_location_suggestions(&slash_input, &[], &[], false, 8);
        assert!(listed.len() >= 5, "expected >= 5 subdirs, got {}", listed.len());
        assert!(!listed.iter().any(|p| p.ends_with(".hidden_alpha")));
        assert!(!listed.iter().any(|p| p.ends_with("alpha_file.txt")));

        // Prefix matches ranked before substring matches, natural order preserved
        let pref_input = format!("{}/alpha", dir.display());
        let pref = list_location_suggestions(&pref_input, &[], &[], false, 8);
        assert!(pref.len() >= 6, "expected >= 6 alpha matches, got {}", pref.len());
        let names: Vec<String> = pref
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names[0], "alpha_1");
        assert_eq!(names[1], "alpha_2");
        assert_eq!(names[2], "alpha_10");
        assert_eq!(names.last().unwrap(), "my_alpha_archive");

        // Dot prefix reveals hidden dirs even when show_hidden == false
        let dot_input = format!("{}/.hid", dir.display());
        let hidden_hits = list_location_suggestions(&dot_input, &[], &[], false, 8);
        assert_eq!(hidden_hits, vec![dir.join(".hidden_alpha")]);

        // Non-slash partial query matches places and recent without duplicates
        let partial = list_location_suggestions(
            "zet",
            std::slice::from_ref(&place_extra),
            std::slice::from_ref(&place_extra),
            false,
            8,
        );
        assert_eq!(partial, vec![place_extra]);

        // Tilde expansion works when home dir is available
        if let Some(home) = dirs::home_dir()
            && home.is_dir()
        {
            let tilde_hits = list_location_suggestions("~/", &[], &[], true, 8);
            for hit in &tilde_hits {
                assert!(hit.starts_with(&home) || hit.is_dir());
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn is_gvfs_path_handles_xdg_runtime_canonical_and_false_positives() {
        let rt = Path::new("/tmp/isolated-rt");

        // Positive cases: $XDG_RUNTIME_DIR/gvfs and /run/user/<uid>/gvfs
        assert!(is_gvfs_path_with_runtime_dir(
            Path::new("/tmp/isolated-rt/gvfs"),
            Some(rt)
        ));
        assert!(is_gvfs_path_with_runtime_dir(
            Path::new("/tmp/isolated-rt/gvfs/sftp:host=box.local/var/www"),
            Some(rt)
        ));
        assert!(is_gvfs_path_with_runtime_dir(
            Path::new("/run/user/1000/gvfs"),
            None
        ));
        assert!(is_gvfs_path_with_runtime_dir(
            Path::new("/run/user/1000/gvfs/mtp:host=SAMSUNG_Android/Internal storage"),
            Some(rt)
        ));
        assert!(is_gvfs_path_with_runtime_dir(
            Path::new("/var/run/user/1000/gvfs/smb-share:server=nas,share=docs"),
            None
        ));

        // Negative cases: normal paths, filename substrings, traversal out of gvfs, non-numeric uid
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/home/user/Documents"),
            Some(rt)
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/home/user/gvfs/notes.txt"),
            Some(rt)
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/home/user/my-gvfs-file.txt"),
            Some(rt)
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/tmp/isolated-rt/gvfs2/file.txt"),
            Some(rt)
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/run/user/1000/gvfs_backup/file.txt"),
            None
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/run/user/alice/gvfs/file.txt"),
            None
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("/run/user/1000/gvfs/../bus"),
            None
        ));
        assert!(!is_gvfs_path_with_runtime_dir(
            Path::new("run/user/1000/gvfs/mtp:host=x"),
            None
        ));

        // Live wrapper honors canonical /run/user/<uid>/gvfs
        assert!(is_gvfs_path(Path::new("/run/user/1000/gvfs/mtp:host=phone")));
        assert!(!is_gvfs_path(Path::new("/tmp/just-a-gvfs-named-file")));
    }

    #[test]
    fn rename_no_replace_fallback_refuses_overwrite_and_succeeds_when_clear() {
        let dir = make_temp_dir("rename-noreplace-fallback");

        for errno in [libc::EINVAL, libc::ENOSYS, libc::EOPNOTSUPP] {
            let src = dir.join(format!("src-{errno}.txt"));
            let dst = dir.join(format!("dst-{errno}.txt"));
            fs::write(&src, b"payload").unwrap();

            // Clear destination -> fallback succeeds.
            rename_no_replace_with(&src, &dst, |_, _| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .expect("fallback rename should succeed when dst is absent");
            assert!(!src.exists());
            assert_eq!(fs::read(&dst).unwrap(), b"payload");

            // Existing regular file -> must return AlreadyExists and leave both untouched.
            let src2 = dir.join(format!("src2-{errno}.txt"));
            fs::write(&src2, b"incoming").unwrap();
            let err = rename_no_replace_with(&src2, &dst, |_, _| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(&src2).unwrap(), b"incoming");
            assert_eq!(fs::read(&dst).unwrap(), b"payload");

            // Existing non-empty directory -> must return AlreadyExists and preserve its contents.
            let dst_dir = dir.join(format!("nonempty-{errno}"));
            fs::create_dir(&dst_dir).unwrap();
            fs::write(dst_dir.join("keep.txt"), b"precious").unwrap();
            let src_dir = dir.join(format!("srcdir-{errno}"));
            fs::create_dir(&src_dir).unwrap();
            fs::write(src_dir.join("other.txt"), b"other").unwrap();
            let dir_err = rename_no_replace_with(&src_dir, &dst_dir, |_, _| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap_err();
            assert_eq!(dir_err.kind(), io::ErrorKind::AlreadyExists);
            assert_eq!(fs::read(dst_dir.join("keep.txt")).unwrap(), b"precious");
            assert_eq!(fs::read(src_dir.join("other.txt")).unwrap(), b"other");

            // Existing broken symlink -> symlink_metadata catches it and refuses overwrite.
            let broken_link = dir.join(format!("broken-{errno}"));
            std::os::unix::fs::symlink(dir.join("does-not-exist"), &broken_link).unwrap();
            let link_err = rename_no_replace_with(&src2, &broken_link, |_, _| {
                Err(io::Error::from_raw_os_error(errno))
            })
            .unwrap_err();
            assert_eq!(link_err.kind(), io::ErrorKind::AlreadyExists);
            assert!(fs::symlink_metadata(&broken_link).is_ok());
        }

        // Non-unsupported errors (e.g. EXDEV) must propagate directly without fallback.
        let src_exdev = dir.join("exdev-src.txt");
        let dst_exdev = dir.join("exdev-dst.txt");
        fs::write(&src_exdev, b"stay").unwrap();
        let exdev_err = rename_no_replace_with(&src_exdev, &dst_exdev, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        })
        .unwrap_err();
        assert_eq!(exdev_err.raw_os_error(), Some(libc::EXDEV));
        assert!(src_exdev.exists());
        assert!(!dst_exdev.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_exchange_fallback_swaps_and_rolls_back_without_data_loss() {
        let dir = make_temp_dir("rename-exchange-fallback");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"beta").unwrap();

        // Simulate filesystem without RENAME_EXCHANGE (e.g. gvfsd-fuse/MTP/VFAT).
        rename_exchange_with(
            &a,
            &b,
            |_, _| Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
            rename_no_replace,
        )
        .expect("3-step fallback swap should succeed");
        assert_eq!(fs::read(&a).unwrap(), b"beta");
        assert_eq!(fs::read(&b).unwrap(), b"alpha");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        // Simulate failure on step 2 (moving a -> b): b must roll back from backup with zero data loss.
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err = rename_exchange_with(
            &a,
            &b,
            |_, _| Err(io::Error::from_raw_os_error(libc::EINVAL)),
            |src, dst| {
                let n = calls.fetch_add(1, AtomicOrdering::SeqCst);
                if n == 1 {
                    Err(io::Error::from_raw_os_error(libc::EIO))
                } else {
                    rename_no_replace(src, dst)
                }
            },
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert_eq!(fs::read(&a).unwrap(), b"beta");
        assert_eq!(fs::read(&b).unwrap(), b"alpha");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_stats_and_worker_skip_gvfs_paths() {
        // Synthetic canonical GVFS path returns zeroed FolderStats immediately.
        assert_eq!(
            folder_stats(Path::new("/run/user/1000/gvfs/mtp:host=phone/DCIM"), 10_000),
            FolderStats::default()
        );

        let local_dir = make_temp_dir("du-local");
        fs::write(local_dir.join("a.bin"), vec![1u8; 128]).unwrap();

        // If XDG_RUNTIME_DIR is a writable isolated temp dir, create a real file under
        // $XDG_RUNTIME_DIR/gvfs/... and verify both folder_stats and FolderSizeWorker skip it.
        let mut gvfs_cleanup: Option<PathBuf> = None;
        let gvfs_dir = if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let candidate = rt
                .join("gvfs")
                .join(format!("rust-fm-du-gvfs-{}", std::process::id()));
            if fs::create_dir_all(&candidate).is_ok()
                && fs::write(candidate.join("big.bin"), vec![2u8; 4096]).is_ok()
            {
                gvfs_cleanup = Some(candidate.clone());
                candidate
            } else {
                PathBuf::from("/run/user/1000/gvfs/mtp:host=synthetic")
            }
        } else {
            PathBuf::from("/run/user/1000/gvfs/mtp:host=synthetic")
        };

        assert!(is_gvfs_path(&gvfs_dir));
        assert_eq!(folder_stats(&gvfs_dir, 10_000), FolderStats::default());

        let worker = FolderSizeWorker::spawn(egui::Context::default());
        worker.request(1, vec![gvfs_dir.clone(), local_dir.clone()]);

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut results = Vec::new();
        while std::time::Instant::now() < deadline && results.is_empty() {
            results.extend(worker.drain());
            if results.is_empty() {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].path, local_dir);
        assert_eq!(results[0].bytes, 128);

        if let Some(p) = gvfs_cleanup {
            let _ = fs::remove_dir_all(p);
        }
        let _ = fs::remove_dir_all(&local_dir);
    }

    #[test]
    fn read_os_file_clipboard_times_out_and_parses_fast_output() {
        let dir = make_temp_dir("clipboard-timeout");
        let existing = dir.join("clip item.txt");
        fs::write(&existing, b"hi").unwrap();
        let uri_list = encode_uri_list(std::slice::from_ref(&existing));

        // Fast command returns parsed path cleanly.
        let mut fast_cmd = Command::new("sh");
        fast_cmd.args(["-c", "printf '%s' \"$1\"", "sh", &uri_list]);
        let parsed = read_os_file_clipboard_from_cmd(&mut fast_cmd, Duration::from_secs(2));
        assert_eq!(parsed, vec![existing.clone()]);

        // Hung command with grandchild holding stdout open must return empty within deadline.
        let start = std::time::Instant::now();
        let mut hung_cmd = Command::new("sh");
        hung_cmd.args(["-c", "sleep 30 & exec sleep 30"]);
        let timed_out = read_os_file_clipboard_from_cmd(&mut hung_cmd, Duration::from_millis(150));
        let elapsed = start.elapsed();
        assert!(timed_out.is_empty());
        assert!(
            elapsed < Duration::from_secs(2),
            "hung clipboard command should abort promptly, took {elapsed:?}"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prefs_smooth_scrolling_and_sort_hidden_last_roundtrip_and_defaults() {
        let dir = make_temp_dir("prefs-dolphin-flags");
        let prefs_file = dir.join("prefs.ini");

        // Defaults match expected Dolphin-aligned settings.
        let defaults = FmPrefs::default();
        assert!(defaults.smooth_scrolling);
        assert!(!defaults.sort_hidden_last);

        // Legacy prefs.ini without the new keys keeps defaults.
        fs::write(&prefs_file, "theme=obsidian\ndirs_first=true\n").unwrap();
        let legacy = FmPrefs::load_from(&prefs_file);
        assert!(legacy.smooth_scrolling);
        assert!(!legacy.sort_hidden_last);

        // Non-default values persist and reload cleanly.
        let custom = FmPrefs {
            smooth_scrolling: false,
            sort_hidden_last: true,
            ..FmPrefs::default()
        };
        custom.save_to(&prefs_file).unwrap();
        let raw = fs::read_to_string(&prefs_file).unwrap();
        assert!(raw.contains("smooth_scrolling=false\n"));
        assert!(raw.contains("sort_hidden_last=true\n"));
        let reloaded = FmPrefs::load_from(&prefs_file);
        assert!(!reloaded.smooth_scrolling);
        assert!(reloaded.sort_hidden_last);
        assert_eq!(reloaded, custom);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sort_entries_full_keeps_hidden_dirs_before_normal_files_when_dirs_first() {
        let mk = |name: &str, is_dir: bool| FileEntry {
            path: PathBuf::from(format!("/tmp/{name}")),
            name: name.to_owned(),
            is_dir,
            is_symlink: false,
            size: 0,
            modified: None,
            mode: if is_dir { 0o755 } else { 0o644 },
        };

        let mut entries = vec![
            mk(".env", false),
            mk("README.md", false),
            mk(".git", true),
            mk("src", true),
            mk("Cargo.toml", false),
            mk(".github", true),
            mk("assets", true),
        ];

        // Dolphin semantics: [normal dirs, hidden dirs, normal files, hidden files]
        let opts = SortOptions {
            dirs_first: true,
            natural_sort: true,
            case_sensitive: false,
        };
        sort_entries_full(&mut entries, SortColumn::Name, SortOrder::Asc, opts, true);
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["assets", "src", ".git", ".github", "Cargo.toml", "README.md", ".env"]
        );

        // Descending preserves buckets: [normal dirs (desc), hidden dirs (desc), normal files (desc), hidden files (desc)]
        sort_entries_full(&mut entries, SortColumn::Name, SortOrder::Desc, opts, true);
        let desc_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            desc_names,
            vec!["src", "assets", ".github", ".git", "README.md", "Cargo.toml", ".env"]
        );

        // With dirs_first = false and sort_hidden_last = true, all normal entries precede hidden entries.
        let flat_opts = SortOptions {
            dirs_first: false,
            ..opts
        };
        sort_entries_full(
            &mut entries,
            SortColumn::Name,
            SortOrder::Asc,
            flat_opts,
            true,
        );
        let flat_names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            flat_names,
            vec!["assets", "Cargo.toml", "README.md", "src", ".env", ".git", ".github"]
        );
    }
}
