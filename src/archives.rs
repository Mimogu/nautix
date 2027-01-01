use std::collections::HashSet;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

static EXTRACT_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtractMode {
    /// Extract top-level items directly beside the archive (conflict-safe: never overwrites).
    Here,
    /// Dolphin/Ark smart mode: if the archive has a single top-level entry, extract it directly;
    /// otherwise extract into a non-colliding subfolder named after the archive stem.
    AutodetectSubfolder,
    /// Extract contents into an explicit destination directory (created if missing, conflict-safe).
    IntoDir(PathBuf),
}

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

/// Returns `true` if `path` has an archive extension supported for extraction.
pub fn is_extractable_archive(path: &Path) -> bool {
    is_peekable_archive(path)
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
    let safe_dest = safe_cli_path(&dest);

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

    let output_res = match format {
        ArchiveFormat::Zip => Command::new("zip")
            .current_dir(parent_dir)
            .args(["-r", "-q", "-y"])
            .arg(&safe_dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run zip: {e}")),
        ArchiveFormat::TarGz => Command::new("tar")
            .current_dir(parent_dir)
            .args(["--force-local", "-czf"])
            .arg(&dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar: {e}")),
        ArchiveFormat::TarZst => Command::new("tar")
            .current_dir(parent_dir)
            .args(["--force-local", "-I", "zstd", "-cf"])
            .arg(&dest)
            .arg("--")
            .args(&rel_items)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar+zstd: {e}")),
        ArchiveFormat::SevenZ => {
            let bin = find_7z_binary().ok_or_else(|| "7z is not installed".to_owned())?;
            // Prefix relative items with `./` so 7z never interprets `@listfile` or `-flag`.
            let safe_7z_items: Vec<PathBuf> = rel_items
                .iter()
                .map(|r| Path::new(".").join(r))
                .collect();
            Command::new(bin)
                .current_dir(parent_dir)
                .args(["a", "-y", "--"])
                .arg(&safe_dest)
                .args(&safe_7z_items)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run {bin}: {e}"))
        }
    };

    let output = match output_res {
        Ok(out) => out,
        Err(err) => {
            let _ = std::fs::remove_file(&dest);
            return Err(err);
        }
    };

    if !output.status.success() {
        let _ = std::fs::remove_file(&dest);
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
        .env("LC_ALL", "C")
        .args(["-l", "--"])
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
    cmd.env("LC_ALL", "C").arg("--force-local");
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
    let safe_archive = safe_cli_path(archive_path);
    let output = Command::new(bin)
        .args(["l", "-slt", "--"])
        .arg(&safe_archive)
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

fn safe_cli_path(path: &Path) -> PathBuf {
    let bytes = path.as_os_str().as_bytes();
    if path.is_relative() && (bytes.starts_with(b"-") || bytes.starts_with(b"@")) {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

/// Pre-validates an archive before extraction, rejecting path traversal (`..`),
/// absolute paths, and symlink/hardlink entries that escape the target directory.
pub(crate) fn validate_archive_for_extraction(archive_path: &Path) -> Result<(), String> {
    let meta = std::fs::metadata(archive_path)
        .map_err(|e| format!("Cannot inspect archive {}: {e}", archive_path.display()))?;
    if !meta.is_file() {
        return Err(format!("Archive is not a regular file: {}", archive_path.display()));
    }
    let fname = archive_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| "Invalid archive filename".to_owned())?;
    let lower = fname.to_ascii_lowercase();

    if lower.ends_with(".zip") {
        validate_zip_members(archive_path)
    } else if lower.ends_with(".7z") {
        validate_7z_members(archive_path)
    } else if lower.ends_with(".tar")
        || lower.ends_with(".tar.gz")
        || lower.ends_with(".tgz")
        || lower.ends_with(".tar.zst")
        || lower.ends_with(".tzst")
        || lower.ends_with(".tar.xz")
        || lower.ends_with(".txz")
        || lower.ends_with(".tar.bz2")
        || lower.ends_with(".tbz2")
    {
        let use_zstd = lower.ends_with(".tar.zst") || lower.ends_with(".tzst");
        validate_tar_members(archive_path, use_zstd)
    } else {
        Err(format!("Unsupported archive format: {fname}"))
    }
}

fn validate_7z_slt_listing(output: &str) -> Result<(), String> {
    let mut in_entries = false;
    let mut cur_path: Option<String> = None;
    let mut cur_symlink: Option<String> = None;
    let mut cur_hardlink: Option<String> = None;
    let mut cur_mode_symlink = false;

    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    let flush = |cur_path: &mut Option<String>,
                 cur_symlink: &mut Option<String>,
                 cur_hardlink: &mut Option<String>,
                 cur_mode_symlink: &mut bool,
                 symlink_paths: &mut HashSet<String>,
                 all_members: &mut Vec<(String, Vec<String>)>|
     -> Result<(), String> {
        if let Some(member) = cur_path.take() {
            let parts = validate_member_path(&member)?;
            if let Some(target) = cur_symlink.take() {
                validate_symlink_target(&member, &target)?;
                symlink_paths.insert(parts.join("/"));
            } else if *cur_mode_symlink {
                return Err(format!(
                    "Rejected unverifiable symlink in 7z archive: {member}"
                ));
            }
            if let Some(hl_target) = cur_hardlink.take() {
                validate_member_path(&hl_target)?;
            }
            let owned_parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
            all_members.push((member, owned_parts));
        }
        *cur_symlink = None;
        *cur_hardlink = None;
        *cur_mode_symlink = false;
        Ok(())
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
            flush(
                &mut cur_path,
                &mut cur_symlink,
                &mut cur_hardlink,
                &mut cur_mode_symlink,
                &mut symlink_paths,
                &mut all_members,
            )?;
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Path = ") {
            cur_path = Some(val.to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Symbolic Link = ") {
            cur_symlink = Some(val.to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Hard Link = ") {
            cur_hardlink = Some(val.to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Mode = ") {
            if val.starts_with('l') {
                cur_mode_symlink = true;
            }
        } else if let Some(val) = trimmed.strip_prefix("Attributes = ")
            && val.split_whitespace().any(|tok| tok.starts_with('l'))
        {
            cur_mode_symlink = true;
        }
    }
    flush(
        &mut cur_path,
        &mut cur_symlink,
        &mut cur_hardlink,
        &mut cur_mode_symlink,
        &mut symlink_paths,
        &mut all_members,
    )?;

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
    }
    Ok(())
}

fn validate_7z_members(archive_path: &Path) -> Result<(), String> {
    let bin = find_7z_binary().ok_or_else(|| "7z is not installed".to_owned())?;
    let safe_archive = safe_cli_path(archive_path);
    let output = Command::new(bin)
        .env("LC_ALL", "C")
        .args(["l", "-slt", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect 7z archive with {bin}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!("Failed to inspect 7z archive ({})", output.status)
        } else {
            detail
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_7z_slt_listing(&stdout)
}

fn validate_member_path(member: &str) -> Result<Vec<&str>, String> {
    if member.is_empty() || member.contains('\0') {
        return Err("Archive contains empty or NUL member path".to_owned());
    }
    if member.starts_with('/') || member.starts_with('\\') {
        return Err(format!("Rejected unsafe absolute archive path: {member}"));
    }
    let mut parts = Vec::new();
    for seg in member.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Rejected unsafe archive path traversal: {member}"));
        }
        parts.push(seg);
    }
    Ok(parts)
}

fn validate_symlink_target(member: &str, target: &str) -> Result<(), String> {
    let member_parts = validate_member_path(member)?;
    if target.is_empty() || target.contains('\0') {
        return Err(format!("Rejected invalid symlink target for {member}"));
    }
    if target.starts_with('/') || target.starts_with('\\') {
        return Err(format!(
            "Rejected absolute symlink in archive: {member} -> {target}"
        ));
    }
    let mut depth = member_parts.len().saturating_sub(1);
    for seg in target.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            if depth == 0 {
                return Err(format!(
                    "Rejected escaping symlink in archive: {member} -> {target}"
                ));
            }
            depth -= 1;
        } else {
            depth += 1;
        }
    }
    Ok(())
}

fn check_no_symlink_parent(member: &str, parts: &[&str], symlinks: &HashSet<String>) -> Result<(), String> {
    let mut prefix = String::new();
    for &seg in parts.iter().take(parts.len().saturating_sub(1)) {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        if symlinks.contains(&prefix) {
            return Err(format!(
                "Rejected archive entry traversing symlink directory: {member}"
            ));
        }
    }
    Ok(())
}

fn validate_tar_listing(output: &str) -> Result<(), String> {
    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    for line in output.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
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
        let mode = fields[0];
        let payload = cursor.trim_start();
        if payload.is_empty() {
            continue;
        }

        if mode.starts_with('l') {
            let Some((link_name, target)) = payload.split_once(" -> ") else {
                return Err(format!("Rejected malformed symlink entry in archive: {payload}"));
            };
            validate_symlink_target(link_name, target)?;
            let parts = validate_member_path(link_name)?;
            let norm = parts.join("/");
            symlink_paths.insert(norm);
            all_members.push((
                link_name.to_owned(),
                parts.into_iter().map(str::to_owned).collect(),
            ));
        } else if mode.starts_with('h') {
            let Some((link_name, target)) = payload.split_once(" link to ") else {
                return Err(format!("Rejected malformed hardlink entry in archive: {payload}"));
            };
            let parts = validate_member_path(link_name)?;
            validate_member_path(target)?;
            all_members.push((
                link_name.to_owned(),
                parts.into_iter().map(str::to_owned).collect(),
            ));
        } else {
            let parts = validate_member_path(payload)?;
            all_members.push((
                payload.to_owned(),
                parts.into_iter().map(str::to_owned).collect(),
            ));
        }
    }

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
    }
    Ok(())
}

fn validate_tar_members(archive_path: &Path, use_zstd: bool) -> Result<(), String> {
    let mut cmd = Command::new("tar");
    cmd.env("LC_ALL", "C").arg("--force-local");
    if use_zstd {
        cmd.args(["-I", "zstd"]);
    }
    let output = cmd
        .arg("-tvf")
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect tar archive: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to inspect tar archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_tar_listing(&stdout)
}

fn escape_unzip_glob(member: &str) -> String {
    let mut out = String::with_capacity(member.len());
    for ch in member.chars() {
        if matches!(ch, '[' | ']' | '*' | '?' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out
}

fn validate_zip_members(archive_path: &Path) -> Result<(), String> {
    let output = Command::new("unzip")
        .env("LC_ALL", "C")
        .args(["-Z", "--"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect zip archive: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to inspect zip archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    for line in stdout.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty()
            || trimmed.starts_with("Archive:")
            || trimmed.starts_with("Zip file size:")
            || trimmed.contains(" bytes uncompressed,")
            || trimmed.starts_with("Empty zipfile")
        {
            continue;
        }
        // zipinfo default line: "<perms> <ver> <os> <size> <type> <method> <date> <time> <name>"
        let mut cursor = trimmed;
        let mut fields: Vec<&str> = Vec::with_capacity(8);
        for _ in 0..8 {
            cursor = cursor.trim_start();
            if let Some(idx) = cursor.find(char::is_whitespace) {
                fields.push(&cursor[..idx]);
                cursor = &cursor[idx..];
            } else {
                fields.clear();
                break;
            }
        }
        if fields.len() < 8 {
            continue;
        }
        let mode = fields[0];
        let name = cursor.trim_start();
        if name.is_empty() {
            continue;
        }

        let parts = validate_member_path(name)?;
        if mode.starts_with('l') {
            let escaped_name = escape_unzip_glob(name);
            let target_out = Command::new("unzip")
                .env("LC_ALL", "C")
                .args(["-p", "--"])
                .arg(archive_path)
                .arg(&escaped_name)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to inspect zip symlink {name}: {e}"))?;
            if !target_out.status.success() {
                return Err(format!("Rejected unverifiable symlink in zip archive: {name}"));
            }
            let target = String::from_utf8_lossy(&target_out.stdout);
            validate_symlink_target(name, target.trim_end_matches('\0'))?;
            symlink_paths.insert(parts.join("/"));
        }
        all_members.push((
            name.to_owned(),
            parts.into_iter().map(str::to_owned).collect(),
        ));
    }

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
    }
    Ok(())
}

fn unique_archive_path(parent_dir: &Path, base: &str, ext: &str) -> PathBuf {
    let candidate = parent_dir.join(format!("{base}.{ext}"));
    if std::fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }
    for n in 1..10_000 {
        let next = parent_dir.join(format!("{base} ({n}).{ext}"));
        if std::fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    parent_dir.join(format!("{base}_new.{ext}"))
}

fn run_extract_to_dir(archive: &Path, target_dir: &Path) -> Result<(), String> {
    let fname = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "Invalid archive name".to_owned())?;
    let lower = fname.to_ascii_lowercase();

    let out = if lower.ends_with(".zip") {
        Command::new("unzip")
            .arg("-q")
            .arg("-d")
            .arg(target_dir)
            .arg("--")
            .arg(archive)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run unzip: {e}"))?
    } else if lower.ends_with(".7z") {
        let bin = find_7z_binary().ok_or_else(|| "7z is not installed".to_owned())?;
        let safe_archive = safe_cli_path(archive);
        let mut out_arg = std::ffi::OsString::from("-o");
        out_arg.push(target_dir.as_os_str());
        Command::new(bin)
            .args(["x", "-y"])
            .arg(&out_arg)
            .arg("--")
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run {bin}: {e}"))?
    } else {
        let mut cmd = Command::new("tar");
        cmd.args(["--force-local", "--no-same-owner", "--no-same-permissions"]);
        if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
            cmd.args(["-I", "zstd"]);
        }
        cmd.arg("-xf")
            .arg(archive)
            .arg("-C")
            .arg(target_dir)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run tar: {e}"))?
    };

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!("Archive extraction failed ({})", out.status)
        } else {
            detail
        });
    }
    Ok(())
}

