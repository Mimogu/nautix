use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};

use chrono::Local;

use crate::fs_ops;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashItem {
    /// Filename inside `<trash>/files/<trash_name>`
    pub trash_name: String,
    /// Full path inside `<trash>/files/<trash_name>`
    pub trashed_path: PathBuf,
    /// Full path to `<trash>/info/<trash_name>.trashinfo`
    pub info_path: PathBuf,
    /// Original location before deletion (decoded from `.trashinfo`)
    pub original_path: PathBuf,
    /// ISO-like deletion date string from `.trashinfo`
    pub deletion_date: String,
    pub is_dir: bool,
    pub size: u64,
}

/// Exact identity of a FreeDesktop.org Trash record captured when trashing.
/// Used to restore the exact trashed version rather than guessing by original path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashEntryId {
    /// FreeDesktop Trash root directory containing `files/` and `info/`
    pub trash_root: PathBuf,
    /// Exact entry filename inside `<trash_root>/files/<trash_name>`
    pub trash_name: String,
    #[cfg(unix)]
    trash_name_os: std::ffi::OsString,
    #[cfg(windows)]
    recycle_id: Option<std::ffi::OsString>,
    /// Original location before deletion (decoded from `.trashinfo`)
    pub original_path: PathBuf,
    /// Normalized deletion date string from `.trashinfo` (`YYYY-MM-DD HH:MM:SS`)
    pub deletion_date: String,
    pub is_dir: bool,
    pub is_symlink: bool,
    pub size: u64,
    pub dev: u64,
    pub ino: u64,
}

/// Returns the FreeDesktop.org user Trash root (`$XDG_DATA_HOME/Trash` or `~/.local/share/Trash`).
pub fn trash_root_dir() -> Option<PathBuf> {
    dirs::data_local_dir().map(|d| d.join("Trash"))
}

fn is_virtual_or_skipped_trash_fs(fs_type: &str, mount_point: &Path) -> bool {
    if fs_ops::is_gvfs_path(mount_point) {
        return true;
    }
    let mp_str = mount_point.to_string_lossy();
    if mp_str == "/proc"
        || mp_str.starts_with("/proc/")
        || mp_str == "/sys"
        || mp_str.starts_with("/sys/")
        || mp_str == "/dev"
        || mp_str.starts_with("/dev/")
        || mp_str.starts_with("/run/user/")
        || mp_str.starts_with("/var/run/user/")
        || mp_str.starts_with("/snap/")
    {
        return true;
    }
    matches!(
        fs_type,
        "proc"
            | "sysfs"
            | "devtmpfs"
            | "devpts"
            | "tmpfs"
            | "cgroup"
            | "cgroup2"
            | "pstore"
            | "securityfs"
            | "debugfs"
            | "tracefs"
            | "configfs"
            | "fusectl"
            | "mqueue"
            | "hugetlbfs"
            | "autofs"
            | "binfmt_misc"
            | "efivarfs"
            | "ramfs"
            | "squashfs"
            | "overlay"
            | "nsfs"
            | "bpf"
            | "rpc_pipefs"
            | "fuse.gvfsd-fuse"
            | "fuse.portal"
            | "fuse.kio-fuse"
            | "fuse.lxcfs"
    )
}

