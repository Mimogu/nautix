use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Local};
use regex::RegexBuilder;

use crate::fs_ops;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaseTransform {
    None,
    Lower,
    Upper,
    Title,
    Snake,
    Kebab,
}

impl CaseTransform {
    pub fn label(self) -> &'static str {
        match self {
            Self::None => "Unchanged",
            Self::Lower => "lowercase",
            Self::Upper => "UPPERCASE",
            Self::Title => "Title Case",
            Self::Snake => "snake_case",
            Self::Kebab => "kebab-case",
        }
    }

    pub const ALL: [Self; 6] = [
        Self::None,
        Self::Lower,
        Self::Upper,
        Self::Title,
        Self::Snake,
        Self::Kebab,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NumberingMode {
    Off,
    Prefix,
    Suffix,
    ReplaceStem,
}

impl NumberingMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Prefix => "Prefix (001_name)",
            Self::Suffix => "Suffix (name_001)",
            Self::ReplaceStem => "Replace Stem (001.ext)",
        }
    }

    pub const ALL: [Self; 4] = [
        Self::Off,
        Self::Prefix,
        Self::Suffix,
        Self::ReplaceStem,
    ];
}

#[derive(Clone, Debug)]
pub struct BulkRenameConfig {
    pub find: String,
    pub replace: String,
    pub use_regex: bool,
    pub case_sensitive: bool,
    pub prefix: String,
    pub suffix: String,
    pub case_transform: CaseTransform,
    pub numbering: NumberingMode,
    pub num_start: usize,
    pub num_step: usize,
    pub num_pad: usize,
    pub num_sep: String,
    pub include_extension: bool,
    /// When `true` and `pattern` is non-empty, applies KRename-style token expansion
    /// (`[N]`, `[N1-5]`, `[E]`, `[C]`, `[C:03]`, `[D]`, `[P]`).
    pub use_pattern: bool,
    pub pattern: String,
}

impl Default for BulkRenameConfig {
    fn default() -> Self {
        Self {
            find: String::new(),
            replace: String::new(),
            use_regex: false,
            case_sensitive: false,
            prefix: String::new(),
            suffix: String::new(),
            case_transform: CaseTransform::None,
            numbering: NumberingMode::Off,
            num_start: 1,
            num_step: 1,
            num_pad: 3,
            num_sep: "_".to_owned(),
            include_extension: false,
            use_pattern: false,
            pattern: String::new(),
        }
    }
}

/// Clickable token reference list for KRename-style pattern mode UI.
pub fn available_pattern_tokens() -> &'static [(&'static str, &'static str)] {
    &[
        ("[N]", "Original name (stem)"),
        ("[N1-5]", "Characters 1–5 of name"),
        ("[E]", "File extension"),
        ("[C]", "Counter"),
        ("[C:03]", "Zero-padded counter (3 digits)"),
        ("[D]", "Modified date (YYYY-MM-DD)"),
        ("[P]", "Parent folder name"),
    ]
}

#[derive(Clone, Debug)]
pub struct RenamePreviewRow {
    pub src: PathBuf,
    pub old_name: String,
    pub new_name: String,
    pub changed: bool,
    pub conflict: Option<String>,
}

pub struct BulkRenamePlan {
    pub rows: Vec<RenamePreviewRow>,
    pub regex_error: Option<String>,
    pub has_conflicts: bool,
    pub changed_count: usize,
}

fn split_name_ext(name: &str, is_dir: bool) -> (&str, &str) {
    if is_dir {
        return (name, "");
    }
    // Preserve compound archive extensions (matching fs_ops::split_stem_and_ext).
    const COMPOUND_EXTS: &[&str] = &[".tar.gz", ".tar.zst", ".tar.xz", ".tar.bz2", ".tar.lz4"];
    for compound in COMPOUND_EXTS {
        if name.len() > compound.len() {
            let split_at = name.len() - compound.len();
            if name.is_char_boundary(split_at) {
                let (stem, tail) = name.split_at(split_at);
                if !stem.is_empty() && tail.eq_ignore_ascii_case(compound) {
                    return (stem, tail);
                }
            }
        }
    }
    if let Some(dot) = name.rfind('.')
        && dot > 0
    {
        return (&name[..dot], &name[dot..]);
    }
    (name, "")
}

