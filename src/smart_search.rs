use std::cmp::Ordering as CmpOrdering;
use std::collections::BinaryHeap;
#[cfg(unix)]
use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime};

use crate::fs_ops::FileEntry;

const MAX_VISITED_ENTRIES: usize = 200_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmartSearch {
    pub id: String,
    pub name: String,
    pub root: PathBuf,
    pub name_pattern: String,
    pub extensions: Vec<String>,
    pub min_size_bytes: Option<u64>,
    pub max_age_days: Option<u64>,
    pub include_hidden: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SmartSearchStore {
    pub items: Vec<SmartSearch>,
    /// Populated when an existing smart searches file could not be loaded (unreadable / invalid
    /// UTF-8) so subsequent `save_to` calls to the same path refuse to silently wipe the file.
    load_error: Option<(PathBuf, String)>,
}

impl SmartSearchStore {
    pub fn default_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|dir| dir.join("smart_searches.ini"))
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_ref().map(|(_, msg)| msg.as_str())
    }

    pub fn try_load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!(
                    "Failed to read smart searches {}: {e}",
                    path.display()
                ));
            }
        };
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            format!(
                "Smart searches file {} contains invalid UTF-8: {e}",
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

        let mut items = Vec::new();
        let mut current: Option<SmartSearch> = None;

        for raw_line in content.lines() {
            let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            let trimmed = raw_line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }

            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() > 2 {
                if let Some(rule) = current.take()
                    && !rule.name.is_empty()
                    && !rule.root.as_os_str().is_empty()
                {
                    items.push(rule);
                }
                let id = trimmed[1..trimmed.len() - 1].trim().to_string();
                current = Some(SmartSearch {
                    id,
                    name: String::new(),
                    root: PathBuf::new(),
                    name_pattern: String::new(),
                    extensions: Vec::new(),
                    min_size_bytes: None,
                    max_age_days: None,
                    include_hidden: false,
                });
                continue;
            }

            if let Some(ref mut rule) = current
                && let Some((key, value)) = raw_line.split_once('=')
            {
                let key = key.trim().to_ascii_lowercase();
                match key.as_str() {
                    "name" => rule.name = unescape_ini(value),
                    "root" => rule.root = PathBuf::from(unescape_ini_os_str(value)),
                    "name_pattern" => rule.name_pattern = unescape_ini(value),
                    "extensions" => {
                        let val = unescape_ini(value);
                        rule.extensions = val
                            .split(',')
                            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                            .filter(|e| !e.is_empty())
                            .collect();
                    }
                    "min_size_bytes" => rule.min_size_bytes = value.trim().parse::<u64>().ok(),
                    "max_age_days" => rule.max_age_days = value.trim().parse::<u64>().ok(),
                    "include_hidden" => {
                        rule.include_hidden = matches!(
                            value.trim().to_ascii_lowercase().as_str(),
                            "true" | "1" | "yes"
                        )
                    }
                    _ => {}
                }
            }
        }

        if let Some(rule) = current
            && !rule.name.is_empty()
            && !rule.root.as_os_str().is_empty()
        {
            items.push(rule);
        }

        Self {
            items,
            load_error: None,
        }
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
        let mut out = String::from("# nautix smart saved searches\n\n");
        for (idx, rule) in self.items.iter().enumerate() {
            let id = sanitize_id(&rule.id, idx);
            out.push('[');
            out.push_str(&id);
            out.push_str("]\n");
            out.push_str("name=");
            out.push_str(&escape_ini(&rule.name));
            out.push('\n');
            out.push_str("root=");
            out.push_str(&escape_ini_os_str(rule.root.as_os_str()));
            out.push('\n');
            out.push_str("name_pattern=");
            out.push_str(&escape_ini(&rule.name_pattern));
            out.push('\n');
            out.push_str("extensions=");
            out.push_str(&escape_ini(&rule.extensions.join(",")));
            out.push('\n');
            if let Some(min_sz) = rule.min_size_bytes {
                out.push_str(&format!("min_size_bytes={min_sz}\n"));
            }
            if let Some(max_days) = rule.max_age_days {
                out.push_str(&format!("max_age_days={max_days}\n"));
            }
            out.push_str("include_hidden=");
            out.push_str(if rule.include_hidden { "true" } else { "false" });
            out.push_str("\n\n");
        }

        crate::fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write smart searches {}: {e}", path.display()))
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn add(&mut self, rule: SmartSearch) {
        if let Some(existing) = self.items.iter_mut().find(|r| r.id == rule.id) {
            *existing = rule;
        } else {
            self.items.push(rule);
        }
    }

    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.items.len();
        self.items.retain(|r| r.id != id);
        self.items.len() != before
    }
}

