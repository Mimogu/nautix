use std::cmp::Ordering;
use std::fs;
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
        let name = entry.file_name().to_string_lossy().into_owned();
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

    templates.sort_by(|a, b| natural_cmp_ci(&a.name, &b.name).then_with(|| a.name.cmp(&b.name)));
    templates
}

/// Lists templates from the user's `~/Templates` directory.
pub fn list_templates() -> Vec<FileTemplate> {
    templates_dir()
        .map(|dir| list_templates_in(&dir))
        .unwrap_or_default()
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

    let dest = crate::fs_ops::unique_destination(dest_dir, &template.name);
    fs::copy(&template.path, &dest).map_err(|e| {
        format!(
            "Failed to create file from template '{}': {e}",
            template.name
        )
    })?;
    Ok(dest)
}

/// Saves `src_file` into `templates_root` (creating `templates_root` if missing) without overwriting existing templates.
pub fn save_as_template(src_file: &Path, templates_root: &Path) -> Result<PathBuf, String> {
    if !src_file.is_file() {
        return Err(format!("Source is not a regular file: {}", src_file.display()));
    }
    let file_name = src_file
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .ok_or_else(|| format!("Invalid source filename: {}", src_file.display()))?;

    fs::create_dir_all(templates_root).map_err(|e| {
        format!(
            "Failed to create templates directory {}: {e}",
            templates_root.display()
        )
    })?;

    let dest = crate::fs_ops::unique_destination(templates_root, &file_name);
    fs::copy(src_file, &dest)
        .map_err(|e| format!("Failed to save template '{}': {e}", file_name))?;
    Ok(dest)
}

fn natural_cmp_ci(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    while let Some(&c) = ia.peek() {
                        if c.is_ascii_digit() {
                            na.push(c);
                            ia.next();
                        } else {
                            break;
                        }
                    }
                    let mut nb = String::new();
                    while let Some(&c) = ib.peek() {
                        if c.is_ascii_digit() {
                            nb.push(c);
                            ib.next();
                        } else {
                            break;
                        }
                    }
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let ord = ta
                        .len()
                        .cmp(&tb.len())
                        .then_with(|| ta.cmp(tb))
                        .then_with(|| na.len().cmp(&nb.len()));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let la = ca.to_ascii_lowercase();
                    let lb = cb.to_ascii_lowercase();
                    ia.next();
                    ib.next();
                    let ord = la.cmp(&lb);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rust_fm_templates_{prefix}_{nanos}"));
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
}
