use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
#[cfg(unix)]
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileTemplate {
    pub name: String,
    pub path: PathBuf,
    pub extension: String,
}

/// Returns the user's XDG Templates directory (`~/Templates`).
pub fn templates_dir() -> Option<PathBuf> {
    dirs::template_dir().or_else(|| dirs::home_dir().map(|h| h.join("Templates")))
}

/// Lists regular non-hidden template files in `dir`, sorted naturally.
pub fn list_templates_in(dir: &Path) -> Vec<FileTemplate> {
    let Ok(read_dir) = fs::read_dir(dir) else {
        return Vec::new();
    };

    let mut templates = Vec::new();
    for entry in read_dir.flatten() {
        let raw_name = entry.file_name();
        #[cfg(unix)]
        if raw_name.as_bytes().starts_with(b".") {
            continue;
        }
        let name = raw_name.to_string_lossy().into_owned();
        #[cfg(not(unix))]
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let is_file = match entry.file_type() {
            Ok(ft) if ft.is_file() => true,
            Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_file()),
            _ => false,
        };
        if !is_file {
            continue;
        }

        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        templates.push(FileTemplate {
            name,
            path,
            extension,
        });
    }

    templates.sort_by(|a, b| crate::fs_ops::compare_natural_ci(&a.name, &b.name));
    templates
}

/// Lists templates from the user's `~/Templates` directory.
pub fn list_templates() -> Vec<FileTemplate> {
    templates_dir()
        .map(|dir| list_templates_in(&dir))
        .unwrap_or_default()
}

const MAX_UNIQUE_COPY_ATTEMPTS: u32 = 10_000;

#[cfg(unix)]
fn split_stem_and_ext_bytes(bytes: &[u8]) -> (&[u8], Option<&[u8]>) {
    const COMPOUND_EXTS: &[&[u8]] = &[
        b".tar.gz",
        b".tar.xz",
        b".tar.zst",
        b".tar.bz2",
        b".tar.lz4",
    ];
    for compound in COMPOUND_EXTS {
        if bytes.len() > compound.len() {
            let split_at = bytes.len() - compound.len();
            let (stem, tail) = bytes.split_at(split_at);
            if !stem.is_empty() && tail.eq_ignore_ascii_case(compound) {
                return (stem, Some(&tail[1..]));
            }
        }
    }

    if let Some(dot_idx) = bytes.iter().rposition(|&b| b == b'.')
        && dot_idx > 0
        && dot_idx + 1 < bytes.len()
    {
        return (&bytes[..dot_idx], Some(&bytes[dot_idx + 1..]));
    }
    (bytes, None)
}

fn candidate_copy_name(file_name: &OsStr, attempt: u32) -> OsString {
    if attempt == 0 {
        return file_name.to_os_string();
    }
    let suffix = if attempt == 1 {
        " (copy)".to_owned()
    } else {
        format!(" (copy {attempt})")
    };

    #[cfg(unix)]
    {
        let bytes = file_name.as_bytes();
        let (stem, ext) = split_stem_and_ext_bytes(bytes);
        let mut out = Vec::with_capacity(bytes.len() + suffix.len() + 2);
        match ext {
            Some(e) if !stem.is_empty() => {
                out.extend_from_slice(stem);
                out.extend_from_slice(suffix.as_bytes());
                out.push(b'.');
                out.extend_from_slice(e);
            }
            _ => {
                out.extend_from_slice(bytes);
                out.extend_from_slice(suffix.as_bytes());
            }
        }
        OsString::from_vec(out)
    }

    #[cfg(not(unix))]
    {
        let name_str = file_name.to_string_lossy();
        let (stem, ext) = crate::fs_ops::split_stem_and_ext(&name_str);
        let new_name = match ext {
            Some(e) if !stem.is_empty() => format!("{stem}{suffix}.{e}"),
            _ => format!("{name_str}{suffix}"),
        };
        OsString::from(new_name)
    }
}