fn is_pseudo_fs_path(path: &Path) -> bool {
    path == Path::new("/proc")
        || path.starts_with("/proc/")
        || path == Path::new("/sys")
        || path.starts_with("/sys/")
        || path == Path::new("/dev")
        || path.starts_with("/dev/")
}

struct TopKEntry {
    entry: FileEntry,
    name_lower: String,
}

impl PartialEq for TopKEntry {
    fn eq(&self, other: &Self) -> bool {
        self.entry.modified == other.entry.modified
            && self.name_lower == other.name_lower
            && self.entry.path == other.entry.path
    }
}

impl Eq for TopKEntry {}

impl PartialOrd for TopKEntry {
    fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
        Some(self.cmp(other))
    }
}

impl Ord for TopKEntry {
    fn cmp(&self, other: &Self) -> CmpOrdering {
        // Reverse of the final newest-first sort order so BinaryHeap::peek() holds the WORST
        // item currently retained in the top-K set (evicted first when a newer match arrives).
        other
            .entry
            .modified
            .cmp(&self.entry.modified)
            .then_with(|| self.name_lower.cmp(&other.name_lower))
            .then_with(|| self.entry.path.cmp(&other.entry.path))
    }
}

/// Recursively walks `rule.root` (skipping symlinks, `.git`, GVFS, and pseudo-filesystems),
/// returning the top-`limit` newest matching regular files sorted newest-modified first.
pub fn run_smart_search(rule: &SmartSearch, limit: usize) -> Vec<FileEntry> {
    run_smart_search_with_cancel(rule, limit, &AtomicBool::new(false))
}

/// Cancellable variant of [`run_smart_search`] with a bounded top-K heap and visited-entry cap.
pub fn run_smart_search_with_cancel(
    rule: &SmartSearch,
    limit: usize,
    cancel: &AtomicBool,
) -> Vec<FileEntry> {
    if limit == 0
        || cancel.load(Ordering::Relaxed)
        || crate::fs_ops::is_gvfs_path(&rule.root)
        || is_pseudo_fs_path(&rule.root)
        || !rule.root.is_dir()
    {
        return Vec::new();
    }

    let now = SystemTime::now();
    let max_age = rule
        .max_age_days
        .map(|d| Duration::from_secs(d.saturating_mul(86_400)));
    let norm_exts: Vec<String> = rule
        .extensions
        .iter()
        .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
        .filter(|e| !e.is_empty())
        .collect();
    let pattern = if rule.name_pattern.trim().is_empty() {
        ""
    } else {
        rule.name_pattern.as_str()
    };

    let mut top_k: BinaryHeap<TopKEntry> = BinaryHeap::with_capacity(limit.min(1024));
    #[cfg(unix)]
    let mut seen_dir_inodes: HashSet<(u64, u64)> = HashSet::new();
    #[cfg(unix)]
    if let Ok(root_meta) = fs::metadata(&rule.root) {
        seen_dir_inodes.insert((root_meta.dev(), root_meta.ino()));
    }

    let mut stack = vec![rule.root.clone()];
    let mut visited = 0usize;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) || visited >= MAX_VISITED_ENTRIES {
            break;
        }
        if crate::fs_ops::is_gvfs_path(&dir) || is_pseudo_fs_path(&dir) {
            continue;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in read_dir.flatten() {
            if cancel.load(Ordering::Relaxed) || visited >= MAX_VISITED_ENTRIES {
                break;
            }
            visited += 1;

            let file_name_os = entry.file_name();
            #[cfg(unix)]
            let (is_git, is_hidden) = {
                let name_bytes = file_name_os.as_bytes();
                (name_bytes == b".git", name_bytes.starts_with(b"."))
            };
            #[cfg(not(unix))]
            let (is_git, is_hidden) = {
                let name_s = file_name_os.to_string_lossy();
                (name_s == ".git", name_s.starts_with('.'))
            };
            if is_git {
                continue;
            }
            if !rule.include_hidden && is_hidden {
                continue;
            }

            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }

            let path = entry.path();
            if crate::fs_ops::is_gvfs_path(&path) || is_pseudo_fs_path(&path) {
                continue;
            }

            if ft.is_dir() {
                #[cfg(unix)]
                if let Ok(meta) = fs::symlink_metadata(&path)
                    && seen_dir_inodes.insert((meta.dev(), meta.ino()))
                {
                    stack.push(path);
                }
                #[cfg(not(unix))]
                {
                    stack.push(path);
                }
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            let name = file_name_os.to_string_lossy().into_owned();
            if !pattern.is_empty() && !matches_name_pattern(pattern, &name) {
                continue;
            }

            if !norm_exts.is_empty() {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if !norm_exts.iter().any(|allowed| allowed == &ext) {
                    continue;
                }
            }

            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            let size = meta.len();
            if let Some(min_sz) = rule.min_size_bytes
                && size < min_sz
            {
                continue;
            }

            let modified = meta.modified().ok();
            if let Some(max_dur) = max_age {
                let Some(mtime) = modified else {
                    continue;
                };
                if let Ok(age) = now.duration_since(mtime)
                    && age > max_dur
                {
                    continue;
                }
            }

            let name_lower = name.to_lowercase();
            #[cfg(unix)]
            let mode = meta.permissions().mode();
            #[cfg(not(unix))]
            let mode = if meta.permissions().readonly() { 0o444 } else { 0o644 };
            let candidate = TopKEntry {
                entry: FileEntry {
                    path,
                    name,
                    is_dir: false,
                    is_symlink: false,
                    size,
                    modified,
                    mode,
                },
                name_lower,
            };

            if top_k.len() < limit {
                top_k.push(candidate);
            } else if let Some(worst) = top_k.peek()
                && candidate < *worst
            {
                top_k.pop();
                top_k.push(candidate);
            }
        }
    }

    let mut results: Vec<FileEntry> = top_k.into_iter().map(|h| h.entry).collect();
    results.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.path.cmp(&b.path))
    });
    results
}

