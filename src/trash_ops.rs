use std::fs;
use std::path::{Path, PathBuf};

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
    let path = if path_str.starts_with('/') {
        PathBuf::from(path_str)
    } else if let Some(home) = dirs::home_dir() {
        home.join(path_str)
    } else {
        PathBuf::from(path_str)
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
    let files_dir = trash_root.join("files");
    let info_dir = trash_root.join("info");

    if let Ok(rd) = fs::read_dir(&files_dir) {
        for entry in rd.flatten() {
            fs_ops::delete_permanently(&entry.path())
                .map_err(|e| format!("Failed removing {}: {e}", entry.path().display()))?;
            removed += 1;
        }
    }
    if let Ok(rd) = fs::read_dir(&info_dir) {
        for entry in rd.flatten() {
            let _ = fs::remove_file(entry.path());
        }
    }
    Ok(removed)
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
        let p = PathBuf::from("/var/tmp/pip-scratch/opencode")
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
}
