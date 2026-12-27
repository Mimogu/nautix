use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceItem {
    pub label: String,
    pub path: PathBuf,
    pub icon_hint: String,
    pub is_bookmark: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlacesStore {
    pub items: Vec<PlaceItem>,
}

impl PlacesStore {
    pub fn default_places_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("rust-fm").join("places.ini"))
    }

    pub fn default_system_places() -> Vec<PlaceItem> {
        let mut items = Vec::new();
        let candidates: [(Option<PathBuf>, &str, &str); 7] = [
            (dirs::home_dir(), "Home", "home"),
            (dirs::desktop_dir(), "Desktop", "desktop"),
            (dirs::document_dir(), "Documents", "documents"),
            (dirs::download_dir(), "Downloads", "downloads"),
            (dirs::picture_dir(), "Pictures", "pictures"),
            (dirs::audio_dir(), "Music", "music"),
            (dirs::video_dir(), "Videos", "videos"),
        ];

        for (maybe_path, label, icon_hint) in candidates {
            if let Some(path) = maybe_path
                && !items.iter().any(|it: &PlaceItem| it.path == path)
            {
                items.push(PlaceItem {
                    label: label.to_string(),
                    path,
                    icon_hint: icon_hint.to_string(),
                    is_bookmark: false,
                });
            }
        }

        items
    }

    /// Loads `places.ini` if it exists; otherwise seeds `default_system_places()` and
    /// migrates any `legacy_bookmarks` not already present.
    pub fn load_from_or_migrate(path: &Path, legacy_bookmarks: &[PathBuf]) -> Self {
        if path.exists()
            && let Ok(content) = fs::read_to_string(path)
        {
            return parse_places_ini(&content);
        }

        let mut store = Self {
            items: Self::default_system_places(),
        };
        for bm in legacy_bookmarks {
            store.insert_folder(bm, None);
        }
        store
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let mut out = String::from("# rust-fm customizable places\n\n");
        for (idx, item) in self.items.iter().enumerate() {
            out.push_str(&format!("[place-{}]\n", idx + 1));
            out.push_str("label=");
            out.push_str(&escape_ini(&item.label));
            out.push('\n');
            out.push_str("path=");
            out.push_str(&escape_ini(&item.path.to_string_lossy()));
            out.push('\n');
            out.push_str("icon_hint=");
            out.push_str(&escape_ini(&item.icon_hint));
            out.push_str("\n\n");
        }

        crate::fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write places file {}: {e}", path.display()))
    }

    pub fn contains(&self, path: &Path) -> bool {
        self.items.iter().any(|item| item.path == path)
    }

    /// Toggles `path` in Places (appends if absent, removes if present).
    /// Returns `true` if `path` is now pinned.
    pub fn toggle_pin(&mut self, path: &Path) -> bool {
        if let Some(pos) = self.items.iter().position(|item| item.path == path) {
            self.items.remove(pos);
            false
        } else {
            self.insert_folder(path, None)
        }
    }

    /// Inserts `path` at `index` (or end if `None`), deduplicating existing entries.
    /// Returns `true` if inserted.
    pub fn insert_folder(&mut self, path: &Path, index: Option<usize>) -> bool {
        if path.as_os_str().is_empty() || self.contains(path) {
            return false;
        }
        let item = PlaceItem {
            label: default_label_for_path(path),
            path: path.to_path_buf(),
            icon_hint: infer_icon_hint(path).to_string(),
            is_bookmark: true,
        };
        match index {
            Some(idx) if idx <= self.items.len() => self.items.insert(idx, item),
            _ => self.items.push(item),
        }
        true
    }

    pub fn remove_at(&mut self, idx: usize) -> Option<PlaceItem> {
        if idx < self.items.len() {
            Some(self.items.remove(idx))
        } else {
            None
        }
    }

    pub fn rename_at(&mut self, idx: usize, new_label: &str) -> bool {
        let trimmed = new_label.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(item) = self.items.get_mut(idx) {
            item.label = trimmed.to_string();
            true
        } else {
            false
        }
    }

    pub fn move_item(&mut self, from: usize, to: usize) -> bool {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return false;
        }
        let item = self.items.remove(from);
        self.items.insert(to, item);
        true
    }

    pub fn restore_defaults(&mut self) {
        self.items = Self::default_system_places();
    }
}

fn default_label_for_path(path: &Path) -> String {
    if dirs::home_dir().as_deref() == Some(path) {
        return "Home".to_string();
    }
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

fn infer_icon_hint(path: &Path) -> &'static str {
    if dirs::home_dir().as_deref() == Some(path) {
        "home"
    } else if dirs::desktop_dir().as_deref() == Some(path) {
        "desktop"
    } else if dirs::document_dir().as_deref() == Some(path) {
        "documents"
    } else if dirs::download_dir().as_deref() == Some(path) {
        "downloads"
    } else if dirs::picture_dir().as_deref() == Some(path) {
        "pictures"
    } else if dirs::audio_dir().as_deref() == Some(path) {
        "music"
    } else if dirs::video_dir().as_deref() == Some(path) {
        "videos"
    } else {
        "folder"
    }
}

