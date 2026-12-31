use std::collections::HashSet;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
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

pub fn list_trash_items() -> Vec<TrashItem> {
    let Some(root) = trash_root_dir() else {
        return Vec::new();
    };
    list_trash_items_in(&root)
}

pub fn trash_item_count() -> usize {
    let Some(root) = trash_root_dir() else {
        return 0;
    };
    let files_dir = root.join("files");
    fs::read_dir(files_dir)
        .map(|rd| rd.flatten().count())
        .unwrap_or(0)
}

pub fn list_trash_items_in(trash_root: &Path) -> Vec<TrashItem> {
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    let Ok(rd) = fs::read_dir(&files_dir) else {
        return Vec::new();
    };

    let mut items = Vec::new();
    for entry in rd.flatten() {
        let trashed_path = entry.path();
        let trash_name = entry.file_name().to_string_lossy().into_owned();
        let info_path = info_dir.join(format!("{trash_name}.trashinfo"));

        let (original_path, deletion_date) = parse_trashinfo(&info_path)
            .unwrap_or_else(|| (PathBuf::from(&trash_name), String::new()));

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

fn parse_trashinfo(info_path: &Path) -> Option<(PathBuf, String)> {
    let content = fs::read_to_string(info_path).ok()?;
    let mut raw_path = None;
    let mut del_date = String::new();

    for line in content.lines() {
        if let Some(rest) = line.strip_prefix("Path=") {
            raw_path = Some(percent_decode(rest.trim()));
        } else if let Some(rest) = line.strip_prefix("DeletionDate=") {
            del_date = rest.trim().replace('T', " ");
        }
    }

    let path_str = raw_path?;
    if path_str.is_empty() || path_str.contains('\0') {
        return None;
    }
    let path = if path_str.starts_with('/') {
        PathBuf::from(path_str)
    } else {
        let rel = Path::new(&path_str);
        if rel
            .components()
            .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
        {
            return None;
        }
        if let Some(home) = dirs::home_dir() {
            home.join(rel)
        } else {
            rel.to_path_buf()
        }
    };
    Some((path, del_date))
}

pub fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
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
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode_path(path: &Path) -> String {
    let bytes = path.as_os_str().as_bytes();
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
    trash_name: String,
    original_path: PathBuf,
    deletion_date: String,
    trashed_path: &Path,
) -> Result<TrashEntryId, String> {
    let meta = fs::symlink_metadata(trashed_path)
        .map_err(|e| format!("Cannot stat trashed entry {}: {e}", trashed_path.display()))?;
    let is_dir = meta.is_dir();
    let is_symlink = meta.file_type().is_symlink();
    let size = if is_dir { 0 } else { meta.len() };
    Ok(TrashEntryId {
        trash_root: trash_root.to_path_buf(),
        trash_name,
        original_path,
        deletion_date,
        is_dir,
        is_symlink,
        size,
        dev: meta.dev(),
        ino: meta.ino(),
    })
}

/// Moves `path` into an explicit FreeDesktop Trash root (`<trash_root>/{files,info}`)
/// atomically and returns the exact [`TrashEntryId`] for unambiguous restoration.
pub fn trash_item_in(path: &Path, trash_root: &Path) -> Result<TrashEntryId, String> {
    if let Err(e) = fs::symlink_metadata(path) {
        return Err(format!("Cannot trash {}: {e}", path.display()));
    }
    let original_path = canonical_original_path(path)?;
    let base_name = path
        .file_name()
        .ok_or_else(|| format!("Invalid file name: {}", path.display()))?
        .to_string_lossy()
        .into_owned();

    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");
    let created_root = !trash_root.exists();
    fs::create_dir_all(&files_dir)
        .map_err(|e| format!("Cannot create {}: {e}", files_dir.display()))?;
    fs::create_dir_all(&info_dir)
        .map_err(|e| format!("Cannot create {}: {e}", info_dir.display()))?;
    if created_root {
        let _ = fs::set_permissions(trash_root, fs::Permissions::from_mode(0o700));
    }

    let raw_date = Local::now().format("%Y-%m-%dT%H:%M:%S").to_string();
    let deletion_date = raw_date.replace('T', " ");
    let trashinfo_body = format!(
        "[Trash Info]\nPath={}\nDeletionDate={raw_date}\n",
        percent_encode_path(&original_path)
    );

    // Per FreeDesktop Trash spec, atomically create `.trashinfo` with O_CREAT|O_EXCL
    // before moving the payload into `files/<trash_name>` to eliminate races.
    let mut allocated = None;
    for attempt in 0u32..100_000 {
        let candidate = if attempt == 0 {
            base_name.clone()
        } else {
            format!("{base_name}.{}", attempt + 1)
        };
        let candidate_files = files_dir.join(&candidate);
        if fs::symlink_metadata(&candidate_files).is_ok() {
            continue;
        }
        let candidate_info = info_dir.join(format!("{candidate}.trashinfo"));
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
                allocated = Some((candidate, candidate_files, candidate_info));
                break;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!("Failed creating {}: {e}", candidate_info.display()));
            }
        }
    }

    let Some((trash_name, trashed_path, info_path)) = allocated else {
        return Err(format!(
            "Could not allocate unique Trash name for {base_name}"
        ));
    };

    match fs_ops::rename_no_replace(path, &trashed_path) {
        Ok(()) => entry_id_from_disk(
            trash_root,
            trash_name,
            original_path,
            deletion_date,
            &trashed_path,
        ),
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
    let Some(root) = trash_root_dir() else {
        fs_ops::trash_item(path)?;
        return Ok(None);
    };

    match trash_item_in(path, &root) {
        Ok(id) => Ok(Some(id)),
        Err(_) => {
            let orig = canonical_original_path(path)?;
            let before_names: HashSet<String> = list_trash_items_in(&root)
                .into_iter()
                .map(|i| i.trash_name)
                .collect();
            fs_ops::trash_item(path)?;

            let new_matches: Vec<TrashItem> = list_trash_items_in(&root)
                .into_iter()
                .filter(|i| !before_names.contains(&i.trash_name) && i.original_path == orig)
                .collect();
            if new_matches.len() == 1 {
                let item = &new_matches[0];
                let id = entry_id_from_disk(
                    &root,
                    item.trash_name.clone(),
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

/// Restores ONLY the exact Trash record identified by `id`, verifying that `.trashinfo`
/// metadata and the trashed payload's type, size, and inode still match before moving.
pub fn restore_trash_entry(id: &TrashEntryId) -> Result<PathBuf, String> {
    let trashed_path = id.trash_root.join("files").join(&id.trash_name);
    let info_path = id
        .trash_root
        .join("info")
        .join(format!("{}.trashinfo", id.trash_name));

    let (parsed_orig, parsed_date) = parse_trashinfo(&info_path).ok_or_else(|| {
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
    if actual_is_dir != id.is_dir
        || actual_is_symlink != id.is_symlink
        || actual_size != id.size
        || meta.dev() != id.dev
        || meta.ino() != id.ino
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

/// Restores a trashed entry matched by `original_path` inside `trash_root`, explicitly
/// declining restoration if multiple versions share the newest deletion timestamp
/// (e.g., two versions of the same path trashed within a second) or lack timestamps.
pub fn restore_by_original_path_in(
    trash_root: &Path,
    original_path: &Path,
) -> Result<PathBuf, String> {
    let matches: Vec<TrashItem> = list_trash_items_in(trash_root)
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
/// back to unambiguous original-path lookup (declining if multiple versions share the
/// newest deletion timestamp).
pub fn restore_trashed_record(
    id: Option<&TrashEntryId>,
    original_path: &Path,
) -> Result<PathBuf, String> {
    if let Some(entry_id) = id {
        return restore_trash_entry(entry_id);
    }
    let root = trash_root_dir().ok_or_else(|| "Cannot locate Trash directory".to_owned())?;
    restore_by_original_path_in(&root, original_path)
}

/// Restores a trashed item to its original path (recreating parent dirs and avoiding overwrites).
pub fn restore_trash_item(item: &TrashItem) -> Result<PathBuf, String> {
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

    let file_name = item
        .original_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| item.trash_name.clone());

    let dst = fs_ops::unique_destination(parent, &file_name);
    fs_ops::move_item(&item.trashed_path, &dst)
        .map_err(|e| format!("Restore failed for {}: {e}", item.trash_name))?;
    let _ = fs::remove_file(&item.info_path);
    Ok(dst)
}

/// Permanently deletes a single trashed item and its `.trashinfo` metadata file.
pub fn delete_trash_item_permanently(item: &TrashItem) -> Result<(), String> {
    fs_ops::delete_permanently(&item.trashed_path)
        .map_err(|e| format!("Delete failed for {}: {e}", item.trash_name))?;
    let _ = fs::remove_file(&item.info_path);
    Ok(())
}

/// Empties the user's FreeDesktop Trash directory.
pub fn empty_trash() -> Result<usize, String> {
    let Some(root) = trash_root_dir() else {
        return Err("Cannot locate Trash directory".to_owned());
    };
    empty_trash_in(&root)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir()
            .join(format!("rust-fm-trash-test-{label}-{nanos}-{n}"));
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
        fs::remove_file(&trashed_file).unwrap();
        fs::write(&trashed_file, b"tampered-bytes").unwrap();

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
}