/// Expands KRename-style tokens (`[N]`, `[N1-5]`, `[E]`, `[C]`, `[C:03]`, `[D]`, `[P]`).
/// Returns `(expanded_string, pattern_referenced_ext)`.
fn expand_pattern_tokens(
    pattern: &str,
    stem: &str,
    ext_no_dot: &str,
    parent_name: &str,
    date_str: &str,
    seq_val: usize,
    default_pad: usize,
) -> (String, bool) {
    let mut out = String::with_capacity(pattern.len() + stem.len());
    let mut used_ext = false;
    let bytes = pattern.as_bytes();
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some(rel_close) = pattern[i + 1..].find(']')
        {
            let token = &pattern[i + 1..i + 1 + rel_close];
            if let Some((expanded, is_ext)) =
                eval_single_token(token, stem, ext_no_dot, parent_name, date_str, seq_val, default_pad)
            {
                out.push_str(&expanded);
                if is_ext {
                    used_ext = true;
                }
                i += rel_close + 2;
                continue;
            }
        }
        let ch = pattern[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    (out, used_ext)
}

fn eval_single_token(
    token: &str,
    stem: &str,
    ext_no_dot: &str,
    parent_name: &str,
    date_str: &str,
    seq_val: usize,
    default_pad: usize,
) -> Option<(String, bool)> {
    if token == "N" {
        return Some((stem.to_owned(), false));
    }
    if token == "E" {
        return Some((ext_no_dot.to_owned(), true));
    }
    if token == "D" {
        return Some((date_str.to_owned(), false));
    }
    if token == "P" {
        return Some((parent_name.to_owned(), false));
    }
    if token == "C" {
        let width = default_pad.clamp(1, 8);
        return Some((format!("{seq_val:0width$}"), false));
    }
    if let Some(spec) = token.strip_prefix("C:") {
        let spec = spec.trim();
        let width = if spec.starts_with('0') || spec.chars().all(|c| c.is_ascii_digit()) {
            spec.parse::<usize>().ok()?.clamp(1, 12)
        } else {
            return None;
        };
        return Some((format!("{seq_val:0width$}"), false));
    }
    if let Some(range) = token.strip_prefix('N')
        && let Some((start_s, end_s)) = range.split_once('-')
    {
        let chars: Vec<char> = stem.chars().collect();
        let start_1 = if start_s.is_empty() {
            1usize
        } else {
            start_s.parse::<usize>().ok()?
        };
        let end_1 = if end_s.is_empty() {
            chars.len()
        } else {
            end_s.parse::<usize>().ok()?
        };
        if start_1 == 0 || end_1 < start_1 || start_1 > chars.len() {
            return Some((String::new(), false));
        }
        let slice: String = chars[start_1 - 1..end_1.min(chars.len())].iter().collect();
        return Some((slice, false));
    }
    None
}

fn apply_case(input: &str, mode: CaseTransform) -> String {
    match mode {
        CaseTransform::None => input.to_owned(),
        CaseTransform::Lower => input.to_lowercase(),
        CaseTransform::Upper => input.to_uppercase(),
        CaseTransform::Title => {
            let mut out = String::with_capacity(input.len());
            let mut capitalize_next = true;
            for ch in input.chars() {
                if ch.is_alphanumeric() {
                    if capitalize_next {
                        for uc in ch.to_uppercase() {
                            out.push(uc);
                        }
                        capitalize_next = false;
                    } else {
                        for lc in ch.to_lowercase() {
                            out.push(lc);
                        }
                    }
                } else {
                    out.push(ch);
                    capitalize_next = true;
                }
            }
            out
        }
        CaseTransform::Snake => split_words_join(input, '_'),
        CaseTransform::Kebab => split_words_join(input, '-'),
    }
}

fn split_words_join(input: &str, sep: char) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_sep = true;
    for ch in input.chars() {
        if ch.is_whitespace() || ch == '-' || ch == '_' {
            if !prev_sep && !out.is_empty() {
                out.push(sep);
                prev_sep = true;
            }
        } else {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_sep = false;
        }
    }
    while out.ends_with(sep) {
        out.pop();
    }
    out
}

fn error_plan(targets: &[PathBuf], error: String) -> BulkRenamePlan {
    let rows = targets
        .iter()
        .map(|p| {
            let old = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            RenamePreviewRow {
                src: p.clone(),
                new_name: old.clone(),
                old_name: old,
                changed: false,
                conflict: None,
            }
        })
        .collect();
    BulkRenamePlan {
        rows,
        regex_error: Some(error),
        has_conflicts: true,
        changed_count: 0,
    }
}

#[cfg(any(windows, test))]
fn validate_windows_filename(name: &str) -> Option<&'static str> {
    if name.chars().any(|c| {
        matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) <= 0x1F
    }) {
        return Some("Name contains forbidden Windows character");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Some("Name cannot end with '.' or space on Windows");
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let is_dos_reserved = matches!(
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
    );
    if is_dos_reserved {
        return Some("Name is reserved on Windows");
    }
    if name.encode_utf16().count() > 255 {
        return Some("Name exceeds 255 UTF-16 code units");
    }
    None
}

fn validate_platform_filename(name: &str) -> Option<&'static str> {
    #[cfg(windows)]
    {
        validate_windows_filename(name)
    }
    #[cfg(not(windows))]
    {
        if name.len() > 255 {
            Some("Name exceeds 255 bytes")
        } else {
            None
        }
    }
}

