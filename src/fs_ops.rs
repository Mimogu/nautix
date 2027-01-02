use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::{CStr, CString};
use std::fs;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const APP_CONFIG_DIR_NAME: &str = "nautix";
pub const LEGACY_CONFIG_DIR_NAME: &str = "rust-fm";
const MAX_MIGRATED_CONFIG_BYTES: u64 = 32 * 1024 * 1024;

/// Returns the Nautix configuration directory (`$XDG_CONFIG_HOME/nautix` or `~/.config/nautix`).
pub fn app_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join(APP_CONFIG_DIR_NAME))
}

/// Returns the legacy `rust-fm` configuration directory (`$XDG_CONFIG_HOME/rust-fm` or `~/.config/rust-fm`).
pub fn legacy_config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join(LEGACY_CONFIG_DIR_NAME))
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ConfigMigrationReport {
    pub skipped: bool,
    pub migrated: Vec<String>,
    pub failed: Vec<(String, String)>,
}

/// One-time, zero-data-loss migration of `*.ini` files from `legacy_dir` to `new_dir`.
///
/// Safety guarantees:
/// - Idempotent: returns `skipped: true` immediately if `legacy_dir` is not a directory,
///   or if `new_dir` already exists and is non-empty (or is not a directory).
/// - Never creates `new_dir` when `legacy_dir` has no eligible `*.ini` files.
/// - Follows regular-file symlinks (e.g. GNU Stow dotfiles) and skips subdirectories,
///   FIFOs/sockets, broken symlinks, and temporary `.tmp` files.
/// - Writes each file atomically via `atomic_write_file` without clobbering existing files.
/// - Leaves `legacy_dir` completely untouched as a permanent backup.
pub fn migrate_legacy_config_dirs(
    legacy_dir: &Path,
    new_dir: &Path,
) -> io::Result<ConfigMigrationReport> {
    if !legacy_dir.is_dir() {
        return Ok(ConfigMigrationReport {
            skipped: true,
            ..Default::default()
        });
    }

    match fs::symlink_metadata(new_dir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
        Ok(_) => {
            if !new_dir.is_dir() {
                return Ok(ConfigMigrationReport {
                    skipped: true,
                    ..Default::default()
                });
            }
            if fs::read_dir(new_dir)?.next().is_some() {
                return Ok(ConfigMigrationReport {
                    skipped: true,
                    ..Default::default()
                });
            }
        }
    }

    let mut eligible: Vec<(String, PathBuf, u64)> = Vec::new();
    for entry in fs::read_dir(legacy_dir)? {
        let entry = match entry {
            Ok(e) => e,
            Err(_) => continue,
        };
        let os_name = entry.file_name();
        let Some(name) = os_name.to_str() else {
            continue;
        };
        if !name.ends_with(".ini") || name.ends_with(".tmp") {
            continue;
        }
        let src = entry.path();
        let Ok(meta) = fs::metadata(&src) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        eligible.push((name.to_owned(), src, meta.len()));
    }

    if eligible.is_empty() {
        return Ok(ConfigMigrationReport {
            skipped: true,
            ..Default::default()
        });
    }

    eligible.sort_by(|a, b| a.0.cmp(&b.0));
    fs::create_dir_all(new_dir)?;

    let mut report = ConfigMigrationReport {
        skipped: false,
        migrated: Vec::new(),
        failed: Vec::new(),
    };

    for (name, src, size) in eligible {
        if size > MAX_MIGRATED_CONFIG_BYTES {
            let reason = format!(
                "file size ({size} bytes) exceeds {} MiB limit",
                MAX_MIGRATED_CONFIG_BYTES / (1024 * 1024)
            );
            eprintln!("nautix: warning: skipping legacy config '{}': {reason}", src.display());
            report.failed.push((name, reason));
            continue;
        }

        let dst = new_dir.join(&name);
        if fs::symlink_metadata(&dst).is_ok() {
            continue;
        }

        match fs::read(&src) {
            Ok(bytes) => match atomic_write_file(&dst, &bytes) {
                Ok(()) => report.migrated.push(name),
                Err(e) => {
                    eprintln!(
                        "nautix: warning: failed to write migrated config '{}': {e}",
                        dst.display()
                    );
                    report.failed.push((name, e.to_string()));
                }
            },
            Err(e) => {
                eprintln!(
                    "nautix: warning: skipping unreadable legacy config '{}': {e}",
                    src.display()
                );
                report.failed.push((name, e.to_string()));
            }
        }
    }

    Ok(report)
}

/// Runs one-time migration from `~/.config/rust-fm` to `~/.config/nautix` if needed.
pub fn migrate_legacy_config_if_needed() -> io::Result<ConfigMigrationReport> {
    let (Some(legacy_dir), Some(new_dir)) = (legacy_config_dir(), app_config_dir()) else {
        return Ok(ConfigMigrationReport {
            skipped: true,
            ..Default::default()
        });
    };
    let report = migrate_legacy_config_dirs(&legacy_dir, &new_dir)?;
    if !report.skipped && (!report.migrated.is_empty() || !report.failed.is_empty()) {
        eprintln!(
            "nautix: legacy config migration complete ({} migrated, {} failed) from {} to {}",
            report.migrated.len(),
            report.failed.len(),
            legacy_dir.display(),
            new_dir.display()
        );
    }
    Ok(report)
}

static ATOMIC_WRITE_SEQ: AtomicU64 = AtomicU64::new(0);
static RENAME_EXCHANGE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Validates a single file/folder entry name (no path separators, no NUL, not `.`/`..`,
/// platform length limits, and on Windows no forbidden characters, trailing dot/space, or DOS device names).
pub fn validate_entry_name(name: &str) -> Result<(), &'static str> {
    #[cfg(windows)]
    {
        validate_entry_name_windows(name)
    }
    #[cfg(not(windows))]
    {
        if name.is_empty() || name.trim().is_empty() {
            return Err("Name cannot be empty");
        }
        if name == "." || name == ".." {
            return Err("Name cannot be '.' or '..'");
        }
        if name.contains('/') {
            return Err("Name cannot contain '/'");
        }
        if name.contains('\0') {
            return Err("Name cannot contain NUL characters");
        }
        if name.len() > 255 {
            return Err("Name exceeds maximum length (255 bytes)");
        }
        Ok(())
    }
}

#[cfg(any(windows, test))]
pub(crate) fn validate_entry_name_windows(name: &str) -> Result<(), &'static str> {
    if name.is_empty() || name.trim().is_empty() {
        return Err("Name cannot be empty");
    }
    if name == "." || name == ".." {
        return Err("Name cannot be '.' or '..'");
    }
    if name.contains('/') || name.contains('\\') {
        return Err("Name cannot contain '/' or '\\'");
    }
    if name.contains('\0') {
        return Err("Name cannot contain NUL characters");
    }
    if name
        .chars()
        .any(|c| (c as u32) <= 0x1F || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("Name contains characters forbidden on Windows");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("Name cannot end with a dot or space on Windows");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    ) {
        return Err("Name is reserved by Windows");
    }
    if name.encode_utf16().count() > 255 {
        return Err("Name exceeds maximum length (255 UTF-16 code units)");
    }
    Ok(())
}

/// Returns `true` for dotfiles on all platforms and entries with `FILE_ATTRIBUTE_HIDDEN` on Windows.
pub(crate) fn is_hidden_entry(name: &str, meta: Option<&fs::Metadata>) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x0000_0002;
        if let Some(m) = meta {
            return (m.file_attributes() & FILE_ATTRIBUTE_HIDDEN) != 0;
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    false
}

/// Returns `true` for symbolic links on all platforms and NTFS reparse points (junctions,
/// mount points, symlinks) on Windows.
pub(crate) fn is_symlink_or_junction(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(windows)]
const WIN_FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0000_0400;

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinFileTime {
    dw_low_date_time: u32,
    dw_high_date_time: u32,
}

/// Exact Win32 `BY_HANDLE_FILE_INFORMATION` layout (52 bytes on x86 and x64).
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ByHandleFileInformation {
    dw_file_attributes: u32,
    ft_creation_time: WinFileTime,
    ft_last_access_time: WinFileTime,
    ft_last_write_time: WinFileTime,
    dw_volume_serial_number: u32,
    n_file_size_high: u32,
    n_file_size_low: u32,
    n_number_of_links: u32,
    n_file_index_high: u32,
    n_file_index_low: u32,
}

#[cfg(windows)]
impl ByHandleFileInformation {
    fn file_id(&self) -> (u64, u64) {
        let vol = self.dw_volume_serial_number as u64;
        let idx = ((self.n_file_index_high as u64) << 32) | (self.n_file_index_low as u64);
        (vol, idx)
    }

    fn file_size(&self) -> u64 {
        ((self.n_file_size_high as u64) << 32) | (self.n_file_size_low as u64)
    }

    fn last_write_time_u64(&self) -> u64 {
        ((self.ft_last_write_time.dw_high_date_time as u64) << 32)
            | (self.ft_last_write_time.dw_low_date_time as u64)
    }
}

#[cfg(windows)]
fn system_time_to_filetime_u64(t: SystemTime) -> Option<u64> {
    const EPOCH_DIFF_100NS: i128 = 116_444_736_000_000_000;
    let unix_100ns: i128 = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => (d.as_secs() as i128) * 10_000_000 + (d.subsec_nanos() / 100) as i128,
        Err(e) => {
            let d = e.duration();
            -((d.as_secs() as i128) * 10_000_000 + (d.subsec_nanos() / 100) as i128)
        }
    };
    let ft = EPOCH_DIFF_100NS.checked_add(unix_100ns)?;
    u64::try_from(ft).ok()
}

#[cfg(windows)]
fn win_file_info_for_handle(handle: *mut std::ffi::c_void) -> io::Result<ByHandleFileInformation> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }
    let mut info = ByHandleFileInformation::default();
    // SAFETY: `info` is a valid, properly aligned `BY_HANDLE_FILE_INFORMATION` (52 bytes).
    let ok = unsafe { GetFileInformationByHandle(handle, &mut info) };
    if ok != 0 {
        Ok(info)
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn win_open_attr_handle(path: &Path, follow_symlinks: bool) -> io::Result<*mut std::ffi::c_void> {
    use std::os::windows::ffi::OsStrExt;
    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_READ: u32 = 0x0001;
    const FILE_SHARE_WRITE: u32 = 0x0002;
    const FILE_SHARE_DELETE: u32 = 0x0004;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: *mut std::ffi::c_void,
        ) -> *mut std::ffi::c_void;
    }
    let wide: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let mut flags = FILE_FLAG_BACKUP_SEMANTICS;
    if !follow_symlinks {
        flags |= FILE_FLAG_OPEN_REPARSE_POINT;
    }
    // SAFETY: `wide` is NUL-terminated UTF-16 and lives across the call.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null_mut(),
            OPEN_EXISTING,
            flags,
            std::ptr::null_mut(),
        )
    };
    if handle as isize == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(handle)
    }
}

#[cfg(windows)]
fn win_close_raw_handle(handle: *mut std::ffi::c_void) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CloseHandle(h_object: *mut std::ffi::c_void) -> i32;
    }
    if !handle.is_null() && handle as isize != -1 {
        // SAFETY: caller transfers ownership of a valid Win32 handle.
        unsafe {
            let _ = CloseHandle(handle);
        }
    }
}

/// Returns a stable `(device/volume_serial, inode/file_index)` identity for `path`.
pub(crate) fn file_id_for_path(path: &Path, follow_symlinks: bool) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = if follow_symlinks {
            fs::metadata(path).ok()?
        } else {
            fs::symlink_metadata(path).ok()?
        };
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let handle = win_open_attr_handle(path, follow_symlinks).ok()?;
        let info = win_file_info_for_handle(handle);
        win_close_raw_handle(handle);
        info.ok().map(|i| i.file_id())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, follow_symlinks);
        None
    }
}

/// Returns a stable `(device/volume_serial, inode/file_index)` identity for an open `File`.
pub(crate) fn file_id_for_file(file: &fs::File) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let meta = file.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        win_file_info_for_handle(file.as_raw_handle() as *mut std::ffi::c_void)
            .ok()
            .map(|i| i.file_id())
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        None
    }
}

/// Returns a directory cycle-guard key matching `file_id_for_path(path, false)`.
pub(crate) fn dir_cycle_key(path: &Path, meta: &fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        let _ = path;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(windows)]
    {
        let _ = meta;
        file_id_for_path(path, false)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, meta);
        None
    }
}

/// Fsyncs the parent directory of `path` on Unix so renames, creates, and deletes are durable.
/// Tolerates non-POSIX filesystem errors and skips GVFS FUSE paths immediately.
pub(crate) fn sync_parent_dir(path: &Path) -> io::Result<()> {
    if is_gvfs_path(path) {
        return Ok(());
    }
    #[cfg(unix)]
    {
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        match fs::File::open(parent) {
            Ok(dir) => match dir.sync_all() {
                Ok(()) => Ok(()),
                Err(err) if is_nonfatal_fs_attr_error(&err) => Ok(()),
                Err(err) => Err(err),
            },
            Err(err) if is_nonfatal_fs_attr_error(&err) => Ok(()),
            Err(err) => Err(err),
        }
    }
    #[cfg(not(unix))]
    {
        Ok(())
    }
}

/// Applies modification time `mtime` to `path` without following symlinks (`utimensat` + `AT_SYMLINK_NOFOLLOW`).
#[cfg(unix)]
pub(crate) fn set_path_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "Path contains interior NUL"))?;
    let mtime_spec = system_time_to_timespec(mtime);
    let times = [
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        mtime_spec,
    ];
    // SAFETY: `c_path` is NUL-terminated and `times` points to a valid 2-element array.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c_path.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
pub(crate) fn set_path_mtime(path: &Path, mtime: SystemTime) -> io::Result<()> {
    if let Ok(file) = fs::OpenOptions::new().write(true).open(path) {
        let _ = file.set_modified(mtime);
    }
    Ok(())
}

#[cfg(unix)]
fn system_time_to_timespec(t: SystemTime) -> libc::timespec {
    match t.duration_since(UNIX_EPOCH) {
        Ok(dur) => libc::timespec {
            tv_sec: dur.as_secs() as libc::time_t,
            tv_nsec: dur.subsec_nanos() as libc::c_long,
        },
        Err(err) => {
            let dur = err.duration();
            let secs = dur.as_secs() as i64;
            let nanos = dur.subsec_nanos() as i64;
            if nanos == 0 {
                libc::timespec {
                    tv_sec: (-secs) as libc::time_t,
                    tv_nsec: 0,
                }
            } else {
                libc::timespec {
                    tv_sec: (-secs - 1) as libc::time_t,
                    tv_nsec: (1_000_000_000 - nanos) as libc::c_long,
                }
            }
        }
    }
}

/// Returns `true` when an error from `set_permissions` or `sync_all` indicates a
/// non-POSIX/FUSE/MTP/SMB/FAT filesystem limitation rather than a fatal I/O failure.
pub(crate) fn is_nonfatal_fs_attr_error(err: &io::Error) -> bool {
    #[cfg(unix)]
    {
        err.kind() == io::ErrorKind::Unsupported
            || matches!(
                err.raw_os_error(),
                Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EPERM | libc::EINVAL)
            )
    }
    #[cfg(not(unix))]
    {
        err.kind() == io::ErrorKind::Unsupported || err.kind() == io::ErrorKind::PermissionDenied
    }
}

#[cfg(unix)]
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

#[cfg(unix)]
fn kill_process_group(pid: libc::pid_t) {
    if pid > 0 {
        // SAFETY: `pid` is the leader of a new process group (`process_group(0)`)
        // whose direct child has not been reaped yet, so its PID/PGID cannot be recycled.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
}

#[cfg(unix)]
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
#[cfg(unix)]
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

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectBasicLimitInformation {
    per_process_user_time_limit: i64,
    per_job_user_time_limit: i64,
    limit_flags: u32,
    minimum_working_set_size: usize,
    maximum_working_set_size: usize,
    active_process_limit: u32,
    affinity: usize,
    priority_class: u32,
    scheduling_class: u32,
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct WinIoCounters {
    read_operation_count: u64,
    write_operation_count: u64,
    other_operation_count: u64,
    read_transfer_count: u64,
    write_transfer_count: u64,
    other_transfer_count: u64,
}

/// Exact Win32 `JOBOBJECT_EXTENDED_LIMIT_INFORMATION` layout (144 bytes on x64, 112 on x86).
#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct JobObjectExtendedLimitInformation {
    basic_limit_information: JobObjectBasicLimitInformation,
    io_info: WinIoCounters,
    process_memory_limit: usize,
    job_memory_limit: usize,
    peak_process_memory_used: usize,
    peak_job_memory_used: usize,
}

#[cfg(windows)]
struct WinJob(*mut std::ffi::c_void);

#[cfg(windows)]
impl WinJob {
    fn for_child(child: &std::process::Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;
        const JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS: i32 = 9;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn CreateJobObjectW(
                lp_job_attributes: *mut std::ffi::c_void,
                lp_name: *const u16,
            ) -> *mut std::ffi::c_void;
            fn SetInformationJobObject(
                h_job: *mut std::ffi::c_void,
                job_object_information_class: i32,
                lp_job_object_information: *const std::ffi::c_void,
                cb_job_object_information_length: u32,
            ) -> i32;
            fn AssignProcessToJobObject(
                h_job: *mut std::ffi::c_void,
                h_process: *mut std::ffi::c_void,
            ) -> i32;
        }
        // SAFETY: anonymous job object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`
        // and assigned to our direct child handle.
        unsafe {
            let handle = CreateJobObjectW(std::ptr::null_mut(), std::ptr::null());
            if handle.is_null() {
                return None;
            }
            let job = Self(handle);
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job.0,
                JOB_OBJECT_EXTENDED_LIMIT_INFO_CLASS,
                (&info as *const JobObjectExtendedLimitInformation).cast(),
                std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
            ) == 0
            {
                return None;
            }
            if AssignProcessToJobObject(job.0, child.as_raw_handle() as *mut std::ffi::c_void) == 0 {
                return None;
            }
            Some(job)
        }
    }

    fn terminate(&self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn TerminateJobObject(h_job: *mut std::ffi::c_void, u_exit_code: u32) -> i32;
        }
        // SAFETY: `self.0` is a valid job object handle owned by `self`.
        unsafe {
            let _ = TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WinJob {
    fn drop(&mut self) {
        win_close_raw_handle(self.0);
    }
}

#[cfg(not(unix))]
pub(crate) fn run_command_output_with_timeout(
    cmd: &mut Command,
    timeout: Duration,
    max_stdout_bytes: usize,
) -> Option<Vec<u8>> {
    use std::io::Read;
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    #[cfg(windows)]
    let job = WinJob::for_child(&child);
    let mut stdout = child.stdout.take()?;
    let (out_tx, out_rx) = mpsc::channel::<Vec<u8>>();
    let _reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let cap = (max_stdout_bytes as u64).saturating_add(1);
        let _ = stdout.by_ref().take(cap).read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let wait_budget = deadline
                    .saturating_duration_since(Instant::now())
                    .max(Duration::from_millis(25));
                match out_rx.recv_timeout(wait_budget) {
                    Ok(bytes) => {
                        if !status.success() || bytes.len() > max_stdout_bytes {
                            return None;
                        }
                        return Some(bytes);
                    }
                    Err(_) => {
                        #[cfg(windows)]
                        if let Some(ref j) = job {
                            j.terminate();
                        }
                        return None;
                    }
                }
            }
            Ok(None) if Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
            _ => {
                #[cfg(windows)]
                if let Some(ref j) = job {
                    j.terminate();
                }
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Runs an external command in its own process group with a hard wall-clock timeout,
/// discarding stdout/stderr and killing the entire process group on timeout.
#[cfg(unix)]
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

#[cfg(not(unix))]
pub(crate) fn run_command_status_with_timeout(cmd: &mut Command, timeout: Duration) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    #[cfg(windows)]
    let job = WinJob::for_child(&child);
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(s)) => return s.success(),
            Ok(None) if Instant::now() < deadline => {
                let remaining = deadline.saturating_duration_since(Instant::now());
                std::thread::sleep(Duration::from_millis(10).min(remaining));
            }
            _ => {
                #[cfg(windows)]
                if let Some(ref j) = job {
                    j.terminate();
                }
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
        .name("nautix-reaper".to_owned())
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
            .name("nautix-reap-once".to_owned())
            .spawn(move || {
                let _ = orphaned.wait();
            });
    }
    Ok(())
}

