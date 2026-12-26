use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ArchiveFormat {
    Zip,
    TarGz,
    TarZst,
    SevenZ,
}

impl ArchiveFormat {
    pub const ALL: [ArchiveFormat; 4] = [
        ArchiveFormat::Zip,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::SevenZ,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP (.zip)",
            Self::TarGz => "TAR.GZ (.tar.gz)",
            Self::TarZst => "TAR.ZST (.tar.zst)",
            Self::SevenZ => "7-Zip (.7z)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::SevenZ => "7z",
        }
    }

    pub fn is_available(self) -> bool {
        match self {
            Self::Zip => command_exists("zip"),
            Self::TarGz => command_exists("tar"),
            Self::TarZst => command_exists("tar") && command_exists("zstd"),
            Self::SevenZ => find_7z_binary().is_some(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: Option<u64>,
    pub is_dir: bool,
}

/// Returns `true` if `path` has an archive extension that `list_archive_contents` can inspect.
pub fn is_peekable_archive(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".zip")
        || lower.ends_with(".tar")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".tar.zst")
        || lower.ends_with(".tzst")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".txz")
        || lower.ends_with(".tar.bz2")
        || lower.ends_with(".tbz2")
        || lower.ends_with(".7z")
}

/// Creates an archive inside `parent_dir` containing `items` without overwriting existing files.
pub fn create_archive(
    parent_dir: &Path,
    items: &[PathBuf],
    archive_name: &str,
    format: ArchiveFormat,
) -> Result<PathBuf, String> {
    if items.is_empty() {
        return Err("No items selected to archive".to_owned());
    }
    if !parent_dir.is_dir() {
        return Err(format!(
            "Parent directory does not exist: {}",
            parent_dir.display()
        ));
    }
    if !format.is_available() {
        return Err(format!(
            "Required tool for {} is not installed",
            format.label()
        ));
    }

    let clean_base = sanitize_archive_base(archive_name, format.extension());
    if clean_base.is_empty() {
        return Err("Archive name cannot be empty".to_owned());
    }

    let dest = unique_archive_path(parent_dir, &clean_base, format.extension());

    let mut rel_items: Vec<PathBuf> = Vec::with_capacity(items.len());
    for item in items {
        let rel = if let Ok(r) = item.strip_prefix(parent_dir) {
            r.to_path_buf()
        } else if let Some(name) = item.file_name() {
            PathBuf::from(name)
        } else {
            return Err(format!("Invalid item path: {}", item.display()));
        };
        if rel.as_os_str().is_empty() {
            return Err(format!("Invalid item path: {}", item.display()));
        }
        rel_items.push(rel);
    }

    let output = match format {
        ArchiveFormat::Zip => Command::new("zip")
            .current_dir(parent_dir)
            .args(["-r", "-q"])
            .arg(&dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run zip: {e}"))?,
        ArchiveFormat::TarGz => Command::new("tar")
            .current_dir(parent_dir)
            .arg("-czf")
            .arg(&dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar: {e}"))?,
        ArchiveFormat::TarZst => Command::new("tar")
            .current_dir(parent_dir)
            .args(["-I", "zstd", "-cf"])
            .arg(&dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar+zstd: {e}"))?,
        ArchiveFormat::SevenZ => {
            let bin = find_7z_binary().ok_or_else(|| "7z is not installed".to_owned())?;
            Command::new(bin)
                .current_dir(parent_dir)
                .args(["a", "-y"])
                .arg(&dest)
                .arg("--")
                .args(&rel_items)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run {bin}: {e}"))?
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!("Archive creation failed ({})", output.status)
        } else {
            format!("Archive creation failed: {detail}")
        });
    }

    Ok(dest)
}

/// Peeks inside `.zip`, `.tar.*`, or `.7z` archives without extracting them.
pub fn list_archive_contents(
    archive_path: &Path,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    if !archive_path.is_file() {
        return Err(format!("Archive not found: {}", archive_path.display()));
    }
    let Some(name) = archive_path.file_name().and_then(|n| n.to_str()) else {
        return Err("Invalid archive filename".to_owned());
    };
    let lower = name.to_ascii_lowercase();

    if lower.ends_with(".zip") {
        peek_zip(archive_path, limit)
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        peek_tar(archive_path, true, limit)
    } else if lower.ends_with(".tar")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".txz")
        || lower.ends_with(".tar.bz2")
        || lower.ends_with(".tbz2")
    {
        peek_tar(archive_path, false, limit)
    } else if lower.ends_with(".7z") {
        peek_7z(archive_path, limit)
    } else {
        Err(format!("Unsupported archive format: {name}"))
    }
}

fn peek_zip(archive_path: &Path, limit: usize) -> Result<Vec<ArchiveEntry>, String> {
    let output = Command::new("unzip")
        .arg("-l")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run unzip: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list zip archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_unzip_list(&stdout, limit))
}