#[cfg(windows)]
fn path_collision_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

#[cfg(not(windows))]
fn path_collision_key(path: &Path) -> PathBuf {
    path.to_path_buf()
}

/// Computes a live preview of all bulk renames with collision & validation checks.
pub fn compute_plan(targets: &[PathBuf], cfg: &BulkRenameConfig) -> BulkRenamePlan {
    let compiled_regex = if !cfg.find.is_empty() && cfg.use_regex {
        match RegexBuilder::new(&cfg.find)
            .case_insensitive(!cfg.case_sensitive)
            .build()
        {
            Ok(re) => Some(re),
            Err(err) => return error_plan(targets, err.to_string()),
        }
    } else {
        None
    };

    // Precompile case-insensitive literal finder once per compute_plan instead of per file.
    let compiled_ci_literal = if !cfg.find.is_empty() && !cfg.use_regex && !cfg.case_sensitive {
        match RegexBuilder::new(&regex::escape(&cfg.find))
            .case_insensitive(true)
            .build()
        {
            Ok(re) => Some(re),
            Err(err) => return error_plan(targets, format!("Search pattern error: {err}")),
        }
    } else {
        None
    };

    let src_set: HashSet<_> = targets.iter().map(|p| path_collision_key(p)).collect();
    let mut rows = Vec::with_capacity(targets.len());
    let mut target_counts: HashMap<_, usize> = HashMap::new();

    for (idx, src) in targets.iter().enumerate() {
        let raw_name = src.file_name();
        let old_name = raw_name
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        if raw_name.is_some_and(|n| n.to_str().is_none()) {
            rows.push(RenamePreviewRow {
                src: src.clone(),
                new_name: old_name.clone(),
                old_name,
                changed: false,
                conflict: Some("Non-UTF-8 filename is not supported in bulk rename".to_owned()),
            });
            continue;
        }
        // Use symlink_metadata so a symlink pointing to a directory is NOT treated as a directory.
        let sym_meta = fs::symlink_metadata(src).ok();
        let is_dir = sym_meta.as_ref().is_some_and(|m| m.is_dir());

        let (base_part, ext_part) = if cfg.include_extension {
            (old_name.as_str(), "")
        } else {
            split_name_ext(&old_name, is_dir)
        };

        let seq_val = cfg
            .num_start
            .saturating_add(idx.saturating_mul(cfg.num_step.max(1)));
        let mut pattern_used_ext = false;

        let mut stem = if cfg.use_pattern && !cfg.pattern.is_empty() {
            let ext_no_dot = ext_part.strip_prefix('.').unwrap_or(ext_part);
            let parent_name = src
                .parent()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let date_str = sym_meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .map(|t| DateTime::<Local>::from(t).format("%Y-%m-%d").to_string())
                .unwrap_or_else(|| Local::now().format("%Y-%m-%d").to_string());
            let (expanded, used_ext) = expand_pattern_tokens(
                &cfg.pattern,
                base_part,
                ext_no_dot,
                &parent_name,
                &date_str,
                seq_val,
                cfg.num_pad,
            );
            pattern_used_ext = used_ext;
            expanded
        } else {
            base_part.to_owned()
        };

        // 1. Find & replace
        if !cfg.find.is_empty() {
            if let Some(re) = &compiled_regex {
                stem = re.replace_all(&stem, cfg.replace.as_str()).into_owned();
            } else if cfg.case_sensitive {
                stem = stem.replace(&cfg.find, &cfg.replace);
            } else if let Some(re) = &compiled_ci_literal {
                stem = re
                    .replace_all(&stem, regex::NoExpand(cfg.replace.as_str()))
                    .into_owned();
            }
        }

        // 2. Case transform
        stem = apply_case(&stem, cfg.case_transform);

        // 3. Sequential numbering (when not in pattern mode, or if user explicitly enabled both)
        if !(cfg.use_pattern && !cfg.pattern.is_empty()) {
            let num_str = format!("{:0width$}", seq_val, width = cfg.num_pad.clamp(1, 8));
            stem = match cfg.numbering {
                NumberingMode::Off => stem,
                NumberingMode::Prefix => format!("{num_str}{}{stem}", cfg.num_sep),
                NumberingMode::Suffix => format!("{stem}{}{num_str}", cfg.num_sep),
                NumberingMode::ReplaceStem => num_str,
            };
        }

        // 4. Prefix / Suffix
        if !cfg.prefix.is_empty() || !cfg.suffix.is_empty() {
            stem = format!("{}{stem}{}", cfg.prefix, cfg.suffix);
        }

        let new_name = if pattern_used_ext {
            stem
        } else {
            format!("{stem}{ext_part}")
        };
        let changed = new_name != old_name;

        let mut conflict = None;
        if new_name.trim().is_empty() || new_name == "." || new_name == ".." {
            conflict = Some("Invalid filename".to_owned());
        } else if new_name.contains('/') || new_name.contains('\0') {
            conflict = Some("Name cannot contain '/' or NUL".to_owned());
        } else if let Some(err) = validate_platform_filename(&new_name) {
            conflict = Some(err.to_owned());
        } else if let Some(parent) = src.parent() {
            let dst = parent.join(&new_name);
            let dst_key = path_collision_key(&dst);
            *target_counts.entry(dst_key.clone()).or_insert(0) += 1;
            if changed && !src_set.contains(&dst_key) && (dst.exists() || fs::symlink_metadata(&dst).is_ok()) {
                conflict = Some("Already exists on disk".to_owned());
            }
        }

        rows.push(RenamePreviewRow {
            src: src.clone(),
            old_name,
            new_name,
            changed,
            conflict,
        });
    }

    // Mark duplicate target collisions within the batch
    for row in &mut rows {
        if row.conflict.is_none()
            && let Some(parent) = row.src.parent()
        {
            let dst_key = path_collision_key(&parent.join(&row.new_name));
            if target_counts.get(&dst_key).copied().unwrap_or(0) > 1 {
                row.conflict = Some("Duplicate target name".to_owned());
            }
        }
    }

    let has_conflicts = rows.iter().any(|r| r.conflict.is_some());
    let changed_count = rows.iter().filter(|r| r.changed).count();

    BulkRenamePlan {
        rows,
        regex_error: None,
        has_conflicts,
        changed_count,
    }
}