#[cfg(unix)]
fn resolve_atomic_write_target(path: &Path) -> io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        match fs::symlink_metadata(&current) {
            Ok(meta) if meta.file_type().is_symlink() => {
                let link_target = fs::read_link(&current)?;
                current = if link_target.is_absolute() {
                    link_target
                } else {
                    current
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or_else(|| Path::new("."))
                        .join(link_target)
                };
            }
            Ok(meta) if meta.is_dir() => {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    "destination is a directory",
                ));
            }
            Ok(_) => return Ok(current),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if current != path {
                    return Err(io::Error::new(
                        io::ErrorKind::NotFound,
                        format!(
                            "cannot atomically write through broken symlink '{}' (target '{}' does not exist)",
                            path.display(),
                            current.display()
                        ),
                    ));
                }
                return Ok(current);
            }
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "too many levels of symbolic links resolving '{}'",
            path.display()
        ),
    ))
}

/// Atomically writes `content` to `path` via a unique sibling temp file + `rename(2)`.
/// On Unix, preserves symlinked targets (e.g. GNU Stow dotfiles) by writing atomically to
/// the resolved target path, and preserves existing file permissions (e.g. `0600`).
/// Fails cleanly if `path` is a directory, a broken symlink, or if the parent directory is
/// not writable, leaving no stray temp files behind.
pub fn atomic_write_file(path: &Path, content: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    let target_path = resolve_atomic_write_target(path)?;
    #[cfg(not(unix))]
    let target_path = {
        if fs::symlink_metadata(path).is_ok_and(|m| m.is_dir()) {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "destination is a directory",
            ));
        }
        path.to_path_buf()
    };

    #[cfg(unix)]
    let existing_mode: Option<u32> = fs::symlink_metadata(&target_path)
        .ok()
        .map(|m| m.permissions().mode() & 0o7777);

    let parent = target_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;

    let (tmp_path, mut f) = {
        let mut created = None;
        for _ in 0..64 {
            let seq = ATOMIC_WRITE_SEQ.fetch_add(1, AtomicOrdering::Relaxed);
            let cand = parent.join(format!(".nautix.{}.{seq}.tmp", std::process::id()));
            let mut opts = fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            if existing_mode.is_some() {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match opts.open(&cand) {
                Ok(file) => {
                    created = Some((cand, file));
                    break;
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        created.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "could not allocate unique temporary file",
            )
        })?
    };

    let write_res = (|| -> io::Result<()> {
        f.write_all(content)?;
        f.flush()?;
        #[cfg(unix)]
        if let Some(mode) = existing_mode
            && let Err(e) = f.set_permissions(fs::Permissions::from_mode(mode))
            && !is_nonfatal_fs_attr_error(&e)
        {
            return Err(e);
        }
        f.sync_all()?;
        Ok(())
    })();

    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    if let Err(e) = fs::rename(&tmp_path, &target_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(e);
    }

    sync_parent_dir(&target_path)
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

/// Extra POSIX metadata loaded lazily for optional Details columns and Information panels.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileEntryExtra {
    pub uid: u32,
    pub gid: u32,
    pub owner: String,
    pub group: String,
    pub link_target: Option<PathBuf>,
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
}

impl FileEntry {
    /// Reads lazy extra metadata (`uid`, `gid`, cached owner/group names, symlink target,
    /// `created`, and `accessed`) without following symbolic links.
    pub fn extra_metadata(&self) -> Option<FileEntryExtra> {
        let meta = fs::symlink_metadata(&self.path).ok()?;
        #[cfg(unix)]
        let (uid, gid) = (meta.uid(), meta.gid());
        #[cfg(not(unix))]
        let (uid, gid) = (0u32, 0u32);
        let link_target = if meta.file_type().is_symlink() {
            fs::read_link(&self.path).ok()
        } else {
            None
        };
        Some(FileEntryExtra {
            uid,
            gid,
            owner: uid_to_name(uid),
            group: gid_to_name(gid),
            link_target,
            created: meta.created().ok(),
            accessed: meta.accessed().ok(),
        })
    }

    /// Returns the file extension (empty string for directories or extensionless names).
    pub fn extension_str(&self) -> &str {
        if self.is_dir {
            return "";
        }
        Path::new(&self.name)
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Size,
    Modified,
    Type,
    Extension,
    Owner,
    Group,
    Created,
    Rating,
}

impl SortColumn {
    pub const ALL: [Self; 9] = [
        Self::Name,
        Self::Type,
        Self::Extension,
        Self::Size,
        Self::Modified,
        Self::Created,
        Self::Owner,
        Self::Group,
        Self::Rating,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::Size => "size",
            Self::Modified => "modified",
            Self::Type => "type",
            Self::Extension => "extension",
            Self::Owner => "owner",
            Self::Group => "group",
            Self::Created => "created",
            Self::Rating => "rating",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Size => "Size",
            Self::Modified => "Modified",
            Self::Type => "Type",
            Self::Extension => "Extension",
            Self::Owner => "Owner",
            Self::Group => "Group",
            Self::Created => "Created",
            Self::Rating => "Rating",
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "size" => Self::Size,
            "modified" => Self::Modified,
            "type" => Self::Type,
            "extension" | "ext" => Self::Extension,
            "owner" => Self::Owner,
            "group" => Self::Group,
            "created" => Self::Created,
            "rating" => Self::Rating,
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
    #[cfg(unix)]
    let mode = meta.permissions().mode();
    #[cfg(not(unix))]
    let mode = if meta.permissions().readonly() { 0o444 } else { 0o644 };
    Some(FileEntry {
        path: path.to_path_buf(),
        name,
        is_dir,
        is_symlink,
        size: if is_dir { 0 } else { meta.len() },
        modified: meta.modified().ok(),
        mode,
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

        if !show_hidden && is_hidden_entry(&name, None) {
            continue;
        }
        if !filter_lower.is_empty() && !contains_ignore_case(&name, &filter_lower) {
            continue;
        }

        // DirEntry::metadata uses lstat (does not follow symlinks), so broken symlinks still appear safely.
        let sym_meta = entry.metadata().ok();
        #[cfg(windows)]
        if !show_hidden && is_hidden_entry(&name, sym_meta.as_ref()) {
            continue;
        }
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
            Some(m) => {
                #[cfg(unix)]
                let mode = m.permissions().mode();
                #[cfg(not(unix))]
                let mode = if m.permissions().readonly() { 0o444 } else { 0o644 };
                (
                    m.is_dir(),
                    if m.is_dir() { 0 } else { m.len() },
                    m.modified().ok(),
                    mode,
                )
            }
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
    if a.is_ascii() && b.is_ascii() {
        return compare_natural_ci_ascii(a, b);
    }
    compare_natural_ci_unicode(a, b)
}

fn compare_natural_ci_ascii(a: &str, b: &str) -> Ordering {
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

fn compare_natural_ci_unicode(a: &str, b: &str) -> Ordering {
    let a_low = a.to_lowercase();
    let b_low = b.to_lowercase();
    let mut ia = a_low.char_indices().peekable();
    let mut ib = b_low.char_indices().peekable();

    while let (Some(&(pa, ca)), Some(&(pb, cb))) = (ia.peek(), ib.peek()) {
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let mut a_end = pa + ca.len_utf8();
            ia.next();
            while let Some(&(p, c)) = ia.peek() {
                if !c.is_ascii_digit() {
                    break;
                }
                a_end = p + c.len_utf8();
                ia.next();
            }

            let mut b_end = pb + cb.len_utf8();
            ib.next();
            while let Some(&(p, c)) = ib.peek() {
                if !c.is_ascii_digit() {
                    break;
                }
                b_end = p + c.len_utf8();
                ib.next();
            }

            let a_run = &a_low.as_bytes()[pa..a_end];
            let b_run = &b_low.as_bytes()[pb..b_end];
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
            let ord = ca.cmp(&cb);
            if ord != Ordering::Equal {
                return ord;
            }
            ia.next();
            ib.next();
        }
    }

    match (ia.peek(), ib.peek()) {
        (None, Some(_)) => Ordering::Less,
        (Some(_), None) => Ordering::Greater,
        _ => a.cmp(b),
    }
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
    sort_entries_full_with_metadata(entries, col, order, opts, sort_hidden_last, None);
}

pub fn sort_entries_full_with_metadata(
    entries: &mut [FileEntry],
    col: SortColumn,
    order: SortOrder,
    opts: SortOptions,
    sort_hidden_last: bool,
    metadata_store: Option<&crate::metadata::MetadataStore>,
) {
    let extra_map: HashMap<PathBuf, FileEntryExtra> =
        if matches!(col, SortColumn::Owner | SortColumn::Group | SortColumn::Created) {
            entries
                .iter()
                .filter_map(|e| e.extra_metadata().map(|x| (e.path.clone(), x)))
                .collect()
        } else {
            HashMap::new()
        };
    let rating_map: HashMap<PathBuf, u8> = if col == SortColumn::Rating {
        let fallback_store;
        let store = match metadata_store {
            Some(s) => s,
            None => {
                fallback_store = crate::metadata::MetadataStore::default();
                &fallback_store
            }
        };
        entries
            .iter()
            .map(|e| (e.path.clone(), store.get_rating(&e.path)))
            .collect()
    } else {
        HashMap::new()
    };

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
            SortColumn::Extension => compare_ascii_ci(a.extension_str(), b.extension_str())
                .then_with(|| compare_names(&a.name, &b.name, opts)),
            SortColumn::Owner => {
                let oa = extra_map.get(&a.path).map(|x| x.owner.as_str()).unwrap_or("");
                let ob = extra_map.get(&b.path).map(|x| x.owner.as_str()).unwrap_or("");
                compare_ascii_ci(oa, ob).then_with(|| compare_names(&a.name, &b.name, opts))
            }
            SortColumn::Group => {
                let ga = extra_map.get(&a.path).map(|x| x.group.as_str()).unwrap_or("");
                let gb = extra_map.get(&b.path).map(|x| x.group.as_str()).unwrap_or("");
                compare_ascii_ci(ga, gb).then_with(|| compare_names(&a.name, &b.name, opts))
            }
            SortColumn::Created => {
                let ca = extra_map.get(&a.path).and_then(|x| x.created);
                let cb = extra_map.get(&b.path).and_then(|x| x.created);
                ca.cmp(&cb)
                    .then_with(|| compare_names(&a.name, &b.name, opts))
            }
            SortColumn::Rating => {
                let ra = rating_map.get(&a.path).copied().unwrap_or(0);
                let rb = rating_map.get(&b.path).copied().unwrap_or(0);
                ra.cmp(&rb)
                    .then_with(|| compare_names(&a.name, &b.name, opts))
            }
        };

        match order {
            SortOrder::Asc => ord,
            SortOrder::Desc => ord.reverse(),
        }
    });
}

pub fn format_size_with_format(bytes: u64, decimal: bool) -> String {
    let base: f64 = if decimal { 1000.0 } else { 1024.0 };
    let units: [&str; 6] = if decimal {
        ["B", "KB", "MB", "GB", "TB", "PB"]
    } else {
        ["B", "KiB", "MiB", "GiB", "TiB", "PiB"]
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
    // Promote unit if 1-decimal rounding reaches the next boundary (e.g. 1023.96 KiB -> 1.0 MiB).
    while idx < units.len() - 1 && (val * 10.0).round() / 10.0 >= base {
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

#[cfg(not(windows))]
fn name_unit_len(s: &str) -> usize {
    s.len()
}

#[cfg(windows)]
fn name_unit_len(s: &str) -> usize {
    s.encode_utf16().count()
}

fn truncate_to_unit_limit(s: &str, max_units: usize) -> &str {
    if name_unit_len(s) <= max_units {
        return s;
    }
    let mut end = 0usize;
    let mut used = 0usize;
    for ch in s.chars() {
        #[cfg(windows)]
        let ch_units = ch.len_utf16();
        #[cfg(not(windows))]
        let ch_units = ch.len_utf8();
        if used + ch_units > max_units {
            break;
        }
        used += ch_units;
        end += ch.len_utf8();
    }
    &s[..end]
}

fn is_path_free(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
}

/// Returns a non-colliding destination path inside `target_dir` for `file_name`,
/// clamping the stem so the resulting name never exceeds filesystem limits (255 bytes on
/// Unix, 255 UTF-16 code units on Windows).
pub fn unique_destination(target_dir: &Path, file_name: &str) -> PathBuf {
    let candidate = target_dir.join(file_name);
    if is_path_free(&candidate) {
        return candidate;
    }

    let (stem, ext) = split_stem_and_ext(file_name);
    let max_units: usize = 255;

    for n in 1u32..10_000 {
        let suffix = if n == 1 {
            " (copy)".to_owned()
        } else {
            format!(" (copy {n})")
        };
        let suffix_units = name_unit_len(&suffix);
        let new_name = match ext {
            Some(e) if !stem.is_empty() => {
                let tail_units = 1 + name_unit_len(e) + suffix_units;
                if tail_units < max_units {
                    let clamped_stem = truncate_to_unit_limit(stem, max_units - tail_units);
                    format!("{clamped_stem}{suffix}.{e}")
                } else {
                    let clamped_full =
                        truncate_to_unit_limit(file_name, max_units.saturating_sub(suffix_units));
                    format!("{clamped_full}{suffix}")
                }
            }
            _ => {
                let clamped =
                    truncate_to_unit_limit(file_name, max_units.saturating_sub(suffix_units));
                format!("{clamped}{suffix}")
            }
        };
        let next = target_dir.join(new_name);
        if is_path_free(&next) {
            return next;
        }
    }
    let fallback_suffix = ".copy";
    let clamped = truncate_to_unit_limit(file_name, max_units.saturating_sub(fallback_suffix.len()));
    target_dir.join(format!("{clamped}{fallback_suffix}"))
}

/// Byte-preserving variant of [`unique_destination`] for arbitrary Unix `OsStr` filenames.
pub(crate) fn unique_destination_os(target_dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    if let Some(s) = file_name.to_str() {
        return unique_destination(target_dir, s);
    }
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let candidate = target_dir.join(file_name);
        if is_path_free(&candidate) {
            return candidate;
        }
        let raw = file_name.as_bytes();
        for n in 1u32..10_000 {
            let suffix = if n == 1 {
                " (copy)".to_owned()
            } else {
                format!(" (copy {n})")
            };
            let suffix_bytes = suffix.as_bytes();
            let max_stem = 255usize.saturating_sub(suffix_bytes.len());
            let mut out = Vec::with_capacity(raw.len().min(max_stem) + suffix_bytes.len());
            out.extend_from_slice(&raw[..raw.len().min(max_stem)]);
            out.extend_from_slice(suffix_bytes);
            let next = target_dir.join(OsString::from_vec(out));
            if is_path_free(&next) {
                return next;
            }
        }
        let suffix = b".copy";
        let max_stem = 255usize.saturating_sub(suffix.len());
        let mut out = Vec::with_capacity(raw.len().min(max_stem) + suffix.len());
        out.extend_from_slice(&raw[..raw.len().min(max_stem)]);
        out.extend_from_slice(suffix);
        target_dir.join(OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        let lossy = file_name.to_string_lossy();
        unique_destination(target_dir, &lossy)
    }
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

/// Recursively copies `src` to `dst` without overwriting any existing destination entry
/// and without following a symlink at `dst`. Preserves permissions and modification timestamps.
pub fn copy_recursive(src: &Path, dst: &Path) -> io::Result<()> {
    // Fail closed if destination already exists (including broken symlinks or non-empty dirs).
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }

    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(src)?;
        create_symlink(&link_target, dst)?;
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

        // Use `create_dir` (never `create_dir_all`) so we never silently merge into an existing dir.
        fs::create_dir(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dst = dst.join(entry.file_name());
            copy_recursive(&entry.path(), &child_dst)?;
        }
        if let Ok(mtime) = meta.modified()
            && let Err(err) = set_path_mtime(dst, mtime)
            && !is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        if let Err(err) = fs::set_permissions(dst, meta.permissions())
            && !is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        Ok(())
    } else if meta.is_file() {
        let mut reader = fs::File::open(src)?;
        let mut writer = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(dst)?;
        let owned_id = file_id_for_file(&writer);
        let write_res = (|| -> io::Result<u64> {
            let bytes_written = io::copy(&mut reader, &mut writer)?;
            if bytes_written != meta.len() || reader.metadata()?.len() != meta.len() {
                return Err(io::Error::other("Source size changed during copy"));
            }
            if let Ok(mtime) = meta.modified()
                && let Err(err) = writer.set_modified(mtime)
                && !is_nonfatal_fs_attr_error(&err)
            {
                return Err(err);
            }
            writer.flush()?;
            if let Err(err) = writer.sync_all()
                && !is_nonfatal_fs_attr_error(&err)
            {
                return Err(err);
            }
            if let Err(err) = writer.set_permissions(meta.permissions())
                && !is_nonfatal_fs_attr_error(&err)
            {
                return Err(err);
            }
            Ok(bytes_written)
        })();
        #[cfg(unix)]
        let close_res = {
            use std::os::fd::IntoRawFd;
            let fd = writer.into_raw_fd();
            // SAFETY: `fd` is uniquely owned after `into_raw_fd()` and closed exactly once.
            if unsafe { libc::close(fd) } == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        };
        #[cfg(not(unix))]
        let close_res: io::Result<()> = {
            drop(writer);
            Ok(())
        };
        let result = (|| -> io::Result<()> {
            let bytes_written = write_res?;
            close_res?;
            let reported_len = fs::symlink_metadata(dst).map(|m| m.len())?;
            if bytes_written != meta.len() {
                return Err(io::Error::other("Source size changed during copy"));
            }
            if reported_len != meta.len() && !(reported_len == 0 && is_gvfs_path(dst)) {
                return Err(io::Error::other("Copied file size did not match source"));
            }
            sync_parent_dir(dst)?;
            Ok(())
        })();
        if let Err(err) = result {
            if let Some(owned) = owned_id
                && file_id_for_path(dst, false) == Some(owned)
            {
                let _ = fs::remove_file(dst);
            }
            return Err(err);
        }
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
#[cfg(unix)]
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

#[cfg(windows)]
pub fn open_nosymlink(path: &Path) -> io::Result<isize> {
    let handle = win_open_attr_handle(path, false)?;
    match win_file_info_for_handle(handle) {
        Ok(info) => {
            if (info.dw_file_attributes & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                win_close_raw_handle(handle);
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "refusing symlink or reparse point",
                ));
            }
            Ok(handle as isize)
        }
        Err(err) => {
            win_close_raw_handle(handle);
            Err(err)
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub fn open_nosymlink(path: &Path) -> io::Result<std::os::raw::c_int> {
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "refusing symlink"));
    }
    Ok(0)
}

/// Compares an fd's `(dev, ino)`, size, and mtime against expected metadata,
/// failing closed if a concurrent path substitution or same-size edit changed it.
#[cfg(unix)]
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

#[cfg(windows)]
pub fn fd_matches_expected(fd: isize, expected: &fs::Metadata) -> io::Result<bool> {
    let info = win_file_info_for_handle(fd as *mut std::ffi::c_void)?;
    if (info.dw_file_attributes & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Ok(false);
    }
    let Some(expected_mtime) = expected.modified().ok().and_then(system_time_to_filetime_u64)
    else {
        return Ok(false);
    };
    Ok(info.file_size() == expected.len() && info.last_write_time_u64() == expected_mtime)
}

#[cfg(windows)]
pub(crate) fn fd_matches_file_id(fd: isize, expected_id: (u64, u64)) -> io::Result<bool> {
    let info = win_file_info_for_handle(fd as *mut std::ffi::c_void)?;
    if (info.dw_file_attributes & WIN_FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Ok(false);
    }
    Ok(info.file_id() == expected_id)
}

#[cfg(not(any(unix, windows)))]
pub fn fd_matches_expected(_fd: std::os::raw::c_int, _expected: &fs::Metadata) -> io::Result<bool> {
    Ok(true)
}

#[cfg(unix)]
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
        let candidate = parent.join(format!(".nautix-xchg-{}-{seq}.tmp", std::process::id()));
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

#[cfg(unix)]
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
                if let Err(rb_err) = step_rename(&backup, b) {
                    return Err(io::Error::other(format!(
                        "Swap failed moving {} to {} ({step2_err}) and rollback failed ({rb_err}); original preserved at {}",
                        a.display(),
                        b.display(),
                        backup.display()
                    )));
                }
                return Err(step2_err);
            }
            if let Err(step3_err) = step_rename(&backup, a) {
                if step_rename(b, a).is_ok() {
                    if let Err(rb_err) = step_rename(&backup, b) {
                        return Err(io::Error::other(format!(
                            "Swap failed moving backup to {} ({step3_err}) and rollback to {} failed ({rb_err}); original preserved at {}",
                            a.display(),
                            b.display(),
                            backup.display()
                        )));
                    }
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
#[cfg(unix)]
pub fn rename_exchange(a: &Path, b: &Path) -> io::Result<()> {
    rename_exchange_with(
        a,
        b,
        |x, y| renameat2_raw(x, y, libc::RENAME_EXCHANGE),
        rename_no_replace,
    )
}

#[cfg(not(unix))]
pub fn rename_exchange(a: &Path, b: &Path) -> io::Result<()> {
    if a == b {
        fs::symlink_metadata(a)?;
        return Ok(());
    }
    let a_meta = fs::symlink_metadata(a)?;
    let b_meta = fs::symlink_metadata(b)?;
    #[cfg(windows)]
    if let (Some((va, _)), Some((vb, _))) = (file_id_for_path(a, false), file_id_for_path(b, false))
        && va != vb
    {
        return Err(io::Error::from_raw_os_error(17)); // ERROR_NOT_SAME_DEVICE
    }
    if (a_meta.is_dir() && is_same_or_descendant(a, b))
        || (b_meta.is_dir() && is_same_or_descendant(b, a))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot swap a folder with itself or its descendant",
        ));
    }
    let backup = unique_exchange_backup_path(b)?;
    rename_no_replace(b, &backup)?;
    if let Err(step2_err) = rename_no_replace(a, b) {
        if let Err(rb_err) = rename_no_replace(&backup, b) {
            return Err(io::Error::other(format!(
                "Swap failed moving {} to {} ({step2_err}) and rollback failed ({rb_err}); original preserved at {}",
                a.display(),
                b.display(),
                backup.display()
            )));
        }
        return Err(step2_err);
    }
    if let Err(step3_err) = rename_no_replace(&backup, a) {
        if rename_no_replace(b, a).is_ok() {
            if let Err(rb_err) = rename_no_replace(&backup, b) {
                return Err(io::Error::other(format!(
                    "Swap failed moving backup to {} ({step3_err}) and rollback to {} failed ({rb_err}); original preserved at {}",
                    a.display(),
                    b.display(),
                    backup.display()
                )));
            }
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

/// Closes an fd or Win32 handle safely, ignoring errors.
#[cfg(unix)]
pub fn close_fd(fd: std::os::raw::c_int) {
    let _ = unsafe { libc::close(fd) };
}

#[cfg(windows)]
pub fn close_fd(fd: isize) {
    if fd != 0 && fd != -1 {
        win_close_raw_handle(fd as *mut std::ffi::c_void);
    }
}

#[cfg(not(any(unix, windows)))]
pub fn close_fd(fd: std::os::raw::c_int) {
    let _ = fd;
}

fn is_case_only_rename(src: &Path, dst: &Path) -> bool {
    if src == dst {
        return false;
    }
    let (Some(sp), Some(dp), Some(sn), Some(dn)) =
        (src.parent(), dst.parent(), src.file_name(), dst.file_name())
    else {
        return false;
    };
    #[cfg(windows)]
    let same_parent = sp.to_string_lossy().to_lowercase() == dp.to_string_lossy().to_lowercase();
    #[cfg(not(windows))]
    let same_parent = sp == dp;
    if !same_parent || sn == dn {
        return false;
    }
    match (sn.to_str(), dn.to_str()) {
        (Some(a), Some(b)) => a.to_lowercase() == b.to_lowercase(),
        _ => {
            #[cfg(unix)]
            {
                sn.as_bytes().eq_ignore_ascii_case(dn.as_bytes())
            }
            #[cfg(not(unix))]
            {
                sn.to_string_lossy().to_lowercase() == dn.to_string_lossy().to_lowercase()
            }
        }
    }
}

#[cfg(unix)]
fn rename_no_replace_with(
    src: &Path,
    dst: &Path,
    atomic_rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match atomic_rename(src, dst) {
        Ok(()) => Ok(()),
        Err(err) if is_renameat2_unsupported(&err) => {
            // Ensure source exists before checking destination so missing source reports ENOENT.
            let src_meta = fs::symlink_metadata(src)?;
            // Fail closed if destination already exists (file, symlink, or directory — never
            // silently overwrite an existing file or non-empty directory), except for a
            // same-inode case-only rename on case-insensitive filesystems.
            match fs::symlink_metadata(dst) {
                Ok(dst_meta) => {
                    let same_file = (src_meta.dev(), src_meta.ino()) == (dst_meta.dev(), dst_meta.ino());
                    if !(same_file && is_case_only_rename(src, dst)) {
                        return Err(io::Error::from_raw_os_error(libc::EEXIST));
                    }
                }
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
/// `symlink_metadata` that `dst` does not exist (returning `AlreadyExists` if it does,
/// while allowing same-inode case-only renames) before calling `std::fs::rename`.
#[cfg(unix)]
pub fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    rename_no_replace_with(src, dst, |s, d| renameat2_raw(s, d, libc::RENAME_NOREPLACE))
}

#[cfg(windows)]
pub fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
    if src == dst {
        fs::symlink_metadata(src)?;
        return Ok(());
    }
    let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    // SAFETY: both NUL-terminated UTF-16 paths live for the duration of the call.
    if unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if matches!(err.raw_os_error(), Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS))
        && is_case_only_rename(src, dst)
        && let (Some(sid), Some(did)) = (file_id_for_path(src, false), file_id_for_path(dst, false))
        && sid == did
    {
        if unsafe { MoveFileExW(src_w.as_ptr(), dst_w.as_ptr(), MOVEFILE_REPLACE_EXISTING) } != 0 {
            return Ok(());
        }
        return Err(io::Error::last_os_error());
    }
    Err(err)
}

#[cfg(not(any(unix, windows)))]
pub fn rename_no_replace(src: &Path, dst: &Path) -> io::Result<()> {
    fs::symlink_metadata(src)?;
    if fs::symlink_metadata(dst).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "destination already exists",
        ));
    }
    fs::rename(src, dst)
}

/// Makes all non-symlink directories under `root` owner-writable/searchable (`u+rwx`)
/// so read-only (`0o555`) directory trees can be cleaned up after cross-device moves.
#[cfg(unix)]
pub(crate) fn make_dir_tree_writable(root: &Path) {
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        return;
    };
    if root_meta.file_type().is_symlink() || !root_meta.is_dir() {
        return;
    }
    let mut visited: HashSet<(u64, u64)> = HashSet::new();
    visited.insert((root_meta.dev(), root_meta.ino()));
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if let Ok(m) = fs::symlink_metadata(&dir)
            && !m.file_type().is_symlink()
            && m.is_dir()
        {
            let mode = m.permissions().mode();
            if (mode & 0o700) != 0o700 {
                let _ = fs::set_permissions(&dir, fs::Permissions::from_mode((mode & 0o7777) | 0o700));
            }
            if let Ok(rd) = fs::read_dir(&dir) {
                for entry in rd.flatten() {
                    let p = entry.path();
                    if let Ok(cm) = fs::symlink_metadata(&p)
                        && !cm.file_type().is_symlink()
                        && cm.is_dir()
                        && visited.insert((cm.dev(), cm.ino()))
                    {
                        stack.push(p);
                    }
                }
            }
        }
    }
}