fn parse_unzip_list(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    let mut in_table = false;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("---------") {
            if !in_table {
                in_table = true;
                continue;
            } else {
                break;
            }
        }
        if !in_table || trimmed.is_empty() {
            continue;
        }

        // Format: "<size>  <date> <time>   <name>"
        let mut parts = trimmed.splitn(4, char::is_whitespace);
        let Some(size_tok) = parts.next() else {
            continue;
        };
        let Ok(size) = size_tok.parse::<u64>() else {
            continue;
        };
        // Skip extra whitespace between tokens by scanning manually after size, date, time.
        let rest_after_size = trimmed[size_tok.len()..].trim_start();
        let Some(date_end) = rest_after_size.find(char::is_whitespace) else {
            continue;
        };
        let rest_after_date = rest_after_size[date_end..].trim_start();
        let Some(time_end) = rest_after_date.find(char::is_whitespace) else {
            continue;
        };
        let name = rest_after_date[time_end..].trim_start().to_owned();
        if name.is_empty() {
            continue;
        }

        let is_dir = name.ends_with('/');
        entries.push(ArchiveEntry {
            name,
            size: if is_dir { None } else { Some(size) },
            is_dir,
        });
        if limit > 0 && entries.len() >= limit {
            break;
        }
    }

    entries
}

fn peek_tar(archive_path: &Path, use_zstd: bool, limit: usize) -> Result<Vec<ArchiveEntry>, String> {
    let mut cmd = Command::new("tar");
    if use_zstd {
        cmd.args(["-I", "zstd"]);
    }
    let output = cmd
        .arg("-tvf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run tar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list tar archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_tar_list(&stdout, limit))
}

fn parse_tar_list(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        // Format: "drwxr-xr-x owner/group 0 2026-12-26 05:20 path/to/file"
        let mut cursor = trimmed;
        let mut fields: Vec<&str> = Vec::with_capacity(5);
        for _ in 0..5 {
            cursor = cursor.trim_start();
            if let Some(idx) = cursor.find(char::is_whitespace) {
                fields.push(&cursor[..idx]);
                cursor = &cursor[idx..];
            } else {
                fields.clear();
                break;
            }
        }
        if fields.len() < 5 {
            continue;
        }
        let name = cursor.trim_start().to_owned();
        if name.is_empty() {
            continue;
        }
        let is_dir = fields[0].starts_with('d') || name.ends_with('/');
        let size = fields[2].parse::<u64>().ok();
        entries.push(ArchiveEntry {
            name,
            size: if is_dir { None } else { size },
            is_dir,
        });
        if limit > 0 && entries.len() >= limit {
            break;
        }
    }

    entries
}