fn unescape_proc_mount_field(raw: &str) -> String {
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

#[cfg(unix)]
fn is_valid_owned_trash_dir(candidate: &Path, uid: u32) -> Option<(u64, u64)> {
    let meta = fs::symlink_metadata(candidate).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    if meta.uid() != uid {
        return None;
    }
    let files_meta = fs::symlink_metadata(candidate.join("files")).ok()?;
    if files_meta.file_type().is_symlink() || !files_meta.is_dir() {
        return None;
    }
    Some((meta.dev(), meta.ino()))
}

/// Discovers per-volume FreeDesktop.org Trash roots (`<mount>/.Trash-$UID` and sticky
/// `<mount>/.Trash/$UID`) from `/proc/mounts` text, skipping virtual/GVFS filesystems
/// and deduplicating by `(dev, ino)` against `home_trash` and bind mounts.
#[cfg(unix)]
pub(crate) fn discover_volume_trash_roots_from_mounts(
    proc_mounts: &str,
    uid: u32,
    home_trash: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen_inodes: HashSet<(u64, u64)> = HashSet::new();

    if let Some(home) = home_trash {
        if let Ok(meta) = fs::symlink_metadata(home) {
            seen_inodes.insert((meta.dev(), meta.ino()));
        }
        roots.push(home.to_path_buf());
    }

    let uid_dir_name = format!(".Trash-{uid}");
    let uid_str = uid.to_string();

    for line in proc_mounts.lines() {
        let mut parts = line.split_whitespace();
        let (Some(_dev), Some(raw_mount), Some(fs_type)) =
            (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let mount_path = PathBuf::from(unescape_proc_mount_field(raw_mount));
        if is_virtual_or_skipped_trash_fs(fs_type, &mount_path) {
            continue;
        }

        // 1. Standard FreeDesktop per-user top-level Trash: `<mount>/.Trash-$UID`
        let per_user = mount_path.join(&uid_dir_name);
        if let Some(key) = is_valid_owned_trash_dir(&per_user, uid)
            && seen_inodes.insert(key)
        {
            roots.push(per_user);
        }

        // 2. Shared sticky-bit Trash directory per FreeDesktop spec: `<mount>/.Trash/$UID`
        let shared_parent = mount_path.join(".Trash");
        if let Ok(parent_meta) = fs::symlink_metadata(&shared_parent)
            && !parent_meta.file_type().is_symlink()
            && parent_meta.is_dir()
            && (parent_meta.permissions().mode() & libc::S_ISVTX) != 0
        {
            let shared_user = shared_parent.join(&uid_str);
            if let Some(key) = is_valid_owned_trash_dir(&shared_user, uid)
                && seen_inodes.insert(key)
            {
                roots.push(shared_user);
            }
        }
    }

    roots
}

/// Discovers all active FreeDesktop.org Trash roots: home Trash (`$XDG_DATA_HOME/Trash`)
/// plus mounted per-volume `.Trash-$UID` / `.Trash/$UID` directories (skipping GVFS/virtual FS).
pub fn discover_trash_roots() -> Vec<PathBuf> {
    let home = trash_root_dir();
    #[cfg(not(unix))]
    {
        return home.into_iter().collect();
    }
    #[cfg(unix)]
    {
        if std::env::var_os("NAUTIX_ISOLATED_TRASH_ONLY").is_some()
            || std::env::var_os("RUST_FM_ISOLATED_TRASH_ONLY").is_some()
        {
            return home.into_iter().collect();
        }
        let proc_mounts = fs::read_to_string("/proc/mounts").unwrap_or_default();
        // SAFETY: `geteuid` is always safe to call and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        discover_volume_trash_roots_from_mounts(&proc_mounts, uid, home.as_deref())
    }
}

fn relative_base_for_trash_root(trash_root: &Path) -> Option<PathBuf> {
    if let Some(name) = trash_root.file_name().and_then(|n| n.to_str()) {
        if name.starts_with(".Trash-") {
            return trash_root.parent().map(Path::to_path_buf);
        }
        if !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_digit())
            && let Some(parent) = trash_root.parent()
            && parent.file_name().and_then(|n| n.to_str()) == Some(".Trash")
        {
            return parent.parent().map(Path::to_path_buf);
        }
    }
    dirs::home_dir()
}

pub fn list_trash_items() -> Vec<TrashItem> {
    #[cfg(windows)]
    {
        let Ok(raw_items) = trash::os_limited::list() else {
            return Vec::new();
        };
        let mut items: Vec<TrashItem> = raw_items
            .into_iter()
            .map(|ti| {
                let trash_name = ti.name.to_string_lossy().into_owned();
                let original_path = ti.original_path();
                let deletion_date = chrono::DateTime::from_timestamp(ti.time_deleted, 0)
                    .map(|dt| {
                        dt.with_timezone(&Local)
                            .format("%Y-%m-%d %H:%M:%S")
                            .to_string()
                    })
                    .unwrap_or_default();
                let meta = trash::os_limited::metadata(&ti).ok();
                let is_dir = meta
                    .as_ref()
                    .is_some_and(|m| matches!(m.size, trash::TrashItemSize::Entries(_)));
                let size = meta
                    .map(|m| match m.size {
                        trash::TrashItemSize::Bytes(b) => b,
                        trash::TrashItemSize::Entries(_) => 0,
                    })
                    .unwrap_or(0);
                TrashItem {
                    trash_name,
                    trashed_path: PathBuf::from(ti.id),
                    info_path: PathBuf::new(),
                    original_path,
                    deletion_date,
                    is_dir,
                    size,
                }
            })
            .collect();
        items.sort_by(|a, b| {
            b.deletion_date
                .cmp(&a.deletion_date)
                .then_with(|| fs_ops::compare_natural_ci(&a.trash_name, &b.trash_name))
        });
        return items;
    }
    #[cfg(not(windows))]
    {
        let roots = discover_trash_roots();
        list_trash_items_in_roots(&roots)
    }
}

pub fn list_trash_items_in_roots(roots: &[PathBuf]) -> Vec<TrashItem> {
    let mut items = Vec::new();
    for root in roots {
        items.extend(list_trash_items_in(root));
    }
    // Newest deleted first, then alphabetical
    items.sort_by(|a, b| {
        b.deletion_date
            .cmp(&a.deletion_date)
            .then_with(|| fs_ops::compare_natural_ci(&a.trash_name, &b.trash_name))
    });
    items
}

pub fn trash_item_count() -> usize {
    #[cfg(windows)]
    {
        return trash::os_limited::list().map(|v| v.len()).unwrap_or(0);
    }
    #[cfg(not(windows))]
    {
        let roots = discover_trash_roots();
        trash_item_count_in_roots(&roots)
    }
}

pub fn trash_item_count_in_roots(roots: &[PathBuf]) -> usize {
    let mut total = 0usize;
    for root in roots {
        let files_dir = root.join("files");
        total = total.saturating_add(
            fs::read_dir(files_dir)
                .map(|rd| rd.flatten().count())
                .unwrap_or(0),
        );
    }
    total
}

pub fn list_trash_items_in(trash_root: &Path) -> Vec<TrashItem> {
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    let Ok(rd) = fs::read_dir(&files_dir) else {
        return Vec::new();
    };
    let rel_base = relative_base_for_trash_root(trash_root);

    let mut items = Vec::new();
    for entry in rd.flatten() {
        let trashed_path = entry.path();
        let entry_name_os = entry.file_name();
        let trash_name = entry_name_os.to_string_lossy().into_owned();
        let mut info_name = entry_name_os;
        info_name.push(".trashinfo");
        let info_path = info_dir.join(info_name);

        let (original_path, deletion_date) = parse_trashinfo_with_base(&info_path, rel_base.as_deref())
            .unwrap_or_else(|| (PathBuf::from(trashed_path.file_name().unwrap_or_default()), String::new()));

        let meta = fs::symlink_metadata(&trashed_path).ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta
            .as_ref()
            .map(|m| if m.is_dir() { 0 } else { m.len() })
            .unwrap_or(0);

        items.push(TrashItem {
            trash_name,
            trashed_path,
            info_path,
            original_path,
            deletion_date,
            is_dir,
            size,
        });
    }

    // Newest deleted first, then alphabetical
    items.sort_by(|a, b| {
        b.deletion_date
            .cmp(&a.deletion_date)
            .then_with(|| fs_ops::compare_natural_ci(&a.trash_name, &b.trash_name))
    });
    items
}

pub(crate) fn parse_trashinfo_with_base(
    info_path: &Path,
    relative_base: Option<&Path>,
) -> Option<(PathBuf, String)> {
    let raw_bytes = fs::read(info_path).ok()?;
    let mut raw_path: Option<Vec<u8>> = None;
    let mut del_date = String::new();

    for raw_line in raw_bytes.split(|&b| b == b'\n') {
        let line = raw_line
            .strip_suffix(b"\r")
            .unwrap_or(raw_line);
        if let Some(rest) = line.strip_prefix(b"Path=") {
            let trimmed = rest
                .iter()
                .copied()
                .skip_while(|b| b.is_ascii_whitespace())
                .collect::<Vec<u8>>();
            let end = trimmed
                .iter()
                .rposition(|b| !b.is_ascii_whitespace())
                .map(|i| i + 1)
                .unwrap_or(0);
            raw_path = Some(percent_decode_bytes_slice(&trimmed[..end]));
        } else if let Some(rest) = line.strip_prefix(b"DeletionDate=") {
            del_date = String::from_utf8_lossy(rest).trim().replace('T', " ");
        }
    }

    let path_bytes = raw_path?;
    if path_bytes.is_empty() || path_bytes.contains(&0u8) {
        return None;
    }
    #[cfg(unix)]
    let path = {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let is_abs = path_bytes.starts_with(b"/");
        let p = PathBuf::from(OsString::from_vec(path_bytes));
        if is_abs {
            p
        } else {
            if p.components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
            {
                return None;
            }
            if let Some(base) = relative_base {
                base.join(p)
            } else {
                p
            }
        }
    };
    #[cfg(not(unix))]
    let path = {
        let path_str = String::from_utf8_lossy(&path_bytes).into_owned();
        if path_str.starts_with('/') {
            PathBuf::from(path_str)
        } else {
            let rel = Path::new(&path_str);
            if rel
                .components()
                .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
            {
                return None;
            }
            if let Some(base) = relative_base {
                base.join(rel)
            } else {
                rel.to_path_buf()
            }
        }
    };
    Some((path, del_date))
}

fn percent_decode_bytes_slice(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    out
}

pub fn percent_decode_bytes(input: &str) -> Vec<u8> {
    percent_decode_bytes_slice(input.as_bytes())
}

pub fn percent_decode(input: &str) -> String {
    String::from_utf8_lossy(&percent_decode_bytes(input)).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

pub(crate) fn percent_encode_path(path: &Path) -> String {
    #[cfg(unix)]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Borrowed(path.as_os_str().as_bytes());
    #[cfg(not(unix))]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Owned(path.to_string_lossy().into_owned().into_bytes());
    let bytes = raw_bytes.as_ref();
    let mut out = String::with_capacity(bytes.len());
    for &b in bytes {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn canonical_original_path(path: &Path) -> Result<PathBuf, String> {
    let file_name = path
        .file_name()
        .ok_or_else(|| format!("Invalid path for Trash: {}", path.display()))?;
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => std::env::current_dir()
            .map_err(|e| format!("Cannot resolve current directory: {e}"))?,
    };
    let canon_parent = fs::canonicalize(&parent).unwrap_or(parent);
    Ok(canon_parent.join(file_name))
}

fn entry_id_from_disk(
    trash_root: &Path,
    trash_name_os: std::ffi::OsString,
    original_path: PathBuf,
    deletion_date: String,
    trashed_path: &Path,
) -> Result<TrashEntryId, String> {
    let meta = fs::symlink_metadata(trashed_path)
        .map_err(|e| format!("Cannot stat trashed entry {}: {e}", trashed_path.display()))?;
    let is_dir = meta.is_dir();
    let is_symlink = meta.file_type().is_symlink();
    let size = if is_dir { 0 } else { meta.len() };
    #[cfg(unix)]
    let (dev, ino) = (meta.dev(), meta.ino());
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    let trash_name = trash_name_os.to_string_lossy().into_owned();
    #[cfg(not(unix))]
    let _ = trash_name_os;
    Ok(TrashEntryId {
        trash_root: trash_root.to_path_buf(),
        trash_name,
        #[cfg(unix)]
        trash_name_os,
        #[cfg(windows)]
        recycle_id: None,
        original_path,
        deletion_date,
        is_dir,
        is_symlink,
        size,
        dev,
        ino,
    })
}

fn make_trash_candidate_name(base_name: &std::ffi::OsStr, attempt: u32) -> std::ffi::OsString {
    const MAX_TRASH_NAME_BYTES: usize = 255 - ".trashinfo".len();
    let suffix = if attempt == 0 {
        String::new()
    } else {
        format!(".{}", attempt + 1)
    };
    let max_stem = MAX_TRASH_NAME_BYTES.saturating_sub(suffix.len());
    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;
        let raw = base_name.as_bytes();
        let stem_bytes: &[u8] = if raw.len() <= max_stem {
            raw
        } else if let Some(s) = base_name.to_str() {
            let mut end = 0usize;
            for ch in s.chars() {
                if end + ch.len_utf8() > max_stem {
                    break;
                }
                end += ch.len_utf8();
            }
            &s.as_bytes()[..end]
        } else {
            &raw[..max_stem]
        };
        let mut out = Vec::with_capacity(stem_bytes.len() + suffix.len());
        out.extend_from_slice(stem_bytes);
        out.extend_from_slice(suffix.as_bytes());
        OsString::from_vec(out)
    }
    #[cfg(not(unix))]
    {
        let mut s = base_name.to_string_lossy().into_owned();
        if s.len() > max_stem {
            let mut end = 0usize;
            for ch in s.chars() {
                if end + ch.len_utf8() > max_stem {
                    break;
                }
                end += ch.len_utf8();
            }
            s.truncate(end);
        }
        s.push_str(&suffix);
        std::ffi::OsString::from(s)
    }
}

/// Moves `path` into an explicit FreeDesktop Trash root (`<trash_root>/{files,info}`)
/// atomically and returns the exact [`TrashEntryId`] for unambiguous restoration.
pub fn trash_item_in(path: &Path, trash_root: &Path) -> Result<TrashEntryId, String> {
    if let Err(e) = fs::symlink_metadata(path) {
        return Err(format!("Cannot trash {}: {e}", path.display()));
    }
    let original_path = canonical_original_path(path)?;
    let base_name_os = path
        .file_name()
        .ok_or_else(|| format!("Invalid file name: {}", path.display()))?
        .to_os_string();

    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    let created_root = !trash_root.exists();
    fs::create_dir_all(&files_dir)
        .map_err(|e| format!("Cannot create {}: {e}", files_dir.display()))?;
    fs::create_dir_all(&info_dir)
        .map_err(|e| format!("Cannot create {}: {e}", info_dir.display()))?;
    #[cfg(unix)]
    if created_root {
        let _ = fs::set_permissions(trash_root, fs::Permissions::from_mode(0o700));
    }
    #[cfg(not(unix))]
    let _ = created_root;

    let raw_date = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let deletion_date = raw_date.replace('T', " ");
    let trashinfo_body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={raw_date}\n",
        percent_encode_path(&original_path)
    );

    // Per FreeDesktop Trash spec, atomically create `.trashinfo` with O_CREAT|O_EXCL
    // (clamped so `{candidate}.trashinfo` never overflows NAME_MAX) before moving the payload.
    let mut allocated = None;
    for attempt in 0u32..100_000 {
        let candidate = make_trash_candidate_name(&base_name_os, attempt);
        let candidate_files = files_dir.join(&candidate);
        if fs::symlink_metadata(&candidate_files).is_ok() {
            continue;
        }
        let mut info_name = candidate.clone();
        info_name.push(".trashinfo");
        let candidate_info = info_dir.join(info_name);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate_info)
        {
            Ok(mut file) => {
                if let Err(e) = file
                    .write_all(trashinfo_body.as_bytes())
                    .and_then(|()| file.sync_all())
                {
                    let _ = fs::remove_file(&candidate_info);
                    return Err(format!("Failed writing {}: {e}", candidate_info.display()));
                }
                if let Err(e) = fs_ops::sync_parent_dir(&candidate_info) {
                    let _ = fs::remove_file(&candidate_info);
                    return Err(format!(
                        "Failed syncing {}: {e}",
                        info_dir.display()
                    ));
                }
                allocated = Some((candidate, candidate_files, candidate_info));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("Failed creating {}: {e}", candidate_info.display()));
            }
        }
    }

    let Some((trash_name_os, trashed_path, info_path)) = allocated else {
        return Err(format!(
            "Could not allocate unique Trash name for {}",
            base_name_os.to_string_lossy()
        ));
    };

    match fs_ops::rename_no_replace(path, &trashed_path) {
        Ok(()) => {
            let _ = fs_ops::sync_parent_dir(&trashed_path);
            let _ = fs_ops::sync_parent_dir(path);
            entry_id_from_disk(
                trash_root,
                trash_name_os,
                original_path,
                deletion_date,
                &trashed_path,
            )
        }
        Err(e) => {
            let _ = fs::remove_file(&info_path);
            Err(format!("Failed moving {} to Trash: {e}", path.display()))
        }
    }
}