fn matches_name_pattern(pattern: &str, name: &str) -> bool {
    if pattern.contains('*') || pattern.contains('?') || pattern.contains(';') {
        pattern
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .any(|p| crate::fs_ops::matches_glob(name, p))
    } else {
        name.to_lowercase().contains(&pattern.to_lowercase())
    }
}

fn sanitize_id(id: &str, idx: usize) -> String {
    let cleaned: String = id
        .trim()
        .chars()
        .filter(|&c| c != '[' && c != ']' && c != '\n' && c != '\r')
        .collect();
    if cleaned.is_empty() {
        format!("search-{}", idx + 1)
    } else {
        cleaned
    }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nautix_smart_search_{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn store_ini_roundtrip_and_crud() {
        let dir = unique_temp_dir("store");
        let ini_path = dir.join("smart_searches.ini");

        let mut store = SmartSearchStore::default();
        assert!(store.is_empty());

        let rule = SmartSearch {
            id: "large-videos".into(),
            name: "Large Videos".into(),
            root: PathBuf::from("/home/user/Videos"),
            name_pattern: "*.mp4;*.mkv".into(),
            extensions: vec!["mp4".into(), "mkv".into()],
            min_size_bytes: Some(50 * 1024 * 1024),
            max_age_days: Some(30),
            include_hidden: false,
        };
        store.add(rule.clone());
        assert!(!store.is_empty());

        store.save_to(&ini_path).expect("save smart searches");
        let loaded = SmartSearchStore::load_from(&ini_path);
        assert_eq!(loaded, store);
        assert_eq!(loaded.items, vec![rule]);

        assert!(store.remove("large-videos"));
        assert!(!store.remove("nonexistent"));
        assert!(store.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_smart_search_filters_by_extension_size_pattern_and_recency() {
        let dir = unique_temp_dir("run");
        let sub = dir.join("sub");
        let git = dir.join(".git");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&git).unwrap();

        fs::write(dir.join("small.png"), vec![0u8; 10]).unwrap();
        fs::write(sub.join("hero_banner.png"), vec![1u8; 2048]).unwrap();
        fs::write(sub.join("notes.txt"), vec![2u8; 4096]).unwrap();
        fs::write(git.join("ignored.png"), vec![3u8; 4096]).unwrap();
        fs::write(dir.join(".hidden.png"), vec![4u8; 4096]).unwrap();

        let rule = SmartSearch {
            id: "big-pngs".into(),
            name: "Big PNGs".into(),
            root: dir.clone(),
            name_pattern: "banner".into(),
            extensions: vec!["png".into()],
            min_size_bytes: Some(1024),
            max_age_days: Some(7),
            include_hidden: false,
        };

        let found = run_smart_search(&rule, 50);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].name, "hero_banner.png");
        assert_eq!(found[0].size, 2048);

        // Limit cap check
        let all_rule = SmartSearch {
            id: "all".into(),
            name: "All".into(),
            root: dir.clone(),
            name_pattern: String::new(),
            extensions: vec![],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: true,
        };
        let limited = run_smart_search(&all_rule, 2);
        assert_eq!(limited.len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn smart_searches_save_reports_error_on_directory_and_readonly_parent() {
        let dir = unique_temp_dir("save-err");
        let dir_target = dir.join("smart_searches.ini");
        fs::create_dir(&dir_target).unwrap();
        let store = SmartSearchStore::default();
        assert!(store.save_to(&dir_target).is_err());

        if unsafe { libc::geteuid() } != 0 {
            let ro = dir.join("ro");
            fs::create_dir(&ro).unwrap();
            let file = ro.join("smart_searches.ini");
            fs::set_permissions(&ro, fs::Permissions::from_mode(0o555)).unwrap();
            assert!(store.save_to(&file).is_err());

            fs::set_permissions(&ro, fs::Permissions::from_mode(0o755)).unwrap();
            store.save_to(&file).expect("retry should succeed");
            assert!(file.exists());
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn top_k_heap_returns_newest_by_mtime_regardless_of_dfs_order() {
        let dir = unique_temp_dir("topk");
        let sub_a = dir.join("a_dir");
        let sub_z = dir.join("z_dir");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_z).unwrap();

        let set_mtime = |path: &Path, secs: i64| {
            let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
            let times = [
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: 0,
                },
                libc::timespec {
                    tv_sec: secs,
                    tv_nsec: 0,
                },
            ];
            let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
            assert_eq!(rc, 0, "utimensat failed for {}", path.display());
        };

        let f_old1 = dir.join("old1.txt");
        let f_old2 = sub_a.join("old2.txt");
        let f_mid = sub_a.join("mid.txt");
        let f_new1 = sub_z.join("newest_1.txt");
        let f_new2 = dir.join("newest_2.txt");

        for f in [&f_old1, &f_old2, &f_mid, &f_new1, &f_new2] {
            fs::write(f, b"data").unwrap();
        }
        set_mtime(&f_old1, 1_700_000_100);
        set_mtime(&f_old2, 1_700_000_200);
        set_mtime(&f_mid, 1_700_000_300);
        set_mtime(&f_new2, 1_700_000_400);
        set_mtime(&f_new1, 1_700_000_500);

        let rule = SmartSearch {
            id: "recent".into(),
            name: "Recent".into(),
            root: dir.clone(),
            name_pattern: String::new(),
            extensions: vec!["txt".into()],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        };

        let top2 = run_smart_search(&rule, 2);
        assert_eq!(top2.len(), 2);
        assert_eq!(top2[0].name, "newest_1.txt");
        assert_eq!(top2[1].name, "newest_2.txt");

        // Cancellable variant stops immediately when cancelled.
        let cancelled = run_smart_search_with_cancel(&rule, 10, &AtomicBool::new(true));
        assert!(cancelled.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ini_roundtrip_preserves_spaces_escapes_extensions_and_non_utf8_root() {
        let dir = unique_temp_dir("ini-spaces");
        let ini_path = dir.join("smart_searches.ini");

        let mut store = SmartSearchStore::default();
        let rule_spaces = SmartSearch {
            id: "spaced".into(),
            name: " Spaced Rule ".into(),
            root: PathBuf::from("/tmp/ dir with spaces "),
            name_pattern: " report ".into(),
            extensions: vec!["txt".into(), "log".into()],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        };
        let rule_non_utf8 = SmartSearch {
            id: "rawbytes".into(),
            name: "Raw Bytes".into(),
            root: PathBuf::from(OsStr::from_bytes(b"/tmp/raw_\xff_\xfe_dir\\x41")),
            name_pattern: "a\\nb".into(),
            extensions: vec!["rs".into()],
            min_size_bytes: Some(128),
            max_age_days: None,
            include_hidden: true,
        };
        store.add(rule_spaces.clone());
        store.add(rule_non_utf8.clone());

        store.save_to(&ini_path).unwrap();
        let loaded = SmartSearchStore::load_from(&ini_path);
        assert_eq!(loaded.items, vec![rule_spaces, rule_non_utf8]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_error_blocks_overwriting_corrupt_or_unreadable_file() {
        let dir = unique_temp_dir("load-err");
        let ini_path = dir.join("smart_searches.ini");
        let invalid = b"[bad]\nroot=/tmp/\xff\n";
        fs::write(&ini_path, invalid).unwrap();

        let mut loaded = SmartSearchStore::load_from(&ini_path);
        assert!(loaded.load_error().is_some());
        loaded.add(SmartSearch {
            id: "new".into(),
            name: "New".into(),
            root: PathBuf::from("/tmp"),
            name_pattern: String::new(),
            extensions: vec![],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        });
        assert!(loaded.save_to(&ini_path).is_err());
        assert_eq!(fs::read(&ini_path).unwrap(), invalid);

        if unsafe { libc::geteuid() } != 0 {
            let perm_path = dir.join("unreadable.ini");
            let orig = b"[keep]\nname=Keep\nroot=/tmp\n";
            fs::write(&perm_path, orig).unwrap();
            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o000)).unwrap();

            let loaded_ro = SmartSearchStore::load_from(&perm_path);
            assert!(loaded_ro.load_error().is_some());
            assert!(loaded_ro.save_to(&perm_path).is_err());

            fs::set_permissions(&perm_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(fs::read(&perm_path).unwrap(), orig);
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