/// Safely executes a validated bulk rename plan using a two-phase temporary rename
/// so cyclic/overlapping renames (like `1.txt -> 2.txt` and `2.txt -> 3.txt`) never collide.
/// Returns the list of `(original_path, final_path)` pairs for Undo support.
pub fn execute_plan(plan: &BulkRenamePlan) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if plan.has_conflicts {
        return Err("Resolve naming conflicts before applying bulk rename".to_owned());
    }

    let mut pending: Vec<(PathBuf, PathBuf)> = Vec::new();
    for row in &plan.rows {
        if !row.changed {
            continue;
        }
        let parent = row
            .src
            .parent()
            .ok_or_else(|| format!("No parent dir for {}", row.src.display()))?;
        pending.push((row.src.clone(), parent.join(&row.new_name)));
    }
    execute_pairs_two_phase(&pending)
}

/// Safely renames a batch of `(src, dst)` pairs using a two-phase temporary sibling rename.
/// Handles cyclic/overlapping renames (`a -> b, b -> a` or `1 -> 2, 2 -> 3`) without
/// overwriting any file, and rolls back all staged/completed renames using two-phase rollback
/// if any step fails, surfacing any rollback/cleanup failures and recovery paths.
pub fn execute_pairs_two_phase(
    pairs: &[(PathBuf, PathBuf)],
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    execute_pairs_two_phase_with(pairs, fs_ops::rename_no_replace)
}

fn format_rollback_error(
    primary: &str,
    rollback_errors: &[String],
    recovery_paths: &[(PathBuf, PathBuf)],
) -> String {
    if rollback_errors.is_empty() {
        return format!("{primary} (rolled back all changes)");
    }
    let rb_detail = rollback_errors.join("; ");
    let rec_detail = recovery_paths
        .iter()
        .map(|(cur, orig)| format!("{} -> {}", cur.display(), orig.display()))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        "{primary}; rollback failed ({rb_detail}); recovery paths (current -> original): {rec_detail}"
    )
}