fn create_staging_dir(base_dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(base_dir)
        .map_err(|e| format!("Cannot create destination directory {}: {e}", base_dir.display()))?;
    for _ in 0..64 {
        let seq = EXTRACT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = base_dir.join(format!(".rust-fm-extract-{}-{seq}", std::process::id()));
        match std::fs::create_dir(&cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot create extraction staging dir: {e}")),
        }
    }
    Err("Could not allocate extraction staging directory".to_owned())
}

fn move_staged_entries_into(staging: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut moved = Vec::new();
    let entries: Vec<_> = std::fs::read_dir(staging)
        .map_err(|e| format!("Cannot read staging dir: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Cannot read staging entry: {e}"))?;

    for entry in entries {
        let src = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let dst = crate::fs_ops::unique_destination(dest_dir, &name);
        crate::fs_ops::move_item(&src, &dst)
            .map_err(|e| format!("Failed moving extracted entry {name}: {e}"))?;
        moved.push(dst);
    }
    Ok(moved)
}

/// Extracts `archive` with Dolphin/Ark extraction modes (`Here`, `AutodetectSubfolder`, `IntoDir`),
/// pre-validating all members and staging into a temporary directory for conflict-safe output.
pub fn extract_archive_with_mode(archive: &Path, mode: ExtractMode) -> Result<PathBuf, String> {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "Invalid archive name".to_owned())?;

    validate_archive_for_extraction(archive)?;

    let stage_parent = match &mode {
        ExtractMode::IntoDir(dest) => dest.as_path(),
        ExtractMode::Here | ExtractMode::AutodetectSubfolder => parent,
    };
    let staging = create_staging_dir(stage_parent)?;

    if let Err(err) = run_extract_to_dir(archive, &staging) {
        let _ = std::fs::remove_dir_all(&staging);
        return Err(err);
    }

    match mode {
        ExtractMode::Here => {
            let res = move_staged_entries_into(&staging, parent);
            let _ = std::fs::remove_dir_all(&staging);
            res?;
            Ok(parent.to_path_buf())
        }
        ExtractMode::IntoDir(dest) => {
            let res = move_staged_entries_into(&staging, &dest);
            let _ = std::fs::remove_dir_all(&staging);
            res?;
            Ok(dest)
        }
        ExtractMode::AutodetectSubfolder => {
            let top_entries: Vec<_> = std::fs::read_dir(&staging)
                .map_err(|e| {
                    let _ = std::fs::remove_dir_all(&staging);
                    format!("Cannot inspect extracted contents: {e}")
                })?
                .flatten()
                .collect();

            if top_entries.len() == 1 {
                let only = &top_entries[0];
                let name = only.file_name().to_string_lossy().into_owned();
                let dst = crate::fs_ops::unique_destination(parent, &name);
                let move_res = crate::fs_ops::move_item(&only.path(), &dst)
                    .map_err(|e| format!("Failed moving extracted entry {name}: {e}"));
                let _ = std::fs::remove_dir_all(&staging);
                move_res?;
                Ok(dst)
            } else {
                let (stem, _) = crate::fs_ops::split_stem_and_ext(&fname);
                let target_dir = crate::fs_ops::unique_destination(parent, stem);
                if let Err(err) = crate::fs_ops::rename_no_replace(&staging, &target_dir) {
                    let _ = std::fs::remove_dir_all(&staging);
                    return Err(format!("Failed finalizing extraction folder: {err}"));
                }
                Ok(target_dir)
            }
        }
    }
}