/// Moves `path` to the user's FreeDesktop Trash and captures its exact [`TrashEntryId`]
/// when deterministically identifiable. Falls back to `fs_ops::trash_item` (per-volume
/// Trash or XDG portal) on cross-device or restricted mounts, returning `Ok(None)` if
/// the exact Trash record cannot be uniquely identified.
pub fn trash_item_with_id(path: &Path) -> Result<Option<TrashEntryId>, String> {
    if let Err(e) = fs::symlink_metadata(path) {
        return Err(format!("Cannot trash {}: {e}", path.display()));
    }
    #[cfg(windows)]
    {
        let clean_orig = fs_ops::strip_windows_verbatim_path(canonical_original_path(path)?);
        let orig_lower = clean_orig.to_string_lossy().to_lowercase();
        let before_ids: HashSet<std::ffi::OsString> = trash::os_limited::list()
            .map(|items| items.into_iter().map(|ti| ti.id).collect())
            .unwrap_or_default();
        fs_ops::trash_item(path)?;
        let Ok(after_items) = trash::os_limited::list() else {
            return Ok(None);
        };
        let mut new_matches: Vec<_> = after_items
            .into_iter()
            .filter(|ti| {
                !before_ids.contains(&ti.id)
                    && fs_ops::strip_windows_verbatim_path(ti.original_path())
                        .to_string_lossy()
                        .to_lowercase()
                        == orig_lower
            })
            .collect();
        if new_matches.len() == 1 {
            let ti = new_matches.remove(0);
            let deletion_date = chrono::DateTime::from_timestamp(ti.time_deleted, 0)
                .map(|dt| {
                    dt.with_timezone(&Local)
                        .format("%Y-%m-%d %H:%M:%S")
                        .to_string()
                })
                .unwrap_or_default();
            let meta = trash::os_limited::metadata(&ti).ok();
            let is_dir = meta
                .as_ref()
                .is_some_and(|m| matches!(m.size, trash::TrashItemSize::Entries(_)));
            let size = meta
                .map(|m| match m.size {
                    trash::TrashItemSize::Bytes(b) => b,
                    trash::TrashItemSize::Entries(_) => 0,
                })
                .unwrap_or(0);
            let original_path = fs_ops::strip_windows_verbatim_path(ti.original_path());
            let trash_name = ti.name.to_string_lossy().into_owned();
            return Ok(Some(TrashEntryId {
                trash_root: PathBuf::new(),
                trash_name,
                recycle_id: Some(ti.id),
                original_path,
                deletion_date,
                is_dir,
                is_symlink: false,
                size,
                dev: 0,
                ino: 0,
            }));
        }
        return Ok(None);
    }
    #[cfg(not(windows))]
    {
    let Some(root) = trash_root_dir() else {
        fs_ops::trash_item(path)?;
        return Ok(None);
    };

    match trash_item_in(path, &root) {
        Ok(id) => Ok(Some(id)),
        Err(_) => {
            let orig = canonical_original_path(path)?;
            let before_roots = discover_trash_roots();
            let before_paths: HashSet<PathBuf> = list_trash_items_in_roots(&before_roots)
                .into_iter()
                .map(|i| i.trashed_path)
                .collect();
            fs_ops::trash_item(path)?;

            // Re-discover roots in case `trash::delete` just created `<mount>/.Trash-$UID`.
            let after_roots = discover_trash_roots();
            let new_matches: Vec<(PathBuf, TrashItem)> = after_roots
                .into_iter()
                .flat_map(|r| {
                    list_trash_items_in(&r)
                        .into_iter()
                        .map(move |item| (r.clone(), item))
                })
                .filter(|(_, i)| !before_paths.contains(&i.trashed_path) && i.original_path == orig)
                .collect();
            if new_matches.len() == 1 {
                let (matched_root, item) = &new_matches[0];
                let name_os = item
                    .trashed_path
                    .file_name()
                    .map(|n| n.to_os_string())
                    .unwrap_or_else(|| std::ffi::OsString::from(&item.trash_name));
                let id = entry_id_from_disk(
                    matched_root,
                    name_os,
                    item.original_path.clone(),
                    item.deletion_date.clone(),
                    &item.trashed_path,
                )?;
                Ok(Some(id))
            } else {
                Ok(None)
            }
        }
    }
    }
}