fn peek_7z(archive_path: &Path, limit: usize) -> Result<Vec<ArchiveEntry>, String> {
    let bin = find_7z_binary().ok_or_else(|| "7z is not installed".to_owned())?;
    let output = Command::new(bin)
        .args(["l", "-slt"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run {bin}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list 7z archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_7z_slt(&stdout, limit))
}

fn parse_7z_slt(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    let mut in_entries = false;
    let mut cur_name: Option<String> = None;
    let mut cur_size: Option<u64> = None;
    let mut cur_is_dir = false;

    let flush = |entries: &mut Vec<ArchiveEntry>,
                 cur_name: &mut Option<String>,
                 cur_size: &mut Option<u64>,
                 cur_is_dir: &mut bool| {
        if let Some(name) = cur_name.take() {
            let is_dir = *cur_is_dir || name.ends_with('/');
            entries.push(ArchiveEntry {
                name,
                size: if is_dir { None } else { *cur_size },
                is_dir,
            });
        }
        *cur_size = None;
        *cur_is_dir = false;
    };

    for line in output.lines() {
        let trimmed = line.trim();
        if !in_entries {
            if trimmed == "----------" {
                in_entries = true;
            }
            continue;
        }
        if trimmed.is_empty() {
            flush(&mut entries, &mut cur_name, &mut cur_size, &mut cur_is_dir);
            if limit > 0 && entries.len() >= limit {
                return entries;
            }
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Path = ") {
            cur_name = Some(val.to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Size = ") {
            cur_size = val.parse::<u64>().ok();
        } else if let Some(val) = trimmed.strip_prefix("Folder = ") {
            cur_is_dir = val == "+";
        } else if let Some(val) = trimmed.strip_prefix("Attributes = ")
            && val.starts_with('D')
        {
            cur_is_dir = true;
        }
    }
    flush(&mut entries, &mut cur_name, &mut cur_size, &mut cur_is_dir);
    if limit > 0 && entries.len() > limit {
        entries.truncate(limit);
    }
    entries
}

fn sanitize_archive_base(name: &str, ext: &str) -> String {
    let trimmed = name.trim().replace(['/', '\\'], "_");
    let suffix = format!(".{ext}");
    let stripped = if trimmed
        .to_ascii_lowercase()
        .ends_with(&suffix.to_ascii_lowercase())
    {
        &trimmed[..trimmed.len() - suffix.len()]
    } else {
        &trimmed
    };
    stripped.trim().trim_matches('.').to_owned()
}

fn unique_archive_path(parent_dir: &Path, base: &str, ext: &str) -> PathBuf {
    let candidate = parent_dir.join(format!("{base}.{ext}"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1..10_000 {
        let next = parent_dir.join(format!("{base} ({n}).{ext}"));
        if !next.exists() {
            return next;
        }
    }
    parent_dir.join(format!("{base}_new.{ext}"))
}

fn command_exists(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| {
        let full = dir.join(bin);
        full.is_file()
    })
}

fn find_7z_binary() -> Option<&'static str> {
    if command_exists("7z") {
        Some("7z")
    } else if command_exists("7zz") {
        Some("7zz")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-archives-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn peekable_archive_extension_checks() {
        assert!(is_peekable_archive(Path::new("/tmp/a.zip")));
        assert!(is_peekable_archive(Path::new("/tmp/a.TAR.GZ")));
        assert!(is_peekable_archive(Path::new("/tmp/a.tar.zst")));
        assert!(is_peekable_archive(Path::new("/tmp/a.7z")));
        assert!(!is_peekable_archive(Path::new("/tmp/readme.txt")));
        assert!(!is_peekable_archive(Path::new("/tmp/photo.png")));
    }

    #[test]
    fn create_and_peek_zip_and_tar_gz_roundtrip() {
        let dir = unique_temp_dir("roundtrip");
        let file1 = dir.join("hello.txt");
        let sub = dir.join("folder");
        std::fs::create_dir_all(&sub).unwrap();
        let file2 = sub.join("nested.txt");
        std::fs::write(&file1, "hello world").unwrap();
        std::fs::write(&file2, "nested content 12345").unwrap();

        let items = vec![file1.clone(), sub.clone()];

        if ArchiveFormat::Zip.is_available() {
            let zip1 = create_archive(&dir, &items, "bundle", ArchiveFormat::Zip)
                .expect("zip creation failed");
            assert!(zip1.is_file());
            assert_eq!(zip1.file_name().unwrap(), "bundle.zip");

            // Creating again with the same name must not overwrite the existing file.
            let zip2 = create_archive(&dir, &items, "bundle.zip", ArchiveFormat::Zip)
                .expect("second zip creation failed");
            assert_ne!(zip1, zip2);
            assert_eq!(zip2.file_name().unwrap(), "bundle (1).zip");

            let entries = list_archive_contents(&zip1, 100).expect("zip peek failed");
            assert!(entries.iter().any(|e| e.name == "hello.txt" && !e.is_dir));
            assert!(
                entries
                    .iter()
                    .any(|e| e.name.contains("nested.txt") && !e.is_dir)
            );
        }

        if ArchiveFormat::TarGz.is_available() {
            let tar1 = create_archive(&dir, &items, "backup", ArchiveFormat::TarGz)
                .expect("tar.gz creation failed");
            assert!(tar1.is_file());
            assert_eq!(tar1.file_name().unwrap(), "backup.tar.gz");

            let entries = list_archive_contents(&tar1, 100).expect("tar.gz peek failed");
            assert!(entries.iter().any(|e| e.name.ends_with("hello.txt") && !e.is_dir));
            assert!(entries.iter().any(|e| e.name.ends_with("nested.txt") && !e.is_dir));
            assert!(entries.iter().any(|e| e.is_dir));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_7z_slt_output() {
        let sample = "\
7-Zip 23.01

Listing archive: test.7z

----------
Path = folder
Size = 0
Folder = +

Path = folder/hello world.txt
Size = 42
Folder = -
";
        let entries = parse_7z_slt(sample, 10);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "folder");
        assert!(entries[0].is_dir);
        assert_eq!(entries[1].name, "folder/hello world.txt");
        assert_eq!(entries[1].size, Some(42));
        assert!(!entries[1].is_dir);
    }
}