fn is_executable_file(path: &Path) -> bool {
    std::fs::metadata(path)
        .is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
}

fn command_exists(bin: &str) -> bool {
    let Some(path_var) = std::env::var_os("PATH") else {
        return false;
    };
    std::env::split_paths(&path_var).any(|dir| is_executable_file(&dir.join(bin)))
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

    #[test]
    fn unique_archive_path_skips_broken_symlinks() {
        let dir = unique_temp_dir("broken-symlink");
        let broken = dir.join("bundle.zip");
        std::os::unix::fs::symlink(dir.join("nonexistent_target"), &broken).unwrap();

        let next = unique_archive_path(&dir, "bundle", "zip");
        assert_eq!(next.file_name().unwrap(), "bundle (1).zip");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pre_extraction_validation_rejects_traversal_and_escaping_symlinks() {
        assert!(validate_member_path("folder/ok.txt").is_ok());
        assert!(validate_member_path("../escape.txt").is_err());
        assert!(validate_member_path("a/../../escape.txt").is_err());
        assert!(validate_member_path("/etc/passwd").is_err());

        assert!(validate_symlink_target("sub/link", "../ok.txt").is_ok());
        assert!(validate_symlink_target("sub/link", "../../escape.txt").is_err());
        assert!(validate_symlink_target("link", "/etc/passwd").is_err());

        let evil_tar = "lrwxrwxrwx user/group 0 2026-12-31 00:00 escape -> /etc/passwd\n";
        assert!(validate_tar_listing(evil_tar).is_err());

        let chained_tar = "\
lrwxrwxrwx user/group 0 2026-12-31 00:00 sub/sym -> ..
-rw-r--r-- user/group 5 2026-12-31 00:00 sub/sym/pwned.txt
";
        assert!(validate_tar_listing(chained_tar).is_err());

        let safe_tar = "\
drwxr-xr-x user/group 0 2026-12-31 00:00 dir/
-rw-r--r-- user/group 5 2026-12-31 00:00 dir/hello.txt
lrwxrwxrwx user/group 0 2026-12-31 00:00 dir/alias -> hello.txt
";
        assert!(validate_tar_listing(safe_tar).is_ok());
    }

    #[test]
    fn extract_archive_rejects_escaping_symlink_zip_without_leaving_partial_dir() {
        if !ArchiveFormat::Zip.is_available() {
            return;
        }
        let dir = unique_temp_dir("evil-zip");
        let link = dir.join("evil_link");
        std::os::unix::fs::symlink("/etc/passwd", &link).unwrap();

        let archive = create_archive(&dir, std::slice::from_ref(&link), "evil", ArchiveFormat::Zip)
            .expect("zip creation with -y should preserve symlink");
        let res = extract_archive_with_mode(&archive, ExtractMode::AutodetectSubfolder);
        assert!(res.is_err(), "escaping symlink zip must be rejected");
        assert!(
            !dir.join("evil").exists(),
            "rejected extraction must not leave partial target_dir behind"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extractable_archive_supports_7z_tzst_txz_tbz2() {
        for name in [
            "a.7z", "a.tzst", "a.txz", "a.tbz2", "a.tar.zst", "a.tar.xz", "a.tar.bz2", "a.tgz",
            "a.zip", "a.tar",
        ] {
            assert!(
                is_extractable_archive(Path::new(name)),
                "expected {name} to be extractable"
            );
        }
        assert!(!is_extractable_archive(Path::new("notes.txt")));
    }

    #[test]
    fn validate_7z_slt_rejects_traversal_absolute_and_escaping_symlinks() {
        let safe_7z = "\
Listing archive: ok.7z

----------
Path = project
Folder = +

Path = project/readme.txt
Size = 12
Folder = -

Path = project/alias.txt
Symbolic Link = readme.txt
Mode = lrwxrwxrwx
";
        assert!(validate_7z_slt_listing(safe_7z).is_ok());

        let traversal = "----------\nPath = ../escape.txt\nSize = 4\n";
        assert!(validate_7z_slt_listing(traversal).is_err());

        let absolute = "----------\nPath = /etc/passwd\nSize = 4\n";
        assert!(validate_7z_slt_listing(absolute).is_err());

        let escaping_sym = "\
----------
Path = link
Symbolic Link = /etc/passwd
Mode = lrwxrwxrwx
";
        assert!(validate_7z_slt_listing(escaping_sym).is_err());

        let chained_sym = "\
----------
Path = sub/sym
Symbolic Link = ..
Mode = lrwxrwxrwx

Path = sub/sym/pwn.txt
Size = 5
";
        assert!(validate_7z_slt_listing(chained_sym).is_err());

        let unverifiable_sym = "\
----------
Path = mystery_link
Mode = lrwxrwxrwx
";
        assert!(validate_7z_slt_listing(unverifiable_sym).is_err());
    }

    #[test]
    fn extract_mode_here_autodetect_into_dir_and_7z_roundtrip() {
        let dir = unique_temp_dir("extract-modes");
        let work = dir.join("src");
        let single_root = work.join("my_project");
        std::fs::create_dir_all(&single_root).unwrap();
        std::fs::write(single_root.join("main.rs"), "fn main() {}").unwrap();
        let loose_a = work.join("a.txt");
        let loose_b = work.join("b.txt");
        std::fs::write(&loose_a, "alpha").unwrap();
        std::fs::write(&loose_b, "beta").unwrap();

        if ArchiveFormat::TarGz.is_available() {
            // 1. Single top-level dir archive -> AutodetectSubfolder extracts dir directly (no double nesting).
            let single_arch =
                create_archive(&work, std::slice::from_ref(&single_root), "proj", ArchiveFormat::TarGz)
                    .unwrap();
            let auto_dir = dir.join("auto_single");
            std::fs::create_dir_all(&auto_dir).unwrap();
            let single_in_auto = auto_dir.join("proj.tar.gz");
            std::fs::copy(&single_arch, &single_in_auto).unwrap();
            let out_single =
                extract_archive_with_mode(&single_in_auto, ExtractMode::AutodetectSubfolder)
                    .unwrap();
            assert_eq!(out_single, auto_dir.join("my_project"));
            assert_eq!(
                std::fs::read_to_string(out_single.join("main.rs")).unwrap(),
                "fn main() {}"
            );

            // 2. Multi-entry archive -> AutodetectSubfolder creates `<stem>` subfolder.
            let multi_arch =
                create_archive(&work, &[loose_a.clone(), loose_b.clone()], "bundle", ArchiveFormat::TarGz)
                    .unwrap();
            let auto_multi_dir = dir.join("auto_multi");
            std::fs::create_dir_all(&auto_multi_dir).unwrap();
            let multi_in_auto = auto_multi_dir.join("bundle.tar.gz");
            std::fs::copy(&multi_arch, &multi_in_auto).unwrap();
            let out_multi =
                extract_archive_with_mode(&multi_in_auto, ExtractMode::AutodetectSubfolder)
                    .unwrap();
            assert_eq!(out_multi, auto_multi_dir.join("bundle"));
            assert_eq!(std::fs::read_to_string(out_multi.join("a.txt")).unwrap(), "alpha");
            assert_eq!(std::fs::read_to_string(out_multi.join("b.txt")).unwrap(), "beta");

            // 3. ExtractMode::Here is conflict-safe (does not overwrite pre-existing a.txt).
            let here_dir = dir.join("here");
            std::fs::create_dir_all(&here_dir).unwrap();
            std::fs::write(here_dir.join("a.txt"), "preexisting").unwrap();
            let here_arch = here_dir.join("bundle.tar.gz");
            std::fs::copy(&multi_arch, &here_arch).unwrap();
            let out_here = extract_archive_with_mode(&here_arch, ExtractMode::Here).unwrap();
            assert_eq!(out_here, here_dir);
            assert_eq!(
                std::fs::read_to_string(here_dir.join("a.txt")).unwrap(),
                "preexisting"
            );
            assert_eq!(
                std::fs::read_to_string(here_dir.join("a (copy).txt")).unwrap(),
                "alpha"
            );
            assert_eq!(std::fs::read_to_string(here_dir.join("b.txt")).unwrap(), "beta");

            // 4. ExtractMode::IntoDir creates target and extracts safely.
            let custom_dest = dir.join("custom_target");
            let out_into =
                extract_archive_with_mode(&here_arch, ExtractMode::IntoDir(custom_dest.clone()))
                    .unwrap();
            assert_eq!(out_into, custom_dest);
            assert_eq!(std::fs::read_to_string(custom_dest.join("a.txt")).unwrap(), "alpha");
        }

        // 5. Real .7z create + validate + extract round-trip if 7z/7zz is installed.
        if ArchiveFormat::SevenZ.is_available() {
            let seven_arch = create_archive(
                &work,
                &[loose_a.clone(), loose_b.clone()],
                "pack",
                ArchiveFormat::SevenZ,
            )
            .unwrap();
            assert!(is_extractable_archive(&seven_arch));
            let seven_dest = dir.join("seven_out");
            let extracted =
                extract_archive_with_mode(&seven_arch, ExtractMode::IntoDir(seven_dest.clone()))
                    .unwrap();
            assert_eq!(extracted, seven_dest);
            assert_eq!(std::fs::read_to_string(seven_dest.join("a.txt")).unwrap(), "alpha");
            assert_eq!(std::fs::read_to_string(seven_dest.join("b.txt")).unwrap(), "beta");
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_archive_cleans_partial_dest_and_command_exists_checks_exec_bit() {
        let dir = unique_temp_dir("exec-bit-and-cleanup");
        let non_exec = dir.join("not_exec");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!is_executable_file(&non_exec));

        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(is_executable_file(&non_exec));

        // Failing archive creation (nonexistent member) must not leave a partial archive file.
        if ArchiveFormat::TarGz.is_available() {
            let missing = dir.join("does_not_exist.txt");
            let res = create_archive(
                &dir,
                std::slice::from_ref(&missing),
                "broken_out",
                ArchiveFormat::TarGz,
            );
            assert!(res.is_err());
            assert!(
                !dir.join("broken_out.tar.gz").exists(),
                "failed create_archive must remove partial destination file"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