/// Restores ONLY the exact Trash record identified by `id`, verifying that `.trashinfo`
/// metadata and the trashed payload's type, size, and inode still match before moving.
pub fn restore_trash_entry(id: &TrashEntryId) -> Result<PathBuf, String> {
    #[cfg(unix)]
    let (trashed_path, info_path) = {
        let mut info_name = id.trash_name_os.clone();
        info_name.push(".trashinfo");
        (
            id.trash_root.join("files").join(&id.trash_name_os),
            id.trash_root.join("info").join(info_name),
        )
    };
    #[cfg(not(unix))]
    let (trashed_path, info_path) = (
        id.trash_root.join("files").join(&id.trash_name),
        id.trash_root
            .join("info")
            .join(format!("{}.trashinfo", id.trash_name)),
    );
    let rel_base = relative_base_for_trash_root(&id.trash_root);

    let (parsed_orig, parsed_date) =
        parse_trashinfo_with_base(&info_path, rel_base.as_deref()).ok_or_else(|| {
            format!(
                "Cannot restore {}: missing or invalid Trash metadata (.trashinfo)",
                id.trash_name
            )
        })?;
    if parsed_orig != id.original_path || parsed_date != id.deletion_date {
        return Err(format!(
            "Refused to restore {}: Trash metadata no longer matches the recorded deletion",
            id.trash_name
        ));
    }

    let meta = fs::symlink_metadata(&trashed_path).map_err(|e| {
        format!(
            "Cannot restore {}: trashed entry is no longer present ({e})",
            id.trash_name
        )
    })?;
    let actual_is_dir = meta.is_dir();
    let actual_is_symlink = meta.file_type().is_symlink();
    let actual_size = if actual_is_dir { 0 } else { meta.len() };
    #[cfg(unix)]
    let identity_changed = meta.dev() != id.dev || meta.ino() != id.ino;
    #[cfg(not(unix))]
    let identity_changed = false;
    if actual_is_dir != id.is_dir
        || actual_is_symlink != id.is_symlink
        || actual_size != id.size
        || identity_changed
    {
        return Err(format!(
            "Refused to restore {}: Trash entry contents or identity changed",
            id.trash_name
        ));
    }

    let item = TrashItem {
        trash_name: id.trash_name.clone(),
        trashed_path,
        info_path,
        original_path: parsed_orig,
        deletion_date: parsed_date,
        is_dir: actual_is_dir,
        size: actual_size,
    };
    restore_trash_item(&item)
}

/// Restores a trashed entry matched by `original_path` across all provided Trash roots,
/// explicitly declining restoration if multiple versions share the newest deletion timestamp.
pub fn restore_by_original_path_in_roots(
    roots: &[PathBuf],
    original_path: &Path,
) -> Result<PathBuf, String> {
    let matches: Vec<TrashItem> = list_trash_items_in_roots(roots)
        .into_iter()
        .filter(|ti| ti.original_path == original_path)
        .collect();
    if matches.is_empty() {
        return Err(format!(
            "Cannot restore {}: no matching entry found in Trash",
            original_path.display()
        ));
    }
    if matches.len() > 1 {
        if matches.iter().any(|m| m.deletion_date.is_empty()) {
            return Err(format!(
                "Ambiguous Trash restoration for {}: multiple versions exist with missing timestamps; restore directly from Trash",
                original_path.display()
            ));
        }
        let newest_date = &matches[0].deletion_date;
        let tied = matches
            .iter()
            .filter(|m| &m.deletion_date == newest_date)
            .count();
        if tied > 1 {
            return Err(format!(
                "Ambiguous Trash restoration for {}: {tied} versions share deletion timestamp {newest_date}; restore the desired version directly from Trash",
                original_path.display()
            ));
        }
    }
    restore_trash_item(&matches[0])
}