#[cfg(any(windows, test))]
fn is_invalid_windows_filename(name: &str) -> bool {
    if name.chars().any(|c| {
        matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (c as u32) <= 0x1F
    }) {
        return true;
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return true;
    }
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    if matches!(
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
    ) {
        return true;
    }
    name.encode_utf16().count() > 255
}

fn validate_single_filename(file_name: &OsStr) -> Result<(), String> {
    if file_name.is_empty() || file_name == OsStr::new(".") || file_name == OsStr::new("..") {
        return Err(format!("Invalid filename: {:?}", file_name));
    }
    #[cfg(unix)]
    if file_name
        .as_bytes()
        .iter()
        .any(|&b| b == b'/' || b == b'\\' || b == 0)
    {
        return Err(format!("Invalid filename: {:?}", file_name));
    }
    #[cfg(not(unix))]
    {
        let name = file_name.to_string_lossy();
        if name.chars().any(|c| matches!(c, '/' | '\\' | '\0')) {
            return Err(format!("Invalid filename: {:?}", file_name));
        }
        #[cfg(windows)]
        if is_invalid_windows_filename(&name) {
            return Err(format!("Invalid filename: {:?}", file_name));
        }
    }
    Ok(())
}

/// Atomically copies `src_path` into a newly created (`O_CREAT | O_EXCL`) unique file in `dest_dir`.
/// Never overwrites existing files or follows symlinks at the destination path, and ensures the
/// created file is user-writable (`(src_mode & 0o777) | 0o600`, masked by process umask).
fn atomic_copy_unique(
    src_path: &Path,
    dest_dir: &Path,
    file_name: &OsStr,
    action_label: &str,
) -> Result<PathBuf, String> {
    validate_single_filename(file_name)?;
    let mut src = File::open(src_path).map_err(|e| {
        format!(
            "Failed to open source file {}: {e}",
            src_path.display()
        )
    })?;
    let src_meta = src.metadata().map_err(|e| {
        format!(
            "Failed to inspect source file {}: {e}",
            src_path.display()
        )
    })?;
    if !src_meta.is_file() {
        return Err(format!("Source is not a regular file: {}", src_path.display()));
    }

    #[cfg(unix)]
    let target_mode = (src_meta.permissions().mode() & 0o777) | 0o600;

    for attempt in 0..MAX_UNIQUE_COPY_ATTEMPTS {
        let candidate_name = candidate_copy_name(file_name, attempt);
        let dest = dest_dir.join(&candidate_name);

        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        opts.mode(target_mode);

        match opts.open(&dest) {
            Ok(mut dst) => {
                if let Err(e) = io::copy(&mut src, &mut dst) {
                    drop(dst);
                    let _ = fs::remove_file(&dest);
                    return Err(format!(
                        "Failed to {action_label} '{}': {e}",
                        file_name.to_string_lossy()
                    ));
                }
                return Ok(dest);
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(format!(
                    "Failed to {action_label} '{}': {e}",
                    file_name.to_string_lossy()
                ));
            }
        }
    }

    Err(format!(
        "Failed to {action_label} '{}': too many existing copies in {}",
        file_name.to_string_lossy(),
        dest_dir.display()
    ))
}

/// Copies `template` into `dest_dir` using a unique filename so existing files are never overwritten.
pub fn create_from_template(template: &FileTemplate, dest_dir: &Path) -> Result<PathBuf, String> {
    if !template.path.is_file() {
        return Err(format!(
            "Template file does not exist: {}",
            template.path.display()
        ));
    }
    if !dest_dir.is_dir() {
        return Err(format!(
            "Destination directory does not exist: {}",
            dest_dir.display()
        ));
    }

    // Preserve exact non-UTF-8 filename bytes from `template.path` when `template.name` is its
    // display representation, while still honoring custom names in synthetic `FileTemplate` values.
    let target_name: &OsStr = match template.path.file_name() {
        Some(raw) if raw.to_string_lossy() == template.name => raw,
        _ => OsStr::new(&template.name),
    };

    atomic_copy_unique(
        &template.path,
        dest_dir,
        target_name,
        "create file from template",
    )
}

