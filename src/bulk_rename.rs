use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use regex::RegexBuilder;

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
        }
    }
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
    if let Some(dot) = name.rfind('.')
        && dot > 0
    {
        return (&name[..dot], &name[dot..]);
    }
    (name, "")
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

/// Computes a live preview of all bulk renames with collision & validation checks.
pub fn compute_plan(targets: &[PathBuf], cfg: &BulkRenameConfig) -> BulkRenamePlan {
    let compiled_regex = if !cfg.find.is_empty() && cfg.use_regex {
        match RegexBuilder::new(&cfg.find)
            .case_insensitive(!cfg.case_sensitive)
            .build()
        {
            Ok(re) => Some(re),
            Err(err) => {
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
                return BulkRenamePlan {
                    rows,
                    regex_error: Some(err.to_string()),
                    has_conflicts: true,
                    changed_count: 0,
                };
            }
        }
    } else {
        None
    };

    let src_set: HashSet<PathBuf> = targets.iter().cloned().collect();
    let mut rows = Vec::with_capacity(targets.len());
    let mut target_counts: HashMap<PathBuf, usize> = HashMap::new();

    for (idx, src) in targets.iter().enumerate() {
        let old_name = src
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let is_dir = src.is_dir();

        let (base_part, ext_part) = if cfg.include_extension {
            (old_name.as_str(), "")
        } else {
            split_name_ext(&old_name, is_dir)
        };

        let mut stem = base_part.to_owned();

        // 1. Find & replace
        if !cfg.find.is_empty() {
            if let Some(re) = &compiled_regex {
                stem = re.replace_all(&stem, cfg.replace.as_str()).into_owned();
            } else if cfg.case_sensitive {
                stem = stem.replace(&cfg.find, &cfg.replace);
            } else {
                stem = replace_case_insensitive(&stem, &cfg.find, &cfg.replace);
            }
        }

        // 2. Case transform
        stem = apply_case(&stem, cfg.case_transform);

        // 3. Sequential numbering
        let seq_val = cfg.num_start.saturating_add(idx.saturating_mul(cfg.num_step.max(1)));
        let num_str = format!("{:0width$}", seq_val, width = cfg.num_pad.clamp(1, 8));
        stem = match cfg.numbering {
            NumberingMode::Off => stem,
            NumberingMode::Prefix => format!("{num_str}{}{stem}", cfg.num_sep),
            NumberingMode::Suffix => format!("{stem}{}{num_str}", cfg.num_sep),
            NumberingMode::ReplaceStem => num_str,
        };

        // 4. Prefix / Suffix
        if !cfg.prefix.is_empty() || !cfg.suffix.is_empty() {
            stem = format!("{}{stem}{}", cfg.prefix, cfg.suffix);
        }

        let new_name = format!("{stem}{ext_part}");
        let changed = new_name != old_name;

        let mut conflict = None;
        if new_name.trim().is_empty() || new_name == "." || new_name == ".." {
            conflict = Some("Invalid filename".to_owned());
        } else if new_name.contains('/') {
            conflict = Some("Name cannot contain '/'".to_owned());
        } else if let Some(parent) = src.parent() {
            let dst = parent.join(&new_name);
            *target_counts.entry(dst.clone()).or_insert(0) += 1;
            if changed && !src_set.contains(&dst) && (dst.exists() || fs::symlink_metadata(&dst).is_ok()) {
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
            let dst = parent.join(&row.new_name);
            if target_counts.get(&dst).copied().unwrap_or(0) > 1 {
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

fn replace_case_insensitive(haystack: &str, needle: &str, replacement: &str) -> String {
    if needle.is_empty() {
        return haystack.to_owned();
    }
    match RegexBuilder::new(&regex::escape(needle))
        .case_insensitive(true)
        .build()
    {
        Ok(re) => re.replace_all(haystack, regex::NoExpand(replacement)).into_owned(),
        Err(_) => haystack.to_owned(),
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
/// overwriting any file, and rolls back all staged/completed renames if any step fails.
pub fn execute_pairs_two_phase(
    pairs: &[(PathBuf, PathBuf)],
) -> Result<Vec<(PathBuf, PathBuf)>, String> {
    if pairs.is_empty() {
        return Ok(Vec::new());
    }

    // Validate no destination outside the batch already exists on disk (prevents silent clobber).
    let src_set: HashSet<&Path> = pairs.iter().map(|(s, _)| s.as_path()).collect();
    let mut dst_seen: HashSet<&Path> = HashSet::with_capacity(pairs.len());
    for (src, dst) in pairs {
        if src == dst {
            continue;
        }
        if !dst_seen.insert(dst.as_path()) {
            return Err(format!("Duplicate destination in rename batch: {}", dst.display()));
        }
        if !src_set.contains(dst.as_path())
            && (dst.exists() || fs::symlink_metadata(dst).is_ok())
        {
            return Err(format!("Destination already exists: {}", dst.display()));
        }
    }

    // Phase 1: move each source to a unique temporary sibling path.
    let pid = std::process::id();
    let mut staged: Vec<(PathBuf, PathBuf, PathBuf)> = Vec::with_capacity(pairs.len());
    for (i, (src, dst)) in pairs.iter().enumerate() {
        if src == dst {
            continue;
        }
        let parent = src.parent().unwrap_or_else(|| Path::new("."));
        let mut temp = parent.join(format!(".rust-fm-bulkrename-{pid}-{i}"));
        let mut salt = 0u32;
        while temp.exists() || fs::symlink_metadata(&temp).is_ok() {
            salt += 1;
            temp = parent.join(format!(".rust-fm-bulkrename-{pid}-{i}-{salt}"));
        }
        if let Err(e) = fs::rename(src, &temp) {
            // Roll back already-staged items
            for (orig, tmp, _) in staged.into_iter().rev() {
                let _ = fs::rename(&tmp, &orig);
            }
            return Err(format!("Rename failed for {}: {e}", src.display()));
        }
        staged.push((src.clone(), temp, dst.clone()));
    }

    // Phase 2: move each staged temp path to its final destination.
    let mut completed: Vec<(PathBuf, PathBuf)> = Vec::with_capacity(staged.len());
    let mut iter = staged.into_iter();
    while let Some((orig, temp, dst)) = iter.next() {
        if let Err(e) = fs::rename(&temp, &dst) {
            // Roll back this item, all remaining unfinalized staged items, and completed items.
            let mut rollback_temps: Vec<(PathBuf, PathBuf)> = Vec::new();
            rollback_temps.push((temp, orig));
            for (rem_orig, rem_temp, _) in iter {
                rollback_temps.push((rem_temp, rem_orig));
            }
            for (comp_orig, comp_dst) in completed.into_iter().rev() {
                // Move completed destinations back to temp first if needed, or directly to orig
                let _ = fs::rename(&comp_dst, &comp_orig);
            }
            for (tmp, orig_path) in rollback_temps {
                let _ = fs::rename(&tmp, &orig_path);
            }
            return Err(format!("Finalize rename failed for {}: {e}", dst.display()));
        }
        completed.push((orig, dst));
    }

    Ok(completed)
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
            .join(format!("rust-fm-bulk-test-{label}-{nanos}-{n}"));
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
        let dup_cfg = BulkRenameConfig {
            find: "00".to_owned(),
            replace: "same".to_owned(),
            numbering: NumberingMode::ReplaceStem,
            num_start: 1,
            num_step: 0, // coerced to 1 in plan, so test literal collision instead
            ..Default::default()
        };
        let _ = dup_cfg;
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
}