/// Restores a trashed record using its exact [`TrashEntryId`] when available, or falls
/// back to unambiguous original-path lookup across home + per-volume Trash roots
/// (declining if multiple versions share the newest deletion timestamp).
pub fn restore_trashed_record(
    id: Option<&TrashEntryId>,
    original_path: &Path,
) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let clean_orig = fs_ops::strip_windows_verbatim_path(original_path.to_path_buf());
        let clean_orig_lower = clean_orig.to_string_lossy().to_lowercase();
        let list = trash::os_limited::list()
            .map_err(|e| format!("Failed to read Recycle Bin: {e}"))?;
        if let Some(entry_id) = id
            && let Some(ref rid) = entry_id.recycle_id
        {
            let target = list
                .into_iter()
                .find(|ti| &ti.id == rid)
                .ok_or_else(|| format!("Recycle Bin item '{}' no longer exists", entry_id.trash_name))?;
            let dst = fs_ops::strip_windows_verbatim_path(target.original_path());
            trash::os_limited::restore_all([target])
                .map_err(|e| format!("Restore failed for {}: {e}", entry_id.trash_name))?;
            return Ok(dst);
        }
        let mut matches: Vec<_> = list
            .into_iter()
            .filter(|ti| {
                fs_ops::strip_windows_verbatim_path(ti.original_path())
                    .to_string_lossy()
                    .to_lowercase()
                    == clean_orig_lower
            })
            .collect();
        if matches.is_empty() {
            return Err(format!("Cannot find {} in Recycle Bin", clean_orig.display()));
        }
        matches.sort_by_key(|ti| std::cmp::Reverse(ti.time_deleted));
        let newest_time = matches[0].time_deleted;
        let tied = matches
            .iter()
            .filter(|m| m.time_deleted == newest_time)
            .count();
        if tied > 1 {
            return Err(format!(
                "Ambiguous Recycle Bin restoration for {}: {tied} versions share deletion timestamp; restore the desired version directly from Trash",
                clean_orig.display()
            ));
        }
        let target = matches.remove(0);
        let dst = fs_ops::strip_windows_verbatim_path(target.original_path());
        trash::os_limited::restore_all([target])
            .map_err(|e| format!("Restore failed for {}: {e}", clean_orig.display()))?;
        return Ok(dst);
    }
    #[cfg(not(windows))]
    {
    if let Some(entry_id) = id {
        return restore_trash_entry(entry_id);
    }
    let roots = discover_trash_roots();
    if roots.is_empty() {
        return Err("Cannot locate Trash directory".to_owned());
    }
    restore_by_original_path_in_roots(&roots, original_path)
    }
}

/// Restores a trashed item to its original path (recreating parent dirs and avoiding overwrites).
pub fn restore_trash_item(item: &TrashItem) -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        let list = trash::os_limited::list()
            .map_err(|e| format!("Failed to read Recycle Bin: {e}"))?;
        let target = list
            .into_iter()
            .find(|ti| PathBuf::from(&ti.id) == item.trashed_path)
            .ok_or_else(|| format!("Recycle Bin item '{}' no longer exists", item.trash_name))?;
        let dst = fs_ops::strip_windows_verbatim_path(target.original_path());
        trash::os_limited::restore_all([target])
            .map_err(|e| format!("Restore failed for {}: {e}", item.trash_name))?;
        return Ok(dst);
    }
    #[cfg(not(windows))]
    {
    let parent = item
        .original_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| {
            format!(
                "Cannot restore {}: missing original path metadata (.trashinfo)",
                item.trash_name
            )
        })?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Cannot recreate {}: {e}", parent.display()))?;

    let fallback_name = std::ffi::OsString::from(&item.trash_name);
    let file_name_os = item
        .original_path
        .file_name()
        .unwrap_or(fallback_name.as_os_str());

    let dst = fs_ops::unique_destination_os(parent, file_name_os);
    fs_ops::move_item(&item.trashed_path, &dst)
        .map_err(|e| format!("Restore failed for {}: {e}", item.trash_name))?;
    fs_ops::sync_parent_dir(&dst)
        .map_err(|e| format!("Restore failed syncing {}: {e}", parent.display()))?;
    let _ = fs::remove_file(&item.info_path);
    let _ = fs_ops::sync_parent_dir(&item.info_path);
    Ok(dst)
    }
}

/// Batch-restores multiple trashed items, calling `trash::os_limited::list()` only once on Windows.
pub fn restore_trash_items(items: &[TrashItem]) -> Vec<Result<PathBuf, String>> {
    if items.is_empty() {
        return Vec::new();
    }
    #[cfg(windows)]
    {
        let list = match trash::os_limited::list() {
            Ok(list) => list,
            Err(e) => {
                let msg = format!("Failed to read Recycle Bin: {e}");
                return vec![Err(msg); items.len()];
            }
        };
        let mut by_id: std::collections::HashMap<PathBuf, trash::TrashItem> = list
            .into_iter()
            .map(|ti| (PathBuf::from(&ti.id), ti))
            .collect();
        let mut results = Vec::with_capacity(items.len());
        for item in items {
            let Some(target) = by_id.remove(&item.trashed_path) else {
                results.push(Err(format!(
                    "Recycle Bin item '{}' no longer exists",
                    item.trash_name
                )));
                continue;
            };
            let dst = fs_ops::strip_windows_verbatim_path(target.original_path());
            match trash::os_limited::restore_all([target]) {
                Ok(()) => results.push(Ok(dst)),
                Err(e) => results.push(Err(format!("Restore failed for {}: {e}", item.trash_name))),
            }
        }
        return results;
    }
    #[cfg(not(windows))]
    {
        items.iter().map(restore_trash_item).collect()
    }
}

/// Permanently deletes a single trashed item and its `.trashinfo` metadata file.
pub fn delete_trash_item_permanently(item: &TrashItem) -> Result<(), String> {
    #[cfg(windows)]
    {
        let list = trash::os_limited::list()
            .map_err(|e| format!("Failed to read Recycle Bin: {e}"))?;
        let target = list
            .into_iter()
            .find(|ti| PathBuf::from(&ti.id) == item.trashed_path)
            .ok_or_else(|| format!("Recycle Bin item '{}' no longer exists", item.trash_name))?;
        trash::os_limited::purge_all([target])
            .map_err(|e| format!("Delete failed for {}: {e}", item.trash_name))?;
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        fs_ops::delete_permanently(&item.trashed_path)
            .map_err(|e| format!("Delete failed for {}: {e}", item.trash_name))?;
        let _ = fs::remove_file(&item.info_path);
        Ok(())
    }
}

/// Empties the user's Trash (FreeDesktop Trash on Linux, Recycle Bin on Windows).
pub fn empty_trash() -> Result<usize, String> {
    #[cfg(windows)]
    {
        let list = trash::os_limited::list()
            .map_err(|e| format!("Failed to read Recycle Bin: {e}"))?;
        let count = list.len();
        if count > 0 {
            trash::os_limited::purge_all(list)
                .map_err(|e| format!("Empty Recycle Bin failed: {e}"))?;
        }
        return Ok(count);
    }
    #[cfg(not(windows))]
    {
        let roots = discover_trash_roots();
        if roots.is_empty() {
            return Err("Cannot locate Trash directory".to_owned());
        }
        empty_trash_in_roots(&roots)
    }
}

/// Empties all specified Trash roots, aggregating removed counts and any partial errors.
pub fn empty_trash_in_roots(roots: &[PathBuf]) -> Result<usize, String> {
    let mut total_removed = 0usize;
    let mut errors = Vec::new();
    for root in roots {
        match empty_trash_in(root) {
            Ok(n) => total_removed = total_removed.saturating_add(n),
            Err(e) => errors.push(e),
        }
    }
    if errors.is_empty() {
        Ok(total_removed)
    } else {
        Err(format!(
            "Emptied {total_removed} item(s), with errors: {}",
            errors.join(" | ")
        ))
    }
}