/// Saves `src_file` into `templates_root` (creating `templates_root` if missing) without overwriting existing templates.
pub fn save_as_template(src_file: &Path, templates_root: &Path) -> Result<PathBuf, String> {
    if !src_file.is_file() {
        return Err(format!("Source is not a regular file: {}", src_file.display()));
    }
    let file_name = src_file
        .file_name()
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("Invalid source filename: {}", src_file.display()))?;

    fs::create_dir_all(templates_root).map_err(|e| {
        format!(
            "Failed to create templates directory {}: {e}",
            templates_root.display()
        )
    })?;

    atomic_copy_unique(src_file, templates_root, file_name, "save template")
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nautix_templates_{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn list_templates_in_sorts_naturally_and_skips_hidden_and_dirs() {
        let dir = unique_temp_dir("list");
        fs::write(dir.join(".hidden.txt"), "secret").unwrap();
        fs::create_dir_all(dir.join("SubFolder")).unwrap();
        fs::write(dir.join("Note10.md"), "# 10").unwrap();
        fs::write(dir.join("Note2.md"), "# 2").unwrap();
        fs::write(dir.join("Budget.CSV"), "a,b").unwrap();

        let listed = list_templates_in(&dir);
        let names: Vec<&str> = listed.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["Budget.CSV", "Note2.md", "Note10.md"]);
        assert_eq!(listed[0].extension, "csv");
        assert_eq!(listed[1].extension, "md");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_from_template_never_overwrites_existing_files() {
        let tpl_dir = unique_temp_dir("tpl_src");
        let dest_dir = unique_temp_dir("tpl_dest");

        let tpl_file = tpl_dir.join("Letter.md");
        fs::write(&tpl_file, "Template body").unwrap();
        let tpl = &list_templates_in(&tpl_dir)[0];

        let first = create_from_template(tpl, &dest_dir).expect("first create");
        assert_eq!(first, dest_dir.join("Letter.md"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "Template body");

        // Modify existing file and create again -> must get a unique filename.
        fs::write(&first, "User edits").unwrap();
        let second = create_from_template(tpl, &dest_dir).expect("second create");
        assert_ne!(second, first);
        assert_eq!(fs::read_to_string(&first).unwrap(), "User edits");
        assert_eq!(fs::read_to_string(&second).unwrap(), "Template body");

        let _ = fs::remove_dir_all(&tpl_dir);
        let _ = fs::remove_dir_all(&dest_dir);
    }

    #[test]
    fn save_as_template_creates_missing_root_and_avoids_overwrite() {
        let work = unique_temp_dir("save");
        let src = work.join("Report.txt");
        fs::write(&src, "v1").unwrap();

        let tpl_root = work.join("NestedTemplates");
        let saved1 = save_as_template(&src, &tpl_root).expect("save 1");
        assert_eq!(saved1, tpl_root.join("Report.txt"));
        assert_eq!(fs::read_to_string(&saved1).unwrap(), "v1");

        fs::write(&src, "v2").unwrap();
        let saved2 = save_as_template(&src, &tpl_root).expect("save 2");
        assert_ne!(saved2, saved1);
        assert_eq!(fs::read_to_string(&saved1).unwrap(), "v1");
        assert_eq!(fs::read_to_string(&saved2).unwrap(), "v2");

        let _ = fs::remove_dir_all(&work);
    }

    #[cfg(unix)]
    #[test]
    fn create_from_template_uses_o_excl_avoids_symlinks_and_makes_readonly_template_writable() {
        let work = unique_temp_dir("atomic_perms");
        let tpl_dir = work.join("tpls");
        let dest_dir = work.join("dest");
        fs::create_dir_all(&tpl_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let tpl_file = tpl_dir.join("Note.md");
        fs::write(&tpl_file, "readonly body").unwrap();
        fs::set_permissions(&tpl_file, fs::Permissions::from_mode(0o444)).unwrap();

        // Pre-populate destination with a symlink to a victim file AND a dangling symlink at `(copy)`.
        let victim = work.join("victim.txt");
        fs::write(&victim, "DO NOT OVERWRITE").unwrap();
        std::os::unix::fs::symlink(&victim, dest_dir.join("Note.md")).unwrap();
        std::os::unix::fs::symlink(
            work.join("nonexistent_target"),
            dest_dir.join("Note (copy).md"),
        )
        .unwrap();

        let tpl = &list_templates_in(&tpl_dir)[0];
        let created = create_from_template(tpl, &dest_dir).expect("atomic create");
        assert_eq!(created, dest_dir.join("Note (copy 2).md"));
        assert_eq!(fs::read_to_string(&created).unwrap(), "readonly body");
        assert_eq!(
            fs::read_to_string(&victim).unwrap(),
            "DO NOT OVERWRITE",
            "symlink target must never be overwritten"
        );
        assert!(
            !work.join("nonexistent_target").exists(),
            "dangling symlink target must never be created"
        );

        let mode = fs::metadata(&created).unwrap().permissions().mode();
        assert_ne!(
            mode & 0o200,
            0,
            "file created from 0444 template must be user-writable, got {:o}",
            mode & 0o777
        );
        fs::write(&created, "user edit works").expect("created file must be editable");

        let _ = fs::set_permissions(&tpl_file, fs::Permissions::from_mode(0o644));
        let _ = fs::remove_dir_all(&work);
    }

    #[cfg(unix)]
    #[test]
    fn templates_preserve_non_utf8_filenames() {
        let work = unique_temp_dir("non_utf8");
        let src_dir = work.join("src");
        let tpl_dir = work.join("tpls");
        let dest_dir = work.join("dest");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dest_dir).unwrap();

        let raw_name = OsString::from_vec(b"draft_\xff_v1.txt".to_vec());
        let src_path = src_dir.join(&raw_name);
        fs::write(&src_path, "raw bytes payload").unwrap();

        let saved = save_as_template(&src_path, &tpl_dir).expect("save non-utf8 template");
        assert_eq!(saved.file_name(), Some(raw_name.as_os_str()));

        let listed = list_templates_in(&tpl_dir);
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].path, saved);

        let created = create_from_template(&listed[0], &dest_dir).expect("create non-utf8 file");
        assert_eq!(created.file_name(), Some(raw_name.as_os_str()));
        assert_eq!(fs::read_to_string(&created).unwrap(), "raw bytes payload");

        let _ = fs::remove_dir_all(&work);
    }

    #[test]
    fn validate_single_filename_rejects_separators_nul_and_windows_reserved_names() {
        for bad in [
            OsStr::new(""),
            OsStr::new("."),
            OsStr::new(".."),
            OsStr::new("a/b.txt"),
            OsStr::new(r"a\b.txt"),
            OsStr::new("a\0b.txt"),
        ] {
            assert!(
                validate_single_filename(bad).is_err(),
                "expected filename to be rejected: {bad:?}"
            );
        }
        assert!(validate_single_filename(OsStr::new("valid_template.md")).is_ok());

        for win_bad in [
            r"a\b.txt",
            "a:b.txt",
            "a*b.txt",
            "a?b.txt",
            "a\"b.txt",
            "a<b.txt",
            "a>b.txt",
            "a|b.txt",
            "ctrl\x07.txt",
            "trailing.",
            "trailing ",
            "CON",
            "con.txt",
            "PRN.md",
            "aux.tar.gz",
            "NUL",
            "com1",
            "COM9.log",
            "lpt1.txt",
            "LPT9",
        ] {
            assert!(
                is_invalid_windows_filename(win_bad),
                "expected Windows name to be rejected: {win_bad:?}"
            );
        }
        assert!(!is_invalid_windows_filename("console.txt"));
        assert!(!is_invalid_windows_filename("normal-report.md"));
        assert!(is_invalid_windows_filename(&"a".repeat(256)));
    }
}
