use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

fn unreadable_places_registry() -> &'static Mutex<HashSet<PathBuf>> {
    static REGISTRY: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashSet::new()))
}

fn mark_unreadable(path: &Path, unreadable: bool) {
    if let Ok(mut guard) = unreadable_places_registry().lock() {
        if unreadable {
            guard.insert(path.to_path_buf());
        } else {
            guard.remove(path);
        }
    }
}

fn is_marked_unreadable(path: &Path) -> bool {
    unreadable_places_registry()
        .lock()
        .map(|g| g.contains(path))
        .unwrap_or(false)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlaceItem {
    pub label: String,
    pub path: PathBuf,
    pub icon_hint: String,
    pub hidden: bool,
    pub icon_key: Option<String>,
}

impl PlaceItem {
    /// Returns the effective icon key: explicit custom `icon_key` if set, otherwise `icon_hint`.
    pub fn effective_icon_key(&self) -> &str {
        self.icon_key
            .as_deref()
            .filter(|k| !k.trim().is_empty())
            .unwrap_or(self.icon_hint.as_str())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlacesStore {
    pub items: Vec<PlaceItem>,
}

impl PlacesStore {
    pub fn default_places_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|dir| dir.join("places.ini"))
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
                    hidden: false,
                    icon_key: None,
                });
            }
        }

        items
    }

    /// Loads `places.ini` if it exists; otherwise seeds `default_system_places()` and
    /// migrates any `legacy_bookmarks` not already present.
    ///
    /// If `path` exists but cannot be read (e.g. permission denied or non-UTF-8), marks the
    /// path as unreadable so subsequent `save_to(path)` calls refuse to silently wipe the file.
    pub fn load_from_or_migrate(path: &Path, legacy_bookmarks: &[PathBuf]) -> Self {
        match Self::try_load_from_or_migrate(path, legacy_bookmarks) {
            Ok(store) => store,
            Err(_) => {
                let mut store = Self {
                    items: Self::default_system_places(),
                };
                for bm in legacy_bookmarks {
                    store.insert_folder(bm, None);
                }
                store
            }
        }
    }

    /// Like `load_from_or_migrate`, but surfaces I/O or UTF-8 errors when an existing `places.ini`
    /// cannot be read instead of silently falling back.
    pub fn try_load_from_or_migrate(
        path: &Path,
        legacy_bookmarks: &[PathBuf],
    ) -> Result<Self, String> {
        match fs::read_to_string(path) {
            Ok(content) => {
                mark_unreadable(path, false);
                Ok(parse_places_ini(&content))
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                mark_unreadable(path, false);
                let mut store = Self {
                    items: Self::default_system_places(),
                };
                for bm in legacy_bookmarks {
                    store.insert_folder(bm, None);
                }
                Ok(store)
            }
            Err(e) => {
                mark_unreadable(path, true);
                Err(format!(
                    "Failed to read existing places file {}: {e}",
                    path.display()
                ))
            }
        }
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if is_marked_unreadable(path) && fs::symlink_metadata(path).is_ok() {
            return Err(format!(
                "Refusing to overwrite unreadable places file {} (fix permissions or remove it first)",
                path.display()
            ));
        }
        let mut out = String::from("# nautix customizable places\n\n");
        for (idx, item) in self.items.iter().enumerate() {
            out.push_str(&format!("[place-{}]\n", idx + 1));
            out.push_str("label=");
            out.push_str(&escape_ini(&item.label));
            out.push('\n');
            out.push_str("path=");
            out.push_str(&escape_ini_os_str(item.path.as_os_str()));
            out.push('\n');
            out.push_str("icon_hint=");
            out.push_str(&escape_ini(&item.icon_hint));
            out.push('\n');
            if item.hidden {
                out.push_str("hidden=true\n");
            }
            if let Some(ref icon_key) = item.icon_key
                && !icon_key.trim().is_empty()
            {
                out.push_str("icon_key=");
                out.push_str(&escape_ini(icon_key));
                out.push('\n');
            }
            out.push('\n');
        }

        crate::fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write places file {}: {e}", path.display()))?;
        mark_unreadable(path, false);
        Ok(())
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
            hidden: false,
            icon_key: None,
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

    pub fn set_hidden(&mut self, idx: usize, hidden: bool) -> bool {
        if let Some(item) = self.items.get_mut(idx) {
            item.hidden = hidden;
            true
        } else {
            false
        }
    }

    pub fn edit_at(
        &mut self,
        idx: usize,
        label: &str,
        path: PathBuf,
        icon_key: Option<String>,
    ) -> bool {
        let trimmed_label = label.trim();
        if trimmed_label.is_empty() || path.as_os_str().is_empty() || idx >= self.items.len() {
            return false;
        }
        // Reject colliding with another place's path.
        if self
            .items
            .iter()
            .enumerate()
            .any(|(i, it)| i != idx && it.path == path)
        {
            return false;
        }
        let cleaned_icon_key = icon_key
            .map(|k| k.trim().to_owned())
            .filter(|k| !k.is_empty());
        let new_hint = infer_icon_hint(&path).to_string();
        if let Some(item) = self.items.get_mut(idx) {
            item.label = trimmed_label.to_string();
            item.path = path;
            item.icon_hint = new_hint;
            item.icon_key = cleaned_icon_key;
            true
        } else {
            false
        }
    }

    pub fn hidden_count(&self) -> usize {
        self.items.iter().filter(|i| i.hidden).count()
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
        let line_no_eol = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line_no_eol.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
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
                hidden: false,
                icon_key: None,
            });
            continue;
        }

        if let Some(ref mut item) = current
            && let Some((key, raw_val)) = line_no_eol.split_once('=')
        {
            let key = key.trim().to_ascii_lowercase();
            match key.as_str() {
                "label" => item.label = unescape_ini(raw_val),
                // Preserve leading/trailing spaces and raw non-UTF-8 Unix bytes verbatim!
                "path" => item.path = PathBuf::from(unescape_ini_os_str(raw_val)),
                "icon_hint" => {
                    let v = unescape_ini(raw_val.trim());
                    if !v.is_empty() {
                        item.icon_hint = v;
                    }
                }
                "hidden" => {
                    item.hidden = matches!(
                        raw_val.trim().to_ascii_lowercase().as_str(),
                        "true" | "1" | "yes"
                    );
                }
                "icon_key" => {
                    let v = unescape_ini(raw_val.trim());
                    item.icon_key = (!v.is_empty()).then_some(v);
                }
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

fn escape_ini_os_str(s: &OsStr) -> String {
    #[cfg(unix)]
    {
        let bytes = s.as_bytes();
        let mut out = String::with_capacity(bytes.len());
        let mut idx = 0usize;
        while idx < bytes.len() {
            match std::str::from_utf8(&bytes[idx..]) {
                Ok(valid) => {
                    out.push_str(&escape_ini(valid));
                    break;
                }
                Err(err) => {
                    let valid_len = err.valid_up_to();
                    if valid_len > 0 {
                        let valid = std::str::from_utf8(&bytes[idx..idx + valid_len]).unwrap();
                        out.push_str(&escape_ini(valid));
                        idx += valid_len;
                    }
                    let bad_len = err.error_len().unwrap_or(bytes.len() - idx);
                    for &b in &bytes[idx..idx + bad_len] {
                        out.push_str(&format!("\\x{b:02x}"));
                    }
                    idx += bad_len;
                }
            }
        }
        out
    }
    #[cfg(not(unix))]
    {
        escape_ini(&s.to_string_lossy())
    }
}

fn unescape_ini_os_str(s: &str) -> OsString {
    #[cfg(unix)]
    {
        let mut out: Vec<u8> = Vec::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push(b'\n'),
                    Some('r') => out.push(b'\r'),
                    Some('\\') => out.push(b'\\'),
                    Some('x') => {
                        let mut look = chars.clone();
                        if let (Some(h1), Some(h2)) = (look.next(), look.next())
                            && let (Some(d1), Some(d2)) = (h1.to_digit(16), h2.to_digit(16))
                        {
                            out.push(((d1 << 4) | d2) as u8);
                            chars = look;
                        } else {
                            out.extend_from_slice(b"\\x");
                        }
                    }
                    Some(other) => {
                        out.push(b'\\');
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(other.encode_utf8(&mut buf).as_bytes());
                    }
                    None => out.push(b'\\'),
                }
            } else {
                let mut buf = [0u8; 4];
                out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
            }
        }
        OsString::from_vec(out)
    }
    #[cfg(not(unix))]
    {
        OsString::from(unescape_ini(s))
    }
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
            .join(format!("nautix_places_test_{nanos}"))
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
                    hidden: false,
                    icon_key: None,
                },
                PlaceItem {
                    label: "日本語 = Docs".into(),
                    path: PathBuf::from("/home/user/My Docs/a=b "),
                    icon_hint: "folder".into(),
                    hidden: true,
                    icon_key: Some("star".into()),
                },
            ],
        };

        store.save_to(&path).expect("save places.ini");
        let loaded = PlacesStore::load_from_or_migrate(&path, &[]);
        assert_eq!(loaded, store);
        assert_eq!(loaded.items[1].effective_icon_key(), "star");
        assert_eq!(loaded.items.iter().filter(|i| !i.hidden).count(), 1);
        assert_eq!(loaded.hidden_count(), 1);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn places_hidden_edit_at_and_unreadable_ini_protection() {
        use std::os::unix::fs::PermissionsExt;

        let mut store = PlacesStore::default();
        let a = PathBuf::from("/tmp/alpha_place");
        let b = PathBuf::from("/tmp/beta_place ");
        assert!(store.insert_folder(&a, None));
        assert!(store.insert_folder(&b, None));

        assert!(store.set_hidden(0, true));
        assert!(store.items[0].hidden);
        assert!(store.edit_at(0, "Renamed Alpha", PathBuf::from("/tmp/gamma_place "), Some("terminal".into())));
        assert_eq!(store.items[0].label, "Renamed Alpha");
        assert_eq!(store.items[0].path, PathBuf::from("/tmp/gamma_place "));
        assert_eq!(store.items[0].icon_key.as_deref(), Some("terminal"));
        // Reject colliding edit_at with index 1's path
        assert!(!store.edit_at(0, "Dup", b.clone(), None));

        // Unreadable INI must NOT be silently wiped on next save_to
        let path = unique_temp_path("unreadable.ini");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = "[place-1]\nlabel=KeepMe\npath=/tmp/keep \nicon_hint=folder\n";
        fs::write(&path, original).unwrap();

        if unsafe { libc::geteuid() } != 0 {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            assert!(PlacesStore::try_load_from_or_migrate(&path, &[]).is_err());
            let fallback = PlacesStore::load_from_or_migrate(&path, &[]);
            assert!(is_marked_unreadable(&path));
            // Saving the fallback defaults MUST be refused so the unreadable file isn't wiped!
            assert!(fallback.save_to(&path).is_err());

            fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
            let recovered = PlacesStore::load_from_or_migrate(&path, &[]);
            assert!(!is_marked_unreadable(&path));
            assert_eq!(recovered.items.len(), 1);
            assert_eq!(recovered.items[0].path, PathBuf::from("/tmp/keep "));
        }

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

    #[cfg(unix)]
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

    #[cfg(unix)]
    #[test]
    fn places_ini_roundtrips_non_utf8_paths_and_literal_hex_escapes() {
        let path = unique_temp_path("non_utf8.ini");
        let raw_path = PathBuf::from(OsString::from_vec(b"/tmp/raw_\xff_\xfe_dir ".to_vec()));
        let literal_escape = PathBuf::from(r"/tmp/literal\xFF");
        let store = PlacesStore {
            items: vec![
                PlaceItem {
                    label: "Raw Bytes".into(),
                    path: raw_path.clone(),
                    icon_hint: "folder".into(),
                    hidden: false,
                    icon_key: None,
                },
                PlaceItem {
                    label: "Literal Escape".into(),
                    path: literal_escape.clone(),
                    icon_hint: "folder".into(),
                    hidden: false,
                    icon_key: None,
                },
            ],
        };

        store.save_to(&path).expect("save places.ini with non-UTF-8 path");
        let loaded = PlacesStore::try_load_from_or_migrate(&path, &[])
            .expect("reload places.ini with escaped non-UTF-8 bytes");
        assert_eq!(loaded.items[0].path, raw_path);
        assert_eq!(loaded.items[0].path.as_os_str().as_bytes(), b"/tmp/raw_\xff_\xfe_dir ");
        assert_eq!(loaded.items[1].path, literal_escape);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
