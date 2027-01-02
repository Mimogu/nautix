use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TagColor {
    Red,
    Orange,
    Yellow,
    Green,
    Blue,
    Purple,
}

impl TagColor {
    pub const ALL: [TagColor; 6] = [
        Self::Red,
        Self::Orange,
        Self::Yellow,
        Self::Green,
        Self::Blue,
        Self::Purple,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Red => "red",
            Self::Orange => "orange",
            Self::Yellow => "yellow",
            Self::Green => "green",
            Self::Blue => "blue",
            Self::Purple => "purple",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "red" => Some(Self::Red),
            "orange" => Some(Self::Orange),
            "yellow" => Some(Self::Yellow),
            "green" => Some(Self::Green),
            "blue" => Some(Self::Blue),
            "purple" => Some(Self::Purple),
            _ => None,
        }
    }

    pub fn color32(self, is_light: bool) -> egui::Color32 {
        if is_light {
            match self {
                Self::Red => egui::Color32::from_rgb(217, 48, 37),
                Self::Orange => egui::Color32::from_rgb(232, 113, 10),
                Self::Yellow => egui::Color32::from_rgb(204, 146, 0),
                Self::Green => egui::Color32::from_rgb(24, 128, 56),
                Self::Blue => egui::Color32::from_rgb(26, 115, 232),
                Self::Purple => egui::Color32::from_rgb(132, 48, 206),
            }
        } else {
            match self {
                Self::Red => egui::Color32::from_rgb(242, 139, 130),
                Self::Orange => egui::Color32::from_rgb(252, 173, 112),
                Self::Yellow => egui::Color32::from_rgb(253, 214, 99),
                Self::Green => egui::Color32::from_rgb(129, 201, 149),
                Self::Blue => egui::Color32::from_rgb(138, 180, 248),
                Self::Purple => egui::Color32::from_rgb(197, 138, 249),
            }
        }
    }

    fn legacy_name(self) -> &'static str {
        match self {
            Self::Red => "Urgent",
            Self::Orange => "Work",
            Self::Yellow => "Important",
            Self::Green => "Done",
            Self::Blue => "Media",
            Self::Purple => "Personal",
        }
    }

    fn deterministic_for_name(name: &str) -> Self {
        let mut hash: u32 = 2166136261;
        for b in name.to_lowercase().as_bytes() {
            hash ^= u32::from(*b);
            hash = hash.wrapping_mul(16777619);
        }
        Self::ALL[(hash as usize) % Self::ALL.len()]
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TagDef {
    pub name: String,
    pub color: TagColor,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TagStore {
    /// Per-file list of normalized (lowercase) tag keys.
    file_tags: HashMap<PathBuf, Vec<String>>,
    /// Tag definitions keyed by normalized (lowercase) tag name.
    defs: HashMap<String, TagDef>,
    /// Populated when an existing tags file could not be loaded (unreadable / invalid UTF-8)
    /// so subsequent `save_to` calls to the same path refuse to silently wipe the file.
    load_error: Option<(PathBuf, String)>,
}

impl TagStore {
    pub fn default_tags_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|dir| dir.join("tags.ini"))
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_ref().map(|(_, msg)| msg.as_str())
    }

    pub fn try_load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!("Failed to read tags file {}: {e}", path.display()));
            }
        };
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            format!(
                "Tags file {} contains invalid UTF-8: {e}",
                path.display()
            )
        })?;
        Ok(Self::parse_ini(content))
    }

    pub fn load_from(path: &Path) -> Self {
        match Self::try_load_from(path) {
            Ok(store) => store,
            Err(err) => Self {
                load_error: Some((path.to_path_buf(), err)),
                ..Self::default()
            },
        }
    }

    fn parse_ini(content: &str) -> Self {
        #[derive(Copy, Clone, PartialEq, Eq)]
        enum Section {
            None,
            Colors,
            Files,
            LegacyTags,
            Unknown,
        }

        let mut store = Self::default();
        let mut section = Section::None;

        for raw_line in content.lines() {
            // Strip only trailing `\r` (preserving leading/trailing spaces in keys/paths).
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if line.starts_with('#')
                || line.starts_with(';')
                || ((trimmed.starts_with('#') || trimmed.starts_with(';'))
                    && split_escaped_kv(line).is_none())
            {
                continue;
            }
            if trimmed.starts_with('[')
                && trimmed.ends_with(']')
                && !line.starts_with('\\')
                && split_escaped_kv(line).is_none()
            {
                section = match trimmed[1..trimmed.len() - 1]
                    .trim()
                    .to_ascii_lowercase()
                    .as_str()
                {
                    "colors" => Section::Colors,
                    "files" => Section::Files,
                    "tags" => Section::LegacyTags,
                    _ => Section::Unknown,
                };
                continue;
            }

            let Some((raw_k, raw_v)) = split_escaped_kv(line) else {
                continue;
            };

            match section {
                Section::Colors => {
                    let name = unescape_token(raw_k).trim().to_string();
                    if name.is_empty() {
                        continue;
                    }
                    let color = TagColor::from_key(raw_v)
                        .unwrap_or_else(|| TagColor::deterministic_for_name(&name));
                    let key = normalize_key(&name);
                    store.defs.insert(key, TagDef { name, color });
                }
                Section::Files => {
                    let decoded_path = unescape_path_key(raw_k);
                    if decoded_path.as_os_str().is_empty() {
                        continue;
                    }
                    let mut keys = Vec::new();
                    for raw_name in split_escaped_csv(raw_v) {
                        let name = unescape_token(raw_name).trim().to_string();
                        if name.is_empty() {
                            continue;
                        }
                        let key = normalize_key(&name);
                        store.defs.entry(key.clone()).or_insert_with(|| TagDef {
                            color: TagColor::deterministic_for_name(&name),
                            name,
                        });
                        if !keys.contains(&key) {
                            keys.push(key);
                        }
                    }
                    if !keys.is_empty() {
                        keys.sort();
                        store.file_tags.insert(decoded_path, keys);
                    }
                }
                Section::LegacyTags => {
                    let decoded_path = unescape_path_key(raw_k);
                    if decoded_path.as_os_str().is_empty() {
                        continue;
                    }
                    let mut keys = Vec::new();
                    for token in raw_v.split(',') {
                        if let Some(color) = TagColor::from_key(token) {
                            let name = color.legacy_name().to_string();
                            let key = normalize_key(&name);
                            store.defs.entry(key.clone()).or_insert(TagDef { name, color });
                            if !keys.contains(&key) {
                                keys.push(key);
                            }
                        }
                    }
                    if !keys.is_empty() {
                        keys.sort();
                        store.file_tags.insert(decoded_path, keys);
                    }
                }
                Section::None | Section::Unknown => {}
            }
        }

        store.prune_unused_defs();
        store
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some((ref failed_path, ref reason)) = self.load_error
            && failed_path == path
        {
            return Err(format!(
                "Refusing to overwrite {}: previous load failed ({reason})",
                path.display()
            ));
        }

        let mut color_rows: Vec<(String, String)> = self
            .defs
            .values()
            .map(|def| (escape_key_token(&def.name), def.color.key().to_string()))
            .collect();
        color_rows.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()).then_with(|| a.0.cmp(&b.0)));

        let mut file_rows: Vec<(String, String)> = self
            .file_tags
            .iter()
            .filter(|(_, keys)| !keys.is_empty())
            .map(|(p, keys)| {
                let k = escape_path_key(p);
                let v = keys
                    .iter()
                    .map(|key| {
                        let display = self
                            .defs
                            .get(key)
                            .map(|d| d.name.as_str())
                            .unwrap_or(key.as_str());
                        escape_token(display)
                    })
                    .collect::<Vec<_>>()
                    .join(",");
                (k, v)
            })
            .collect();
        file_rows.sort_by(|a, b| a.0.cmp(&b.0));

        let mut out = String::from("# nautix custom tags\n[colors]\n");
        for (k, v) in color_rows {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
            out.push('\n');
        }
        out.push_str("\n[files]\n");
        for (k, v) in file_rows {
            out.push_str(&k);
            out.push('=');
            out.push_str(&v);
            out.push('\n');
        }

        crate::fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write tags file {}: {e}", path.display()))
    }

    /// True when no files currently have any tags applied.
    pub fn is_empty(&self) -> bool {
        self.file_tags.is_empty()
    }

    /// Returns ONLY tags currently applied to `>= 1` file, sorted alphabetically with live counts.
    pub fn active_tags(&self) -> Vec<(TagDef, usize)> {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for keys in self.file_tags.values() {
            for key in keys {
                *counts.entry(key.as_str()).or_insert(0) += 1;
            }
        }

        let mut list: Vec<(TagDef, usize)> = counts
            .into_iter()
            .filter(|(_, count)| *count > 0)
            .map(|(key, count)| (self.resolve_def(key), count))
            .collect();

        list.sort_by(|(a, _), (b, _)| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    /// Returns all defined/active tags sorted alphabetically (for the right-click `Tags ▸` menu).
    pub fn all_known_tags(&self) -> Vec<TagDef> {
        let mut seen = HashSet::new();
        let mut list = Vec::new();

        for (key, def) in &self.defs {
            if seen.insert(key.as_str()) {
                list.push(def.clone());
            }
        }
        for keys in self.file_tags.values() {
            for key in keys {
                if seen.insert(key.as_str()) {
                    list.push(self.resolve_def(key));
                }
            }
        }

        list.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    /// Optional quick suggestions for the right-click `Tags ▸` menu (never shown in sidebar until used).
    pub fn quick_presets() -> Vec<TagDef> {
        TagColor::ALL
            .iter()
            .map(|&color| TagDef {
                name: color.legacy_name().to_string(),
                color,
            })
            .collect()
    }

    /// Applies or removes a tag on `path`, auto-creating its `TagDef` if new,
    /// and cleaning up unused tag definitions when count hits 0.
    /// Returns `true` if the tag is now applied, `false` if removed (or invalid name).
    pub fn toggle_tag(&mut self, path: &Path, name: &str, color: TagColor) -> bool {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return false;
        }
        let key = normalize_key(trimmed);
        let path_buf = path.to_path_buf();

        let entry = self.file_tags.entry(path_buf.clone()).or_default();
        if let Some(pos) = entry.iter().position(|k| k == &key) {
            entry.remove(pos);
            if entry.is_empty() {
                self.file_tags.remove(&path_buf);
            }
            self.prune_unused_def(&key);
            false
        } else {
            self.defs.entry(key.clone()).or_insert_with(|| TagDef {
                name: trimmed.to_string(),
                color,
            });
            entry.push(key);
            entry.sort();
            true
        }
    }

    pub fn tags_for(&self, path: &Path) -> Vec<TagDef> {
        let Some(keys) = self.file_tags.get(path) else {
            return Vec::new();
        };
        let mut defs: Vec<TagDef> = keys.iter().map(|k| self.resolve_def(k)).collect();
        defs.sort_by(|a, b| {
            a.name
                .to_lowercase()
                .cmp(&b.name.to_lowercase())
                .then_with(|| a.name.cmp(&b.name))
        });
        defs
    }

    pub fn has_tag(&self, path: &Path, name: &str) -> bool {
        let key = normalize_key(name);
        if key.is_empty() {
            return false;
        }
        self.file_tags
            .get(path)
            .is_some_and(|keys| keys.iter().any(|k| k == &key))
    }

    pub fn paths_with_tag(&self, name: &str) -> Vec<PathBuf> {
        let key = normalize_key(name);
        if key.is_empty() {
            return Vec::new();
        }
        let mut paths: Vec<PathBuf> = self
            .file_tags
            .iter()
            .filter(|(_, keys)| keys.iter().any(|k| k == &key))
            .map(|(p, _)| p.clone())
            .collect();
        paths.sort();
        paths
    }

    /// Renames and/or recolors a tag across all tagged files.
    pub fn rename_tag(&mut self, old_name: &str, new_name: &str, new_color: TagColor) -> bool {
        let new_trimmed = new_name.trim();
        let old_key = normalize_key(old_name);
        let new_key = normalize_key(new_trimmed);
        if old_key.is_empty() || new_key.is_empty() {
            return false;
        }

        let exists = self.defs.contains_key(&old_key)
            || self
                .file_tags
                .values()
                .any(|keys| keys.iter().any(|k| k == &old_key));
        if !exists {
            return false;
        }

        if old_key != new_key {
            self.defs.remove(&old_key);
        }
        self.defs.insert(
            new_key.clone(),
            TagDef {
                name: new_trimmed.to_string(),
                color: new_color,
            },
        );

        if old_key != new_key {
            for keys in self.file_tags.values_mut() {
                if let Some(pos) = keys.iter().position(|k| k == &old_key) {
                    keys.remove(pos);
                    if !keys.contains(&new_key) {
                        keys.push(new_key.clone());
                    }
                    keys.sort();
                }
            }
        }

        true
    }

    /// Removes a tag from all files and definitions.
    pub fn delete_tag(&mut self, name: &str) {
        let key = normalize_key(name);
        if key.is_empty() {
            return;
        }
        self.defs.remove(&key);
        self.file_tags.retain(|_, keys| {
            keys.retain(|k| k != &key);
            !keys.is_empty()
        });
    }

    /// Updates exact and descendant tagged paths when a file or directory is renamed/moved.
    pub fn rename_path(&mut self, from: &Path, to: &Path) {
        if from == to {
            return;
        }
        let matching: Vec<PathBuf> = self
            .file_tags
            .keys()
            .filter(|p| p.as_path() == from || p.starts_with(from))
            .cloned()
            .collect();

        for old_path in matching {
            if let Some(keys) = self.file_tags.remove(&old_path) {
                let new_path = if old_path == from {
                    to.to_path_buf()
                } else if let Ok(rel) = old_path.strip_prefix(from) {
                    to.join(rel)
                } else {
                    old_path
                };
                let entry = self.file_tags.entry(new_path).or_default();
                for k in keys {
                    if !entry.contains(&k) {
                        entry.push(k);
                    }
                }
                entry.sort();
            }
        }
    }

    /// Removes tags for `path` (and any tagged descendants if `path` was a directory).
    pub fn remove_path(&mut self, path: &Path) {
        self.file_tags
            .retain(|p, _| p.as_path() != path && !p.starts_with(path));
        self.prune_unused_defs();
    }

    fn resolve_def(&self, key: &str) -> TagDef {
        self.defs.get(key).cloned().unwrap_or_else(|| TagDef {
            name: key.to_string(),
            color: TagColor::deterministic_for_name(key),
        })
    }

    fn prune_unused_def(&mut self, key: &str) {
        let still_used = self
            .file_tags
            .values()
            .any(|keys| keys.iter().any(|k| k == key));
        if !still_used {
            self.defs.remove(key);
        }
    }

    fn prune_unused_defs(&mut self) {
        let used: HashSet<&str> = self
            .file_tags
            .values()
            .flat_map(|keys| keys.iter().map(String::as_str))
            .collect();
        self.defs.retain(|k, _| used.contains(k.as_str()));
    }
}

fn normalize_key(name: &str) -> String {
    name.trim().to_lowercase()
}

fn escape_key_token(s: &str) -> String {
    let escaped = escape_token(s);
    if escaped.starts_with('#') || escaped.starts_with(';') || escaped.starts_with('[') {
        format!("\\{escaped}")
    } else {
        escaped
    }
}

pub(crate) fn escape_path_key(path: &Path) -> String {
    #[cfg(unix)]
    {
        let raw = path.as_os_str().as_bytes();
        let mut out = String::with_capacity(raw.len());
        for chunk in raw.utf8_chunks() {
            out.push_str(&escape_token(chunk.valid()));
            for &b in chunk.invalid() {
                out.push_str(&format!("\\x{b:02X}"));
            }
        }
        if out.starts_with('#') || out.starts_with(';') || out.starts_with('[') {
            format!("\\{out}")
        } else {
            out
        }
    }
    #[cfg(not(unix))]
    {
        escape_key_token(&path.to_string_lossy())
    }
}

pub(crate) fn unescape_path_key(s: &str) -> PathBuf {
    #[cfg(unix)]
    {
        let mut out: Vec<u8> = Vec::with_capacity(s.len());
        let mut chars = s.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('=') => out.push(b'='),
                    Some(',') => out.push(b','),
                    Some('#') => out.push(b'#'),
                    Some(';') => out.push(b';'),
                    Some('[') => out.push(b'['),
                    Some('n') => out.push(b'\n'),
                    Some('r') => out.push(b'\r'),
                    Some('\\') => out.push(b'\\'),
                    Some('x') => {
                        let rem = chars.as_str();
                        if rem.len() >= 2
                            && rem.is_char_boundary(2)
                            && let Ok(byte) = u8::from_str_radix(&rem[..2], 16)
                        {
                            out.push(byte);
                            let _ = chars.next();
                            let _ = chars.next();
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
        PathBuf::from(OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(unescape_token(s))
    }
}

fn escape_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '=' => out.push_str("\\="),
            ',' => out.push_str("\\,"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('=') => out.push('='),
                Some(',') => out.push(','),
                Some('#') => out.push('#'),
                Some(';') => out.push(';'),
                Some('[') => out.push('['),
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

fn split_escaped_kv(line: &str) -> Option<(&str, &str)> {
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == '=' {
            return Some((&line[..idx], &line[idx + 1..]));
        }
    }
    None
}

fn split_escaped_csv(s: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut escaped = false;

    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
        } else if ch == ',' {
            parts.push(&s[start..idx]);
            start = idx + 1;
        }
    }
    if start <= s.len() {
        parts.push(&s[start..]);
    }
    parts
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_path(filename: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("nautix_tags_test_{nanos}"))
            .join(filename)
    }

    #[test]
    fn custom_tag_creation_case_insensitive_dedup_and_empty_cleanup() {
        let mut store = TagStore::default();
        assert!(store.is_empty());
        assert!(store.active_tags().is_empty());

        let file = PathBuf::from("/tmp/tax_return.pdf");
        assert!(store.toggle_tag(&file, "Taxes 2026", TagColor::Green));
        assert!(!store.is_empty());
        assert!(store.has_tag(&file, "taxes 2026"));
        assert!(store.has_tag(&file, "TAXES 2026"));

        let active = store.active_tags();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].0.name, "Taxes 2026");
        assert_eq!(active[0].0.color, TagColor::Green);
        assert_eq!(active[0].1, 1);

        // Toggle off with different casing -> removes tag & returns store to empty.
        assert!(!store.toggle_tag(&file, "taxes 2026", TagColor::Red));
        assert!(store.is_empty());
        assert!(store.active_tags().is_empty());
        assert!(store.all_known_tags().is_empty());
    }

    #[test]
    fn rename_and_delete_tag_updates_all_files() {
        let mut store = TagStore::default();
        let f1 = PathBuf::from("/tmp/a.txt");
        let f2 = PathBuf::from("/tmp/b.txt");

        store.toggle_tag(&f1, "College", TagColor::Blue);
        store.toggle_tag(&f2, "College", TagColor::Blue);
        store.toggle_tag(&f2, "Urgent", TagColor::Red);

        assert!(store.rename_tag("college", "University", TagColor::Purple));
        assert!(!store.has_tag(&f1, "College"));
        assert!(store.has_tag(&f1, "University"));
        assert_eq!(
            store.paths_with_tag("university"),
            vec![f1.clone(), f2.clone()]
        );

        let f1_tags = store.tags_for(&f1);
        assert_eq!(
            f1_tags,
            vec![TagDef {
                name: "University".into(),
                color: TagColor::Purple
            }]
        );

        store.delete_tag("University");
        assert!(store.tags_for(&f1).is_empty());
        assert_eq!(store.active_tags().len(), 1);
        assert_eq!(store.active_tags()[0].0.name, "Urgent");

        store.delete_tag("urgent");
        assert!(store.is_empty());
    }

    #[test]
    fn rename_path_and_remove_path_sync_subtrees() {
        let mut store = TagStore::default();
        let dir = PathBuf::from("/tmp/project");
        let child = dir.join("spec.md");

        store.toggle_tag(&dir, "Active", TagColor::Orange);
        store.toggle_tag(&child, "Review", TagColor::Yellow);

        let moved = PathBuf::from("/tmp/project_v2");
        store.rename_path(&dir, &moved);

        assert!(store.tags_for(&dir).is_empty());
        assert!(store.has_tag(&moved, "Active"));
        assert!(store.has_tag(&moved.join("spec.md"), "Review"));

        store.remove_path(&moved);
        assert!(store.is_empty());
        assert!(store.active_tags().is_empty());
    }

    #[test]
    fn tags_ini_roundtrip_and_legacy_migration() {
        let ini_path = unique_temp_path("tags.ini");
        let mut store = TagStore::default();
        let p1 = PathBuf::from("/home/user/My Docs/a=b,c.txt");
        let p2 = PathBuf::from("/home/user/Videos/clip.mp4");

        store.toggle_tag(&p1, "Taxes, 2026=Q4", TagColor::Green);
        store.toggle_tag(&p1, "Personal", TagColor::Purple);
        store.toggle_tag(&p2, "4K Footage", TagColor::Blue);

        store.save_to(&ini_path).expect("save tags.ini");
        let loaded = TagStore::load_from(&ini_path);
        assert_eq!(loaded, store);
        assert_eq!(loaded.active_tags().len(), 3);
        assert!(loaded.has_tag(&p1, "Taxes, 2026=Q4"));

        // Legacy format migration test
        let legacy_path = unique_temp_path("legacy_tags.ini");
        fs::create_dir_all(legacy_path.parent().unwrap()).unwrap();
        fs::write(&legacy_path, "# legacy\n[tags]\n/tmp/old.pdf=red,blue\n").unwrap();
        let migrated = TagStore::load_from(&legacy_path);
        assert!(migrated.has_tag(Path::new("/tmp/old.pdf"), "Urgent"));
        assert!(migrated.has_tag(Path::new("/tmp/old.pdf"), "Media"));
        assert_eq!(migrated.active_tags().len(), 2);

        let _ = fs::remove_dir_all(ini_path.parent().unwrap());
        let _ = fs::remove_dir_all(legacy_path.parent().unwrap());
    }

    #[test]
    fn quick_presets_and_color_palette() {
        let presets = TagStore::quick_presets();
        assert_eq!(presets.len(), 6);
        assert_eq!(presets[0].name, "Urgent");
        assert_eq!(presets[0].color, TagColor::Red);
        for c in TagColor::ALL {
            assert_eq!(TagColor::from_key(c.key()), Some(c));
            assert_ne!(c.color32(false), c.color32(true));
        }
    }

    #[test]
    fn tags_save_reports_error_on_directory_and_readonly_parent() {
        use std::os::unix::fs::PermissionsExt;

        let dir_target = unique_temp_path("tags.ini");
        fs::create_dir_all(&dir_target).unwrap();
        let store = TagStore::default();
        assert!(store.save_to(&dir_target).is_err());

        let base = dir_target.parent().unwrap();
        if unsafe { libc::geteuid() } != 0 {
            let ro = base.join("ro");
            fs::create_dir_all(&ro).unwrap();
            let file = ro.join("tags.ini");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(store.save_to(&file).is_err());

            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            store.save_to(&file).expect("retry should succeed");
            assert!(file.exists());
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn comment_prefixed_tags_roundtrip_and_rename_path_merges_existing_tags() {
        let ini_path = unique_temp_path("special_tags.ini");
        let mut store = TagStore::default();
        let p1 = PathBuf::from("/tmp/first.txt");
        let p2 = PathBuf::from("/tmp/second.txt");

        store.toggle_tag(&p1, "#todo", TagColor::Red);
        store.toggle_tag(&p1, ";later", TagColor::Yellow);
        store.toggle_tag(&p1, "[wip]", TagColor::Blue);
        store.toggle_tag(&p2, "Keep", TagColor::Green);

        store.save_to(&ini_path).unwrap();
        let mut loaded = TagStore::load_from(&ini_path);
        assert_eq!(loaded, store);
        assert!(loaded.has_tag(&p1, "#todo"));
        assert_eq!(
            loaded.tags_for(&p1).iter().find(|d| d.name == "#todo").unwrap().color,
            TagColor::Red
        );
        assert!(loaded.has_tag(&p1, ";later"));
        assert!(loaded.has_tag(&p1, "[wip]"));

        // Renaming p1 onto p2 merges tags rather than discarding p2's existing tags.
        loaded.rename_path(&p1, &p2);
        assert!(loaded.tags_for(&p1).is_empty());
        assert!(loaded.has_tag(&p2, "#todo"));
        assert!(loaded.has_tag(&p2, "Keep"));

        let _ = fs::remove_dir_all(ini_path.parent().unwrap());
    }

    #[test]
    fn unreadable_or_invalid_utf8_tags_file_is_preserved_and_blocks_overwrite() {
        let ini_path = unique_temp_path("corrupt_tags.ini");
        let base = ini_path.parent().unwrap();
        fs::create_dir_all(base).unwrap();

        // 1. Invalid UTF-8 file must record load error and refuse overwrite on save_to.
        let invalid_bytes = b"[files]\n/tmp/a\xffb.txt=Urgent\n";
        fs::write(&ini_path, invalid_bytes).unwrap();
        let mut loaded = TagStore::load_from(&ini_path);
        assert!(loaded.load_error().is_some());
        loaded.toggle_tag(Path::new("/tmp/new.txt"), "Work", TagColor::Orange);
        assert!(
            loaded.save_to(&ini_path).is_err(),
            "save_to must refuse to wipe an unreadable/invalid-UTF-8 tags file"
        );
        assert_eq!(
            fs::read(&ini_path).unwrap(),
            invalid_bytes,
            "original file bytes must remain intact"
        );

        // 2. Unreadable (chmod 000) file must also be preserved (non-root).
        #[cfg(unix)]
        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            let perm_path = base.join("unreadable_tags.ini");
            let orig = b"# nautix custom tags\n[files]\n/tmp/keep.txt=Urgent\n";
            fs::write(&perm_path, orig).unwrap();
            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o000)).unwrap();

            let loaded_ro = TagStore::load_from(&perm_path);
            assert!(loaded_ro.load_error().is_some());
            assert!(loaded_ro.save_to(&perm_path).is_err());

            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(fs::read(&perm_path).unwrap(), orig);
        }

        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn unknown_sections_and_sectionless_entries_are_ignored() {
        let ini_path = unique_temp_path("unknown_sections.ini");
        fs::create_dir_all(ini_path.parent().unwrap()).unwrap();
        fs::write(
            &ini_path,
            "stray_before_section=red\n\
             [metadata]\n\
             format=blue\n\
             [future_v2]\n\
             color_mode=green\n\
             [files]\n\
             /tmp/real.txt=Work\n\
             [unknown_trailing]\n\
             ignored=yellow\n",
        )
        .unwrap();

        let loaded = TagStore::load_from(&ini_path);
        assert!(loaded.load_error().is_none());
        assert_eq!(loaded.paths_with_tag("Work"), vec![PathBuf::from("/tmp/real.txt")]);
        assert!(loaded.tags_for(Path::new("stray_before_section")).is_empty());
        assert!(loaded.tags_for(Path::new("format")).is_empty());
        assert!(loaded.tags_for(Path::new("color_mode")).is_empty());
        assert!(loaded.tags_for(Path::new("ignored")).is_empty());
        assert_eq!(loaded.active_tags().len(), 1);

        let _ = fs::remove_dir_all(ini_path.parent().unwrap());
    }

    #[test]
    fn space_padded_and_non_utf8_paths_roundtrip_cleanly() {
        let ini_path = unique_temp_path("space_and_raw_tags.ini");
        let mut store = TagStore::default();
        let trailing = PathBuf::from("/tmp/folder/trailing space ");
        let leading = PathBuf::from(" /tmp/leading space ");
        let literal_hex = PathBuf::from(r"/tmp/literal\xFF.txt");

        store.toggle_tag(&trailing, "Spaces", TagColor::Blue);
        store.toggle_tag(&leading, "Spaces", TagColor::Blue);
        store.toggle_tag(&literal_hex, "Escapes", TagColor::Green);

        #[cfg(unix)]
        let raw_path = PathBuf::from(OsString::from_vec(b"/tmp/raw_\xff_\xfe.bin".to_vec()));
        #[cfg(unix)]
        store.toggle_tag(&raw_path, "RawBytes", TagColor::Purple);

        store.save_to(&ini_path).expect("save tags");
        let loaded = TagStore::load_from(&ini_path);
        assert_eq!(loaded, store);
        assert!(loaded.has_tag(&trailing, "Spaces"));
        assert!(loaded.has_tag(&leading, "Spaces"));
        assert!(loaded.has_tag(&literal_hex, "Escapes"));
        #[cfg(unix)]
        assert!(loaded.has_tag(&raw_path, "RawBytes"));

        let _ = fs::remove_dir_all(ini_path.parent().unwrap());
    }
}