#[cfg(not(unix))]
pub(crate) fn make_dir_tree_writable(_root: &Path) {}

pub(crate) fn move_item_with_rename(
    src: &Path,
    dst: &Path,
    rename_fn: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && is_same_or_descendant(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot move a folder into itself",
        ));
    }
    match rename_fn(src, dst) {
        Ok(()) => Ok(()),
        Err(e) if is_cross_device_os_err(&e) => {
            // EXDEV: cross-device link; refuse overwrite before falling back to copy + remove.
            if fs::symlink_metadata(dst).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "destination already exists",
                ));
            }
            copy_recursive(src, dst)?;
            match delete_permanently(src) {
                Ok(()) => Ok(()),
                Err(rm_err) if rm_err.kind() == io::ErrorKind::PermissionDenied => {
                    make_dir_tree_writable(src);
                    delete_permanently(src)
                }
                Err(rm_err) => Err(rm_err),
            }
        }
        Err(e) => Err(e),
    }
}

fn is_cross_device_os_err(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(windows)]
    {
        e.raw_os_error() == Some(17)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = e;
        false
    }
}

/// Strips the Win32 verbatim prefix (`\\?\` for drive paths shorter than `MAX_PATH` and
/// `\\?\UNC\` for network shares) so paths returned by `std::fs::canonicalize()` display
/// and interoperate cleanly with Windows Explorer, PowerShell, and Recycle Bin APIs.
#[cfg(any(windows, test))]
pub(crate) fn strip_windows_verbatim_str(raw: &str) -> std::borrow::Cow<'_, str> {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return std::borrow::Cow::Owned(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\")
        && rest.len() >= 2
        && rest.as_bytes()[0].is_ascii_alphabetic()
        && rest.as_bytes()[1] == b':'
        && (rest.len() == 2 || matches!(rest.as_bytes()[2], b'\\' | b'/'))
        && rest.len() < 260
    {
        return std::borrow::Cow::Borrowed(rest);
    }
    std::borrow::Cow::Borrowed(raw)
}

#[cfg(windows)]
pub(crate) fn strip_windows_verbatim_path(path: PathBuf) -> PathBuf {
    let Some(s) = path.to_str() else {
        return path;
    };
    match strip_windows_verbatim_str(s) {
        std::borrow::Cow::Borrowed(clean) if clean.len() == s.len() => path,
        clean => PathBuf::from(clean.into_owned()),
    }
}

#[cfg(not(windows))]
pub(crate) fn strip_windows_verbatim_path(path: PathBuf) -> PathBuf {
    path
}

pub fn move_item(src: &Path, dst: &Path) -> io::Result<()> {
    move_item_with_rename(src, dst, rename_no_replace)
}

pub fn trash_item(path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        let clean = strip_windows_verbatim_path(path.to_path_buf());
        return trash::delete(&clean)
            .map_err(|e| format!("Trash failed for {}: {e}", clean.display()));
    }
    #[cfg(not(windows))]
    {
        trash::delete(path).or_else(|direct_err| {
            crate::portals::trash_via_portal(path)
                .map_err(|portal_err| format!("Trash failed for {}: {direct_err} ({portal_err})", path.display()))
        })
    }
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
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "shell32")]
        unsafe extern "system" {
            fn ShellExecuteW(
                hwnd: *mut std::ffi::c_void,
                lp_operation: *const u16,
                lp_file: *const u16,
                lp_parameters: *const u16,
                lp_directory: *const u16,
                n_show_cmd: i32,
            ) -> isize;
        }
        let op: Vec<u16> = "open\0".encode_utf16().collect();
        let clean = strip_windows_verbatim_path(path.to_path_buf());
        let file: Vec<u16> = clean.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
        // SW_SHOWNORMAL = 1; ShellExecuteW returns > 32 on success.
        let rc = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                op.as_ptr(),
                file.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                1,
            )
        };
        if rc > 32 {
            return Ok(());
        }
        return Err(format!("Failed to launch default application (ShellExecuteW code {rc})"));
    }
    #[cfg(unix)]
    {
        // Prefer `gio open` (used natively by Thunar/Nautilus): it invokes GLib's
        // desktop-entry launcher which handles Flatpak `--file-forwarding @@u %U @@`,
        // removable USB mounts (`/run/media/...`), and filenames with spaces.
        // Detach stdin/stdout/stderr so launched GUI apps inheriting pipes never block the UI thread.
        let mut gio = Command::new("gio");
        gio.args(["open", "--"])
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if spawn_detached(&mut gio).is_ok() {
            return Ok(());
        }

        let xdg_target = safe_dash_path(path);
        let mut xdg = Command::new("xdg-open");
        xdg.arg(&xdg_target)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        spawn_detached(&mut xdg)
            .map_err(|e| format!("Failed to launch default application: {e}"))?;
        Ok(())
    }
}

#[cfg(unix)]
fn safe_dash_path(path: &Path) -> PathBuf {
    if path.is_relative() && path.as_os_str().as_bytes().starts_with(b"-") {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Detect user-relevant mounted filesystems (`/proc/mounts` on Linux, `GetLogicalDrives` on Windows).
pub fn detect_mounts() -> Vec<(String, PathBuf)> {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetLogicalDrives() -> u32;
        }
        // SAFETY: `GetLogicalDrives` takes no arguments and returns a 26-bit drive bitmask.
        let mask = unsafe { GetLogicalDrives() };
        let mut mounts = Vec::new();
        for i in 0u32..26 {
            if (mask & (1u32 << i)) == 0 {
                continue;
            }
            let letter = (b'A' + i as u8) as char;
            let root = PathBuf::from(format!("{letter}:\\"));
            let label = if letter == 'C' {
                "Local Disk (C:)".to_owned()
            } else {
                format!("Drive ({letter}:)")
            };
            mounts.push((label, root));
        }
        return mounts;
    }
    #[cfg(not(windows))]
    {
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

        if !dev.starts_with("/dev/")
            && !matches!(fs_type, "fuse.sshfs" | "cifs" | "smb3" | "nfs" | "nfs4")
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
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "Invalid file name"))?;
    let dst = unique_destination_os(parent, name);
    copy_recursive(src, &dst)?;
    Ok(dst)
}