fn execute_pairs_two_phase_with<F>(
    pairs: &[(PathBuf, PathBuf)],
    mut rename_fn: F,
) -> Result<Vec<(PathBuf, PathBuf)>, String>
where
    F: FnMut(&Path, &Path) -> io::Result<()>,
{
    if pairs.is_empty() {
        return Ok(Vec::new());
    }

    // Validate no destination outside the moving set already exists on disk (prevents silent clobber).
    let src_set: HashSet<_> = pairs
        .iter()
        .filter(|(s, d)| s != d)
        .map(|(s, _)| path_collision_key(s))
        .collect();
    let mut dst_seen: HashSet<_> = HashSet::with_capacity(pairs.len());
    for (src, dst) in pairs {
        if src == dst {
            continue;
        }
        let dst_key = path_collision_key(dst);
        if !dst_seen.insert(dst_key.clone()) {
            return Err(format!("Duplicate destination in rename batch: {}", dst.display()));
        }
        if !src_set.contains(&dst_key)
            && (dst.exists() || fs::symlink_metadata(dst).is_ok())
        {
            return Err(format!("Destination already exists: {}", dst.display()));
        }
    }

    // Phase 1: move each source to a unique temporary sibling path using no-replace semantics.
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(pairs.len());
    for (i, (src, dst)) in pairs.iter().enumerate() {
        if src == dst {
            continue;
        }
        let parent = src.parent().unwrap_or_else(|| Path::new("."));
        let mut temp = parent.join(format!(".nautix-bulkrename-{pid}-{i}"));
        let mut salt = 0u32;
        while temp.exists() || fs::symlink_metadata(&temp).is_ok() {
            salt += 1;
            temp = parent.join(format!(".nautix-bulkrename-{pid}-{i}-{salt}"));
        }
        if let Err(e) = rename_fn(src, &temp) {
            let mut rollback_errors = Vec::new();
            let mut recovery_paths = Vec::new();
            for (orig, tmp, _) in staged.into_iter().rev() {
                if let Err(rb_err) = rename_fn(&tmp, &orig) {
                    rollback_errors.push(format!(
                        "restore {} -> {}: {rb_err}",
                        tmp.display(),
                        orig.display()
                    ));
                    recovery_paths.push((tmp, orig));
                }
            }
            return Err(format_rollback_error(
                &format!("Rename failed for {}: {e}", src.display()),
                &rollback_errors,
                &recovery_paths,
            ));
        }
        staged.push((src.clone(), temp, dst.clone()));
    }

    // Phase 2: move each staged temp path to its final destination.
    let mut completed: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(staged.len());
    let mut iter = staged.into_iter();
    while let Some((orig, temp, dst)) = iter.next() {
        if let Err(e) = rename_fn(&temp, &dst) {
            // Two-phase rollback:
            // Step A: move already-finalized destinations back to their unique temp paths
            //         so cyclic/overlapping names (e.g. a->b, b->c) never collide or clobber.
            // Step B: move every staged temp path back to its original path without clobbering.
            let mut rollback_errors = Vec::new();
            let mut recovery_paths = Vec::new();
            let mut to_restore: Vec<(PathBuf, PathBuf)> = Vec::new();
            to_restore.push((temp, orig));
            for (rem_orig, rem_temp, _) in iter {
                to_restore.push((rem_temp, rem_orig));
            }
            for (comp_orig, comp_temp, comp_dst) in completed.into_iter().rev() {
                match rename_fn(&comp_dst, &comp_temp) {
                    Ok(()) => to_restore.push((comp_temp, comp_orig)),
                    Err(rb_err) => {
                        rollback_errors.push(format!(
                            "re-stage {} -> {}: {rb_err}",
                            comp_dst.display(),
                            comp_temp.display()
                        ));
                        recovery_paths.push((comp_dst, comp_orig));
                    }
                }
            }
            for (tmp, orig_path) in to_restore {
                if let Err(rb_err) = rename_fn(&tmp, &orig_path) {
                    rollback_errors.push(format!(
                        "restore {} -> {}: {rb_err}",
                        tmp.display(),
                        orig_path.display()
                    ));
                    recovery_paths.push((tmp, orig_path));
                }
            }
            return Err(format_rollback_error(
                &format!("Finalize rename failed for {}: {e}", dst.display()),
                &rollback_errors,
                &recovery_paths,
            ));
        }
        completed.push((orig, temp, dst));
    }

    Ok(completed
        .into_iter()
        .map(|(orig, _, dst)| (orig, dst))
        .collect())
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
            .join(format!("nautix-bulk-test-{label}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn bulk_rename_find_replace_regex_case_and_numbering() {
        let dir = temp_dir("ops");
        let a = dir.join("IMG_001.JPG");
        let b = dir.join("IMG_002.JPG");
        fs::write(&a, "1").unwrap();
        fs::write(&b, "2").unwrap();

        let cfg = BulkRenameConfig {
            find: r"IMG_\d+".to_owned(),
            replace: "vacation photo".to_owned(),
            use_regex: true,
            case_transform: CaseTransform::Snake,
            numbering: NumberingMode::Suffix,
            num_start: 10,
            num_step: 5,
            num_pad: 3,
            num_sep: "-".to_owned(),
            prefix: "trip_".to_owned(),
            ..Default::default()
        };

        let plan = compute_plan(&[a.clone(), b.clone()], &cfg);
        assert!(!plan.has_conflicts);
        assert_eq!(plan.changed_count, 2);
        assert_eq!(plan.rows[0].new_name, "trip_vacation_photo-010.JPG");
        assert_eq!(plan.rows[1].new_name, "trip_vacation_photo-015.JPG");

        let pairs = execute_plan(&plan).unwrap();
        assert_eq!(pairs.len(), 2);
        assert!(dir.join("trip_vacation_photo-010.JPG").exists());
        assert!(dir.join("trip_vacation_photo-015.JPG").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bulk_rename_detects_collisions_and_handles_overlapping_renames_safely() {
        let dir = temp_dir("overlap");
        let f1 = dir.join("001.txt");
        let f2 = dir.join("002.txt");
        fs::write(&f1, "one").unwrap();
        fs::write(&f2, "two").unwrap();

        // Overlapping shift: 001.txt -> 002.txt, 002.txt -> 003.txt
        let shift_cfg = BulkRenameConfig {
            numbering: NumberingMode::ReplaceStem,
            num_start: 2,
            num_step: 1,
            num_pad: 3,
            ..Default::default()
        };
        let plan = compute_plan(&[f1.clone(), f2.clone()], &shift_cfg);
        assert!(!plan.has_conflicts);
        execute_plan(&plan).unwrap();
        assert_eq!(fs::read_to_string(dir.join("002.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(dir.join("003.txt")).unwrap(), "two");

        // Duplicate target collision detection
        let collide_cfg = BulkRenameConfig {
            find: r"\d+".to_owned(),
            replace: "same".to_owned(),
            use_regex: true,
            ..Default::default()
        };
        let collide_plan = compute_plan(&[dir.join("002.txt"), dir.join("003.txt")], &collide_cfg);
        assert!(collide_plan.has_conflicts);
        assert!(execute_plan(&collide_plan).is_err());

        // Cyclic undo via execute_pairs_two_phase preserves all contents without clobbering
        let undo_pairs = vec![
            (dir.join("002.txt"), dir.join("001.txt")),
            (dir.join("003.txt"), dir.join("002.txt")),
        ];
        execute_pairs_two_phase(&undo_pairs).unwrap();
        assert_eq!(fs::read_to_string(dir.join("001.txt")).unwrap(), "one");
        assert_eq!(fs::read_to_string(dir.join("002.txt")).unwrap(), "two");
        assert!(!dir.join("003.txt").exists());

        // Swap cycle: 001.txt <-> 002.txt
        let swap = vec![
            (dir.join("001.txt"), dir.join("002.txt")),
            (dir.join("002.txt"), dir.join("001.txt")),
        ];
        execute_pairs_two_phase(&swap).unwrap();
        assert_eq!(fs::read_to_string(dir.join("001.txt")).unwrap(), "two");
        assert_eq!(fs::read_to_string(dir.join("002.txt")).unwrap(), "one");

        // Refuses to clobber an external existing file
        let ext = dir.join("existing.txt");
        fs::write(&ext, "precious").unwrap();
        let clobber = vec![(dir.join("001.txt"), ext.clone())];
        assert!(execute_pairs_two_phase(&clobber).is_err());
        assert_eq!(fs::read_to_string(&ext).unwrap(), "precious");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe10_swap_failure_after_first_final_rename_restores_every_byte() {
        let dir = temp_dir("safe10-swap-rollback");
        let a = dir.join("alpha.bin");
        let b = dir.join("beta.bin");
        let a_bytes = b"alpha-original-bytes-\x00\x01\xff";
        let b_bytes = b"beta-original-bytes-\xfe\x02\x00";
        fs::write(&a, a_bytes).unwrap();
        fs::write(&b, b_bytes).unwrap();

        let swap = vec![(a.clone(), b.clone()), (b.clone(), a.clone())];
        let mut call_num = 0usize;
        let err = execute_pairs_two_phase_with(&swap, |src, dst| {
            call_num += 1;
            // Calls 1 & 2: Phase 1 staging (a -> temp0, b -> temp1)
            // Call 3: Phase 2 first final rename (temp0 -> b) succeeds
            // Call 4: Phase 2 second final rename (temp1 -> a) fails!
            if call_num == 4 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "injected second final rename failure",
                ));
            }
            fs_ops::rename_no_replace(src, dst)
        })
        .unwrap_err();

        assert!(err.contains("Finalize rename failed"), "unexpected error: {err}");
        assert!(err.contains("rolled back all changes"), "unexpected error: {err}");
        assert_eq!(fs::read(&a).unwrap(), a_bytes);
        assert_eq!(fs::read(&b).unwrap(), b_bytes);
        let entries: Vec<_> = fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(entries.len(), 2, "no leftover staging files should remain");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe10_shift_failure_after_two_final_renames_preserves_every_byte() {
        let dir = temp_dir("safe10-shift-rollback");
        let f1 = dir.join("001.txt");
        let f2 = dir.join("002.txt");
        let f3 = dir.join("003.txt");
        let f4 = dir.join("004.txt");
        fs::write(&f1, b"first-bytes").unwrap();
        fs::write(&f2, b"second-bytes").unwrap();
        fs::write(&f3, b"third-bytes").unwrap();

        // Overlapping shift: 001->002, 002->003, 003->004
        // Fail on the 3rd final rename (call 6: temp2 -> 004) after 001->002 and 002->003 finalized.
        let pairs = vec![
            (f1.clone(), f2.clone()),
            (f2.clone(), f3.clone()),
            (f3.clone(), f4.clone()),
        ];
        let mut call_num = 0usize;
        let err = execute_pairs_two_phase_with(&pairs, |src, dst| {
            call_num += 1;
            if call_num == 6 {
                return Err(io::Error::other("injected third final rename failure"));
            }
            fs_ops::rename_no_replace(src, dst)
        })
        .unwrap_err();

        assert!(err.contains("rolled back all changes"), "unexpected error: {err}");
        assert_eq!(fs::read(&f1).unwrap(), b"first-bytes");
        assert_eq!(fs::read(&f2).unwrap(), b"second-bytes");
        assert_eq!(fs::read(&f3).unwrap(), b"third-bytes");
        assert!(!f4.exists());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe10_rollback_failure_surfaces_errors_and_retains_recovery_paths() {
        let dir = temp_dir("safe10-rollback-fail");
        let a = dir.join("alpha.txt");
        let b = dir.join("beta.txt");
        fs::write(&a, b"alpha-bytes").unwrap();
        fs::write(&b, b"beta-bytes").unwrap();

        let swap = vec![(a.clone(), b.clone()), (b.clone(), a.clone())];
        let mut call_num = 0usize;
        let mut staged_a_temp = PathBuf::new();
        let err = execute_pairs_two_phase_with(&swap, |src, dst| {
            call_num += 1;
            if call_num == 1 {
                staged_a_temp = dst.to_path_buf();
            }
            if call_num == 4 {
                // Before the 2nd final rename (temp1 -> a), an external process creates a new file at `a`.
                // `rename_no_replace` fails with EEXIST for temp1 -> a, AND during rollback
                // `rename_no_replace` refuses to clobber the intruder at `a` when restoring temp0 -> a!
                fs::write(&a, b"external-intruder").unwrap();
            }
            fs_ops::rename_no_replace(src, dst)
        })
        .unwrap_err();

        assert!(err.contains("rollback failed"), "rollback failure must be surfaced: {err}");
        assert!(
            err.contains("recovery paths (current -> original)"),
            "recovery paths must be reported: {err}"
        );
        assert!(
            err.contains(&staged_a_temp.display().to_string()),
            "error must retain exact recovery temp path {}: {err}",
            staged_a_temp.display()
        );
        assert!(
            err.contains(&a.display().to_string()),
            "error must retain original target path {}: {err}",
            a.display()
        );
        // External file at `a` is NOT clobbered; `b` is restored; `alpha-bytes` survives at recovery path!
        assert_eq!(fs::read(&a).unwrap(), b"external-intruder");
        assert_eq!(fs::read(&b).unwrap(), b"beta-bytes");
        assert_eq!(fs::read(&staged_a_temp).unwrap(), b"alpha-bytes");

        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn compute_plan_handles_symlinks_rejects_nul_and_overlong_names_and_ci_literal() {
        let dir = temp_dir("validation");
        let real_dir = dir.join("target_dir");
        fs::create_dir(&real_dir).unwrap();
        let sym = dir.join("alias.lnk");
        std::os::unix::fs::symlink(&real_dir, &sym).unwrap();

        // Symlink to directory must preserve `.lnk` extension when include_extension is false.
        let ci_cfg = BulkRenameConfig {
            find: "ALIAS".to_owned(),
            replace: "renamed".to_owned(),
            case_sensitive: false,
            ..Default::default()
        };
        let plan = compute_plan(std::slice::from_ref(&sym), &ci_cfg);
        assert!(!plan.has_conflicts);
        assert_eq!(plan.rows[0].new_name, "renamed.lnk");

        // NUL byte rejected.
        let nul_cfg = BulkRenameConfig {
            prefix: "bad\0".to_owned(),
            ..Default::default()
        };
        let nul_plan = compute_plan(std::slice::from_ref(&sym), &nul_cfg);
        assert!(nul_plan.has_conflicts);
        assert!(nul_plan.rows[0].conflict.as_deref().unwrap().contains("NUL"));

        // >255 bytes rejected.
        let long_cfg = BulkRenameConfig {
            prefix: "x".repeat(255),
            ..Default::default()
        };
        let long_plan = compute_plan(std::slice::from_ref(&sym), &long_cfg);
        assert!(long_plan.has_conflicts);
        assert!(long_plan.rows[0].conflict.as_deref().unwrap().contains("255"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn krename_pattern_tokens_and_compound_extensions() {
        // Compound extensions preserved cleanly
        assert_eq!(split_name_ext("backup.tar.gz", false), ("backup", ".tar.gz"));
        assert_eq!(split_name_ext("pkg.tar.zst", false), ("pkg", ".tar.zst"));
        assert_eq!(split_name_ext("src.TAR.XZ", false), ("src", ".TAR.XZ"));
        assert_eq!(split_name_ext("old.tar.bz2", false), ("old", ".tar.bz2"));
        assert_eq!(split_name_ext(".bashrc", false), (".bashrc", ""));
        assert_eq!(split_name_ext("my.tar.gz", true), ("my.tar.gz", ""));

        let root = temp_dir("tokens");
        let parent = root.join("Vacation2026");
        fs::create_dir_all(&parent).unwrap();
        let f1 = parent.join("sunrise_photo.tar.gz");
        let f2 = parent.join("sunset_beach.jpg");
        fs::write(&f1, "a").unwrap();
        fs::write(&f2, "b").unwrap();

        // 1. Implicit extension preservation with [P], [N1-6], [C:03]
        let cfg = BulkRenameConfig {
            use_pattern: true,
            pattern: "[P]_[N1-6]_[C:03]".to_owned(),
            num_start: 5,
            num_step: 2,
            ..Default::default()
        };
        let plan = compute_plan(&[f1.clone(), f2.clone()], &cfg);
        assert!(!plan.has_conflicts);
        assert_eq!(plan.rows[0].new_name, "Vacation2026_sunris_005.tar.gz");
        assert_eq!(plan.rows[1].new_name, "Vacation2026_sunset_007.jpg");

        // 2. Explicit [E] + [D] + [C] does not double extension
        let cfg_ext = BulkRenameConfig {
            use_pattern: true,
            pattern: "[D]_[N]_[C].[E]".to_owned(),
            num_start: 1,
            num_pad: 2,
            ..Default::default()
        };
        let plan2 = compute_plan(&[f1.clone(), f2.clone()], &cfg_ext);
        assert!(!plan2.has_conflicts);
        assert!(plan2.rows[0].new_name.ends_with("_sunrise_photo_01.tar.gz"));
        assert!(plan2.rows[1].new_name.ends_with("_sunset_beach_02.jpg"));
        // Date prefix YYYY-MM-DD
        assert_eq!(plan2.rows[0].new_name.as_bytes()[4], b'-');
        assert_eq!(plan2.rows[0].new_name.as_bytes()[7], b'-');

        assert!(!available_pattern_tokens().is_empty());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn windows_filename_validation_and_non_utf8_and_ci_literal_error() {
        for bad in [
            r"a\b.txt",
            "a:b.txt",
            "a*b.txt",
            "a?b.txt",
            "a\"b.txt",
            "a<b.txt",
            "a>b.txt",
            "a|b.txt",
            "a\x01b.txt",
            "a\x1fb.txt",
            "foo.",
            "foo ",
            "CON",
            "con.txt",
            "prn.tar.gz",
            "AUX",
            "nul.log",
            "COM1",
            "com9.txt",
            "LPT1",
            "lpt9.dat",
        ] {
            assert!(
                validate_windows_filename(bad).is_some(),
                "expected Windows filename rejection for {bad:?}"
            );
        }
        assert!(validate_windows_filename("normal_file.txt").is_none());
        // 130 emoji = 260 UTF-16 code units (> 255), whereas 120 emoji = 240 UTF-16 units (<= 255)
        // even though 120 emoji is 480 UTF-8 bytes!
        let emoji_ok = "😀".repeat(120);
        let emoji_too_long = "😀".repeat(130);
        assert!(validate_windows_filename(&emoji_ok).is_none());
        assert!(validate_windows_filename(&emoji_too_long).is_some());

        #[cfg(unix)]
        {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let dir = temp_dir("non-utf8-conflict");
            let raw = dir.join(OsStr::from_bytes(b"bad_\xff_name.txt"));
            fs::write(&raw, b"data").unwrap();
            let cfg = BulkRenameConfig {
                prefix: "p_".to_owned(),
                ..Default::default()
            };
            let plan = compute_plan(std::slice::from_ref(&raw), &cfg);
            assert!(plan.has_conflicts);
            assert!(!plan.rows[0].changed);
            assert!(
                plan.rows[0]
                    .conflict
                    .as_deref()
                    .is_some_and(|c| c.contains("Non-UTF-8"))
            );
            let _ = fs::remove_dir_all(&dir);
        }

        // Case-insensitive literal search exceeding regex compile limit surfaces error instead of silent no-op.
        let sample = vec![PathBuf::from("/tmp/sample.txt")];
        let huge_find = "ab".repeat(600_000);
        let huge_cfg = BulkRenameConfig {
            find: huge_find,
            replace: "b".to_owned(),
            use_regex: false,
            case_sensitive: false,
            ..Default::default()
        };
        let huge_plan = compute_plan(&sample, &huge_cfg);
        assert!(huge_plan.has_conflicts);
        assert!(huge_plan.regex_error.is_some());
    }
}
