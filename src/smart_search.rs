use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::fs_ops::FileEntry;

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
}

impl SmartSearchStore {
    pub fn default_path() -> Option<PathBuf> {
        dirs::config_dir().map(|dir| dir.join("rust-fm").join("smart_searches.ini"))
    }

    pub fn load_from(path: &Path) -> Self {
        let Ok(content) = fs::read_to_string(path) else {
            return Self::default();
        };

        let mut items = Vec::new();
        let mut current: Option<SmartSearch> = None;

        for raw_line in content.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }

            if line.starts_with('[') && line.ends_with(']') && line.len() > 2 {
                if let Some(rule) = current.take()
                    && !rule.name.is_empty()
                    && !rule.root.as_os_str().is_empty()
                {
                    items.push(rule);
                }
                let id = line[1..line.len() - 1].trim().to_string();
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
                && let Some((key, value)) = line.split_once('=')
            {
                let key = key.trim().to_ascii_lowercase();
                let val = unescape_ini(value.trim());
                match key.as_str() {
                    "name" => rule.name = val,
                    "root" => rule.root = PathBuf::from(val),
                    "name_pattern" => rule.name_pattern = val,
                    "extensions" => {
                        rule.extensions = val
                            .split(',')
                            .map(|e| e.trim().trim_start_matches('.').to_ascii_lowercase())
                            .filter(|e| !e.is_empty())
                            .collect();
                    }
                    "min_size_bytes" => rule.min_size_bytes = val.trim().parse::<u64>().ok(),
                    "max_age_days" => rule.max_age_days = val.trim().parse::<u64>().ok(),
                    "include_hidden" => {
                        rule.include_hidden =
                            matches!(val.trim().to_ascii_lowercase().as_str(), "true" | "1" | "yes")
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

        Self { items }
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let mut out = String::from("# rust-fm smart saved searches\n\n");
        for (idx, rule) in self.items.iter().enumerate() {
            let id = sanitize_id(&rule.id, idx);
            out.push('[');
            out.push_str(&id);
            out.push_str("]\n");
            out.push_str("name=");
            out.push_str(&escape_ini(&rule.name));
            out.push('\n');
            out.push_str("root=");
            out.push_str(&escape_ini(&rule.root.to_string_lossy()));
            out.push('\n');
            out.push_str("name_pattern=");
            out.push_str(&escape_ini(&rule.name_pattern));
            out.push('\n');
            out.push_str("extensions=");
            out.push_str(&rule.extensions.join(","));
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

/// Recursively walks `rule.root` (skipping symlinks and `.git`), returning matching regular files
/// capped at `limit`, sorted newest-modified first.
pub fn run_smart_search(rule: &SmartSearch, limit: usize) -> Vec<FileEntry> {
    if limit == 0 || !rule.root.is_dir() {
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
    let trimmed_pattern = rule.name_pattern.trim();

    let mut results = Vec::new();
    let mut stack = vec![rule.root.clone()];

    while let Some(dir) = stack.pop() {
        if results.len() >= limit {
            break;
        }
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };

        for entry in read_dir.flatten() {
            if results.len() >= limit {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == ".git" {
                continue;
            }
            if !rule.include_hidden && name.starts_with('.') {
                continue;
            }

            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }

            let path = entry.path();
            if ft.is_dir() {
                stack.push(path);
                continue;
            }
            if !ft.is_file() {
                continue;
            }

            if !trimmed_pattern.is_empty() && !matches_name_pattern(trimmed_pattern, &name) {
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

            results.push(FileEntry {
                path,
                name,
                is_dir: false,
                is_symlink: false,
                size,
                modified,
                mode: meta.permissions().mode(),
            });
        }
    }

    results.sort_by(|a, b| {
        b.modified
            .cmp(&a.modified)
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
    });
    results
}

fn matches_name_pattern(pattern: &str, name: &str) -> bool {
    if pattern.contains('*') || pattern.contains('?') || pattern.contains(';') {
        pattern
            .split(';')
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .any(|p| glob_matches_ci(p, name))
    } else {
        name.to_lowercase().contains(&pattern.to_lowercase())
    }
}

fn glob_matches_ci(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.to_lowercase().chars().collect();
    let t: Vec<char> = text.to_lowercase().chars().collect();

    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_idx: Option<usize> = None;
    let mut match_idx = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_idx = Some(pi);
            match_idx = ti;
            pi += 1;
        } else if let Some(s_idx) = star_idx {
            pi = s_idx + 1;
            match_idx += 1;
            ti = match_idx;
        } else {
            return false;
        }
    }

    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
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
    use std::time::UNIX_EPOCH;

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rust_fm_smart_search_{prefix}_{nanos}"));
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
}