fn parse_places_ini(content: &str) -> PlacesStore {
    let mut items = Vec::new();
    let mut current: Option<PlaceItem> = None;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') && line.len() > 2 {
            if let Some(item) = current.take()
                && !item.path.as_os_str().is_empty()
                && !items.iter().any(|existing: &PlaceItem| existing.path == item.path)
            {
                items.push(item);
            }
            current = Some(PlaceItem {
                label: String::new(),
                path: PathBuf::new(),
                icon_hint: "folder".to_string(),
                is_bookmark: false,
            });
            continue;
        }

        if let Some(ref mut item) = current
            && let Some((key, val)) = line.split_once('=')
        {
            let key = key.trim().to_ascii_lowercase();
            let val = unescape_ini(val.trim());
            match key.as_str() {
                "label" => item.label = val,
                "path" => item.path = PathBuf::from(val),
                "icon_hint" if !val.is_empty() => item.icon_hint = val,
                _ => {}
            }
        }
    }

    if let Some(mut item) = current
        && !item.path.as_os_str().is_empty()
        && !items.iter().any(|existing: &PlaceItem| existing.path == item.path)
    {
        if item.label.trim().is_empty() {
            item.label = default_label_for_path(&item.path);
        }
        items.push(item);
    }

    for item in &mut items {
        if item.label.trim().is_empty() {
            item.label = default_label_for_path(&item.path);
        }
    }

    PlacesStore { items }
}

fn escape_ini(s: &str) -> String {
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

fn unescape_ini(s: &str) -> String {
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(filename: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("rust_fm_places_test_{nanos}"))
            .join(filename)
    }

    #[test]
    fn load_from_or_migrate_seeds_defaults_and_legacy_bookmarks() {
        let missing = unique_temp_path("places.ini");
        let legacy = vec![
            PathBuf::from("/tmp/Work Projects"),
            PathBuf::from("/tmp/Work Projects"),
        ];

        let store = PlacesStore::load_from_or_migrate(&missing, &legacy);
        assert!(store.contains(Path::new("/tmp/Work Projects")));
        assert_eq!(
            store
                .items
                .iter()
                .filter(|i| i.path == Path::new("/tmp/Work Projects"))
                .count(),
            1
        );
    }

    #[test]
    fn places_ini_roundtrip_preserves_utf8_and_order() {
        let path = unique_temp_path("places.ini");
        let store = PlacesStore {
            items: vec![
                PlaceItem {
                    label: "Home".into(),
                    path: PathBuf::from("/home/user"),
                    icon_hint: "home".into(),
                    is_bookmark: false,
                },
                PlaceItem {
                    label: "日本語 = Docs".into(),
                    path: PathBuf::from("/home/user/My Docs/a=b"),
                    icon_hint: "folder".into(),
                    is_bookmark: false,
                },
            ],
        };

        store.save_to(&path).expect("save places.ini");
        let loaded = PlacesStore::load_from_or_migrate(&path, &[]);
        assert_eq!(loaded, store);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn insert_dedup_toggle_rename_reorder_remove_and_restore() {
        let mut store = PlacesStore::default();
        let a = PathBuf::from("/tmp/alpha");
        let b = PathBuf::from("/tmp/beta");
        let c = PathBuf::from("/tmp/gamma");

        assert!(store.insert_folder(&a, None));
        assert!(!store.insert_folder(&a, None));
        assert!(store.insert_folder(&c, None));
        assert!(store.insert_folder(&b, Some(1)));

        let labels: Vec<&str> = store.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["alpha", "beta", "gamma"]);

        assert!(store.move_item(2, 0));
        let labels: Vec<&str> = store.items.iter().map(|i| i.label.as_str()).collect();
        assert_eq!(labels, vec!["gamma", "alpha", "beta"]);

        assert!(store.rename_at(0, "My Gamma"));
        assert!(!store.rename_at(0, "   "));
        assert_eq!(store.items[0].label, "My Gamma");

        assert!(!store.toggle_pin(&b));
        assert!(!store.contains(&b));
        assert!(store.toggle_pin(&b));
        assert!(store.contains(&b));

        let removed = store.remove_at(0).expect("remove index 0");
        assert_eq!(removed.path, c);

        store.restore_defaults();
        assert_eq!(store.items, PlacesStore::default_system_places());
    }

    #[test]
    fn places_save_reports_error_on_directory_and_readonly_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir_target = unique_temp_path("places.ini");
        fs::create_dir_all(&dir_target).unwrap();
        let store = PlacesStore::default();
        assert!(store.save_to(&dir_target).is_err());

        let base = dir_target.parent().unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let ro = base.join("ro");
            fs::create_dir_all(&ro).unwrap();
            let file = ro.join("places.ini");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(store.save_to(&file).is_err());

            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            store.save_to(&file).expect("retry should succeed");
            assert!(file.exists());
        }

        let _ = fs::remove_dir_all(base);
    }
}