pub fn empty_trash_in(trash_root: &Path) -> Result<usize, String> {
    let mut removed = 0usize;
    let mut errors = Vec::new();
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");

    if let Ok(rd) = fs::read_dir(&files_dir) {
        for entry in rd.flatten() {
            let entry_path = entry.path();
            match fs_ops::delete_permanently(&entry_path) {
                Ok(()) => {
                    removed += 1;
                    let mut info_name = entry.file_name();
                    info_name.push(".trashinfo");
                    let _ = fs::remove_file(info_dir.join(info_name));
                }
                Err(e) => {
                    errors.push(format!("{}: {e}", entry_path.display()));
                }
            }
        }
    }

    // Clean up orphaned `.trashinfo` files whose payload no longer exists in `files/`.
    if let Ok(rd) = fs::read_dir(&info_dir) {
        for entry in rd.flatten() {
            let p = entry.path();
            let name = entry.file_name();
            #[cfg(unix)]
            let keep = {
                use std::os::unix::ffi::OsStringExt;
                name.as_bytes()
                    .strip_suffix(b".trashinfo")
                    .is_some_and(|stem| {
                        fs::symlink_metadata(
                            files_dir.join(std::ffi::OsString::from_vec(stem.to_vec())),
                        )
                        .is_ok()
                    })
            };
            #[cfg(not(unix))]
            let keep = name
                .to_str()
                .and_then(|s| s.strip_suffix(".trashinfo"))
                .is_some_and(|stem| fs::symlink_metadata(files_dir.join(stem)).is_ok());
            if !keep {
                let _ = fs::remove_file(p);
            }
        }
    }

    if errors.is_empty() {
        Ok(removed)
    } else {
        Err(format!(
            "Emptied {removed} item(s), but {} failed: {}",
            errors.len(),
            errors.join("; ")
        ))
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn parse_trashinfo(info_path: &Path) -> Option<(PathBuf, String)> {
        parse_trashinfo_with_base(info_path, dirs::home_dir().as_deref())
    }

    fn restore_by_original_path_in(
        trash_root: &Path,
        original_path: &Path,
    ) -> Result<PathBuf, String> {
        restore_by_original_path_in_roots(&[trash_root.to_path_buf()], original_path)
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir()
            .join(format!("nautix-trash-test-{label}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn percent_decode_handles_spaces_and_unicode() {
        assert_eq!(percent_decode("/home/user/My%20Docs/caf%C3%A9.txt"), "/home/user/My Docs/café.txt");
        assert_eq!(percent_decode("plain%ZZname"), "plain%ZZname");
    }

    #[test]
    fn list_restore_and_empty_trash_roundtrip() {
        let base = temp_dir("roundtrip");
        let trash_root = base.join("Trash");
        let files_dir = trash_root.join("files");
        let info_dir = trash_root.join("info");
        let orig_dir = base.join("orig");
        fs::create_dir_all(&files_dir).unwrap();
        fs::create_dir_all(&info_dir).unwrap();

        let orig_file = orig_dir.join("hello world.txt");
        fs::write(files_dir.join("hello world.txt"), "payload").unwrap();
        let encoded = orig_file.display().to_string().replace(' ', "%20");
        fs::write(
            info_dir.join("hello world.txt.trashinfo"),
            format!("[Trash Info]\nPath={encoded}\nDeletionDate=2026-12-26T10:00:00\n"),
        )
        .unwrap();

        fs::write(files_dir.join("second.log"), "logdata").unwrap();
        fs::write(
            info_dir.join("second.log.trashinfo"),
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-12-26T11:00:00\n",
                orig_dir.join("second.log").display()
            ),
        )
        .unwrap();

        let items = list_trash_items_in(&trash_root);
        assert_eq!(items.len(), 2);
        // Sorted newest first
        assert_eq!(items[0].trash_name, "second.log");
        assert_eq!(items[1].trash_name, "hello world.txt");
        assert_eq!(items[1].original_path, orig_file);

        // Restore hello world.txt (recreates missing orig_dir automatically)
        let restored = restore_trash_item(&items[1]).unwrap();
        assert_eq!(restored, orig_file);
        assert_eq!(fs::read_to_string(&orig_file).unwrap(), "payload");
        assert!(!items[1].info_path.exists());

        // Empty remaining trash
        let emptied = empty_trash_in(&trash_root).unwrap();
        assert_eq!(emptied, 1);
        assert!(list_trash_items_in(&trash_root).is_empty());

        // Orphan item without .trashinfo returns a clear error instead of trying create_dir_all("")
        fs::write(files_dir.join("orphan.txt"), "data").unwrap();
        let orphans = list_trash_items_in(&trash_root);
        assert_eq!(orphans.len(), 1);
        let err = restore_trash_item(&orphans[0]).unwrap_err();
        assert!(err.contains(".trashinfo"), "unexpected error: {err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe06_exact_id_restores_right_version_when_two_trashed_within_a_second() {
        let base = temp_dir("safe06-exact-id");
        let trash_root = base.join("Trash");
        let work_dir = base.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let doc = work_dir.join("report 100%.txt");
        fs::write(&doc, b"version-one-bytes").unwrap();
        let mut id1 = trash_item_in(&doc, &trash_root).unwrap();
        assert!(!doc.exists());

        fs::write(&doc, b"version-two-longer-bytes").unwrap();
        let mut id2 = trash_item_in(&doc, &trash_root).unwrap();
        assert!(!doc.exists());
        assert_ne!(id1.trash_name, id2.trash_name);
        assert_eq!(id1.original_path, id2.original_path);

        // Pin both `.trashinfo` records to the exact same 1-second timestamp to simulate
        // trashing two versions within the same second deterministically.
        let same_raw_date = "2026-12-27T12:34:56";
        let same_norm_date = "2026-12-27 12:34:56";
        for id in [&mut id1, &mut id2] {
            let info = trash_root
                .join("info")
                .join(format!("{}.trashinfo", id.trash_name));
            fs::write(
                &info,
                format!(
                    "[Trash Info]\nPath={}\nDeletionDate={same_raw_date}\n",
                    percent_encode_path(&id.original_path)
                ),
            )
            .unwrap();
            id.deletion_date = same_norm_date.to_owned();
        }

        // Exact restoration of version 2 must restore version-two bytes, NOT version-one!
        let restored2 = restore_trash_entry(&id2).unwrap();
        assert_eq!(restored2, id2.original_path);
        assert_eq!(fs::read(&restored2).unwrap(), b"version-two-longer-bytes");
        assert_eq!(list_trash_items_in(&trash_root).len(), 1);

        // Exact restoration of version 1 restores to a unique sibling without clobbering version 2.
        let restored1 = restore_trash_entry(&id1).unwrap();
        assert_ne!(restored1, restored2);
        assert_eq!(fs::read(&restored1).unwrap(), b"version-one-bytes");
        assert_eq!(fs::read(&restored2).unwrap(), b"version-two-longer-bytes");
        assert!(list_trash_items_in(&trash_root).is_empty());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe06_path_only_restore_declines_ambiguous_same_second_versions() {
        let base = temp_dir("safe06-ambiguous");
        let trash_root = base.join("Trash");
        let work_dir = base.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let doc = work_dir.join("notes.txt");
        fs::write(&doc, b"first-version").unwrap();
        let id1 = trash_item_in(&doc, &trash_root).unwrap();
        fs::write(&doc, b"second-version").unwrap();
        let id2 = trash_item_in(&doc, &trash_root).unwrap();

        let same_raw_date = "2026-12-27T12:34:56";
        for id in [&id1, &id2] {
            let info = trash_root
                .join("info")
                .join(format!("{}.trashinfo", id.trash_name));
            fs::write(
                &info,
                format!(
                    "[Trash Info]\nPath={}\nDeletionDate={same_raw_date}\n",
                    percent_encode_path(&id.original_path)
                ),
            )
            .unwrap();
        }

        let err = restore_by_original_path_in(&trash_root, &id1.original_path).unwrap_err();
        assert!(
            err.contains("Ambiguous"),
            "must explicitly decline ambiguous same-second restore: {err}"
        );
        assert!(!doc.exists(), "ambiguous restore must not write anything");
        assert_eq!(
            list_trash_items_in(&trash_root).len(),
            2,
            "both Trash entries must remain untouched"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe06_exact_id_refuses_tampered_or_replaced_entry() {
        let base = temp_dir("safe06-tampered");
        let trash_root = base.join("Trash");
        let work_dir = base.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        let doc = work_dir.join("secret.txt");
        fs::write(&doc, b"original-bytes").unwrap();
        let id = trash_item_in(&doc, &trash_root).unwrap();

        // Replace payload inside Trash with different contents/inode under the same trash_name
        let trashed_file = trash_root.join("files").join(&id.trash_name);
        let decoy = trash_root.join("files").join(".inode-decoy");
        fs::write(&decoy, b"hold-inode").unwrap();
        fs::remove_file(&trashed_file).unwrap();
        fs::write(&trashed_file, b"tampered-payload-bytes").unwrap();

        let err = restore_trash_entry(&id).unwrap_err();
        assert!(
            err.contains("Refused to restore"),
            "tampered entry must be refused: {err}"
        );
        assert!(!doc.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe06_xdg_data_home_trash_item_with_id_roundtrip() {
        // Only run the env-backed `trash_item_with_id` / `restore_trashed_record` roundtrip
        // when `XDG_DATA_HOME` is explicitly isolated in a temp directory (never touch real Trash).
        let Some(xdg_data) = std::env::var_os("XDG_DATA_HOME").map(PathBuf::from) else {
            return;
        };
        let Some(root) = trash_root_dir() else {
            return;
        };
        if !root.starts_with(&xdg_data) {
            return;
        }

        let work = temp_dir("safe06-xdg-roundtrip");
        let file = work.join("café notes.txt");
        fs::write(&file, b"xdg-v1").unwrap();
        let id1 = trash_item_with_id(&file).unwrap().expect("exact TrashEntryId");
        assert!(!file.exists());

        fs::write(&file, b"xdg-v2").unwrap();
        let id2 = trash_item_with_id(&file).unwrap().expect("exact TrashEntryId");
        assert!(!file.exists());
        assert_ne!(id1.trash_name, id2.trash_name);

        let restored = restore_trashed_record(Some(&id2), &id2.original_path).unwrap();
        assert_eq!(fs::read(&restored).unwrap(), b"xdg-v2");

        // Clean up remaining v1 from isolated Trash
        let _ = restore_trashed_record(Some(&id1), &id1.original_path);
        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn parse_trashinfo_rejects_parent_dir_traversal_in_relative_path() {
        let base = temp_dir("rel-traversal");
        let bad_info = base.join("escape.trashinfo");
        fs::write(
            &bad_info,
            "[Trash Info]\nPath=../../etc/passwd\nDeletionDate=2026-12-31T00:00:00\n",
        )
        .unwrap();
        assert!(parse_trashinfo(&bad_info).is_none());

        let ok_info = base.join("ok.trashinfo");
        fs::write(
            &ok_info,
            "[Trash Info]\nPath=Documents/notes.txt\nDeletionDate=2026-12-31T00:00:00\n",
        )
        .unwrap();
        assert!(parse_trashinfo(&ok_info).is_some());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn empty_trash_in_continues_past_unremovable_item_and_preserves_its_trashinfo() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        let base = temp_dir("empty-partial");
        let trash_root = base.join("Trash");
        let files_dir = trash_root.join("files");
        let info_dir = trash_root.join("info");
        fs::create_dir_all(&files_dir).unwrap();
        fs::create_dir_all(&info_dir).unwrap();

        let removable = files_dir.join("deletable.txt");
        fs::write(&removable, b"ok").unwrap();
        fs::write(
            info_dir.join("deletable.txt.trashinfo"),
            "[Trash Info]\nPath=/tmp/deletable.txt\nDeletionDate=2026-12-31T00:00:00\n",
        )
        .unwrap();

        let locked_dir = files_dir.join("locked_dir");
        fs::create_dir(&locked_dir).unwrap();
        fs::write(locked_dir.join("inner.txt"), b"stuck").unwrap();
        fs::write(
            info_dir.join("locked_dir.trashinfo"),
            "[Trash Info]\nPath=/tmp/locked_dir\nDeletionDate=2026-12-31T00:00:00\n",
        )
        .unwrap();
        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o555)).unwrap();

        let err = empty_trash_in(&trash_root).unwrap_err();
        assert!(err.contains("Emptied 1 item(s)"));
        assert!(!removable.exists(), "deletable item should have been removed");
        assert!(
            !info_dir.join("deletable.txt.trashinfo").exists(),
            "removed item's trashinfo should be removed"
        );
        assert!(
            info_dir.join("locked_dir.trashinfo").exists(),
            "failed item's trashinfo must be preserved"
        );

        fs::set_permissions(&locked_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn per_volume_trash_discovery_aggregation_relative_path_and_empty() {
        let base = temp_dir("per-volume-trash");
        let uid = unsafe { libc::geteuid() };

        // Home trash
        let home_trash = base.join("home_trash");
        fs::create_dir_all(home_trash.join("files")).unwrap();
        fs::create_dir_all(home_trash.join("info")).unwrap();
        let home_orig = base.join("home_doc.txt");
        fs::write(home_trash.join("files/home_doc.txt"), b"from-home").unwrap();
        fs::write(
            home_trash.join("info/home_doc.txt.trashinfo"),
            format!(
                "[Trash Info]\nPath={}\nDeletionDate=2026-12-30T10:00:00\n",
                percent_encode_path(&home_orig)
            ),
        )
        .unwrap();

        // External volume 1 with `.Trash-$UID` and relative Path= per FreeDesktop spec
        let vol1 = base.join("vol1");
        let vol1_trash = vol1.join(format!(".Trash-{uid}"));
        fs::create_dir_all(vol1_trash.join("files")).unwrap();
        fs::create_dir_all(vol1_trash.join("info")).unwrap();
        fs::write(vol1_trash.join("files/usb_note.txt"), b"from-usb").unwrap();
        fs::write(
            vol1_trash.join("info/usb_note.txt.trashinfo"),
            "[Trash Info]\nPath=docs/usb_note.txt\nDeletionDate=2026-12-31T12:00:00\n",
        )
        .unwrap();

        // External volume 2 with sticky-bit `.Trash/$UID`
        let vol2 = base.join("vol2");
        let vol2_shared = vol2.join(".Trash");
        let vol2_trash = vol2_shared.join(uid.to_string());
        fs::create_dir_all(vol2_trash.join("files")).unwrap();
        fs::create_dir_all(vol2_trash.join("info")).unwrap();
        fs::set_permissions(&vol2_shared, fs::Permissions::from_mode(0o1777)).unwrap();
        fs::write(vol2_trash.join("files/shared.log"), b"shared-trash").unwrap();
        fs::write(
            vol2_trash.join("info/shared.log.trashinfo"),
            "[Trash Info]\nPath=logs/shared.log\nDeletionDate=2026-12-29T08:00:00\n",
        )
        .unwrap();

        // Synthetic /proc/mounts with virtual FS, GVFS, real volumes, and duplicate bind mount
        let fake_mounts = format!(
            "proc /proc proc rw 0 0\n\
             tmpfs /tmp tmpfs rw 0 0\n\
             gvfsd-fuse /run/user/{uid}/gvfs fuse.gvfsd-fuse rw 0 0\n\
             /dev/sdb1 {} ext4 rw 0 0\n\
             /dev/sdb1 {} ext4 rw 0 0\n\
             /dev/sdc1 {} ext4 rw 0 0\n",
            vol1.display(),
            vol1.display(),
            vol2.display(),
        );
        let discovered =
            discover_volume_trash_roots_from_mounts(&fake_mounts, uid, Some(&home_trash));
        assert_eq!(discovered.len(), 3, "expected home + vol1 + vol2 deduped: {discovered:?}");
        assert!(discovered.contains(&home_trash));
        assert!(discovered.contains(&vol1_trash));
        assert!(discovered.contains(&vol2_trash));

        // Aggregate list & count across all 3 roots
        assert_eq!(trash_item_count_in_roots(&discovered), 3);
        let items = list_trash_items_in_roots(&discovered);
        assert_eq!(items.len(), 3);
        // Newest first: usb_note.txt (Dec 31) -> home_doc.txt (Dec 30) -> shared.log (Dec 29)
        assert_eq!(items[0].trash_name, "usb_note.txt");
        // Relative Path= in per-volume .Trash-$UID resolves against volume mount point, NOT $HOME!
        assert_eq!(items[0].original_path, vol1.join("docs/usb_note.txt"));
        assert_eq!(items[1].trash_name, "home_doc.txt");
        assert_eq!(items[2].trash_name, "shared.log");
        assert_eq!(items[2].original_path, vol2.join("logs/shared.log"));

        // Restore by original path across roots restores the per-volume item to vol1/docs/usb_note.txt
        let restored =
            restore_by_original_path_in_roots(&discovered, &vol1.join("docs/usb_note.txt"))
                .unwrap();
        assert_eq!(restored, vol1.join("docs/usb_note.txt"));
        assert_eq!(fs::read(&restored).unwrap(), b"from-usb");
        assert_eq!(trash_item_count_in_roots(&discovered), 2);

        // Empty trash across all roots removes remaining 2 items from both home and vol2
        let emptied = empty_trash_in_roots(&discovered).unwrap();
        assert_eq!(emptied, 2);
        assert_eq!(trash_item_count_in_roots(&discovered), 0);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn non_utf8_unix_filename_and_max_len_survive_trash_and_restore() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let base = temp_dir("raw-bytes-trash");
        let trash_root = base.join("Trash");
        let work_dir = base.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        // 1. Non-UTF-8 raw Unix filename roundtrips through trash_item_in, list, and restore.
        let raw_name = OsString::from_vec(b"latin1_caf\xe9.txt".to_vec());
        let raw_file = work_dir.join(&raw_name);
        fs::write(&raw_file, b"raw-payload").unwrap();
        let id = trash_item_in(&raw_file, &trash_root).unwrap();
        assert!(!raw_file.exists());
        assert_eq!(id.original_path, raw_file);

        let listed = list_trash_items_in(&trash_root);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].original_path, raw_file);

        // Ensure orphan cleanup in empty_trash_in preserves non-UTF-8 trashinfo when payload exists.
        let restored = restore_trash_entry(&id).unwrap();
        assert_eq!(restored, raw_file);
        assert_eq!(restored.file_name().unwrap().as_bytes(), b"latin1_caf\xe9.txt");
        assert_eq!(fs::read(&restored).unwrap(), b"raw-payload");

        // 2. 255-byte filename does not overflow NAME_MAX when appending `.trashinfo`.
        let max_name = format!("{}.txt", "z".repeat(251));
        assert_eq!(max_name.len(), 255);
        let max_file = work_dir.join(&max_name);
        fs::write(&max_file, b"max-len-v1").unwrap();
        let max_id1 = trash_item_in(&max_file, &trash_root).unwrap();
        assert!(max_id1.trash_name_os.as_bytes().len() <= 245);

        fs::write(&max_file, b"max-len-v2").unwrap();
        let max_id2 = trash_item_in(&max_file, &trash_root).unwrap();
        assert!(max_id2.trash_name_os.as_bytes().len() <= 245);
        assert_ne!(max_id1.trash_name_os, max_id2.trash_name_os);

        let max_restored = restore_trash_entry(&max_id2).unwrap();
        assert_eq!(max_restored, max_file);
        assert_eq!(fs::read(&max_restored).unwrap(), b"max-len-v2");
        let _ = restore_trash_entry(&max_id1).unwrap();

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn batch2b_mutant_killers_trash_validation_encoding_and_canonical_parent() {
        let base = temp_dir("b2b-killers");
        let uid = unsafe { libc::geteuid() };

        // 1. is_valid_owned_trash_dir rejects symlinked root, regular file, and symlinked `files/`.
        let real_trash = base.join("real_trash");
        fs::create_dir_all(real_trash.join("files")).unwrap();
        assert!(is_valid_owned_trash_dir(&real_trash, uid).is_some());

        let sym_root = base.join("sym_trash");
        std::os::unix::fs::symlink(&real_trash, &sym_root).unwrap();
        assert!(is_valid_owned_trash_dir(&sym_root, uid).is_none());

        let reg_file = base.join("not_dir");
        fs::write(&reg_file, b"x").unwrap();
        assert!(is_valid_owned_trash_dir(&reg_file, uid).is_none());

        let bad_files_trash = base.join("bad_files_trash");
        fs::create_dir_all(&bad_files_trash).unwrap();
        let other_dir = base.join("other_dir");
        fs::create_dir_all(&other_dir).unwrap();
        std::os::unix::fs::symlink(&other_dir, bad_files_trash.join("files")).unwrap();
        assert!(is_valid_owned_trash_dir(&bad_files_trash, uid).is_none());

        // 2. parse_trashinfo_with_base rejects empty Path and NUL-byte Path.
        let empty_info = base.join("empty.trashinfo");
        fs::write(&empty_info, b"[Trash Info]\nPath=\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
        assert!(parse_trashinfo_with_base(&empty_info, None).is_none());

        let nul_info = base.join("nul.trashinfo");
        fs::write(&nul_info, b"[Trash Info]\nPath=a%00b\nDeletionDate=2026-01-01T00:00:00\n").unwrap();
        assert!(parse_trashinfo_with_base(&nul_info, None).is_none());

        // 3. percent_encode_path preserves unreserved ASCII and encodes spaces/specials.
        assert_eq!(
            percent_encode_path(Path::new("/a-b_c.d~e/f g%h")),
            "/a-b_c.d~e/f%20g%25h"
        );

        // 4. canonical_original_path resolves bare relative filename against current_dir.
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(
            canonical_original_path(Path::new("bare.txt")).unwrap(),
            fs::canonicalize(&cwd).unwrap_or(cwd).join("bare.txt")
        );

        let _ = fs::remove_dir_all(&base);
    }
}