fn split_terminal_command(spec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in spec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if in_single {
            if ch == '\'' {
                in_single = false;
            } else {
                current.push(ch);
            }
        } else if in_double {
            match ch {
                '"' => in_double = false,
                '\\' => escaped = true,
                _ => current.push(ch),
            }
        } else {
            match ch {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => escaped = true,
                c if c.is_whitespace() => {
                    if !current.is_empty() {
                        tokens.push(std::mem::take(&mut current));
                    }
                }
                _ => current.push(ch),
            }
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

pub(crate) fn build_terminal_argv(spec: &str, dir: &Path) -> Option<(String, Vec<std::ffi::OsString>)> {
    let tokens = split_terminal_command(spec);
    let prog = tokens.first()?.clone();
    let extra_args = &tokens[1..];
    let base = Path::new(&prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(prog.as_str());

    let mut argv: Vec<std::ffi::OsString> = extra_args.iter().map(Into::into).collect();
    if base == "wezterm" {
        let has_subcmd = extra_args.iter().any(|a| a == "start" || a == "ssh" || a == "connect");
        if !has_subcmd {
            argv.push("start".into());
        }
        if !extra_args.iter().any(|a| a == "--cwd" || a.starts_with("--cwd=")) {
            argv.push("--cwd".into());
            argv.push(dir.as_os_str().to_os_string());
        }
    } else if base == "konsole" {
        if !extra_args.iter().any(|a| a == "--workdir" || a.starts_with("--workdir=")) {
            argv.push("--workdir".into());
            argv.push(dir.as_os_str().to_os_string());
        }
    } else if matches!(base, "gnome-terminal" | "xfce4-terminal" | "tilix")
        && !extra_args.iter().any(|a| {
            a == "--working-directory"
                || a.starts_with("--working-directory=")
                || (base == "tilix" && (a == "-w" || a.starts_with("-w=")))
        })
    {
        let mut arg = std::ffi::OsString::from("--working-directory=");
        arg.push(dir.as_os_str());
        argv.push(arg);
    }
    Some((prog, argv))
}

/// Launch the user's preferred terminal emulator in `dir` with an optional custom binary override.
/// Supports full paths (e.g. `/usr/bin/wezterm`) and custom arguments (e.g. `kitty --single-instance`).
pub fn open_terminal_in_with_override(dir: &Path, custom_term: &str) -> Result<String, String> {
    #[cfg(windows)]
    {
        let clean_dir = strip_windows_verbatim_path(dir.to_path_buf());
        let mut candidates: Vec<String> = Vec::new();
        let custom = custom_term.trim();
        if !custom.is_empty() && !custom.eq_ignore_ascii_case("auto") {
            candidates.push(custom.to_owned());
        }
        for term in ["wt.exe", "pwsh.exe", "powershell.exe", "cmd.exe"] {
            if !candidates.iter().any(|c| c.eq_ignore_ascii_case(term)) {
                candidates.push(term.to_owned());
            }
        }
        for spec in candidates {
            let tokens = split_terminal_command(&spec);
            let Some(prog) = tokens.first() else {
                continue;
            };
            let extra_args = &tokens[1..];
            let base = Path::new(prog)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(prog.as_str());
            let mut cmd = Command::new(prog);
            cmd.args(extra_args);
            if base.eq_ignore_ascii_case("wt.exe") {
                if !extra_args.iter().any(|a| a == "-d" || a == "--startingDirectory") {
                    cmd.arg("-d").arg(&clean_dir);
                }
            } else {
                cmd.current_dir(&clean_dir);
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            if spawn_detached(&mut cmd).is_ok() {
                return Ok(spec);
            }
        }
        return Err("No Windows terminal found (tried wt.exe, pwsh.exe, powershell.exe, cmd.exe)".to_owned());
    }
    #[cfg(unix)]
    {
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
        "foot",
        "alacritty",
        "wezterm",
        "ghostty",
        "konsole",
        "gnome-terminal",
        "xfce4-terminal",
        "tilix",
        "xterm",
        "urxvt",
        "st",
    ] {
        if !candidates.iter().any(|c| c == term) {
            candidates.push(term.to_owned());
        }
    }

    for spec in candidates {
        let Some((prog, argv)) = build_terminal_argv(&spec, dir) else {
            continue;
        };
        let mut cmd = Command::new(&prog);
        cmd.args(&argv)
            .current_dir(dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if spawn_detached(&mut cmd).is_ok() {
            return Ok(spec);
        }
    }
    Err("No supported terminal emulator found in PATH".to_owned())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderStats {
    pub files: usize,
    pub dirs: usize,
    pub symlinks: usize,
    pub apparent_bytes: u64,
    pub size_on_disk: u64,
    pub unreadable: usize,
    pub skipped_mounts: usize,
    pub partial: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderStatsProgress {
    pub stats: FolderStats,
    pub finished: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct WalkFolderOptions {
    pub same_filesystem: bool,
    pub max_entries: Option<usize>,
    pub progress_interval: Duration,
}

impl Default for WalkFolderOptions {
    fn default() -> Self {
        Self {
            same_filesystem: true,
            max_entries: None,
            progress_interval: Duration::from_millis(150),
        }
    }
}

fn is_virtual_root_dir(path: &Path) -> bool {
    path == Path::new("/proc") || path == Path::new("/sys") || path == Path::new("/dev")
}

/// Accurate, streaming, cancellable recursive directory walk with:
/// - hardlink deduplication via `(st_dev, st_ino)` when `nlink > 1` (matching `du`)
/// - both `apparent_bytes` (`st_size`) and `size_on_disk` (`st_blocks * 512`)
/// - same-filesystem `st_dev == root_dev` boundary by default + `/proc`/`/sys`/`/dev` skip
/// - visited `(dev, ino)` directory cycle guard (protects against bind-mount loops)
/// - GVFS/FUSE guard (`is_gvfs_path`)
/// - cooperative cancellation checked every ~1,024 entries + throttled progress snapshots
pub fn walk_folder_stats(
    root: &Path,
    cancel: &AtomicBool,
    opts: WalkFolderOptions,
    on_progress: impl FnMut(&FolderStatsProgress),
) -> FolderStats {
    walk_folder_stats_with_cancel(
        root,
        || cancel.load(AtomicOrdering::Relaxed),
        opts,
        on_progress,
    )
}

fn walk_folder_stats_with_cancel(
    root: &Path,
    is_cancelled: impl Fn() -> bool,
    opts: WalkFolderOptions,
    mut on_progress: impl FnMut(&FolderStatsProgress),
) -> FolderStats {
    if is_gvfs_path(root) {
        let stats = FolderStats::default();
        on_progress(&FolderStatsProgress {
            stats: stats.clone(),
            finished: true,
        });
        return stats;
    }

    let mut stats = FolderStats::default();
    let Ok(root_meta) = fs::symlink_metadata(root) else {
        stats.unreadable = 1;
        on_progress(&FolderStatsProgress {
            stats: stats.clone(),
            finished: true,
        });
        return stats;
    };

    #[cfg(unix)]
    let root_dev = root_meta.dev();
    #[cfg(unix)]
    let meta_blocks = |m: &fs::Metadata| m.blocks().saturating_mul(512);
    #[cfg(not(unix))]
    let meta_blocks = |m: &fs::Metadata| m.len();

    if !root_meta.is_dir() {
        if root_meta.file_type().is_symlink() {
            stats.symlinks = 1;
            stats.size_on_disk = meta_blocks(&root_meta);
        } else {
            stats.files = 1;
            stats.apparent_bytes = root_meta.len();
            stats.size_on_disk = meta_blocks(&root_meta);
        }
        on_progress(&FolderStatsProgress {
            stats: stats.clone(),
            finished: true,
        });
        return stats;
    }

    // Include root directory's own allocated blocks in `size_on_disk` (matching `du`).
    stats.size_on_disk = meta_blocks(&root_meta);

    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Some(root_key) = dir_cycle_key(root, &root_meta) {
        visited_dirs.insert(root_key);
    }
    #[cfg(unix)]
    let mut seen_hardlinks: HashSet<(u64, u64)> = HashSet::new();
    let mut stack = vec![root.to_path_buf()];
    let mut visited_entries: usize = 0;
    let mut check_counter: usize = 0;
    let mut last_emit = Instant::now();

    'walk: while let Some(dir) = stack.pop() {
        if is_cancelled() {
            stats.partial = true;
            break;
        }
        if is_gvfs_path(&dir) {
            stats.skipped_mounts += 1;
            continue;
        }
        let rd = match fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(_) => {
                stats.unreadable += 1;
                continue;
            }
        };

        for entry_res in rd {
            check_counter += 1;
            if (check_counter & 1023) == 0 {
                if is_cancelled() {
                    stats.partial = true;
                    break 'walk;
                }
                if last_emit.elapsed() >= opts.progress_interval {
                    last_emit = Instant::now();
                    on_progress(&FolderStatsProgress {
                        stats: stats.clone(),
                        finished: false,
                    });
                }
            }

            if let Some(limit) = opts.max_entries
                && visited_entries >= limit
            {
                stats.partial = true;
                break 'walk;
            }
            visited_entries += 1;

            let Ok(entry) = entry_res else {
                stats.unreadable += 1;
                continue;
            };
            let p = entry.path();
            if is_gvfs_path(&p) || is_virtual_root_dir(&p) {
                stats.skipped_mounts += 1;
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                stats.unreadable += 1;
                continue;
            };

            #[cfg(unix)]
            if opts.same_filesystem && meta.dev() != root_dev {
                stats.skipped_mounts += 1;
                continue;
            }

            if is_symlink_or_junction(&meta) {
                stats.symlinks += 1;
                #[cfg(unix)]
                let duplicate_hardlink =
                    meta.nlink() > 1 && !seen_hardlinks.insert((meta.dev(), meta.ino()));
                #[cfg(not(unix))]
                let duplicate_hardlink = false;
                if !duplicate_hardlink {
                    stats.size_on_disk = stats.size_on_disk.saturating_add(meta_blocks(&meta));
                }
            } else if meta.is_dir() {
                if let Some(key) = dir_cycle_key(&p, &meta)
                    && !visited_dirs.insert(key)
                {
                    continue;
                }
                stats.dirs += 1;
                stats.size_on_disk = stats.size_on_disk.saturating_add(meta_blocks(&meta));
                stack.push(p);
            } else {
                stats.files += 1;
                #[cfg(unix)]
                let duplicate_hardlink =
                    meta.nlink() > 1 && !seen_hardlinks.insert((meta.dev(), meta.ino()));
                #[cfg(not(unix))]
                let duplicate_hardlink = false;
                if !duplicate_hardlink {
                    let len = meta.len();
                    stats.apparent_bytes = stats.apparent_bytes.saturating_add(len);
                    stats.size_on_disk = stats.size_on_disk.saturating_add(meta_blocks(&meta));
                }
            }
        }

        if last_emit.elapsed() >= opts.progress_interval {
            last_emit = Instant::now();
            on_progress(&FolderStatsProgress {
                stats: stats.clone(),
                finished: false,
            });
        }
    }

    on_progress(&FolderStatsProgress {
        stats: stats.clone(),
        finished: true,
    });
    stats
}

/// Handle to a background streaming `walk_folder_stats` job (e.g. for async Properties dialog).
/// Automatically cancels the worker when dropped.
pub struct FolderStatsJob {
    cancel_flag: Arc<AtomicBool>,
    rx: mpsc::Receiver<FolderStatsProgress>,
    pub latest: Option<FolderStatsProgress>,
}

impl FolderStatsJob {
    pub fn spawn(root: PathBuf, same_filesystem: bool, repaint_ctx: egui::Context) -> Self {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let worker_cancel = Arc::clone(&cancel_flag);
        let (tx, rx) = mpsc::channel::<FolderStatsProgress>();

        let _ = std::thread::Builder::new()
            .name("nautix-folder-stats".to_owned())
            .spawn(move || {
                let opts = WalkFolderOptions {
                    same_filesystem,
                    max_entries: None,
                    progress_interval: Duration::from_millis(150),
                };
                walk_folder_stats(&root, &worker_cancel, opts, |progress| {
                    let _ = tx.send(progress.clone());
                    repaint_ctx.request_repaint();
                });
            });

        Self {
            cancel_flag,
            rx,
            latest: None,
        }
    }

    pub fn cancel(&self) {
        self.cancel_flag.store(true, AtomicOrdering::Relaxed);
    }

    /// Drains all queued updates and returns the most recent progress snapshot if any arrived.
    pub fn poll(&mut self) -> Option<&FolderStatsProgress> {
        let mut updated = false;
        while let Ok(p) = self.rx.try_recv() {
            self.latest = Some(p);
            updated = true;
        }
        if updated { self.latest.as_ref() } else { None }
    }
}

impl Drop for FolderStatsJob {
    fn drop(&mut self) {
        self.cancel();
    }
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
    #[cfg(unix)]
    {
        let mut mode = meta.permissions().mode();
        if executable {
            mode |= (mode & 0o444) >> 2;
        } else {
            mode &= !0o111;
        }
        fs::set_permissions(path, fs::Permissions::from_mode(mode))?;
        Ok(mode)
    }
    #[cfg(not(unix))]
    {
        let _ = executable;
        Ok(if meta.permissions().readonly() { 0o444 } else { 0o644 })
    }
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
    #[cfg(unix)]
    {
        fs::set_permissions(path, fs::Permissions::from_mode(mode & 0o7777))
    }
    #[cfg(not(unix))]
    {
        let mut perms = meta.permissions();
        perms.set_readonly((mode & 0o200) == 0);
        fs::set_permissions(path, perms)
    }
}

/// Returns `true` for Unix virtual pseudo-filesystems (`/proc`, `/sys`, `/dev`) that
/// should be skipped during recursive filename searches.
#[cfg(unix)]
pub(crate) fn is_pseudo_fs_path(path: &Path) -> bool {
    let normalized = normalize_lexical(path);
    if !normalized.is_absolute() {
        return false;
    }
    matches!(
        normalized.components().nth(1),
        Some(std::path::Component::Normal(seg))
            if seg == "proc" || seg == "sys" || seg == "dev"
    )
}

#[cfg(not(unix))]
pub(crate) fn is_pseudo_fs_path(_path: &Path) -> bool {
    false
}

/// Bounded recursive filename search inside `root`, returning `(matches, truncated)`.
pub(crate) fn search_recursive_with_truncated(
    root: &Path,
    query: &str,
    show_hidden: bool,
    max_results: usize,
) -> (Vec<FileEntry>, bool) {
    let q = query.trim().to_lowercase();
    if q.is_empty() || max_results == 0 || is_gvfs_path(root) || is_pseudo_fs_path(root) {
        return (Vec::new(), false);
    }
    let mut results = Vec::new();
    let mut truncated = false;
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(root_meta) = fs::symlink_metadata(root)
        && let Some(key) = dir_cycle_key(root, &root_meta)
    {
        visited_dirs.insert(key);
    }
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    const MAX_VISITED: usize = 20_000;

    while let Some(dir) = stack.pop() {
        if results.len() >= max_results || visited >= MAX_VISITED {
            truncated = true;
            break;
        }
        if is_gvfs_path(&dir) || is_pseudo_fs_path(&dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_VISITED || results.len() >= max_results {
                truncated = true;
                break;
            }
            let path = entry.path();
            if is_gvfs_path(&path) || is_pseudo_fs_path(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !show_hidden && is_hidden_entry(&name, None) {
                continue;
            }
            let sym_meta = fs::symlink_metadata(&path).ok();
            #[cfg(windows)]
            if !show_hidden && is_hidden_entry(&name, sym_meta.as_ref()) {
                continue;
            }
            let is_symlink = sym_meta
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink());
            let is_link_or_junction = sym_meta.as_ref().is_some_and(is_symlink_or_junction);
            let meta = if is_symlink {
                fs::metadata(&path).ok().or(sym_meta)
            } else {
                sym_meta
            };
            let (is_dir, size, modified, mode) = match meta.as_ref() {
                Some(m) => {
                    #[cfg(unix)]
                    let mode = m.permissions().mode();
                    #[cfg(not(unix))]
                    let mode = if m.permissions().readonly() { 0o444 } else { 0o644 };
                    (
                        m.is_dir(),
                        if m.is_dir() { 0 } else { m.len() },
                        m.modified().ok(),
                        mode,
                    )
                }
                None => (false, 0, None, 0),
            };
            if is_dir
                && !is_link_or_junction
                && meta
                    .as_ref()
                    .and_then(|m| dir_cycle_key(&path, m))
                    .is_none_or(|k| visited_dirs.insert(k))
            {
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
    (results, truncated)
}

/// Bounded recursive filename search inside `root`.
#[cfg(test)]
pub fn search_recursive(
    root: &Path,
    query: &str,
    show_hidden: bool,
    max_results: usize,
) -> Vec<FileEntry> {
    search_recursive_with_truncated(root, query, show_hidden, max_results).0
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskSpace {
    pub total_bytes: u64,
    pub available_bytes: u64,
}

/// Accurate `statvfs(2)` filesystem capacity model separating total free blocks (`f_bfree`)
/// from unprivileged user-available blocks (`f_bavail`), so root-reserved blocks are NOT
/// miscounted as used space (matching `df`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DiskSpaceInfo {
    pub total_bytes: u64,
    pub free_bytes: u64,
    pub available_bytes: u64,
}

impl DiskSpaceInfo {
    pub fn from_counts(total_bytes: u64, free_bytes: u64, available_bytes: u64) -> Self {
        Self {
            total_bytes,
            free_bytes,
            available_bytes,
        }
    }

    pub fn from_statvfs_raw(f_blocks: u64, f_bfree: u64, f_bavail: u64, frsize: u64) -> Self {
        Self {
            total_bytes: f_blocks.saturating_mul(frsize),
            free_bytes: f_bfree.saturating_mul(frsize),
            available_bytes: f_bavail.saturating_mul(frsize),
        }
    }

    /// Blocks actually allocated (`total - free`, matching `df` Used).
    pub fn used_bytes(self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// Blocks reserved for root/privileged processes (`free - available`).
    pub fn reserved_bytes(self) -> u64 {
        self.free_bytes.saturating_sub(self.available_bytes)
    }

    /// Ratio matching `df` Use% (`used / (used + available)`).
    pub fn used_ratio_df(self) -> f32 {
        let usable = self.used_bytes().saturating_add(self.available_bytes);
        if usable == 0 {
            0.0
        } else {
            (self.used_bytes() as f64 / usable as f64).clamp(0.0, 1.0) as f32
        }
    }

    pub fn to_disk_space(self) -> DiskSpace {
        DiskSpace {
            total_bytes: self.total_bytes,
            available_bytes: self.available_bytes,
        }
    }
}

/// Queries accurate `statvfs(2)` (Unix) or `GetDiskFreeSpaceExW` (Windows) filesystem capacity.
pub fn disk_space_info_for_path(path: &Path) -> Option<DiskSpaceInfo> {
    #[cfg(unix)]
    {
        let stat = statvfs_for_path(path)?;
        let frsize = if stat.f_frsize > 0 {
            stat.f_frsize
        } else {
            stat.f_bsize
        };
        Some(DiskSpaceInfo::from_statvfs_raw(
            stat.f_blocks,
            stat.f_bfree,
            stat.f_bavail,
            frsize,
        ))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetDiskFreeSpaceExW(
                lp_directory_name: *const u16,
                lp_free_bytes_available_to_caller: *mut u64,
                lp_total_number_of_bytes: *mut u64,
                lp_total_number_of_free_bytes: *mut u64,
            ) -> i32;
        }
        let try_query = |p: &Path| -> Option<DiskSpaceInfo> {
            let wide: Vec<u16> = p.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut avail = 0u64;
            let mut total = 0u64;
            let mut free = 0u64;
            // SAFETY: `wide` is NUL-terminated UTF-16 and output pointers are valid locals.
            let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut avail, &mut total, &mut free) };
            (ok != 0).then(|| DiskSpaceInfo::from_counts(total, free, avail))
        };
        let clean = strip_windows_verbatim_path(path.to_path_buf());
        try_query(&clean).or_else(|| clean.parent().and_then(try_query))
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Queries `statvfs(2)` filesystem capacity and inode counters in a single syscall.
#[cfg(unix)]
pub(crate) fn statvfs_space_and_inodes(path: &Path) -> Option<(DiskSpaceInfo, u64, u64)> {
    let stat = statvfs_for_path(path)?;
    let frsize = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let space = DiskSpaceInfo::from_statvfs_raw(stat.f_blocks, stat.f_bfree, stat.f_bavail, frsize);
    Some((space, stat.f_files, stat.f_ffree))
}

/// Queries filesystem total and user-available disk space for `path` via `statvfs(2)`.
pub fn disk_space_for_path(path: &Path) -> Option<DiskSpace> {
    disk_space_info_for_path(path).map(DiskSpaceInfo::to_disk_space)
}

#[cfg(unix)]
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
    pub free_bytes: u64,
    pub avail_bytes: u64,
    pub used_bytes: u64,
    pub reserved_bytes: u64,
    pub inodes_total: u64,
    pub inodes_free: u64,
    pub read_only: bool,
}

impl MountStorageInfo {
    pub fn disk_space_info(&self) -> DiskSpaceInfo {
        DiskSpaceInfo {
            total_bytes: self.total_bytes,
            free_bytes: self.free_bytes,
            available_bytes: self.avail_bytes,
        }
    }

    pub fn used_ratio_df(&self) -> f32 {
        self.disk_space_info().used_ratio_df()
    }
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
#[cfg(unix)]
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
    let space = DiskSpaceInfo::from_statvfs_raw(stat.f_blocks, stat.f_bfree, stat.f_bavail, frsize);
    let inodes_total = stat.f_files;
    let inodes_free = stat.f_ffree;
    let read_only =
        (stat.f_flag & libc::ST_RDONLY) != 0 || mount_options.split(',').any(|o| o == "ro");

    Some(MountStorageInfo {
        device,
        mount_point,
        fs_type,
        mount_options,
        total_bytes: space.total_bytes,
        free_bytes: space.free_bytes,
        avail_bytes: space.available_bytes,
        used_bytes: space.used_bytes(),
        reserved_bytes: space.reserved_bytes(),
        inodes_total,
        inodes_free,
        read_only,
    })
}

#[cfg(not(unix))]
pub fn inspect_mount_storage(path: &Path) -> Option<MountStorageInfo> {
    let space = disk_space_info_for_path(path)?;
    let mount_point = path
        .ancestors()
        .last()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.to_path_buf());
    let device = mount_point.display().to_string();
    Some(MountStorageInfo {
        device,
        mount_point,
        fs_type: "NTFS".to_owned(),
        mount_options: String::new(),
        total_bytes: space.total_bytes,
        free_bytes: space.free_bytes,
        avail_bytes: space.available_bytes,
        used_bytes: space.used_bytes(),
        reserved_bytes: space.reserved_bytes(),
        inodes_total: 0,
        inodes_free: 0,
        read_only: false,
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

#[cfg(unix)]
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

#[cfg(not(unix))]
fn resolve_uid_name(_uid: u32) -> String {
    std::env::var("USERNAME").unwrap_or_else(|_| "user".to_owned())
}

#[cfg(unix)]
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

#[cfg(not(unix))]
fn resolve_gid_name(_gid: u32) -> String {
    "Users".to_owned()
}

static UID_NAME_CACHE: LazyLock<Mutex<HashMap<u32, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static GID_NAME_CACHE: LazyLock<Mutex<HashMap<u32, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Resolves a numeric UID to a username using a process-wide lookup cache.
pub fn uid_to_name(uid: u32) -> String {
    if let Ok(cache) = UID_NAME_CACHE.lock()
        && let Some(name) = cache.get(&uid)
    {
        return name.clone();
    }
    let resolved = resolve_uid_name(uid);
    if let Ok(mut cache) = UID_NAME_CACHE.lock() {
        cache.insert(uid, resolved.clone());
    }
    resolved
}

/// Resolves a numeric GID to a group name using a process-wide lookup cache.
pub fn gid_to_name(gid: u32) -> String {
    if let Ok(cache) = GID_NAME_CACHE.lock()
        && let Some(name) = cache.get(&gid)
    {
        return name.clone();
    }
    let resolved = resolve_gid_name(gid);
    if let Ok(mut cache) = GID_NAME_CACHE.lock() {
        cache.insert(gid, resolved.clone());
    }
    resolved
}

/// Inspects detailed POSIX metadata and backing mount storage for `path` without following symlinks.
pub fn inspect_extended_file_info(path: &Path) -> Option<ExtendedFileInfo> {
    let meta = fs::symlink_metadata(path).ok()?;
    #[cfg(unix)]
    let (uid, gid, mode, nlink, inode, size_on_disk) = (
        meta.uid(),
        meta.gid(),
        meta.permissions().mode(),
        meta.nlink(),
        meta.ino(),
        meta.blocks().saturating_mul(512),
    );
    #[cfg(not(unix))]
    let (uid, gid, mode, nlink, inode, size_on_disk) = (
        0u32,
        0u32,
        if meta.permissions().readonly() { 0o444 } else { 0o644 },
        1u64,
        0u64,
        meta.len(),
    );
    let mount = inspect_mount_storage(path);
    let is_readonly = meta.permissions().readonly() || mount.as_ref().is_some_and(|m| m.read_only);
    Some(ExtendedFileInfo {
        owner: uid_to_name(uid),
        group: gid_to_name(gid),
        uid,
        gid,
        mode,
        nlink,
        inode,
        size_on_disk,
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
            if !is_gvfs_path(cand) && cand.is_dir() && seen.insert(cand.clone()) {
                results.push(cand.clone());
            }
        }
        return results;
    }

    let (parent_dir, name_prefix): (Option<PathBuf>, &str) =
        if expanded.ends_with('/') || expanded.ends_with('\\') {
            let dir_str = expanded.trim_end_matches(['/', '\\']);
            let p = if dir_str.is_empty() {
                PathBuf::from("/")
            } else if dir_str.len() == 2 && dir_str.as_bytes()[1] == b':' {
                PathBuf::from(format!("{dir_str}\\"))
            } else {
                PathBuf::from(dir_str)
            };
            (Some(p), "")
        } else if let Some(slash_idx) = expanded.rfind(['/', '\\']) {
            let raw_parent = &expanded[..slash_idx];
            let dir_str = raw_parent.trim_end_matches(['/', '\\']);
            let p = if dir_str.is_empty() {
                PathBuf::from("/")
            } else if dir_str.len() == 2 && dir_str.as_bytes()[1] == b':' {
                PathBuf::from(format!("{dir_str}\\"))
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
        && !is_gvfs_path(pdir)
        && pdir.is_dir()
        && let Ok(read_dir) = fs::read_dir(pdir)
    {
        let mut prefix_matches: Vec<(String, PathBuf)> = Vec::new();
        let mut substr_matches: Vec<(String, PathBuf)> = Vec::new();

        for entry in read_dir.take(MAX_SCAN_ENTRIES).flatten() {
            let path = entry.path();
            if is_gvfs_path(&path) {
                continue;
            }
            let is_dir = match entry.file_type() {
                Ok(ft) if ft.is_dir() => true,
                Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_dir()),
                _ => false,
            };
            if !is_dir {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && is_hidden_entry(&name, None) {
                continue;
            }
            #[cfg(windows)]
            if !include_hidden && is_hidden_entry(&name, entry.metadata().ok().as_ref()) {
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
            if seen.contains(cand)
                || !extra_seen.insert(cand.clone())
                || is_gvfs_path(cand)
                || !cand.is_dir()
            {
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
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path)
    }
    #[cfg(windows)]
    {
        if target.is_dir() {
            std::os::windows::fs::symlink_dir(target, link_path)
        } else {
            std::os::windows::fs::symlink_file(target, link_path)
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link_path);
        Err(io::Error::new(io::ErrorKind::Unsupported, "symlinks unsupported"))
    }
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
    pub show_recent_files_sidebar: bool,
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
    // Dolphin parity preferences
    pub confirm_dnd_action: bool,
    pub show_folders_panel: bool,
    pub show_col_ext: bool,
    pub show_col_owner: bool,
    pub show_col_group: bool,
    pub show_col_link_target: bool,
    pub show_col_created: bool,
    pub show_col_rating: bool,
    pub show_col_comment: bool,
    pub show_col_tags: bool,
    pub show_hidden_places: bool,
    pub per_folder_zoom: bool,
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
            show_recent_files_sidebar: false,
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
            double_click_empty_goes_up: false,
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
            confirm_dnd_action: true,
            show_folders_panel: false,
            show_col_ext: false,
            show_col_owner: false,
            show_col_group: false,
            show_col_link_target: false,
            show_col_created: false,
            show_col_rating: false,
            show_col_comment: false,
            show_col_tags: false,
            show_hidden_places: false,
            per_folder_zoom: true,
        }
    }
}

pub(crate) fn escape_prefs_value(s: &str) -> String {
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

pub(crate) fn unescape_prefs_value(s: &str) -> String {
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
        app_config_dir().map(|d| d.join("prefs.ini"))
    }

    pub fn folder_views_path() -> Option<PathBuf> {
        app_config_dir().map(|d| d.join("folder_views.ini"))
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
                "show_recent_files_sidebar" => {
                    prefs.show_recent_files_sidebar = raw_val == "true"
                }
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
                "confirm_dnd_action" => prefs.confirm_dnd_action = raw_val == "true",
                "show_folders_panel" => prefs.show_folders_panel = raw_val == "true",
                "show_col_ext" => prefs.show_col_ext = raw_val == "true",
                "show_col_owner" => prefs.show_col_owner = raw_val == "true",
                "show_col_group" => prefs.show_col_group = raw_val == "true",
                "show_col_link_target" => prefs.show_col_link_target = raw_val == "true",
                "show_col_created" => prefs.show_col_created = raw_val == "true",
                "show_col_rating" => prefs.show_col_rating = raw_val == "true",
                "show_col_comment" => prefs.show_col_comment = raw_val == "true",
                "show_col_tags" => prefs.show_col_tags = raw_val == "true",
                "show_hidden_places" => prefs.show_hidden_places = raw_val == "true",
                "per_folder_zoom" => prefs.per_folder_zoom = raw_val == "true",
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
            "theme={}\nshow_hidden={}\nshow_preview={}\nshow_sidebar={}\nview_mode={}\ngrid_mode={}\nzoom_percent={}\nthumb_size={:.0}\nsession_active_tab={}\nsplit_view={}\nsort_col={}\nsort_order={}\nsize_col_w={:.0}\nmod_col_w={:.0}\nperms_col_w={:.0}\nsidebar_width={:.0}\npreview_width={:.0}\ndisk_usage_mode={}\nshow_places_sidebar={}\nshow_tags_sidebar={}\nshow_smart_searches_sidebar={}\nshow_recent_sidebar={}\nshow_recent_files_sidebar={}\nshow_drives_sidebar={}\nshow_network_sidebar={}\nshow_trash_sidebar={}\nmax_recent_folders={}\nfont_scale={:.2}\nui_font={}\nmono_font={}\ncompact_toolbar={}\nrow_density={}\ngrid_label_lines={}\nshow_git_badges={}\nshow_drive_bars={}\nshow_video_badges={}\nsingle_click_open={}\nconfirm_trash={}\nconfirm_permanent_delete={}\nrestore_session_tabs={}\nremember_folder_views={}\nstartup_mode={}\nstartup_custom_dir={}\nenable_type_ahead={}\ninline_rename_enabled={}\ndestructive_dialog_focus_confirm={}\ndouble_click_empty_goes_up={}\nspring_loaded_folders={}\nauto_select_created={}\nshow_toast_notifications={}\nshow_selection_checkboxes={}\nsmooth_scrolling={}\ndirs_first={}\nnatural_sort={}\ncase_sensitive_sort={}\nsort_hidden_last={}\ngroup_by={}\nsize_format={}\ndate_format={}\nshow_col_type={}\nshow_col_size={}\nshow_col_modified={}\nshow_col_perms={}\nthumbs_enabled={}\nthumbs_images={}\nthumbs_videos={}\nthumbs_audio={}\nthumbs_pdfs={}\nthumbs_svgs={}\nfolder_previews={}\nmax_thumb_image_mb={}\nmax_text_preview_kb={}\ncustom_terminal={}\n",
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
            self.show_recent_files_sidebar,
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
        out.push_str(&format!(
            "confirm_dnd_action={}\nshow_folders_panel={}\nshow_col_ext={}\nshow_col_owner={}\nshow_col_group={}\nshow_col_link_target={}\nshow_col_created={}\nshow_col_rating={}\nshow_col_comment={}\nshow_col_tags={}\nshow_hidden_places={}\nper_folder_zoom={}\n",
            self.confirm_dnd_action,
            self.show_folders_panel,
            self.show_col_ext,
            self.show_col_owner,
            self.show_col_group,
            self.show_col_link_target,
            self.show_col_created,
            self.show_col_rating,
            self.show_col_comment,
            self.show_col_tags,
            self.show_hidden_places,
            self.per_folder_zoom,
        ));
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

/// Clears cached thumbnail files in `~/.cache/thumbnails/{normal,large}`,
/// `~/.cache/thumbnails/fail/nautix`, and `~/.cache/nautix/folder-thumbs`.
pub fn clear_thumbnail_cache() -> Result<usize, String> {
    let Some(cache_dir) = dirs::cache_dir() else {
        return Err("Cannot resolve cache directory".to_owned());
    };
    let mut removed = 0usize;
    for sub in [
        cache_dir.join("thumbnails").join("normal"),
        cache_dir.join("thumbnails").join("large"),
        cache_dir.join("thumbnails").join("fail").join(APP_CONFIG_DIR_NAME),
        cache_dir.join(APP_CONFIG_DIR_NAME).join("folder-thumbs"),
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

/// Rich per-folder view properties (Dolphin "Adjust View Display Style" semantics).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderViewProps {
    pub view_mode: Option<String>,
    pub sort_col: Option<String>,
    pub sort_order: Option<String>,
    pub show_hidden: Option<bool>,
    pub group_by: Option<String>,
    pub zoom_percent: Option<u16>,
    pub dirs_first: Option<bool>,
    pub sort_hidden_last: Option<bool>,
}

impl FolderViewProps {
    pub fn is_empty(&self) -> bool {
        self.view_mode.is_none()
            && self.sort_col.is_none()
            && self.sort_order.is_none()
            && self.show_hidden.is_none()
            && self.group_by.is_none()
            && self.zoom_percent.is_none()
            && self.dirs_first.is_none()
            && self.sort_hidden_last.is_none()
    }

    fn is_legacy_view_mode_only(&self) -> bool {
        self.view_mode.is_some()
            && self.sort_col.is_none()
            && self.sort_order.is_none()
            && self.show_hidden.is_none()
            && self.group_by.is_none()
            && self.zoom_percent.is_none()
            && self.dirs_first.is_none()
            && self.sort_hidden_last.is_none()
    }
}

fn parse_rich_folder_view_fields(spec: &str) -> FolderViewProps {
    let mut props = FolderViewProps::default();
    for pair in spec.split(';') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "view_mode" | "view" => {
                if matches!(val, "list" | "grid" | "compact") {
                    props.view_mode = Some(val.to_owned());
                }
            }
            "sort_col" | "sort" => {
                if !val.is_empty() && !val.contains(['\n', '\r', ';']) {
                    props.sort_col = Some(val.to_owned());
                }
            }
            "sort_order" | "order" => {
                if matches!(val, "asc" | "desc") {
                    props.sort_order = Some(val.to_owned());
                }
            }
            "show_hidden" | "hidden" => {
                if let Ok(b) = val.parse::<bool>() {
                    props.show_hidden = Some(b);
                }
            }
            "group_by" | "group" => {
                if matches!(val, "none" | "type" | "date" | "size") {
                    props.group_by = Some(val.to_owned());
                }
            }
            "zoom_percent" | "zoom" => {
                if let Ok(zp) = val.parse::<u16>() {
                    props.zoom_percent = Some(((zp.clamp(50, 200) + 5) / 10) * 10);
                }
            }
            "dirs_first" => {
                if let Ok(b) = val.parse::<bool>() {
                    props.dirs_first = Some(b);
                }
            }
            "sort_hidden_last" | "hidden_last" => {
                if let Ok(b) = val.parse::<bool>() {
                    props.sort_hidden_last = Some(b);
                }
            }
            _ => {}
        }
    }
    props
}

/// Loads rich per-folder view properties from `folder_views.ini`.
/// Backward-compatible with legacy `path=grid|list|compact` lines as well as rich `path=v2:k=v;...` lines.
pub fn load_folder_view_props(path: &Path) -> HashMap<PathBuf, FolderViewProps> {
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let mut map = HashMap::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some((raw_dir, spec)) = trimmed.rsplit_once("=v2:") {
            let dir_str = unescape_prefs_value(raw_dir);
            let props = parse_rich_folder_view_fields(spec);
            if !dir_str.is_empty() && !props.is_empty() {
                map.insert(PathBuf::from(dir_str), props);
            }
        } else if let Some((k, v)) = trimmed.rsplit_once('=') {
            let mode = v.trim();
            if !k.is_empty() && matches!(mode, "list" | "grid" | "compact") {
                map.insert(
                    PathBuf::from(k),
                    FolderViewProps {
                        view_mode: Some(mode.to_owned()),
                        ..FolderViewProps::default()
                    },
                );
            }
        }
    }
    map
}

/// Saves rich per-folder view properties to `folder_views.ini` atomically.
/// Keeps view-mode-only entries in legacy `path=mode` format when safe for full backward compatibility.
pub fn save_folder_view_props(
    path: &Path,
    map: &HashMap<PathBuf, FolderViewProps>,
) -> io::Result<()> {
    let mut entries: Vec<(&PathBuf, &FolderViewProps)> = map.iter().collect();
    entries.sort_by(|a, b| a.0.cmp(b.0));
    let mut out = String::new();
    for (dir, props) in entries {
        if props.is_empty() {
            continue;
        }
        let dir_str = dir.to_string_lossy();
        let needs_escape = dir_str.contains(['\\', '\n', '\r']) || dir_str.contains("=v2:");
        if !needs_escape
            && props.is_legacy_view_mode_only()
            && let Some(mode) = props.view_mode.as_deref()
            && matches!(mode, "list" | "grid" | "compact")
        {
            out.push_str(&dir_str);
            out.push('=');
            out.push_str(mode);
            out.push('\n');
            continue;
        }
        let mut parts: Vec<String> = Vec::new();
        if let Some(vm) = props.view_mode.as_deref()
            && matches!(vm, "list" | "grid" | "compact")
        {
            parts.push(format!("view_mode={vm}"));
        }
        if let Some(sc) = props.sort_col.as_deref()
            && !sc.is_empty()
            && !sc.contains(['\n', '\r', ';'])
        {
            parts.push(format!("sort_col={sc}"));
        }
        if let Some(so) = props.sort_order.as_deref()
            && matches!(so, "asc" | "desc")
        {
            parts.push(format!("sort_order={so}"));
        }
        if let Some(sh) = props.show_hidden {
            parts.push(format!("show_hidden={sh}"));
        }
        if let Some(gb) = props.group_by.as_deref()
            && matches!(gb, "none" | "type" | "date" | "size")
        {
            parts.push(format!("group_by={gb}"));
        }
        if let Some(zp) = props.zoom_percent {
            let clamped = ((zp.clamp(50, 200) + 5) / 10) * 10;
            parts.push(format!("zoom_percent={clamped}"));
        }
        if let Some(df) = props.dirs_first {
            parts.push(format!("dirs_first={df}"));
        }
        if let Some(shl) = props.sort_hidden_last {
            parts.push(format!("sort_hidden_last={shl}"));
        }
        if parts.is_empty() {
            continue;
        }
        out.push_str(&escape_prefs_value(&dir_str));
        out.push_str("=v2:");
        out.push_str(&parts.join(";"));
        out.push('\n');
    }
    atomic_write_file(path, out.as_bytes())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FolderSizeResult {
    pub generation: u64,
    pub path: PathBuf,
    pub apparent_bytes: u64,
    pub size_on_disk: u64,
    pub files: usize,
    pub dirs: usize,
    pub unreadable: usize,
    pub skipped_mounts: usize,
    pub in_progress: bool,
}

/// Background worker that calculates recursive folder sizes without blocking the UI.
/// Uses `Arc<AtomicU64>` generation cancellation checked inside `walk_folder_stats` so
/// navigation aborts mid-walk immediately, and streams interim + final updates.
pub struct FolderSizeWorker {
    repaint_ctx: egui::Context,
    res_tx: std::sync::mpsc::Sender<FolderSizeResult>,
    tx: std::sync::OnceLock<std::sync::mpsc::Sender<(u64, u64, Vec<PathBuf>)>>,
    rx: std::sync::mpsc::Receiver<FolderSizeResult>,
    cancel_token: Arc<AtomicU64>,
}

impl FolderSizeWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (res_tx, res_rx) = std::sync::mpsc::channel::<FolderSizeResult>();
        let cancel_token = Arc::new(AtomicU64::new(0));
        Self {
            repaint_ctx,
            res_tx,
            tx: std::sync::OnceLock::new(),
            rx: res_rx,
            cancel_token,
        }
    }

    fn ensure_tx(&self) -> &std::sync::mpsc::Sender<(u64, u64, Vec<PathBuf>)> {
        self.tx.get_or_init(|| {
            let (req_tx, req_rx) = std::sync::mpsc::channel::<(u64, u64, Vec<PathBuf>)>();
            let res_tx = self.res_tx.clone();
            let repaint_ctx = self.repaint_ctx.clone();
            let worker_token = Arc::clone(&self.cancel_token);

            std::thread::Builder::new()
                .name("nautix-du".to_owned())
                .spawn(move || {
                    let mut pending: Option<(u64, u64, Vec<PathBuf>)> = None;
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
                        let (generation, my_token, dirs) = latest;
                        for dir in dirs {
                            if worker_token.load(AtomicOrdering::Relaxed) != my_token {
                                break;
                            }
                            if let Ok(newer) = req_rx.try_recv() {
                                pending = Some(newer);
                                break;
                            }
                            if is_gvfs_path(&dir) {
                                continue;
                            }
                            let mut disconnected = false;
                            let opts = WalkFolderOptions {
                                same_filesystem: true,
                                max_entries: None,
                                progress_interval: Duration::from_millis(150),
                            };
                            let stats = walk_folder_stats_with_cancel(
                                &dir,
                                || worker_token.load(AtomicOrdering::Relaxed) != my_token,
                                opts,
                                |progress| {
                                    if progress.finished
                                        || worker_token.load(AtomicOrdering::Relaxed) != my_token
                                    {
                                        return;
                                    }
                                    let update = FolderSizeResult {
                                        generation,
                                        path: dir.clone(),
                                        apparent_bytes: progress.stats.apparent_bytes,
                                        size_on_disk: progress.stats.size_on_disk,
                                        files: progress.stats.files,
                                        dirs: progress.stats.dirs,
                                        unreadable: progress.stats.unreadable,
                                        skipped_mounts: progress.stats.skipped_mounts,
                                        in_progress: true,
                                    };
                                    if res_tx.send(update).is_err() {
                                        disconnected = true;
                                    } else {
                                        repaint_ctx.request_repaint();
                                    }
                                },
                            );
                            if disconnected {
                                return;
                            }
                            if worker_token.load(AtomicOrdering::Relaxed) != my_token
                                || stats.partial
                            {
                                break;
                            }
                            if res_tx
                                .send(FolderSizeResult {
                                    generation,
                                    path: dir,
                                    apparent_bytes: stats.apparent_bytes,
                                    size_on_disk: stats.size_on_disk,
                                    files: stats.files,
                                    dirs: stats.dirs,
                                    unreadable: stats.unreadable,
                                    skipped_mounts: stats.skipped_mounts,
                                    in_progress: false,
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
            req_tx
        })
    }

    /// Cancels any currently running folder walk immediately (within <=1,024 entries).
    pub fn cancel(&self) {
        self.cancel_token.fetch_add(1, AtomicOrdering::Relaxed);
    }

    pub fn request(&self, generation: u64, dirs: Vec<PathBuf>) {
        let token = self.cancel_token.fetch_add(1, AtomicOrdering::Relaxed) + 1;
        let local_dirs: Vec<PathBuf> = dirs.into_iter().filter(|d| !is_gvfs_path(d)).collect();
        if !local_dirs.is_empty() {
            let _ = self.ensure_tx().send((generation, token, local_dirs));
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

impl Drop for FolderSizeWorker {
    fn drop(&mut self) {
        self.cancel();
    }
}

/// Encodes local file paths as RFC 2483 `text/uri-list` (`file:///...` lines).
pub fn encode_uri_list(paths: &[PathBuf]) -> String {
    let mut out = String::new();
    for p in paths {
        out.push_str("file://");
        #[cfg(unix)]
        let raw_bytes: std::borrow::Cow<'_, [u8]> = {
            use std::os::unix::ffi::OsStrExt;
            std::borrow::Cow::Borrowed(p.as_os_str().as_bytes())
        };
        #[cfg(not(unix))]
        let raw_bytes: std::borrow::Cow<'_, [u8]> = {
            let clean = strip_windows_verbatim_path(p.clone());
            let s = clean.to_string_lossy().replace('\\', "/");
            if s.starts_with('/') {
                std::borrow::Cow::Owned(s.into_bytes())
            } else {
                std::borrow::Cow::Owned(format!("/{s}").into_bytes())
            }
        };
        for &b in raw_bytes.as_ref() {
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
        #[cfg(unix)]
        let path = {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;
            PathBuf::from(OsString::from_vec(decoded))
        };
        #[cfg(not(unix))]
        let path = {
            let Ok(s) = String::from_utf8(decoded) else {
                continue;
            };
            let trimmed = if s.len() >= 3
                && s.as_bytes()[0] == b'/'
                && s.as_bytes()[1].is_ascii_alphabetic()
                && s.as_bytes()[2] == b':'
            {
                &s[1..]
            } else {
                s.as_str()
            };
            PathBuf::from(trimmed)
        };
        if path.symlink_metadata().is_ok() && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

#[cfg(not(windows))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ClipboardBackend {
    WlClipboard,
    Xclip,
    Xsel,
}

#[cfg(not(windows))]
fn has_nonempty_env(var: &str) -> bool {
    std::env::var_os(var).is_some_and(|v| !v.is_empty())
}

#[cfg(not(windows))]
fn clipboard_backend_order(has_wayland: bool, has_x11: bool) -> Vec<ClipboardBackend> {
    let mut order = Vec::with_capacity(3);
    if has_wayland {
        order.push(ClipboardBackend::WlClipboard);
    }
    if has_x11 {
        order.push(ClipboardBackend::Xclip);
        order.push(ClipboardBackend::Xsel);
    }
    order
}

#[cfg(windows)]
#[repr(C)]
#[derive(Clone, Copy)]
struct WinDropFiles {
    p_files: u32,
    pt_x: i32,
    pt_y: i32,
    f_nc: i32,
    f_wide: i32,
}

#[cfg(windows)]
fn write_win32_clipboard_files(paths: &[PathBuf]) {
    use std::os::windows::ffi::OsStrExt;
    const CF_HDROP: u32 = 15;
    const GHND: u32 = 0x0042; // GMEM_MOVEABLE | GMEM_ZEROINIT
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn EmptyClipboard() -> i32;
        fn SetClipboardData(u_format: u32, h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalAlloc(u_flags: u32, dw_bytes: usize) -> *mut std::ffi::c_void;
        fn GlobalFree(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalLock(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalUnlock(h_mem: *mut std::ffi::c_void) -> i32;
    }

    let mut utf16: Vec<u16> = Vec::new();
    for p in paths {
        let clean = strip_windows_verbatim_path(p.clone());
        utf16.extend(clean.as_os_str().encode_wide());
        utf16.push(0);
    }
    utf16.push(0);

    let header_size = std::mem::size_of::<WinDropFiles>();
    let Some(list_bytes) = utf16.len().checked_mul(std::mem::size_of::<u16>()) else {
        return;
    };
    let Some(total_bytes) = header_size.checked_add(list_bytes) else {
        return;
    };

    // SAFETY: allocates a `DROPFILES` header (20 bytes) followed by double-NUL-terminated UTF-16
    // paths and transfers ownership to the clipboard only when `SetClipboardData` succeeds.
    unsafe {
        let hmem = GlobalAlloc(GHND, total_bytes);
        if hmem.is_null() {
            return;
        }
        let ptr = GlobalLock(hmem) as *mut u8;
        if ptr.is_null() {
            let _ = GlobalFree(hmem);
            return;
        }
        let header = WinDropFiles {
            p_files: header_size as u32,
            pt_x: 0,
            pt_y: 0,
            f_nc: 0,
            f_wide: 1,
        };
        std::ptr::write_unaligned(ptr.cast::<WinDropFiles>(), header);
        std::ptr::copy_nonoverlapping(
            utf16.as_ptr(),
            ptr.add(header_size).cast::<u16>(),
            utf16.len(),
        );
        let _ = GlobalUnlock(hmem);

        let mut opened = false;
        for _ in 0..3 {
            if OpenClipboard(std::ptr::null_mut()) != 0 {
                opened = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        if !opened {
            let _ = GlobalFree(hmem);
            return;
        }
        if EmptyClipboard() == 0 || SetClipboardData(CF_HDROP, hmem).is_null() {
            let _ = GlobalFree(hmem);
        }
        let _ = CloseClipboard();
    }
}

/// Writes copied file paths to the OS clipboard (`CF_HDROP` on Windows, `text/uri-list` via
/// `wl-copy` / `xclip` / `xsel` on Linux) on a detached background thread.
pub fn write_os_file_clipboard(paths: Vec<PathBuf>) {
    if paths.is_empty() {
        return;
    }
    #[cfg(windows)]
    {
        std::thread::spawn(move || {
            write_win32_clipboard_files(&paths);
        });
        return;
    }
    #[cfg(not(windows))]
    {
    let payload = encode_uri_list(&paths);
    let backends = clipboard_backend_order(
        has_nonempty_env("WAYLAND_DISPLAY"),
        has_nonempty_env("DISPLAY"),
    );
    if backends.is_empty() {
        return;
    }
    std::thread::spawn(move || {
        use std::io::Write;
        use std::process::{Command, Stdio};

        for backend in backends {
            let mut cmd = match backend {
                ClipboardBackend::WlClipboard => {
                    let mut c = Command::new("wl-copy");
                    c.args(["--type", "text/uri-list"]);
                    c
                }
                ClipboardBackend::Xclip => {
                    let mut c = Command::new("xclip");
                    c.args(["-selection", "clipboard", "-t", "text/uri-list"]);
                    c
                }
                ClipboardBackend::Xsel => {
                    let mut c = Command::new("xsel");
                    c.args(["--clipboard", "--input"]);
                    c
                }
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
                if child.wait().is_ok_and(|s| s.success()) {
                    return;
                }
            }
        }
    });
    }
}

#[cfg(not(windows))]
const CLIPBOARD_READ_TIMEOUT: Duration = Duration::from_millis(750);
#[cfg(not(windows))]
const CLIPBOARD_PAYLOAD_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(not(windows))]
const MAX_CLIPBOARD_URI_BYTES: usize = 2 * 1024 * 1024;
#[cfg(not(windows))]
const MAX_CLIPBOARD_TARGETS_BYTES: usize = 64 * 1024;
const MAX_CLIPBOARD_PAYLOAD_BYTES: usize = 20 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardPayload {
    Files(Vec<PathBuf>),
    ImagePng(Vec<u8>),
    Text(String),
}

#[cfg(not(windows))]
#[derive(Clone, Debug, PartialEq, Eq)]
enum ClipboardMimeChoice {
    UriList(String),
    ImagePng(String),
    ImageOther(String),
    Text(String),
}

#[cfg(not(windows))]
fn choose_clipboard_mime_order(targets_output: &str) -> Vec<ClipboardMimeChoice> {
    let targets: Vec<String> = targets_output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect();
    let find_exact = |want: &str| {
        targets
            .iter()
            .find(|t| t.eq_ignore_ascii_case(want))
            .cloned()
    };

    let mut choices = Vec::new();
    if let Some(m) = find_exact("text/uri-list") {
        choices.push(ClipboardMimeChoice::UriList(m));
    }
    if let Some(m) = find_exact("image/png") {
        choices.push(ClipboardMimeChoice::ImagePng(m));
    } else {
        for cand in ["image/jpeg", "image/webp", "image/bmp"] {
            if let Some(m) = find_exact(cand) {
                choices.push(ClipboardMimeChoice::ImageOther(m));
                break;
            }
        }
    }
    for cand in ["text/plain;charset=utf-8", "UTF8_STRING", "text/plain", "STRING"] {
        if let Some(m) = find_exact(cand) {
            choices.push(ClipboardMimeChoice::Text(m));
            break;
        }
    }
    choices
}

#[cfg(not(windows))]
fn read_os_clipboard_payload_with(
    list_targets: impl FnOnce() -> Option<Vec<u8>>,
    mut read_mime: impl FnMut(&str, usize) -> Option<Vec<u8>>,
) -> Option<ClipboardPayload> {
    let raw_targets = list_targets()?;
    let targets_str = String::from_utf8_lossy(&raw_targets);
    for choice in choose_clipboard_mime_order(&targets_str) {
        match choice {
            ClipboardMimeChoice::UriList(mime) => {
                if let Some(bytes) = read_mime(&mime, MAX_CLIPBOARD_URI_BYTES) {
                    let paths = parse_uri_list_paths(&String::from_utf8_lossy(&bytes));
                    if !paths.is_empty() {
                        return Some(ClipboardPayload::Files(paths));
                    }
                }
            }
            ClipboardMimeChoice::ImagePng(mime) => {
                if let Some(bytes) = read_mime(&mime, MAX_CLIPBOARD_PAYLOAD_BYTES)
                    && !bytes.is_empty()
                {
                    return Some(ClipboardPayload::ImagePng(bytes));
                }
            }
            ClipboardMimeChoice::ImageOther(mime) => {
                if let Some(bytes) = read_mime(&mime, MAX_CLIPBOARD_PAYLOAD_BYTES)
                    && !bytes.is_empty()
                {
                    let mut limits = image::Limits::default();
                    limits.max_image_width = Some(16_384);
                    limits.max_image_height = Some(16_384);
                    limits.max_alloc = Some(128 * 1024 * 1024);
                    if let Ok(mut reader) =
                        image::ImageReader::new(std::io::Cursor::new(&bytes)).with_guessed_format()
                    {
                        reader.limits(limits);
                        if let Ok(img) = reader.decode() {
                            let mut png_out = Vec::new();
                            let mut cursor = std::io::Cursor::new(&mut png_out);
                            if img.write_to(&mut cursor, image::ImageFormat::Png).is_ok()
                                && !png_out.is_empty()
                                && png_out.len() <= MAX_CLIPBOARD_PAYLOAD_BYTES
                            {
                                return Some(ClipboardPayload::ImagePng(png_out));
                            }
                        }
                    }
                }
            }
            ClipboardMimeChoice::Text(mime) => {
                if let Some(bytes) = read_mime(&mime, MAX_CLIPBOARD_PAYLOAD_BYTES)
                    && !bytes.is_empty()
                {
                    let text = String::from_utf8_lossy(&bytes).into_owned();
                    if !text.is_empty() {
                        return Some(ClipboardPayload::Text(text));
                    }
                }
            }
        }
    }
    None
}

#[cfg(not(windows))]
fn decode_xsel_clipboard_bytes(bytes: &[u8]) -> Option<ClipboardPayload> {
    if bytes.is_empty() {
        return None;
    }
    let text = String::from_utf8_lossy(bytes);
    let paths = parse_uri_list_paths(&text);
    if !paths.is_empty() {
        return Some(ClipboardPayload::Files(paths));
    }
    if text.is_empty() {
        None
    } else {
        Some(ClipboardPayload::Text(text.into_owned()))
    }
}

/// Fast native Win32 clipboard text reader (`CF_UNICODETEXT`) used by `raw_input_hook`
/// when `clipboard_shortcuts` is disabled on Windows so `TextEdit` `Ctrl+V` stays instant
/// while file-pane `Ctrl+V` (for `CF_HDROP` files) and `Shift+Delete` are never swallowed.
#[cfg(windows)]
pub(crate) fn read_win32_clipboard_text() -> Option<String> {
    const CF_UNICODETEXT: u32 = 13;
    const MAX_U16S: usize = 8 * 1024 * 1024;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut std::ffi::c_void;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalUnlock(h_mem: *mut std::ffi::c_void) -> i32;
        fn GlobalSize(h_mem: *mut std::ffi::c_void) -> usize;
    }
    // SAFETY: Standard Win32 clipboard access paired with `CloseClipboard`/`GlobalUnlock`,
    // bounded by `GlobalSize(handle)` and `MAX_U16S`.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(CF_UNICODETEXT);
            if handle.is_null() {
                return None;
            }
            let max_len = (GlobalSize(handle) / 2).min(MAX_U16S);
            if max_len == 0 {
                return None;
            }
            let ptr = GlobalLock(handle) as *const u16;
            if ptr.is_null() {
                return None;
            }
            let slice = std::slice::from_raw_parts(ptr, max_len);
            let nul_pos = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
            let text = String::from_utf16_lossy(&slice[..nul_pos]).replace("\r\n", "\n");
            let _ = GlobalUnlock(handle);
            Some(text)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(windows)]
fn read_win32_clipboard_files() -> Option<Vec<PathBuf>> {
    use std::os::windows::ffi::OsStringExt;
    const CF_HDROP: u32 = 15;
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut std::ffi::c_void;
    }
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn DragQueryFileW(
            h_drop: *mut std::ffi::c_void,
            i_file: u32,
            lpsz_file: *mut u16,
            cch: u32,
        ) -> u32;
    }
    // SAFETY: reads clipboard-owned `HDROP` via `DragQueryFileW` without calling `DragFinish`.
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let result = (|| {
            let hdrop = GetClipboardData(CF_HDROP);
            if hdrop.is_null() {
                return None;
            }
            let count = DragQueryFileW(hdrop, u32::MAX, std::ptr::null_mut(), 0).min(100_000);
            if count == 0 {
                return None;
            }
            let mut paths = Vec::new();
            for i in 0..count {
                let len = DragQueryFileW(hdrop, i, std::ptr::null_mut(), 0);
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; (len as usize).saturating_add(1)];
                let copied = DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32);
                if copied == 0 {
                    continue;
                }
                let path = PathBuf::from(std::ffi::OsString::from_wide(&buf[..copied as usize]));
                if path.symlink_metadata().is_ok() {
                    paths.push(strip_windows_verbatim_path(path));
                }
            }
            (!paths.is_empty()).then_some(paths)
        })();
        let _ = CloseClipboard();
        result
    }
}

#[cfg(windows)]
fn read_win32_clipboard_png() -> Option<Vec<u8>> {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn OpenClipboard(hwnd_new_owner: *mut std::ffi::c_void) -> i32;
        fn CloseClipboard() -> i32;
        fn GetClipboardData(u_format: u32) -> *mut std::ffi::c_void;
        fn RegisterClipboardFormatW(lpsz_format: *const u16) -> u32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GlobalLock(h_mem: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
        fn GlobalUnlock(h_mem: *mut std::ffi::c_void) -> i32;
        fn GlobalSize(h_mem: *mut std::ffi::c_void) -> usize;
    }
    let fmt_name: [u16; 4] = [b'P' as u16, b'N' as u16, b'G' as u16, 0];
    // SAFETY: reads registered `"PNG"` clipboard format bounded by `MAX_CLIPBOARD_PAYLOAD_BYTES`.
    unsafe {
        let png_fmt = RegisterClipboardFormatW(fmt_name.as_ptr());
        if png_fmt == 0 || OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let result = (|| {
            let handle = GetClipboardData(png_fmt);
            if handle.is_null() {
                return None;
            }
            let size = GlobalSize(handle);
            if size == 0 || size > MAX_CLIPBOARD_PAYLOAD_BYTES {
                return None;
            }
            let ptr = GlobalLock(handle) as *const u8;
            if ptr.is_null() {
                return None;
            }
            let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
            let _ = GlobalUnlock(handle);
            Some(bytes)
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Reads the OS clipboard (`Files`, `ImagePng`, or `Text`) via native Win32 APIs on Windows
/// (`CF_HDROP`, registered `"PNG"`, `CF_UNICODETEXT`), or `wl-paste` / `xclip` / `xsel` on Linux.
pub fn read_os_clipboard_payload() -> Option<ClipboardPayload> {
    #[cfg(windows)]
    {
        if let Some(paths) = read_win32_clipboard_files() {
            return Some(ClipboardPayload::Files(paths));
        }
        if let Some(png) = read_win32_clipboard_png() {
            return Some(ClipboardPayload::ImagePng(png));
        }
        if let Some(text) = read_win32_clipboard_text()
            && !text.is_empty()
        {
            return Some(ClipboardPayload::Text(text));
        }
        return None;
    }
    #[cfg(not(windows))]
    {
    let backends = clipboard_backend_order(
        has_nonempty_env("WAYLAND_DISPLAY"),
        has_nonempty_env("DISPLAY"),
    );
    for backend in backends {
        let payload = match backend {
            ClipboardBackend::WlClipboard => read_os_clipboard_payload_with(
                || {
                    let mut c = Command::new("wl-paste");
                    c.arg("--list-types");
                    run_command_output_with_timeout(
                        &mut c,
                        CLIPBOARD_READ_TIMEOUT,
                        MAX_CLIPBOARD_TARGETS_BYTES,
                    )
                },
                |mime, max_bytes| {
                    let mut c = Command::new("wl-paste");
                    c.args(["--no-newline", "--type", mime]);
                    run_command_output_with_timeout(&mut c, CLIPBOARD_PAYLOAD_TIMEOUT, max_bytes)
                },
            ),
            ClipboardBackend::Xclip => read_os_clipboard_payload_with(
                || {
                    let mut c = Command::new("xclip");
                    c.args(["-o", "-selection", "clipboard", "-t", "TARGETS"]);
                    run_command_output_with_timeout(
                        &mut c,
                        CLIPBOARD_READ_TIMEOUT,
                        MAX_CLIPBOARD_TARGETS_BYTES,
                    )
                },
                |mime, max_bytes| {
                    let mut c = Command::new("xclip");
                    c.args(["-o", "-selection", "clipboard", "-t", mime]);
                    run_command_output_with_timeout(&mut c, CLIPBOARD_PAYLOAD_TIMEOUT, max_bytes)
                },
            ),
            ClipboardBackend::Xsel => {
                let mut c = Command::new("xsel");
                c.args(["--clipboard", "--output"]);
                run_command_output_with_timeout(
                    &mut c,
                    CLIPBOARD_PAYLOAD_TIMEOUT,
                    MAX_CLIPBOARD_PAYLOAD_BYTES,
                )
                .and_then(|bytes| decode_xsel_clipboard_bytes(&bytes))
            }
        };
        if payload.is_some() {
            return payload;
        }
    }
    None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn read_os_file_clipboard_from_cmd(cmd: &mut Command, timeout: Duration) -> Vec<PathBuf> {
        let Some(stdout) = run_command_output_with_timeout(cmd, timeout, MAX_CLIPBOARD_URI_BYTES)
        else {
            return Vec::new();
        };
        parse_uri_list_paths(&String::from_utf8_lossy(&stdout))
    }

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn make_temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = TEST_COUNTER.fetch_add(1, AtomicOrdering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("nautix-test-{label}-{nanos}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn formats_sizes_and_permissions() {
        assert_eq!(format_size_with_format(512, false), "512 B");
        assert_eq!(format_size_with_format(1024, false), "1.0 KiB");
        assert_eq!(format_size_with_format(1024 * 1024 * 3 / 2, false), "1.5 MiB");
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

        let visible = read_directory_with_options(
            &dir,
            false,
            "",
            SortColumn::Name,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
        assert_eq!(visible.len(), 2);
        // Folder must come before file even though 'b' > 'a'.
        assert_eq!(visible[0].name, "beta_dir");
        assert_eq!(visible[1].name, "alpha.txt");

        let with_hidden = read_directory_with_options(
            &dir,
            true,
            "",
            SortColumn::Name,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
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

        let stats = walk_folder_stats(
            &dir,
            &AtomicBool::new(false),
            WalkFolderOptions {
                max_entries: Some(1000),
                ..WalkFolderOptions::default()
            },
            |_| {},
        );
        assert_eq!(stats.dirs, 1);
        assert_eq!(stats.files, 3);
        assert!(stats.apparent_bytes >= 5);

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
        assert!(crate::archives::is_extractable_archive(&archive));
        let extracted = crate::archives::extract_archive_with_mode(
            &archive,
            crate::archives::ExtractMode::IntoDir(dir.join("extracted_script")),
        )
        .unwrap();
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
        fv.insert(
            dir.clone(),
            FolderViewProps {
                view_mode: Some("grid".to_owned()),
                ..FolderViewProps::default()
            },
        );
        fv.insert(
            sub.clone(),
            FolderViewProps {
                view_mode: Some("compact".to_owned()),
                ..FolderViewProps::default()
            },
        );
        save_folder_view_props(&fv_file, &fv).unwrap();
        let fv_loaded = load_folder_view_props(&fv_file);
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
            crate::checksum::sha256_bytes(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            crate::checksum::sha256_bytes(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        let dir = make_temp_dir("extras");
        let f = dir.join("sample.txt");
        fs::write(&f, b"abc").unwrap();
        assert_eq!(
            crate::checksum::sha256_file_with_cancel(&f, &AtomicBool::new(false)).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // Disk space
        let ds = disk_space_for_path(&dir).expect("statvfs should succeed on temp dir");
        assert!(ds.total_bytes > 0);
        let dsi = disk_space_info_for_path(&dir).expect("statvfs info should succeed on temp dir");
        assert!(dsi.used_ratio_df() >= 0.0 && dsi.used_ratio_df() <= 1.0);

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
        let entries = read_directory_with_options(
            &dir,
            false,
            "",
            SortColumn::Type,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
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
        let visible = read_directory_with_options(
            &dir,
            false,
            "",
            SortColumn::Name,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
        assert_eq!(visible.len(), 1952);
        assert!(visible[0].is_dir && visible[1].is_dir);
        assert!(!visible[2].is_dir);

        // Read with hidden enabled (1952 + 48 = 2000)
        let all = read_directory_with_options(
            &dir,
            true,
            "",
            SortColumn::Name,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
        assert_eq!(all.len(), 2000);

        // Filter for videos
        let videos = read_directory_with_options(
            &dir,
            false,
            ".mp4",
            SortColumn::Size,
            SortOrder::Desc,
            SortOptions::default(),
        )
        .unwrap();
        assert_eq!(videos.len(), 390);
        for w in videos.windows(2) {
            assert!(w[0].size >= w[1].size);
        }

        // Recursive search across 2,000+ entries
        let hits = search_recursive(&dir, "needle_match", false, 100);
        assert_eq!(hits.len(), 2);

        // Folder stats across 2,000+ entries
        let stats = walk_folder_stats(
            &dir,
            &AtomicBool::new(false),
            WalkFolderOptions {
                max_entries: Some(5000),
                ..WalkFolderOptions::default()
            },
            |_| {},
        );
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
        let extracted = crate::archives::extract_archive_with_mode(
            &tar_path,
            crate::archives::ExtractMode::AutodetectSubfolder,
        )
        .unwrap();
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
        map.insert(
            dir.clone(),
            FolderViewProps {
                view_mode: Some("grid".to_owned()),
                ..FolderViewProps::default()
            },
        );
        assert!(save_folder_view_props(&fv_as_dir, &map).is_err());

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
        assert_eq!(info.used_bytes, info.total_bytes.saturating_sub(info.free_bytes));
        assert_eq!(
            info.reserved_bytes,
            info.free_bytes.saturating_sub(info.avail_bytes)
        );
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
        let walk_once = |p: &Path| {
            walk_folder_stats(
                p,
                &AtomicBool::new(false),
                WalkFolderOptions {
                    max_entries: Some(10_000),
                    ..WalkFolderOptions::default()
                },
                |_| {},
            )
        };
        assert_eq!(
            walk_once(Path::new("/run/user/1000/gvfs/mtp:host=phone/DCIM")),
            FolderStats::default()
        );

        let local_dir = make_temp_dir("du-local");
        fs::write(local_dir.join("a.bin"), vec![1u8; 128]).unwrap();

        // If XDG_RUNTIME_DIR is a writable isolated temp dir, create a real file under
        // $XDG_RUNTIME_DIR/gvfs/... and verify both walk_folder_stats and FolderSizeWorker skip it.
        let mut gvfs_cleanup: Option<PathBuf> = None;
        let gvfs_dir = if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let candidate = rt
                .join("gvfs")
                .join(format!("nautix-du-gvfs-{}", std::process::id()));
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
        assert_eq!(walk_once(&gvfs_dir), FolderStats::default());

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
        assert_eq!(results[0].apparent_bytes, 128);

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

    #[test]
    fn walk_folder_stats_dedups_hardlinks_tracks_size_on_disk_and_cancels() {
        let dir = make_temp_dir("walk-du");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();

        let f1 = dir.join("file1.bin");
        fs::write(&f1, vec![0x42u8; 8192]).unwrap();
        let hardlink = sub.join("file1_hardlink.bin");
        fs::hard_link(&f1, &hardlink).unwrap();

        let f2 = sub.join("file2.bin");
        fs::write(&f2, vec![0x11u8; 1024]).unwrap();

        let sym = dir.join("link.bin");
        create_symlink(&f1, &sym).unwrap();

        let stats = walk_folder_stats(
            &dir,
            &AtomicBool::new(false),
            WalkFolderOptions::default(),
            |_| {},
        );
        assert_eq!(stats.dirs, 1);
        assert_eq!(stats.files, 3); // file1, hardlink, file2
        assert_eq!(stats.symlinks, 1);
        // Hardlink must be deduplicated: 8192 + 1024 = 9216, NOT 8192*2 + 1024!
        assert_eq!(stats.apparent_bytes, 8192 + 1024);
        assert!(stats.size_on_disk > 0);
        assert!(!stats.partial);

        // Pre-cancelled walk aborts immediately and marks partial = true.
        let cancelled = AtomicBool::new(true);
        let partial_stats =
            walk_folder_stats(&dir, &cancelled, WalkFolderOptions::default(), |_| {});
        assert!(partial_stats.partial);
        assert_eq!(partial_stats.apparent_bytes, 0);

        // Virtual root directories must be skipped.
        assert!(is_virtual_root_dir(Path::new("/proc")));
        assert!(is_virtual_root_dir(Path::new("/sys")));
        assert!(is_virtual_root_dir(Path::new("/dev")));
        assert!(!is_virtual_root_dir(Path::new("/home")));

        // FolderStatsJob streams final result cleanly.
        let mut job = FolderStatsJob::spawn(dir.clone(), true, egui::Context::default());
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut done_stats = None;
        while Instant::now() < deadline {
            if let Some(p) = job.poll()
                && p.finished
            {
                done_stats = Some(p.stats.clone());
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let done_stats = done_stats.expect("FolderStatsJob should finish");
        assert_eq!(done_stats.apparent_bytes, 8192 + 1024);
        assert_eq!(done_stats.size_on_disk, stats.size_on_disk);

        // FolderSizeWorker emits apparent_bytes + size_on_disk and honors generation cancel.
        let worker = FolderSizeWorker::spawn(egui::Context::default());
        worker.request(1, vec![dir.clone()]);
        worker.request(2, vec![sub.clone()]);
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut gen2_final = None;
        while Instant::now() < deadline {
            for res in worker.drain() {
                if res.generation == 2 && !res.in_progress {
                    gen2_final = Some(res);
                }
            }
            if gen2_final.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let gen2 = gen2_final.expect("gen 2 FolderSizeUpdate should finish");
        assert_eq!(gen2.path, sub);
        assert_eq!(gen2.apparent_bytes, 8192 + 1024);
        assert!(gen2.size_on_disk > 0);
        assert!(!gen2.in_progress);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_space_info_excludes_root_reserved_blocks_from_used() {
        // 1000 total blocks, 300 free (f_bfree), 250 user-available (f_bavail), 4096 B block size.
        let info = DiskSpaceInfo::from_statvfs_raw(1000, 300, 250, 4096);
        assert_eq!(info.total_bytes, 4_096_000);
        assert_eq!(info.free_bytes, 1_228_800);
        assert_eq!(info.available_bytes, 1_024_000);
        // Used must be total - free (700 blocks), NOT total - avail (750 blocks)!
        assert_eq!(info.used_bytes(), 700 * 4096);
        assert_eq!(info.reserved_bytes(), 50 * 4096);
        assert!((info.used_ratio_df() - (700.0 / 950.0)).abs() < 1e-5);

        let dir = make_temp_dir("disk-space-info");
        let live = disk_space_info_for_path(&dir).expect("statvfs should succeed");
        assert!(live.total_bytes > 0);
        assert_eq!(
            live.used_bytes(),
            live.total_bytes.saturating_sub(live.free_bytes)
        );
        assert_eq!(
            live.reserved_bytes(),
            live.free_bytes.saturating_sub(live.available_bytes)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_size_promotes_rounding_boundary() {
        // 1023.96 KiB -> 1.0 MiB (never "1024.0 KiB")
        assert_eq!(format_size_with_format(1_048_535, false), "1.0 MiB");
        // 1023.94 KiB -> 1023.9 KiB
        assert_eq!(format_size_with_format(1_048_514, false), "1023.9 KiB");
        // 999.96 KB decimal -> 1.0 MB (never "1000.0 KB")
        assert_eq!(format_size_with_format(999_960, true), "1.0 MB");
        // ~1023.96 MiB -> 1.0 GiB
        assert_eq!(format_size_with_format(1_073_700_000, false), "1.0 GiB");
        assert_eq!(format_size_with_format(1000, true), "1.0 KB");
        assert_eq!(format_size_with_format(1024, false), "1.0 KiB");
    }

    #[test]
    fn copy_recursive_and_exdev_move_refuse_overwrite_and_preserve_mtime() {
        let dir = make_temp_dir("p04-exdev-mtime");
        let src_file = dir.join("orig.txt");
        fs::write(&src_file, b"original-payload").unwrap();
        let past = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        set_path_mtime(&src_file, past).unwrap();

        let src_dir = dir.join("src_dir");
        fs::create_dir(&src_dir).unwrap();
        fs::write(src_dir.join("inner.txt"), b"inner").unwrap();
        set_path_mtime(&src_dir, past).unwrap();

        // 1. copy_recursive preserves mtime on both files and directories.
        let dst_file = dir.join("copied.txt");
        copy_recursive(&src_file, &dst_file).unwrap();
        assert_eq!(
            fs::metadata(&dst_file)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_600_000_000
        );

        let dst_dir = dir.join("copied_dir");
        copy_recursive(&src_dir, &dst_dir).unwrap();
        assert_eq!(
            fs::metadata(&dst_dir)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_600_000_000
        );

        // 2. copy_recursive refuses to overwrite existing file, non-empty dir, or symlink target.
        let existing = dir.join("existing.txt");
        fs::write(&existing, b"keep-me").unwrap();
        assert_eq!(
            copy_recursive(&src_file, &existing).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");

        let sym_target = dir.join("sym_target.txt");
        fs::write(&sym_target, b"do-not-clobber").unwrap();
        let dst_sym = dir.join("dst_sym.txt");
        create_symlink(&sym_target, &dst_sym).unwrap();
        assert_eq!(
            copy_recursive(&src_file, &dst_sym).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&sym_target).unwrap(), b"do-not-clobber");

        assert_eq!(
            copy_recursive(&src_dir, &dst_dir).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );

        // 3. Simulated EXDEV move_item refuses overwrite on existing file & existing dir.
        let exdev_err = move_item_with_rename(&src_file, &existing, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        })
        .unwrap_err();
        assert_eq!(exdev_err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&existing).unwrap(), b"keep-me");
        assert!(src_file.exists());

        let exdev_dir_err = move_item_with_rename(&src_dir, &dst_dir, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        })
        .unwrap_err();
        assert_eq!(exdev_dir_err.kind(), io::ErrorKind::AlreadyExists);
        assert!(src_dir.exists());

        // 4. Simulated EXDEV move_item on a read-only (0o555) directory succeeds and removes source.
        if unsafe { libc::geteuid() } != 0 {
            let ro_src = dir.join("ro_dir");
            fs::create_dir(&ro_src).unwrap();
            fs::write(ro_src.join("data.txt"), b"ro-data").unwrap();
            fs::set_permissions(&ro_src, fs::Permissions::from_mode(0o555)).unwrap();
            let ro_dst = dir.join("ro_moved");
            move_item_with_rename(&ro_src, &ro_dst, |_, _| {
                Err(io::Error::from_raw_os_error(libc::EXDEV))
            })
            .expect("EXDEV move should remove 0o555 source dir after chmod +w");
            assert!(!ro_src.exists());
            assert_eq!(fs::read(ro_dst.join("data.txt")).unwrap(), b"ro-data");
            make_dir_tree_writable(&ro_dst);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_entry_name_and_unicode_natural_sort_and_terminal_argv() {
        assert!(validate_entry_name("").is_err());
        assert!(validate_entry_name("   ").is_err());
        assert!(validate_entry_name(".").is_err());
        assert!(validate_entry_name("..").is_err());
        assert!(validate_entry_name("foo/bar").is_err());
        assert!(validate_entry_name("/tmp/x").is_err());
        assert!(validate_entry_name("../escape").is_err());
        assert!(validate_entry_name("bad\0name").is_err());
        assert!(validate_entry_name(&"a".repeat(256)).is_err());

        assert!(validate_entry_name("report.txt").is_ok());
        assert!(validate_entry_name(".hidden").is_ok());
        assert!(validate_entry_name("..dots").is_ok());
        assert!(validate_entry_name(&"a".repeat(255)).is_ok());
        assert!(validate_entry_name("café 日本語.md").is_ok());

        // Unicode natural case-insensitive sort
        assert_eq!(compare_natural_ci("Übung 2", "übung 10"), Ordering::Less);
        assert_eq!(compare_natural_ci("Äpfel", "äpfel"), Ordering::Less);
        assert_eq!(compare_natural_ci("äpfel", "Äpfel"), Ordering::Greater);
        let unicode_samples = ["Ä1", "ä2", "Ä10", "ä01", "Éclair", "éclair", "Übung", "übung"];
        for &x in &unicode_samples {
            assert_eq!(compare_natural_ci(x, x), Ordering::Equal);
            for &y in &unicode_samples {
                assert_eq!(compare_natural_ci(x, y), compare_natural_ci(y, x).reverse());
                for &z in &unicode_samples {
                    if compare_natural_ci(x, y) == Ordering::Less
                        && compare_natural_ci(y, z) == Ordering::Less
                    {
                        assert_eq!(compare_natural_ci(x, z), Ordering::Less);
                    }
                }
            }
        }

        // Terminal override parsing (full paths & extra args)
        let dir = Path::new("/tmp/my dir");
        let (prog, args) = build_terminal_argv("/usr/bin/wezterm", dir).unwrap();
        assert_eq!(prog, "/usr/bin/wezterm");
        assert_eq!(
            args,
            vec![
                std::ffi::OsString::from("start"),
                std::ffi::OsString::from("--cwd"),
                std::ffi::OsString::from("/tmp/my dir")
            ]
        );
        let (prog2, args2) = build_terminal_argv("kitty --single-instance", dir).unwrap();
        assert_eq!(prog2, "kitty");
        assert_eq!(args2, vec![std::ffi::OsString::from("--single-instance")]);
        let (prog3, args3) = build_terminal_argv("/usr/bin/konsole --new-tab", dir).unwrap();
        assert_eq!(prog3, "/usr/bin/konsole");
        assert_eq!(
            args3,
            vec![
                std::ffi::OsString::from("--new-tab"),
                std::ffi::OsString::from("--workdir"),
                std::ffi::OsString::from("/tmp/my dir")
            ]
        );
    }

    #[test]
    fn folder_view_props_legacy_and_rich_ini_roundtrip() {
        let dir = make_temp_dir("fv-props");
        let ini = dir.join("folder_views.ini");

        // Legacy file parses cleanly into FolderViewProps.
        fs::write(&ini, "/tmp/photos=grid\n/tmp/docs=compact\n# comment\n").unwrap();
        let legacy = load_folder_view_props(&ini);
        assert_eq!(
            legacy
                .get(Path::new("/tmp/photos"))
                .unwrap()
                .view_mode
                .as_deref(),
            Some("grid")
        );
        assert_eq!(
            legacy
                .get(Path::new("/tmp/docs"))
                .unwrap()
                .view_mode
                .as_deref(),
            Some("compact")
        );

        // Save mixed legacy-only + rich props (including path with '=' and spaces).
        let mut map = HashMap::new();
        map.insert(
            PathBuf::from("/tmp/simple"),
            FolderViewProps {
                view_mode: Some("grid".to_owned()),
                ..FolderViewProps::default()
            },
        );
        let rich_path = PathBuf::from("/tmp/a=b/my photos");
        let rich_props = FolderViewProps {
            view_mode: Some("list".to_owned()),
            sort_col: Some("modified".to_owned()),
            sort_order: Some("desc".to_owned()),
            show_hidden: Some(true),
            group_by: Some("date".to_owned()),
            zoom_percent: Some(130),
            dirs_first: Some(false),
            sort_hidden_last: Some(true),
        };
        map.insert(rich_path.clone(), rich_props);

        save_folder_view_props(&ini, &map).unwrap();
        let reloaded = load_folder_view_props(&ini);
        assert_eq!(reloaded, map);
        assert_eq!(
            reloaded
                .get(Path::new("/tmp/simple"))
                .and_then(|p| p.view_mode.as_deref()),
            Some("grid")
        );
        assert_eq!(
            reloaded.get(&rich_path).and_then(|p| p.view_mode.as_deref()),
            Some("list")
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_folder_stats_counts_long_symlink_allocated_blocks() {
        let dir = make_temp_dir("long-symlink-du");
        // >130-byte symlink target forces out-of-inode block allocation on ext4/tmpfs
        let long_target = format!("/nonexistent/{}", "a".repeat(160));
        let link_path = dir.join("long_symlink");
        create_symlink(Path::new(&long_target), &link_path).unwrap();

        let dir_blocks = fs::symlink_metadata(&dir).unwrap().blocks().saturating_mul(512);
        let link_blocks = fs::symlink_metadata(&link_path)
            .unwrap()
            .blocks()
            .saturating_mul(512);

        let stats = walk_folder_stats(
            &dir,
            &AtomicBool::new(false),
            WalkFolderOptions::default(),
            |_| {},
        );
        assert_eq!(stats.symlinks, 1);
        assert_eq!(stats.apparent_bytes, 0);
        assert_eq!(
            stats.size_on_disk,
            dir_blocks.saturating_add(link_blocks),
            "size_on_disk must include allocated blocks of symlinks (du -s -B1 parity)"
        );

        // Walking the symlink directly as root also reports its allocated blocks
        let root_sym_stats = walk_folder_stats(
            &link_path,
            &AtomicBool::new(false),
            WalkFolderOptions::default(),
            |_| {},
        );
        assert_eq!(root_sym_stats.symlinks, 1);
        assert_eq!(root_sym_stats.size_on_disk, link_blocks);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clipboard_payload_priority_file_entry_extra_and_dolphin_prefs() {
        let dir = make_temp_dir("dolphin-core");
        let file = dir.join("clip.txt");
        fs::write(&file, b"hello").unwrap();
        let link = dir.join("clip_link");
        create_symlink(&file, &link).unwrap();

        // 1. ClipboardPayload priority: Files > ImagePng > Text
        let uri_bytes = encode_uri_list(std::slice::from_ref(&file)).into_bytes();
        let payload_files = read_os_clipboard_payload_with(
            || Some(b"text/plain\ntext/uri-list\n".to_vec()),
            |mime, _| {
                if mime == "text/uri-list" {
                    Some(uri_bytes.clone())
                } else {
                    Some(b"fallback text".to_vec())
                }
            },
        );
        assert_eq!(
            payload_files,
            Some(ClipboardPayload::Files(vec![file.clone()]))
        );

        let payload_img = read_os_clipboard_payload_with(
            || Some(b"image/png\ntext/plain\n".to_vec()),
            |mime, _| {
                if mime == "image/png" {
                    Some(vec![0x89, b'P', b'N', b'G'])
                } else {
                    None
                }
            },
        );
        assert_eq!(
            payload_img,
            Some(ClipboardPayload::ImagePng(vec![0x89, b'P', b'N', b'G']))
        );

        let payload_txt = read_os_clipboard_payload_with(
            || Some(b"UTF8_STRING\n".to_vec()),
            |_, _| Some(b"hello clipboard".to_vec()),
        );
        assert_eq!(
            payload_txt,
            Some(ClipboardPayload::Text("hello clipboard".to_owned()))
        );

        // 2. FileEntry extra metadata & cached uid/gid lookup
        let fe = entry_from_path(&link).unwrap();
        let extra = fe.extra_metadata().unwrap();
        assert_eq!(extra.link_target.as_deref(), Some(file.as_path()));
        assert_eq!(extra.owner, uid_to_name(extra.uid));
        assert_eq!(extra.group, gid_to_name(extra.gid));
        let fe_file = entry_from_path(&file).unwrap();
        assert_eq!(fe_file.extension_str(), "txt");

        // 3. New Dolphin FmPrefs defaults & INI round-trip
        let defs = FmPrefs::default();
        assert!(defs.confirm_dnd_action);
        assert!(!defs.show_folders_panel);
        assert!(!defs.show_col_ext);
        assert!(!defs.show_hidden_places);
        assert!(defs.per_folder_zoom);

        let custom = FmPrefs {
            confirm_dnd_action: false,
            show_folders_panel: true,
            show_col_ext: true,
            show_col_owner: true,
            show_col_group: true,
            show_col_link_target: true,
            show_col_created: true,
            show_col_rating: true,
            show_col_comment: true,
            show_hidden_places: true,
            per_folder_zoom: false,
            ..FmPrefs::default()
        };
        let prefs_path = dir.join("prefs.ini");
        custom.save_to(&prefs_path).unwrap();
        assert_eq!(FmPrefs::load_from(&prefs_path), custom);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn migrate_legacy_config_fresh_copies_all_ini_skips_tmp_and_subdirs_preserves_legacy() {
        let base = make_temp_dir("mig-fresh");
        let legacy = base.join("rust-fm");
        let new_dir = base.join("nautix");
        fs::create_dir_all(legacy.join("nested_subdir")).unwrap();

        let ini_files: [(&str, &[u8]); 9] = [
            ("prefs.ini", b"theme=obsidian\nper_folder_zoom=false\n"),
            ("folder_views.ini", b"/tmp/a=grid\n"),
            ("places.ini", b"# rust-fm customizable places\n[place-1]\nlabel=Home\n"),
            ("shortcuts.ini", b"[shortcuts]\nopen_terminal=F4\n"),
            ("tags.ini", b"[colors]\nUrgent=red\n"),
            ("metadata.ini", b"[entry-1]\npath=/tmp/a\nrating=8\n"),
            ("folder_colors.ini", b"[folder-1]\npath=/tmp/a\ncolor=blue\n"),
            ("smart_searches.ini", b"[s1]\nname=Docs\nroot=/tmp\n"),
            ("actions.ini", b"[action-1]\nname=Term\n"),
        ];
        for (name, bytes) in &ini_files {
            fs::write(legacy.join(name), bytes).unwrap();
        }
        // Stray temp file and nested directory must be skipped.
        fs::write(legacy.join(".rust-fm.123.0.tmp"), b"stray").unwrap();
        fs::write(legacy.join("notes.txt"), b"ignore").unwrap();
        fs::write(legacy.join("nested_subdir").join("inner.ini"), b"ignore").unwrap();

        let report = migrate_legacy_config_dirs(&legacy, &new_dir).unwrap();
        assert!(!report.skipped);
        assert!(report.failed.is_empty());
        assert_eq!(report.migrated.len(), 9);

        for (name, bytes) in &ini_files {
            assert_eq!(
                fs::read(new_dir.join(name)).unwrap(),
                *bytes,
                "migrated {name} must match byte-for-byte"
            );
            assert_eq!(
                fs::read(legacy.join(name)).unwrap(),
                *bytes,
                "legacy {name} must remain untouched"
            );
        }
        assert!(!new_dir.join(".rust-fm.123.0.tmp").exists());
        assert!(!new_dir.join("notes.txt").exists());
        assert!(!new_dir.join("nested_subdir").exists());
        assert!(legacy.join(".rust-fm.123.0.tmp").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_legacy_config_empty_existing_new_dir_migrates_cleanly() {
        let base = make_temp_dir("mig-empty-new");
        let legacy = base.join("rust-fm");
        let new_dir = base.join("nautix");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(legacy.join("prefs.ini"), b"theme=daylight\n").unwrap();

        let report = migrate_legacy_config_dirs(&legacy, &new_dir).unwrap();
        assert!(!report.skipped);
        assert_eq!(report.migrated, vec!["prefs.ini".to_owned()]);
        assert!(report.failed.is_empty());
        assert_eq!(fs::read(new_dir.join("prefs.ini")).unwrap(), b"theme=daylight\n");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_legacy_config_non_empty_new_dir_skips_and_never_overwrites() {
        let base = make_temp_dir("mig-nonempty");
        let legacy = base.join("rust-fm");
        let new_dir = base.join("nautix");
        fs::create_dir_all(&legacy).unwrap();
        fs::create_dir_all(&new_dir).unwrap();
        fs::write(legacy.join("prefs.ini"), b"theme=legacy\n").unwrap();
        fs::write(legacy.join("tags.ini"), b"[colors]\nOld=red\n").unwrap();
        fs::write(new_dir.join("prefs.ini"), b"theme=nautix-new\n").unwrap();

        let report = migrate_legacy_config_dirs(&legacy, &new_dir).unwrap();
        assert!(report.skipped);
        assert!(report.migrated.is_empty());
        assert!(report.failed.is_empty());
        assert_eq!(fs::read(new_dir.join("prefs.ini")).unwrap(), b"theme=nautix-new\n");
        assert!(!new_dir.join("tags.ini").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_legacy_config_missing_or_empty_legacy_skips_without_creating_new_dir() {
        let base = make_temp_dir("mig-missing-empty");
        let missing_legacy = base.join("no-such-legacy");
        let new_dir_a = base.join("nautix-a");

        let report_missing = migrate_legacy_config_dirs(&missing_legacy, &new_dir_a).unwrap();
        assert!(report_missing.skipped);
        assert!(!new_dir_a.exists());

        let empty_legacy = base.join("empty-legacy");
        let new_dir_b = base.join("nautix-b");
        fs::create_dir_all(&empty_legacy).unwrap();
        fs::write(empty_legacy.join(".rust-fm.1.0.tmp"), b"temp").unwrap();

        let report_empty = migrate_legacy_config_dirs(&empty_legacy, &new_dir_b).unwrap();
        assert!(report_empty.skipped);
        assert!(!new_dir_b.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_legacy_config_partial_unreadable_warns_and_migrates_rest() {
        let base = make_temp_dir("mig-unreadable");
        let legacy = base.join("rust-fm");
        let new_dir = base.join("nautix");
        fs::create_dir_all(&legacy).unwrap();

        let good_src = legacy.join("prefs.ini");
        let bad_src = legacy.join("tags.ini");
        fs::write(&good_src, b"theme=obsidian\n").unwrap();
        fs::write(&bad_src, b"[colors]\nLocked=red\n").unwrap();

        // SAFETY: `geteuid` has no preconditions.
        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&bad_src, fs::Permissions::from_mode(0o000)).unwrap();

            let report = migrate_legacy_config_dirs(&legacy, &new_dir).unwrap();
            assert!(!report.skipped);
            assert_eq!(report.migrated, vec!["prefs.ini".to_owned()]);
            assert_eq!(report.failed.len(), 1);
            assert_eq!(report.failed[0].0, "tags.ini");
            assert_eq!(fs::read(new_dir.join("prefs.ini")).unwrap(), b"theme=obsidian\n");
            assert!(!new_dir.join("tags.ini").exists());

            // Restore perms so temp dir cleans up cleanly.
            fs::set_permissions(&bad_src, fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn migrate_legacy_config_symlinked_ini_copies_as_regular_file() {
        let base = make_temp_dir("mig-symlink");
        let stow_dir = base.join("dotfiles");
        let legacy = base.join("rust-fm");
        let new_dir = base.join("nautix");
        fs::create_dir_all(&stow_dir).unwrap();
        fs::create_dir_all(&legacy).unwrap();

        let real_prefs = stow_dir.join("prefs.ini");
        fs::write(&real_prefs, b"theme=emerald\n").unwrap();
        std::os::unix::fs::symlink(&real_prefs, legacy.join("prefs.ini")).unwrap();
        // Broken symlink must be skipped safely.
        std::os::unix::fs::symlink(base.join("missing.ini"), legacy.join("broken.ini")).unwrap();

        let report = migrate_legacy_config_dirs(&legacy, &new_dir).unwrap();
        assert!(!report.skipped);
        assert!(report.failed.is_empty());
        assert_eq!(report.migrated, vec!["prefs.ini".to_owned()]);

        let dst = new_dir.join("prefs.ini");
        let meta = fs::symlink_metadata(&dst).unwrap();
        assert!(meta.file_type().is_file(), "migrated file must be a regular file, not a symlink");
        assert_eq!(fs::read(&dst).unwrap(), b"theme=emerald\n");
        assert!(!new_dir.join("broken.ini").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn clipboard_backend_order_covers_wayland_x11_xwayland_and_headless() {
        assert_eq!(
            clipboard_backend_order(true, false),
            vec![ClipboardBackend::WlClipboard]
        );
        assert_eq!(
            clipboard_backend_order(false, true),
            vec![ClipboardBackend::Xclip, ClipboardBackend::Xsel]
        );
        assert_eq!(
            clipboard_backend_order(true, true),
            vec![
                ClipboardBackend::WlClipboard,
                ClipboardBackend::Xclip,
                ClipboardBackend::Xsel,
            ]
        );
        assert!(clipboard_backend_order(false, false).is_empty());

        assert_eq!(decode_xsel_clipboard_bytes(b""), None);
        assert_eq!(
            decode_xsel_clipboard_bytes(b"hello linux"),
            Some(ClipboardPayload::Text("hello linux".to_owned()))
        );
        let dir = make_temp_dir("xsel-clip");
        let demo = dir.join("demo file.txt");
        fs::write(&demo, "ok").unwrap();
        let uri_list = encode_uri_list(std::slice::from_ref(&demo));
        assert_eq!(
            decode_xsel_clipboard_bytes(uri_list.as_bytes()),
            Some(ClipboardPayload::Files(vec![demo]))
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn strip_windows_verbatim_normalizes_drive_and_unc_paths() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\Mimogu\AppData\Local\Temp"),
            r"C:\Users\Mimogu\AppData\Local\Temp"
        );
        assert_eq!(strip_windows_verbatim_str(r"\\?\c:\"), r"c:\");
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\server\share\dir"),
            r"\\server\share\dir"
        );
        assert_eq!(
            strip_windows_verbatim_str("/home/mimogu/Documents"),
            "/home/mimogu/Documents"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\.\PhysicalDrive0"),
            r"\\.\PhysicalDrive0"
        );
        let long = format!(r"\\?\C:\{}", "a".repeat(265));
        assert_eq!(strip_windows_verbatim_str(&long), long.as_str());
    }

    #[test]
    fn utf8_multilingual_cjk_arabic_emoji_and_ntfs_mounts_work_safely() {
        let dir = make_temp_dir("utf8-multilingual");
        let names = [
            "中文测试文档.txt",
            "日本語ファイル.md",
            "한국어_자료.txt",
            "مرحبا بالعالم.txt",
            "🚀🎉_emoji_文件名.txt",
        ];
        for name in names {
            assert!(validate_entry_name(name).is_ok(), "name should validate: {name}");
            let p = dir.join(name);
            atomic_write_file(&p, format!("content: {name}").as_bytes()).unwrap();
            let dup = unique_destination(&dir, name);
            assert_ne!(dup, p);
            assert!(dup.file_name().unwrap().to_string_lossy().contains("copy"));
        }
        let entries = read_directory_with_options(
            &dir,
            false,
            "",
            SortColumn::Name,
            SortOrder::Asc,
            SortOptions::default(),
        )
        .unwrap();
        assert_eq!(entries.len(), names.len());
        // Natural case-insensitive sort handles CJK, Arabic, and emoji cleanly.
        let mut sorted = entries.iter().map(|e| e.name.clone()).collect::<Vec<_>>();
        sorted.sort_by(|a, b| compare_natural_ci(a, b));
        assert_eq!(sorted.len(), names.len());

        // Linux /proc/mounts parsing recognizes both kernel ntfs3 and FUSE ntfs-3g (fuseblk).
        #[cfg(unix)]
        {
            let mounts = "/dev/nvme0n1p3 /mnt/Windows ntfs3 rw,relatime 0 0\n\
                          /dev/sdb1 /run/media/u/NTFS_USB fuseblk rw,nosuid 0 0\n";
            let (_, _, fst_ntfs3, _) =
                parse_best_mount_entry(mounts, Path::new("/mnt/Windows/Users"))
                    .expect("ntfs3 mount should parse");
            assert_eq!(fst_ntfs3, "ntfs3");
            let (_, _, fst_fuseblk, _) =
                parse_best_mount_entry(mounts, Path::new("/run/media/u/NTFS_USB/file.txt"))
                    .expect("fuseblk mount should parse");
            assert_eq!(fst_fuseblk, "fuseblk");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_entry_name_windows_rejects_reserved_chars_trailing_and_dos_names() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "a/b",
            r"a\b",
            "a:b",
            "a*b",
            "a?b",
            "a\"b",
            "a<b>c",
            "a|b",
            "ctrl\x01name",
            "ctrl\x1fname",
            "trail.",
            "trail ",
            "CON",
            "con.txt",
            "CON .txt",
            "PrN",
            "aux.tar.gz",
            "NUL",
            "COM1",
            "com9.log",
            "LPT1",
            "lpt9.bin",
        ] {
            assert!(
                validate_entry_name_windows(bad).is_err(),
                "expected Windows validation failure for {bad:?}"
            );
        }
        let too_long_utf16 = "a".repeat(256);
        assert!(validate_entry_name_windows(&too_long_utf16).is_err());
        // 128 supplementary-plane emoji = 256 UTF-16 code units -> rejected.
        let too_long_emoji = "🚀".repeat(128);
        assert!(validate_entry_name_windows(&too_long_emoji).is_err());

        for good in ["ok.txt", "CON1.txt", "CONSOLE", "LPT0", "notes (copy).md", "🚀"] {
            assert!(
                validate_entry_name_windows(good).is_ok(),
                "expected Windows validation pass for {good:?}"
            );
        }
    }

    #[test]
    fn unique_destination_clamps_long_names_and_handles_non_utf8_unix() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let dir = make_temp_dir("unique-clamp");
        let long_name = format!("{}.txt", "a".repeat(251));
        assert_eq!(long_name.len(), 255);
        fs::write(dir.join(&long_name), b"orig").unwrap();

        let copy1 = unique_destination(&dir, &long_name);
        let copy1_name = copy1.file_name().unwrap().to_str().unwrap();
        assert!(copy1_name.len() <= 255, "name overflowed NAME_MAX: {}", copy1_name.len());
        assert!(copy1_name.ends_with(" (copy).txt"), "unexpected name: {copy1_name}");
        fs::write(&copy1, b"c1").unwrap();

        let copy2 = unique_destination(&dir, &long_name);
        assert!(copy2.file_name().unwrap().len() <= 255);
        assert_ne!(copy2, copy1);

        // Non-UTF-8 raw Unix filename preserves raw bytes in duplicate_item.
        let raw_name = OsString::from_vec(b"bad_\xff_file".to_vec());
        let raw_path = dir.join(&raw_name);
        fs::write(&raw_path, b"raw-bytes").unwrap();
        let dup = duplicate_item(&raw_path).unwrap();
        let dup_bytes = dup.file_name().unwrap().as_bytes();
        assert!(dup_bytes.starts_with(b"bad_\xff_file"), "raw bytes lost: {dup_bytes:?}");
        assert!(dup_bytes.ends_with(b" (copy)"));
        assert_eq!(fs::read(&dup).unwrap(), b"raw-bytes");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rename_no_replace_fallback_allows_case_only_same_inode_and_rejects_other_inode() {
        let dir = make_temp_dir("rename-case-fallback");
        let lower = dir.join("foo.txt");
        let upper = dir.join("FOO.txt");
        fs::write(&lower, b"same-file").unwrap();
        // Hardlink simulates a case-insensitive filesystem resolving FOO.txt to foo.txt.
        fs::hard_link(&lower, &upper).unwrap();

        rename_no_replace_with(&lower, &upper, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        })
        .expect("same-inode case-only rename should succeed on fallback FS");
        assert_eq!(fs::read(&upper).unwrap(), b"same-file");

        // Different inode with case-only name must still fail with AlreadyExists.
        let lower2 = dir.join("bar.txt");
        let upper2 = dir.join("BAR.txt");
        fs::write(&lower2, b"one").unwrap();
        fs::write(&upper2, b"two").unwrap();
        let err = rename_no_replace_with(&lower2, &upper2, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);

        // Same-inode hardlink with a DIFFERENT (non-case-only) name must still fail with AlreadyExists.
        let link_a = dir.join("hard_a.txt");
        let link_b = dir.join("hard_b.txt");
        fs::write(&link_a, b"hl").unwrap();
        fs::hard_link(&link_a, &link_b).unwrap();
        let err_hl = rename_no_replace_with(&link_a, &link_b, |_, _| {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        })
        .unwrap_err();
        assert_eq!(err_hl.kind(), io::ErrorKind::AlreadyExists);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn build_terminal_argv_preserves_non_utf8_working_dir_bytes() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let dir = PathBuf::from(OsString::from_vec(b"/tmp/dir_\xff_test".to_vec()));
        let (prog, argv) = build_terminal_argv("gnome-terminal", &dir).unwrap();
        assert_eq!(prog, "gnome-terminal");
        assert_eq!(argv.len(), 1);
        assert_eq!(
            argv[0].as_bytes(),
            b"--working-directory=/tmp/dir_\xff_test"
        );
    }

    #[test]
    fn rename_exchange_fallback_surfaces_backup_path_when_step2_rollback_fails() {
        let dir = make_temp_dir("xchg-step2-rb");
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        fs::write(&a, b"alpha").unwrap();
        fs::write(&b, b"beta").unwrap();

        let calls = std::sync::atomic::AtomicUsize::new(0);
        let err = rename_exchange_with(
            &a,
            &b,
            |_, _| Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
            |src, dst| {
                let n = calls.fetch_add(1, AtomicOrdering::SeqCst);
                match n {
                    0 => rename_no_replace(src, dst), // b -> backup succeeds
                    _ => Err(io::Error::from_raw_os_error(libc::EIO)), // step 2 & rollback fail
                }
            },
        )
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("original preserved at"), "missing backup path in: {msg}");
        assert!(msg.contains(".nautix-xchg-"), "missing temp name in: {msg}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn atomic_write_file_preserves_0600_permissions_and_symlinked_dotfiles() {
        let dir = make_temp_dir("atomic-perms-symlink");

        // 1. Existing 0600 file retains exact 0600 permissions after atomic rewrite.
        let secret = dir.join("secret.ini");
        fs::write(&secret, b"old_secret").unwrap();
        fs::set_permissions(&secret, fs::Permissions::from_mode(0o600)).unwrap();
        atomic_write_file(&secret, b"new_secret").unwrap();
        assert_eq!(fs::read(&secret).unwrap(), b"new_secret");
        let mode = fs::symlink_metadata(&secret).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode, 0o600, "atomic_write_file must preserve 0600 mode");

        // 2. GNU Stow-style symlinked config preserves the symlink and updates the target file.
        let stow_dir = dir.join("dotfiles");
        fs::create_dir(&stow_dir).unwrap();
        let real_cfg = stow_dir.join("prefs.ini");
        fs::write(&real_cfg, b"v1").unwrap();
        fs::set_permissions(&real_cfg, fs::Permissions::from_mode(0o600)).unwrap();
        let link_cfg = dir.join("prefs.ini");
        std::os::unix::fs::symlink(&real_cfg, &link_cfg).unwrap();

        atomic_write_file(&link_cfg, b"v2").unwrap();
        assert!(
            fs::symlink_metadata(&link_cfg)
                .unwrap()
                .file_type()
                .is_symlink(),
            "symlink must NOT be replaced with a regular file"
        );
        assert_eq!(fs::read(&real_cfg).unwrap(), b"v2");
        assert_eq!(fs::read(&link_cfg).unwrap(), b"v2");
        assert_eq!(
            fs::symlink_metadata(&real_cfg).unwrap().permissions().mode() & 0o7777,
            0o600,
            "resolved symlink target mode must also be preserved"
        );

        // 3. Broken symlink returns an error without destroying the symlink.
        let broken_link = dir.join("broken.ini");
        std::os::unix::fs::symlink(dir.join("missing_target.ini"), &broken_link).unwrap();
        assert!(atomic_write_file(&broken_link, b"nope").is_err());
        assert!(
            fs::symlink_metadata(&broken_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "broken symlink must not be destroyed on error"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_recursive_skips_pseudo_fs_and_reports_truncation() {
        assert!(is_pseudo_fs_path(Path::new("/proc")));
        assert!(is_pseudo_fs_path(Path::new("/proc/self/fd")));
        assert!(is_pseudo_fs_path(Path::new("/sys/class/net")));
        assert!(is_pseudo_fs_path(Path::new("/dev/null")));
        assert!(!is_pseudo_fs_path(Path::new("/tmp/proc")));

        let (proc_hits, proc_trunc) = search_recursive_with_truncated(Path::new("/proc"), "stat", false, 10);
        assert!(proc_hits.is_empty());
        assert!(!proc_trunc);

        let dir = make_temp_dir("search-trunc");
        for i in 0..5 {
            fs::write(dir.join(format!("needle_{i}.txt")), b"x").unwrap();
        }
        let (capped, trunc) = search_recursive_with_truncated(&dir, "needle", false, 2);
        assert_eq!(capped.len(), 2);
        assert!(trunc, "hitting max_results with more entries must set truncated=true");

        let (all, not_trunc) = search_recursive_with_truncated(&dir, "needle", false, 10);
        assert_eq!(all.len(), 5);
        assert!(!not_trunc, "completing below caps must set truncated=false");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batch2a_mutant_killers_migration_windows_names_atomic_write_and_rename() {
        let dir = make_temp_dir("b2a-killers");

        // 1. validate_entry_name_windows edges (whitespace, dot/dotdot messages, UTF-16 255/256).
        assert!(validate_entry_name_windows("").unwrap_err().contains("cannot be empty"));
        assert!(validate_entry_name_windows("   ").unwrap_err().contains("cannot be empty"));
        assert!(validate_entry_name_windows(".").unwrap_err().contains("'.' or '..'"));
        assert!(validate_entry_name_windows("..").unwrap_err().contains("'.' or '..'"));
        assert!(validate_entry_name_windows(&"a".repeat(255)).is_ok());
        assert!(validate_entry_name_windows(&"a".repeat(256)).is_err());

        // 2. migrate_legacy_config_dirs: ENOTDIR error, new_dir is regular file (skipped=true),
        //    and exact MAX_MIGRATED_CONFIG_BYTES boundary using sparse files (0 disk blocks).
        let legacy = dir.join("legacy");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("prefs.ini"), b"[prefs]\n").unwrap();

        let blocker_file = dir.join("not_a_dir");
        fs::write(&blocker_file, b"file").unwrap();
        assert!(
            migrate_legacy_config_dirs(&legacy, &blocker_file.join("child")).is_err(),
            "ENOTDIR on new_dir must propagate as error, not NotFound"
        );
        let skipped_rep = migrate_legacy_config_dirs(&legacy, &blocker_file).unwrap();
        assert!(skipped_rep.skipped);

        let over_legacy = dir.join("over_legacy");
        fs::create_dir_all(&over_legacy).unwrap();
        let exact_f = fs::File::create(over_legacy.join("exact.ini")).unwrap();
        exact_f.set_len(MAX_MIGRATED_CONFIG_BYTES).unwrap();
        let over_f = fs::File::create(over_legacy.join("over.ini")).unwrap();
        over_f.set_len(MAX_MIGRATED_CONFIG_BYTES + 1).unwrap();
        drop((exact_f, over_f));

        let dst_mig = dir.join("migrated");
        let rep = migrate_legacy_config_dirs(&over_legacy, &dst_mig).unwrap();
        assert!(!rep.skipped);
        assert!(rep.migrated.contains(&"exact.ini".to_owned()));
        assert!(rep.failed.iter().any(|(n, _)| n == "over.ini"));

        // 3. atomic_write_file creates missing nested parent dir and propagates EACCES (not AlreadyExists).
        let nested_cfg = dir.join("deep/sub/settings.ini");
        atomic_write_file(&nested_cfg, b"ok=1\n").unwrap();
        assert_eq!(fs::read(&nested_cfg).unwrap(), b"ok=1\n");

        if unsafe { libc::geteuid() } != 0 {
            let ro_dir = dir.join("ro_dir");
            fs::create_dir_all(&ro_dir).unwrap();
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o555)).unwrap();
            let err = atomic_write_file(&ro_dir.join("blocked.ini"), b"nope").unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
            fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o755)).unwrap();
        }

        // 4. rename_no_replace_with fallback propagates ENOTDIR instead of swallowing as NotFound.
        let src_f = dir.join("src_rn.txt");
        fs::write(&src_f, b"data").unwrap();
        let res = rename_no_replace_with(&src_f, &blocker_file.join("dst.txt"), |_, _| {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        });
        assert!(res.is_err());
        assert_ne!(res.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert!(src_f.exists());

        let _ = fs::remove_dir_all(&dir);
    }
}
