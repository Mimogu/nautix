use std::collections::HashSet;
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::sys_caps::{ArchiveCaps, current as current_sys_caps};

static EXTRACT_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ExtractMode {
    /// Extract top-level items directly beside the archive (conflict-safe: never overwrites).
    Here,
    /// Dolphin/Ark smart mode: if the archive has a single meaningful top-level entry
    /// (ignoring macOS/Windows junk like `__MACOSX` and `.DS_Store`), extract it directly;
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
    TarXz,
    TarBz2,
    Tar,
    SevenZ,
}

impl ArchiveFormat {
    pub const ALL: [ArchiveFormat; 7] = [
        ArchiveFormat::Zip,
        ArchiveFormat::TarGz,
        ArchiveFormat::TarZst,
        ArchiveFormat::TarXz,
        ArchiveFormat::TarBz2,
        ArchiveFormat::Tar,
        ArchiveFormat::SevenZ,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Zip => "ZIP (.zip)",
            Self::TarGz => "TAR.GZ (.tar.gz)",
            Self::TarZst => "TAR.ZST (.tar.zst)",
            Self::TarXz => "TAR.XZ (.tar.xz)",
            Self::TarBz2 => "TAR.BZ2 (.tar.bz2)",
            Self::Tar => "TAR (.tar)",
            Self::SevenZ => "7-Zip (.7z)",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Zip => "zip",
            Self::TarGz => "tar.gz",
            Self::TarZst => "tar.zst",
            Self::TarXz => "tar.xz",
            Self::TarBz2 => "tar.bz2",
            Self::Tar => "tar",
            Self::SevenZ => "7z",
        }
    }

    pub fn is_available_with(self, caps: &ArchiveCaps) -> bool {
        match self {
            Self::Zip => {
                caps.zip.is_some() || caps.seven_z_bin.is_some() || caps.bsdtar.is_some()
            }
            Self::TarGz => (caps.tar.is_some() && caps.has_gzip()) || caps.bsdtar.is_some(),
            Self::TarZst => (caps.tar.is_some() && caps.zstd.is_some()) || caps.bsdtar.is_some(),
            Self::TarXz => (caps.tar.is_some() && caps.xz.is_some()) || caps.bsdtar.is_some(),
            Self::TarBz2 => (caps.tar.is_some() && caps.has_bzip2()) || caps.bsdtar.is_some(),
            Self::Tar => caps.tar.is_some() || caps.bsdtar.is_some(),
            Self::SevenZ => caps.seven_z_bin.is_some(),
        }
    }

    #[cfg(test)]
    pub fn is_available(self) -> bool {
        self.is_available_with(&current_sys_caps().archives)
    }

    pub fn first_available(caps: &ArchiveCaps) -> Option<ArchiveFormat> {
        Self::ALL
            .into_iter()
            .find(|fmt| fmt.is_available_with(caps))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ArchiveEntry {
    pub name: String,
    pub size: Option<u64>,
    pub is_dir: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ArchiveKind {
    Zip,
    Tar,
    TarGz,
    TarZst,
    TarXz,
    TarBz2,
    SevenZ,
    Rar,
    Iso,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ExtractBackend {
    Unzip,
    GnuTar { zstd: bool },
    Bsdtar,
    SevenZ,
    Unrar,
    Unar,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PeekBackend {
    Unzip,
    GnuTar { zstd: bool },
    Bsdtar,
    SevenZ,
    Unrar,
    Lsar,
}

fn classify_archive_path(path: &Path) -> Option<ArchiveKind> {
    let name = path.file_name().and_then(|n| n.to_str())?;
    let lower = name.to_ascii_lowercase();
    if lower.ends_with(".zip") {
        Some(ArchiveKind::Zip)
    } else if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        Some(ArchiveKind::TarGz)
    } else if lower.ends_with(".tar.zst") || lower.ends_with(".tzst") {
        Some(ArchiveKind::TarZst)
    } else if lower.ends_with(".tar.xz") || lower.ends_with(".txz") {
        Some(ArchiveKind::TarXz)
    } else if lower.ends_with(".tar.bz2") || lower.ends_with(".tbz2") {
        Some(ArchiveKind::TarBz2)
    } else if lower.ends_with(".tar") {
        Some(ArchiveKind::Tar)
    } else if lower.ends_with(".7z") {
        Some(ArchiveKind::SevenZ)
    } else if lower.ends_with(".rar") {
        Some(ArchiveKind::Rar)
    } else if lower.ends_with(".iso") {
        Some(ArchiveKind::Iso)
    } else {
        None
    }
}

fn select_peek_backend(kind: ArchiveKind, caps: &ArchiveCaps) -> Option<PeekBackend> {
    match kind {
        ArchiveKind::Zip => {
            if caps.unzip.is_some() {
                Some(PeekBackend::Unzip)
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else if caps.seven_z_bin.is_some() {
                Some(PeekBackend::SevenZ)
            } else {
                None
            }
        }
        ArchiveKind::Tar => {
            if caps.tar.is_some() {
                Some(PeekBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarGz => {
            if caps.tar.is_some() && caps.has_gzip() {
                Some(PeekBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarZst => {
            if caps.tar.is_some() && caps.zstd.is_some() {
                Some(PeekBackend::GnuTar { zstd: true })
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarXz => {
            if caps.tar.is_some() && caps.xz.is_some() {
                Some(PeekBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarBz2 => {
            if caps.tar.is_some() && caps.has_bzip2() {
                Some(PeekBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::SevenZ => {
            if caps.seven_z_bin.is_some() {
                Some(PeekBackend::SevenZ)
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::Rar => {
            if caps.unrar.is_some() {
                Some(PeekBackend::Unrar)
            } else if caps.lsar.is_some() {
                Some(PeekBackend::Lsar)
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else if caps.seven_z_bin.is_some() {
                Some(PeekBackend::SevenZ)
            } else {
                None
            }
        }
        ArchiveKind::Iso => {
            if caps.seven_z_bin.is_some() {
                Some(PeekBackend::SevenZ)
            } else if caps.bsdtar.is_some() {
                Some(PeekBackend::Bsdtar)
            } else {
                None
            }
        }
    }
}

fn select_extract_backend(kind: ArchiveKind, caps: &ArchiveCaps) -> Option<ExtractBackend> {
    match kind {
        ArchiveKind::Zip => {
            if caps.unzip.is_some() {
                Some(ExtractBackend::Unzip)
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else if caps.seven_z_bin.is_some() {
                Some(ExtractBackend::SevenZ)
            } else {
                None
            }
        }
        ArchiveKind::Tar => {
            if caps.tar.is_some() {
                Some(ExtractBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarGz => {
            if caps.tar.is_some() && caps.has_gzip() {
                Some(ExtractBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarZst => {
            if caps.tar.is_some() && caps.zstd.is_some() {
                Some(ExtractBackend::GnuTar { zstd: true })
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarXz => {
            if caps.tar.is_some() && caps.xz.is_some() {
                Some(ExtractBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::TarBz2 => {
            if caps.tar.is_some() && caps.has_bzip2() {
                Some(ExtractBackend::GnuTar { zstd: false })
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::SevenZ => {
            if caps.seven_z_bin.is_some() {
                Some(ExtractBackend::SevenZ)
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
        ArchiveKind::Rar => {
            if caps.unrar.is_some() {
                Some(ExtractBackend::Unrar)
            } else if caps.unar.is_some() && caps.lsar.is_some() {
                Some(ExtractBackend::Unar)
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else if caps.seven_z_bin.is_some() {
                Some(ExtractBackend::SevenZ)
            } else {
                None
            }
        }
        ArchiveKind::Iso => {
            if caps.seven_z_bin.is_some() {
                Some(ExtractBackend::SevenZ)
            } else if caps.bsdtar.is_some() {
                Some(ExtractBackend::Bsdtar)
            } else {
                None
            }
        }
    }
}

/// Returns `true` if `path` has a recognized archive extension (`.zip`, `.tar.*`, `.7z`, `.rar`, `.iso`).
pub fn is_peekable_archive(path: &Path) -> bool {
    classify_archive_path(path).is_some()
}

/// Returns `true` if `path` has an archive extension supported for extraction.
pub fn is_extractable_archive(path: &Path) -> bool {
    classify_archive_path(path).is_some()
}

/// Returns `true` if `path` can be peeked with the currently detected `ArchiveCaps`.
pub fn can_peek_with(path: &Path, caps: &ArchiveCaps) -> bool {
    classify_archive_path(path)
        .and_then(|kind| select_peek_backend(kind, caps))
        .is_some()
}

/// Returns `true` if `path` can be safely validated and extracted with `ArchiveCaps`.
pub fn can_extract_with(path: &Path, caps: &ArchiveCaps) -> bool {
    classify_archive_path(path)
        .and_then(|kind| select_extract_backend(kind, caps))
        .is_some()
}

/// Returns a helpful missing-tool hint when `path` is a recognized archive whose CLI extractor is absent.
pub fn missing_tool_hint(path: &Path, caps: &ArchiveCaps) -> Option<&'static str> {
    let kind = classify_archive_path(path)?;
    if select_extract_backend(kind, caps).is_some() {
        return None;
    }
    Some(match kind {
        ArchiveKind::Zip => "Install unzip, libarchive (bsdtar), or 7zip",
        ArchiveKind::Tar => "Install tar or libarchive (bsdtar)",
        ArchiveKind::TarGz => "Install tar + gzip or libarchive (bsdtar)",
        ArchiveKind::TarZst => "Install tar + zstd or libarchive (bsdtar)",
        ArchiveKind::TarXz => "Install tar + xz or libarchive (bsdtar)",
        ArchiveKind::TarBz2 => "Install tar + bzip2 or libarchive (bsdtar)",
        ArchiveKind::SevenZ => "Install 7zip (7z/7zz/7za) or libarchive (bsdtar)",
        ArchiveKind::Rar => "Install unrar, unar, libarchive (bsdtar), or 7zip",
        ArchiveKind::Iso => "Install 7zip (7z/7zz) or libarchive (bsdtar)",
    })
}

fn resolve_tool_cmd(explicit: Option<&Path>, fallback_name: &str) -> Command {
    match explicit {
        Some(p) => Command::new(p),
        None => Command::new(fallback_name),
    }
}

fn tar_compressor_arg(explicit: Option<&Path>, fallback_name: &str) -> OsString {
    match explicit {
        Some(p) => p.as_os_str().to_os_string(),
        None => OsString::from(fallback_name),
    }
}

fn resolve_7z_cmd(caps: &ArchiveCaps) -> Result<(Command, String), String> {
    let name = caps
        .seven_z()
        .ok_or_else(|| "7z/7zz/7za is not installed".to_owned())?;
    let cmd = match caps.seven_z_path.as_deref() {
        Some(p) => Command::new(p),
        None => Command::new(name),
    };
    Ok((cmd, name.to_owned()))
}

/// Creates an archive inside `parent_dir` containing `items` without overwriting existing files.
pub fn create_archive(
    parent_dir: &Path,
    items: &[PathBuf],
    archive_name: &str,
    format: ArchiveFormat,
) -> Result<PathBuf, String> {
    let caps = current_sys_caps();
    create_archive_with_caps(parent_dir, items, archive_name, format, &caps.archives)
}

/// Creates an archive using an explicit `ArchiveCaps` snapshot (supporting fallback chains).
pub fn create_archive_with_caps(
    parent_dir: &Path,
    items: &[PathBuf],
    archive_name: &str,
    format: ArchiveFormat,
    caps: &ArchiveCaps,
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
    if !format.is_available_with(caps) {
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

    let safe_7z_items = || -> Vec<PathBuf> {
        rel_items
            .iter()
            .map(|r| Path::new(".").join(r))
            .collect()
    };

    let output_res = match format {
        ArchiveFormat::Zip => {
            if caps.zip.is_some() {
                resolve_tool_cmd(caps.zip.as_deref(), "zip")
                    .current_dir(parent_dir)
                    .args(["-r", "-q", "-y"])
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run zip: {e}"))
            } else if caps.seven_z_bin.is_some() {
                let (mut cmd, bin) = resolve_7z_cmd(caps)?;
                cmd.current_dir(parent_dir)
                    .args(["a", "-tzip", "-y", "--"])
                    .arg(&safe_dest)
                    .args(safe_7z_items())
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run {bin}: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .args(["-a", "-cf"])
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::Tar => {
            if caps.tar.is_some() {
                resolve_tool_cmd(caps.tar.as_deref(), "tar")
                    .current_dir(parent_dir)
                    .args(["--force-local", "-cf"])
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run tar: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .arg("-cf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::TarGz => {
            if caps.tar.is_some()
                && let Some(gz) = caps.gzip_bin()
            {
                let mut cmd = resolve_tool_cmd(caps.tar.as_deref(), "tar");
                cmd.current_dir(parent_dir).arg("--force-local");
                if gz == "pigz" {
                    cmd.arg("-I")
                        .arg(tar_compressor_arg(caps.pigz.as_deref(), "pigz"))
                        .arg("-cf");
                } else {
                    cmd.arg("-I")
                        .arg(tar_compressor_arg(caps.gzip.as_deref(), "gzip"))
                        .arg("-cf");
                }
                cmd.arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run tar+{gz}: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .arg("-czf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::TarZst => {
            if caps.tar.is_some() && caps.zstd.is_some() {
                resolve_tool_cmd(caps.tar.as_deref(), "tar")
                    .current_dir(parent_dir)
                    .args(["--force-local", "-I"])
                    .arg(tar_compressor_arg(caps.zstd.as_deref(), "zstd"))
                    .arg("-cf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run tar+zstd: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .args(["--zstd", "-cf"])
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::TarXz => {
            if caps.tar.is_some() && caps.xz.is_some() {
                resolve_tool_cmd(caps.tar.as_deref(), "tar")
                    .current_dir(parent_dir)
                    .args(["--force-local", "-I"])
                    .arg(tar_compressor_arg(caps.xz.as_deref(), "xz"))
                    .arg("-cf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run tar+xz: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .arg("-cJf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::TarBz2 => {
            if caps.tar.is_some()
                && let Some(bz) = caps.bzip2_bin()
            {
                let mut cmd = resolve_tool_cmd(caps.tar.as_deref(), "tar");
                cmd.current_dir(parent_dir).arg("--force-local");
                if bz == "pbzip2" {
                    cmd.arg("-I")
                        .arg(tar_compressor_arg(caps.pbzip2.as_deref(), "pbzip2"))
                        .arg("-cf");
                } else {
                    cmd.arg("-I")
                        .arg(tar_compressor_arg(caps.bzip2.as_deref(), "bzip2"))
                        .arg("-cf");
                }
                cmd.arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run tar+{bz}: {e}"))
            } else {
                resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                    .current_dir(parent_dir)
                    .arg("-cjf")
                    .arg(&safe_dest)
                    .arg("--")
                    .args(&rel_items)
                    .stdin(Stdio::null())
                    .output()
                    .map_err(|e| format!("Failed to run bsdtar: {e}"))
            }
        }
        ArchiveFormat::SevenZ => {
            let (mut cmd, bin) = resolve_7z_cmd(caps)?;
            cmd.current_dir(parent_dir)
                .args(["a", "-y", "--"])
                .arg(&safe_dest)
                .args(safe_7z_items())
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

/// Peeks inside `.zip`, `.tar.*`, `.7z`, `.rar`, or `.iso` archives without extracting them.
pub fn list_archive_contents(
    archive_path: &Path,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    let caps = current_sys_caps();
    list_archive_contents_with_caps(archive_path, limit, &caps.archives)
}

/// Peeks inside an archive using an explicit `ArchiveCaps` snapshot.
pub fn list_archive_contents_with_caps(
    archive_path: &Path,
    limit: usize,
    caps: &ArchiveCaps,
) -> Result<Vec<ArchiveEntry>, String> {
    if !archive_path.is_file() {
        return Err(format!("Archive not found: {}", archive_path.display()));
    }
    let Some(kind) = classify_archive_path(archive_path) else {
        let name = archive_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Err(format!("Unsupported archive format: {name}"));
    };

    let Some(backend) = select_peek_backend(kind, caps) else {
        let hint = missing_tool_hint(archive_path, caps)
            .unwrap_or("Required archive tool is not installed");
        return Err(hint.to_owned());
    };

    match backend {
        PeekBackend::Unzip => peek_zip(archive_path, caps, limit),
        PeekBackend::GnuTar { zstd } => peek_tar(archive_path, caps, zstd, limit),
        PeekBackend::Bsdtar => peek_bsdtar(archive_path, caps, limit),
        PeekBackend::SevenZ => peek_7z(archive_path, caps, limit),
        PeekBackend::Unrar => peek_unrar(archive_path, caps, limit),
        PeekBackend::Lsar => peek_lsar(archive_path, caps, limit),
    }
}

fn peek_zip(archive_path: &Path, caps: &ArchiveCaps, limit: usize) -> Result<Vec<ArchiveEntry>, String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
        .env("LC_ALL", "C")
        .args(["-l", "--"])
        .arg(&safe_archive)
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

fn peek_tar(
    archive_path: &Path,
    caps: &ArchiveCaps,
    use_zstd: bool,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    let safe_archive = safe_cli_path(archive_path);
    let mut cmd = resolve_tool_cmd(caps.tar.as_deref(), "tar");
    cmd.env("LC_ALL", "C").arg("--force-local");
    if use_zstd {
        cmd.arg("-I")
            .arg(tar_compressor_arg(caps.zstd.as_deref(), "zstd"));
    }
    let output = cmd
        .arg("-tvf")
        .arg(&safe_archive)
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
        // GNU tar format: "drwxr-xr-x owner/group 0 2026-12-26 05:20 path/to/file"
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

fn peek_bsdtar(
    archive_path: &Path,
    caps: &ArchiveCaps,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    // Note: NEVER pass `--force-local` to `bsdtar` (GNU tar only).
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
        .env("LC_ALL", "C")
        .arg("-tvf")
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run bsdtar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list archive with bsdtar ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_bsdtar_list(&stdout, limit))
}

fn parse_bsdtar_line(line: &str) -> Option<(&str, Option<u64>, &str)> {
    // bsdtar -tvf format:
    // Regular (8 fields before name): "-rw-r--r--  0 1000   1000        2 Jan  1 15:08 hello.txt"
    // Device (9 fields before name):  "crw-r--r--  0 0      0       1, 3 Jan  1 15:08 dev/null"
    let trimmed = line.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    let mut cursor = trimmed;
    let mut fields: Vec<&str> = Vec::with_capacity(9);
    for idx_field in 0..8 {
        cursor = cursor.trim_start();
        let idx = cursor.find(char::is_whitespace)?;
        let tok = &cursor[..idx];
        fields.push(tok);
        cursor = &cursor[idx..];
        if idx_field == 4 && tok.ends_with(',') {
            cursor = cursor.trim_start();
            let minor_idx = cursor.find(char::is_whitespace)?;
            fields.push(&cursor[..minor_idx]);
            cursor = &cursor[minor_idx..];
        }
    }
    let payload = cursor.trim_start();
    if payload.is_empty() {
        return None;
    }
    let mode = fields[0];
    let size = if fields.len() == 8 {
        fields[4].parse::<u64>().ok()
    } else {
        None
    };
    Some((mode, size, payload))
}

fn parse_bsdtar_list(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let Some((mode, size, payload)) = parse_bsdtar_line(line) else {
            continue;
        };
        let name = if mode.starts_with('l') {
            payload
                .split_once(" -> ")
                .map(|(n, _)| n)
                .unwrap_or(payload)
        } else if mode.starts_with('h') {
            payload
                .split_once(" link to ")
                .map(|(n, _)| n)
                .unwrap_or(payload)
        } else {
            payload
        };
        let is_dir = mode.starts_with('d') || name.ends_with('/');
        entries.push(ArchiveEntry {
            name: name.to_owned(),
            size: if is_dir { None } else { size },
            is_dir,
        });
        if limit > 0 && entries.len() >= limit {
            break;
        }
    }
    entries
}

fn peek_7z(
    archive_path: &Path,
    caps: &ArchiveCaps,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    let (mut cmd, bin) = resolve_7z_cmd(caps)?;
    let safe_archive = safe_cli_path(archive_path);
    let output = cmd
        .env("LC_ALL", "C")
        .args(["l", "-slt", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run {bin}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list archive with {bin} ({})", output.status)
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
            && val.split_whitespace().any(|tok| tok.starts_with('D') || tok.starts_with('d'))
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

fn check_unrar_lt_stdout(stdout: &str) -> Result<(), String> {
    let lower = stdout.to_ascii_lowercase();
    if lower.contains("is not rar archive")
        || lower.contains("not rar archive")
        || lower.contains("cannot open ")
    {
        return Err("File is not a valid RAR archive".to_owned());
    }
    let has_header = stdout.lines().any(|l| {
        let t = l.trim();
        t.starts_with("Archive:") || t.starts_with("Name:")
    });
    if !has_header {
        return Err("Unrecognized or empty unrar listing output".to_owned());
    }
    Ok(())
}

fn peek_unrar(
    archive_path: &Path,
    caps: &ArchiveCaps,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unrar.as_deref(), "unrar")
        .env("LC_ALL", "C")
        .args(["lt", "-@", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run unrar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list RAR archive ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    check_unrar_lt_stdout(&stdout)?;
    Ok(parse_unrar_lt(&stdout, limit))
}

fn parse_unrar_lt(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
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

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush(&mut entries, &mut cur_name, &mut cur_size, &mut cur_is_dir);
            if limit > 0 && entries.len() >= limit {
                return entries;
            }
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Name:") {
            flush(&mut entries, &mut cur_name, &mut cur_size, &mut cur_is_dir);
            if limit > 0 && entries.len() >= limit {
                return entries;
            }
            let name = val.trim();
            if !name.is_empty() {
                cur_name = Some(name.to_owned());
            }
        } else if let Some(val) = trimmed.strip_prefix("Type:") {
            if val.trim().eq_ignore_ascii_case("directory") {
                cur_is_dir = true;
            }
        } else if let Some(val) = trimmed.strip_prefix("Size:") {
            cur_size = val.trim().parse::<u64>().ok();
        }
    }
    flush(&mut entries, &mut cur_name, &mut cur_size, &mut cur_is_dir);
    if limit > 0 && entries.len() > limit {
        entries.truncate(limit);
    }
    entries
}

fn peek_lsar(
    archive_path: &Path,
    caps: &ArchiveCaps,
    limit: usize,
) -> Result<Vec<ArchiveEntry>, String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.lsar.as_deref(), "lsar")
        .env("LC_ALL", "C")
        .args(["-l", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run lsar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to list archive with lsar ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    Ok(parse_lsar_list(&stdout, limit))
}

fn is_lsar_index_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let Some((idx_part, _)) = trimmed.split_once(':') else {
        return false;
    };
    !idx_part.is_empty() && idx_part.chars().all(|c| c.is_ascii_digit())
}

fn is_iso_date_tok(tok: &str) -> bool {
    let b = tok.as_bytes();
    b.len() == 10
        && b[4] == b'-'
        && b[7] == b'-'
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[8..10].iter().all(u8::is_ascii_digit)
}

fn is_hm_time_tok(tok: &str) -> bool {
    let b = tok.as_bytes();
    (b.len() == 5
        && b[2] == b':'
        && b[0..2].iter().all(u8::is_ascii_digit)
        && b[3..5].iter().all(u8::is_ascii_digit))
        || (b.len() == 8
            && b[2] == b':'
            && b[5] == b':'
            && b[0..2].iter().all(u8::is_ascii_digit)
            && b[3..5].iter().all(u8::is_ascii_digit)
            && b[6..8].iter().all(u8::is_ascii_digit))
}

fn parse_lsar_line(line: &str) -> Option<(&str, Option<u64>, &str)> {
    // Real `lsar -l` format (6 metadata columns before Name):
    //   "  0: .....       123  45.0%  -rw-r--r--  2026-01-01 00:00  folder/file.txt"
    //   "  1: D....         0     -   drwxr-xr-x  2026-01-01 00:00  folder/"
    // Compact 4-column format (Flags Size Date Time Name) is also supported via Date+Time anchor.
    let trimmed = line.trim_start();
    let (idx_part, rest) = trimmed.split_once(':')?;
    if idx_part.is_empty() || !idx_part.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let mut cursor = rest.trim_start();
    let mut fields: Vec<&str> = Vec::with_capacity(6);
    while fields.len() < 6 {
        cursor = cursor.trim_start();
        let idx = cursor.find(char::is_whitespace)?;
        let tok = &cursor[..idx];
        fields.push(tok);
        cursor = &cursor[idx..];
        if fields.len() >= 4
            && is_iso_date_tok(fields[fields.len() - 2])
            && is_hm_time_tok(fields[fields.len() - 1])
        {
            break;
        }
    }
    if fields.len() < 4
        || !is_iso_date_tok(fields[fields.len() - 2])
        || !is_hm_time_tok(fields[fields.len() - 1])
    {
        return None;
    }
    let name = cursor.trim_start();
    if name.is_empty() {
        return None;
    }
    let flags = fields[0];
    let size = fields[1].parse::<u64>().ok();
    Some((flags, size, name))
}

fn parse_lsar_list(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let Some((flags, size, name)) = parse_lsar_line(line) else {
            continue;
        };
        let is_dir = flags.starts_with('d') || flags.contains('D') || name.ends_with('/');
        entries.push(ArchiveEntry {
            name: name.to_owned(),
            size: if is_dir { None } else { size },
            is_dir,
        });
        if limit > 0 && entries.len() >= limit {
            break;
        }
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
    #[cfg(unix)]
    let starts_unsafe = {
        let bytes = path.as_os_str().as_bytes();
        bytes.starts_with(b"-") || bytes.starts_with(b"@")
    };
    #[cfg(not(unix))]
    let starts_unsafe = path
        .to_str()
        .is_some_and(|s| s.starts_with('-') || s.starts_with('@'));
    if path.is_relative() && starts_unsafe {
        Path::new(".").join(path)
    } else {
        path.to_path_buf()
    }
}

fn validate_with_backend(
    archive_path: &Path,
    backend: ExtractBackend,
    caps: &ArchiveCaps,
) -> Result<(), String> {
    match backend {
        ExtractBackend::Unzip => validate_zip_members(archive_path, caps),
        ExtractBackend::GnuTar { zstd } => validate_tar_members(archive_path, caps, zstd),
        ExtractBackend::Bsdtar => validate_bsdtar_members(archive_path, caps),
        ExtractBackend::SevenZ => validate_7z_members(archive_path, caps),
        ExtractBackend::Unrar => validate_unrar_members(archive_path, caps),
        ExtractBackend::Unar => validate_lsar_members(archive_path, caps),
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

fn validate_7z_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let (mut cmd, bin) = resolve_7z_cmd(caps)?;
    let safe_archive = safe_cli_path(archive_path);
    let output = cmd
        .env("LC_ALL", "C")
        .args(["l", "-slt", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect archive with {bin}: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        return Err(if detail.is_empty() {
            format!("Failed to inspect archive with {bin} ({})", output.status)
        } else {
            detail
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_7z_slt_listing(&stdout)
}

fn validate_unrar_lt_listing(output: &str) -> Result<(), String> {
    check_unrar_lt_stdout(output)?;
    let mut cur_name: Option<String> = None;
    let mut cur_type: Option<String> = None;
    let mut cur_target: Option<String> = None;
    let mut cur_mode_symlink = false;

    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    let flush = |cur_name: &mut Option<String>,
                 cur_type: &mut Option<String>,
                 cur_target: &mut Option<String>,
                 cur_mode_symlink: &mut bool,
                 symlink_paths: &mut HashSet<String>,
                 all_members: &mut Vec<(String, Vec<String>)>|
     -> Result<(), String> {
        if let Some(member) = cur_name.take() {
            let parts = validate_member_path(&member)?;
            let is_sym = *cur_mode_symlink
                || cur_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("symlink") || t.eq_ignore_ascii_case("symbolic link"));
            let is_hard = cur_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("hardlink") || t.eq_ignore_ascii_case("hard link"));

            if is_sym {
                let target = cur_target.take().ok_or_else(|| {
                    format!("Rejected unverifiable symlink in RAR archive: {member}")
                })?;
                validate_symlink_target(&member, &target)?;
                symlink_paths.insert(parts.join("/"));
            } else if is_hard {
                let target = cur_target.take().ok_or_else(|| {
                    format!("Rejected unverifiable hardlink in RAR archive: {member}")
                })?;
                validate_member_path(&target)?;
            } else if let Some(target) = cur_target.take() {
                validate_symlink_target(&member, &target)?;
                symlink_paths.insert(parts.join("/"));
            }
            let owned_parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
            all_members.push((member, owned_parts));
        }
        *cur_type = None;
        *cur_target = None;
        *cur_mode_symlink = false;
        Ok(())
    };

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            flush(
                &mut cur_name,
                &mut cur_type,
                &mut cur_target,
                &mut cur_mode_symlink,
                &mut symlink_paths,
                &mut all_members,
            )?;
            continue;
        }
        if let Some(val) = trimmed.strip_prefix("Name:") {
            flush(
                &mut cur_name,
                &mut cur_type,
                &mut cur_target,
                &mut cur_mode_symlink,
                &mut symlink_paths,
                &mut all_members,
            )?;
            let n = val.trim();
            if !n.is_empty() {
                cur_name = Some(n.to_owned());
            }
        } else if let Some(val) = trimmed.strip_prefix("Type:") {
            cur_type = Some(val.trim().to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Target:") {
            cur_target = Some(val.trim().to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Attributes:")
            && val.trim().starts_with('l')
        {
            cur_mode_symlink = true;
        }
    }
    flush(
        &mut cur_name,
        &mut cur_type,
        &mut cur_target,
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

fn validate_unrar_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unrar.as_deref(), "unrar")
        .env("LC_ALL", "C")
        .args(["lt", "-@", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect RAR archive with unrar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to inspect RAR archive ({})", output.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_unrar_lt_listing(&stdout)
}

fn validate_lsar_listing(output: &str) -> Result<(), String> {
    for line in output.lines() {
        if !is_lsar_index_line(line) {
            continue;
        }
        let Some((flags, _, name)) = parse_lsar_line(line) else {
            return Err(format!(
                "Rejected unparseable lsar archive entry: {}",
                line.trim()
            ));
        };
        if flags.starts_with('l') || flags.contains('L') {
            return Err(format!(
                "Rejected unverifiable symlink in lsar archive listing: {name}"
            ));
        }
        validate_member_path(name)?;
    }
    Ok(())
}

fn validate_lsar_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.lsar.as_deref(), "lsar")
        .env("LC_ALL", "C")
        .args(["-l", "--"])
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect archive with lsar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to inspect archive with lsar ({})", output.status)
        } else {
            stderr
        });
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_lsar_listing(&stdout)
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

fn check_no_symlink_parent(
    member: &str,
    parts: &[&str],
    symlinks: &HashSet<String>,
) -> Result<(), String> {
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

fn validate_tar_like_entries<'a, I>(entries: I) -> Result<(), String>
where
    I: Iterator<Item = (&'a str, &'a str)>,
{
    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    for (mode, payload) in entries {
        if mode.starts_with('b') || mode.starts_with('c') || mode.starts_with('p') {
            return Err(format!(
                "Rejected unsafe special file (device/FIFO) in archive: {payload}"
            ));
        }
        if mode.starts_with('l') {
            let Some((link_name, target)) = payload.split_once(" -> ") else {
                return Err(format!(
                    "Rejected malformed symlink entry in archive: {payload}"
                ));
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
                return Err(format!(
                    "Rejected malformed hardlink entry in archive: {payload}"
                ));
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

fn validate_tar_listing(output: &str) -> Result<(), String> {
    let mut parsed: Vec<(&str, &str)> = Vec::new();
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
                return Err(format!(
                    "Rejected unparseable tar archive listing entry: {trimmed}"
                ));
            }
        }
        let payload = cursor.trim_start();
        if payload.is_empty() {
            return Err(format!(
                "Rejected unparseable tar archive listing entry: {trimmed}"
            ));
        }
        parsed.push((fields[0], payload));
    }
    validate_tar_like_entries(parsed.into_iter())
}

fn validate_bsdtar_listing(output: &str) -> Result<(), String> {
    let mut parsed: Vec<(&str, &str)> = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let Some((mode, _, payload)) = parse_bsdtar_line(trimmed) else {
            return Err(format!(
                "Rejected unparseable bsdtar archive listing entry: {trimmed}"
            ));
        };
        parsed.push((mode, payload));
    }
    validate_tar_like_entries(parsed.into_iter())
}

fn validate_tar_members(
    archive_path: &Path,
    caps: &ArchiveCaps,
    use_zstd: bool,
) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let mut cmd = resolve_tool_cmd(caps.tar.as_deref(), "tar");
    cmd.env("LC_ALL", "C").arg("--force-local");
    if use_zstd {
        cmd.arg("-I")
            .arg(tar_compressor_arg(caps.zstd.as_deref(), "zstd"));
    }
    let output = cmd
        .arg("-tvf")
        .arg(&safe_archive)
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

fn validate_bsdtar_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
        .env("LC_ALL", "C")
        .arg("-tvf")
        .arg(&safe_archive)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to inspect archive with bsdtar: {e}"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("Failed to inspect archive with bsdtar ({})", output.status)
        } else {
            stderr
        });
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    validate_bsdtar_listing(&stdout)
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

fn validate_zip_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
        .env("LC_ALL", "C")
        .args(["-Z", "--"])
        .arg(&safe_archive)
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
            let target_out = resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
                .env("LC_ALL", "C")
                .args(["-p", "--"])
                .arg(&safe_archive)
                .arg(&escaped_name)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to inspect zip symlink {name}: {e}"))?;
            if !target_out.status.success() {
                return Err(format!(
                    "Rejected unverifiable symlink in zip archive: {name}"
                ));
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

fn run_extract_to_dir(
    archive: &Path,
    target_dir: &Path,
    backend: ExtractBackend,
    caps: &ArchiveCaps,
) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive);
    let out = match backend {
        ExtractBackend::Unzip => resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
            .arg("-q")
            .arg("-d")
            .arg(target_dir)
            .arg("--")
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run unzip: {e}"))?,
        ExtractBackend::SevenZ => {
            let (mut cmd, bin) = resolve_7z_cmd(caps)?;
            let mut out_arg = OsString::from("-o");
            out_arg.push(target_dir.as_os_str());
            cmd.args(["x", "-y"])
                .arg(&out_arg)
                .arg("--")
                .arg(&safe_archive)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run {bin}: {e}"))?
        }
        ExtractBackend::GnuTar { zstd } => {
            let mut cmd = resolve_tool_cmd(caps.tar.as_deref(), "tar");
            cmd.args(["--force-local", "--no-same-owner", "--no-same-permissions"]);
            if zstd {
                cmd.arg("-I")
                    .arg(tar_compressor_arg(caps.zstd.as_deref(), "zstd"));
            }
            cmd.arg("-xf")
                .arg(&safe_archive)
                .arg("-C")
                .arg(target_dir)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run tar: {e}"))?
        }
        ExtractBackend::Bsdtar => {
            // Note: NEVER pass `--force-local` to `bsdtar`.
            resolve_tool_cmd(caps.bsdtar.as_deref(), "bsdtar")
                .args(["--no-same-owner", "--no-same-permissions", "-xf"])
                .arg(&safe_archive)
                .arg("-C")
                .arg(target_dir)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run bsdtar: {e}"))?
        }
        ExtractBackend::Unrar => {
            let abs_archive = std::fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf());
            let safe_abs = safe_cli_path(&abs_archive);
            resolve_tool_cmd(caps.unrar.as_deref(), "unrar")
                .current_dir(target_dir)
                .args(["x", "-y", "-o+", "-@", "--"])
                .arg(&safe_abs)
                .stdin(Stdio::null())
                .output()
                .map_err(|e| format!("Failed to run unrar: {e}"))?
        }
        ExtractBackend::Unar => resolve_tool_cmd(caps.unar.as_deref(), "unar")
            .args(["-q", "-f", "-D", "-o"])
            .arg(target_dir)
            .arg("--")
            .arg(&safe_archive)
            .stdin(Stdio::null())
            .output()
            .map_err(|e| format!("Failed to run unar: {e}"))?,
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
    std::fs::create_dir_all(base_dir).map_err(|e| {
        format!(
            "Cannot create destination directory {}: {e}",
            base_dir.display()
        )
    })?;
    for _ in 0..64 {
        let seq = EXTRACT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = base_dir.join(format!(".nautix-extract-{}-{seq}", std::process::id()));
        match std::fs::create_dir(&cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot create extraction staging dir: {e}")),
        }
    }
    Err("Could not allocate extraction staging directory".to_owned())
}

fn is_archive_metadata_junk(name: &str) -> bool {
    name == "__MACOSX" || name == ".DS_Store" || name.eq_ignore_ascii_case("Thumbs.db")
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
    let caps = current_sys_caps();
    extract_archive_with_mode_and_caps(archive, mode, &caps.archives)
}

/// Extracts `archive` using an explicit `ArchiveCaps` snapshot.
pub fn extract_archive_with_mode_and_caps(
    archive: &Path,
    mode: ExtractMode,
    caps: &ArchiveCaps,
) -> Result<PathBuf, String> {
    let parent = archive
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let fname = archive
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .ok_or_else(|| "Invalid archive name".to_owned())?;

    let Some(kind) = classify_archive_path(archive) else {
        return Err(format!("Unsupported archive format: {fname}"));
    };
    let Some(backend) = select_extract_backend(kind, caps) else {
        let hint = missing_tool_hint(archive, caps)
            .unwrap_or("Required archive extractor is not installed");
        return Err(hint.to_owned());
    };

    let meta = std::fs::metadata(archive)
        .map_err(|e| format!("Cannot inspect archive {}: {e}", archive.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Archive is not a regular file: {}",
            archive.display()
        ));
    }
    validate_with_backend(archive, backend, caps)?;

    let stage_parent = match &mode {
        ExtractMode::IntoDir(dest) => dest.as_path(),
        ExtractMode::Here | ExtractMode::AutodetectSubfolder => parent,
    };
    let staging = create_staging_dir(stage_parent)?;

    if let Err(err) = run_extract_to_dir(archive, &staging, backend, caps) {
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

            // Ignore macOS/Windows archive junk (`__MACOSX`, `.DS_Store`, `Thumbs.db`) when deciding
            // whether the archive already has a single top-level root (prevents `foo/foo/<contents>`!).
            let meaningful: Vec<_> = top_entries
                .iter()
                .filter(|entry| {
                    let name = entry.file_name();
                    !is_archive_metadata_junk(&name.to_string_lossy())
                })
                .collect();

            if meaningful.len() == 1 {
                let only = meaningful[0];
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-archives-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn peekable_and_extractable_archive_extension_checks() {
        for name in [
            "a.7z",
            "a.tzst",
            "a.txz",
            "a.tbz2",
            "a.tar.zst",
            "a.tar.xz",
            "a.tar.bz2",
            "a.tgz",
            "a.TAR.GZ",
            "a.zip",
            "a.tar",
            "a.rar",
            "a.ISO",
        ] {
            assert!(
                is_peekable_archive(Path::new(name)),
                "expected {name} to be peekable"
            );
            assert!(
                is_extractable_archive(Path::new(name)),
                "expected {name} to be extractable"
            );
        }
        assert!(!is_peekable_archive(Path::new("/tmp/readme.txt")));
        assert!(!is_extractable_archive(Path::new("/tmp/photo.png")));
    }

    #[test]
    fn availability_matrix_respects_bsdtar_and_7za_fallbacks_and_missing_hints() {
        let empty = ArchiveCaps::default();
        for fmt in ArchiveFormat::ALL {
            assert!(!fmt.is_available_with(&empty));
        }
        assert!(ArchiveFormat::first_available(&empty).is_none());
        assert!(!can_extract_with(Path::new("a.zip"), &empty));
        assert!(!can_peek_with(Path::new("a.rar"), &empty));
        assert!(missing_tool_hint(Path::new("a.rar"), &empty).is_some());
        assert!(missing_tool_hint(Path::new("a.iso"), &empty).is_some());
        assert!(missing_tool_hint(Path::new("plain.txt"), &empty).is_none());

        // `bsdtar` alone unlocks Zip + all Tar* + extract/peek for .zip/.tar.*/.7z/.rar/.iso!
        let bsdtar_only = ArchiveCaps {
            bsdtar: Some(PathBuf::from("/usr/bin/bsdtar")),
            ..Default::default()
        };
        assert!(ArchiveFormat::Zip.is_available_with(&bsdtar_only));
        assert!(ArchiveFormat::Tar.is_available_with(&bsdtar_only));
        assert!(ArchiveFormat::TarGz.is_available_with(&bsdtar_only));
        assert!(ArchiveFormat::TarXz.is_available_with(&bsdtar_only));
        assert!(ArchiveFormat::TarBz2.is_available_with(&bsdtar_only));
        assert!(ArchiveFormat::TarZst.is_available_with(&bsdtar_only));
        assert!(!ArchiveFormat::SevenZ.is_available_with(&bsdtar_only));
        assert!(can_extract_with(Path::new("a.rar"), &bsdtar_only));
        assert!(can_extract_with(Path::new("a.iso"), &bsdtar_only));
        assert!(missing_tool_hint(Path::new("a.zip"), &bsdtar_only).is_none());

        // `7za` alone unlocks Zip + SevenZ + peek/extract for .zip/.7z/.rar/.iso.
        let seven_za = ArchiveCaps {
            seven_z_bin: Some("7za".to_owned()),
            seven_z_path: Some(PathBuf::from("/usr/bin/7za")),
            ..Default::default()
        };
        assert!(ArchiveFormat::Zip.is_available_with(&seven_za));
        assert!(ArchiveFormat::SevenZ.is_available_with(&seven_za));
        assert!(!ArchiveFormat::TarGz.is_available_with(&seven_za));
        assert!(can_extract_with(Path::new("a.7z"), &seven_za));
        assert!(can_extract_with(Path::new("a.iso"), &seven_za));
        assert!(can_extract_with(Path::new("a.rar"), &seven_za));
    }

    #[test]
    fn create_and_peek_all_tar_variants_and_zip_roundtrip() {
        let dir = unique_temp_dir("roundtrip-all");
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

        for fmt in [
            ArchiveFormat::Tar,
            ArchiveFormat::TarGz,
            ArchiveFormat::TarXz,
            ArchiveFormat::TarBz2,
            ArchiveFormat::TarZst,
        ] {
            if !fmt.is_available() {
                continue;
            }
            let arch = create_archive(&dir, &items, "backup", fmt)
                .unwrap_or_else(|e| panic!("{} creation failed: {e}", fmt.label()));
            assert!(arch.is_file());
            let entries = list_archive_contents(&arch, 100)
                .unwrap_or_else(|e| panic!("{} peek failed: {e}", fmt.label()));
            assert!(
                entries
                    .iter()
                    .any(|e| e.name.ends_with("hello.txt") && !e.is_dir),
                "{} missing hello.txt: {entries:?}",
                fmt.label()
            );
            assert!(
                entries
                    .iter()
                    .any(|e| e.name.ends_with("nested.txt") && !e.is_dir),
                "{} missing nested.txt: {entries:?}",
                fmt.label()
            );
        }

        // Test bsdtar fallback end-to-end if bsdtar is installed on host.
        let host_caps = current_sys_caps();
        if let Some(bsdtar) = host_caps.archives.bsdtar.clone() {
            let bsd_only = ArchiveCaps {
                bsdtar: Some(bsdtar),
                ..Default::default()
            };
            let bsd_zip = create_archive_with_caps(&dir, &items, "bsdzip", ArchiveFormat::Zip, &bsd_only)
                .expect("bsdtar zip creation failed");
            let entries = list_archive_contents_with_caps(&bsd_zip, 100, &bsd_only)
                .expect("bsdtar zip peek failed");
            assert!(entries.iter().any(|e| e.name == "hello.txt" && !e.is_dir));
            let bsd_out = dir.join("bsd_out");
            extract_archive_with_mode_and_caps(
                &bsd_zip,
                ExtractMode::IntoDir(bsd_out.clone()),
                &bsd_only,
            )
            .expect("bsdtar zip extract failed");
            assert_eq!(
                std::fs::read_to_string(bsd_out.join("hello.txt")).unwrap(),
                "hello world"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn autodetect_subfolder_ignores_macosx_junk_and_avoids_foo_foo_double_nesting() {
        if !ArchiveFormat::Zip.is_available() {
            return;
        }
        let dir = unique_temp_dir("autodetect-macosx");
        let stage_src = dir.join("src");
        let foo_dir = stage_src.join("foo");
        let macosx_dir = stage_src.join("__MACOSX").join("foo");
        std::fs::create_dir_all(&foo_dir).unwrap();
        std::fs::create_dir_all(&macosx_dir).unwrap();
        std::fs::write(foo_dir.join("a.txt"), "real-content").unwrap();
        std::fs::write(macosx_dir.join("._a.txt"), "appledouble-junk").unwrap();
        std::fs::write(stage_src.join(".DS_Store"), "ds-store-junk").unwrap();

        let archive = create_archive(
            &stage_src,
            &[
                foo_dir.clone(),
                stage_src.join("__MACOSX"),
                stage_src.join(".DS_Store"),
            ],
            "foo",
            ArchiveFormat::Zip,
        )
        .unwrap();

        let extract_dir = dir.join("extract");
        std::fs::create_dir_all(&extract_dir).unwrap();
        let copy_arch = extract_dir.join("foo.zip");
        std::fs::copy(&archive, &copy_arch).unwrap();

        let out = extract_archive_with_mode(&copy_arch, ExtractMode::AutodetectSubfolder).unwrap();
        assert_eq!(out, extract_dir.join("foo"));
        assert_eq!(
            std::fs::read_to_string(extract_dir.join("foo/a.txt")).unwrap(),
            "real-content"
        );
        assert!(
            !extract_dir.join("foo/foo").exists(),
            "must NOT double-nest into foo/foo!"
        );
        assert!(
            !extract_dir.join("__MACOSX").exists(),
            "must not dump __MACOSX beside extracted folder"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_7z_slt_bsdtar_and_unrar_lt_outputs() {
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

        let bsdtar_sample = "\
drwxr-xr-x  0 1000   1000        0 Jan  1 15:08 folder/
-rw-r--r--  0 1000   1000       11 Jan  1 15:08 folder/hello world.txt
lrwxrwxrwx  0 1000   1000        0 Jan  1 15:08 folder/link -> hello world.txt
";
        let bsd_entries = parse_bsdtar_list(bsdtar_sample, 10);
        assert_eq!(bsd_entries.len(), 3);
        assert!(bsd_entries[0].is_dir);
        assert_eq!(bsd_entries[1].name, "folder/hello world.txt");
        assert_eq!(bsd_entries[1].size, Some(11));
        assert_eq!(bsd_entries[2].name, "folder/link");
        assert!(validate_bsdtar_listing(bsdtar_sample).is_ok());

        let evil_bsdtar = "\
lrwxrwxrwx  0 1000   1000        0 Jan  1 15:08 evil -> /etc/passwd
";
        assert!(validate_bsdtar_listing(evil_bsdtar).is_err());

        let unrar_sample = "\
        Name: project
        Type: Directory
        Size: 0

        Name: project/app.rs
        Type: File
        Size: 99
";
        let rar_entries = parse_unrar_lt(unrar_sample, 10);
        assert_eq!(rar_entries.len(), 2);
        assert!(rar_entries[0].is_dir);
        assert_eq!(rar_entries[1].name, "project/app.rs");
        assert_eq!(rar_entries[1].size, Some(99));
        assert!(validate_unrar_lt_listing(unrar_sample).is_ok());

        let evil_unrar = "\
        Name: escape
        Type: Symlink
      Target: /etc/passwd
";
        assert!(validate_unrar_lt_listing(evil_unrar).is_err());

        let traversal_unrar = "\
        Name: ../pwn.txt
        Type: File
        Size: 4
";
        assert!(validate_unrar_lt_listing(traversal_unrar).is_err());

        let lsar_evil = "  0: lrwxrwxrwx  0  2026-01-01 00:00  sym\n";
        assert!(validate_lsar_listing(lsar_evil).is_err());
        let lsar_traversal = "  0: -rw-r--r--  4  2026-01-01 00:00  ../evil.txt\n";
        assert!(validate_lsar_listing(lsar_traversal).is_err());
        let lsar_ok = "  0: -rw-r--r--  4  2026-01-01 00:00  ok/file.txt\n";
        assert!(validate_lsar_listing(lsar_ok).is_ok());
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
            let single_arch = create_archive(
                &work,
                std::slice::from_ref(&single_root),
                "proj",
                ArchiveFormat::TarGz,
            )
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
            let multi_arch = create_archive(
                &work,
                &[loose_a.clone(), loose_b.clone()],
                "bundle",
                ArchiveFormat::TarGz,
            )
            .unwrap();
            let auto_multi_dir = dir.join("auto_multi");
            std::fs::create_dir_all(&auto_multi_dir).unwrap();
            let multi_in_auto = auto_multi_dir.join("bundle.tar.gz");
            std::fs::copy(&multi_arch, &multi_in_auto).unwrap();
            let out_multi =
                extract_archive_with_mode(&multi_in_auto, ExtractMode::AutodetectSubfolder)
                    .unwrap();
            assert_eq!(out_multi, auto_multi_dir.join("bundle"));
            assert_eq!(
                std::fs::read_to_string(out_multi.join("a.txt")).unwrap(),
                "alpha"
            );
            assert_eq!(
                std::fs::read_to_string(out_multi.join("b.txt")).unwrap(),
                "beta"
            );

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
            assert_eq!(
                std::fs::read_to_string(here_dir.join("b.txt")).unwrap(),
                "beta"
            );

            // 4. ExtractMode::IntoDir creates target and extracts safely.
            let custom_dest = dir.join("custom_target");
            let out_into =
                extract_archive_with_mode(&here_arch, ExtractMode::IntoDir(custom_dest.clone()))
                    .unwrap();
            assert_eq!(out_into, custom_dest);
            assert_eq!(
                std::fs::read_to_string(custom_dest.join("a.txt")).unwrap(),
                "alpha"
            );
        }

        // 5. Real .7z create + validate + extract round-trip if 7z/7zz/7za is installed.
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
            assert_eq!(
                std::fs::read_to_string(seven_dest.join("a.txt")).unwrap(),
                "alpha"
            );
            assert_eq!(
                std::fs::read_to_string(seven_dest.join("b.txt")).unwrap(),
                "beta"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn create_archive_cleans_partial_dest_and_exec_bit_check() {
        let dir = unique_temp_dir("exec-bit-and-cleanup");
        let non_exec = dir.join("not_exec");
        std::fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(!crate::sys_caps::is_executable_file(&non_exec));

        std::fs::set_permissions(&non_exec, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(crate::sys_caps::is_executable_file(&non_exec));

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

    #[test]
    fn lsar_six_field_parsing_traversal_and_fail_closed_validation() {
        let valid_6col = "\
archive.rar: RAR 5
Idx   Flags      Size  Ratio        Mode       Date  Time  Name
  0: .....       123  45.0%  -rw-r--r-- 2026-01-01 12:34  folder/hello world.txt
  1: D....         0     -   drwxr-xr-x 2026-01-01 12:34  folder/
";
        let entries = parse_lsar_list(valid_6col, 100);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].name, "folder/hello world.txt");
        assert_eq!(entries[0].size, Some(123));
        assert!(!entries[0].is_dir);
        assert_eq!(entries[1].name, "folder/");
        assert!(entries[1].is_dir);
        assert!(validate_lsar_listing(valid_6col).is_ok());

        // Traversal in real 6-column lsar -l output must be caught (never masked by date/time columns!)
        let traversal_6col =
            "  0: .....        12  10.0%  -rw-r--r-- 2026-01-01 12:34  ../evil.txt\n";
        assert!(validate_lsar_listing(traversal_6col).is_err());

        let abs_6col =
            "  0: .....        12  10.0%  -rw-r--r-- 2026-01-01 12:34  /etc/passwd\n";
        assert!(validate_lsar_listing(abs_6col).is_err());

        // Unparseable index row must fail closed.
        let malformed = "  0: weird-unparseable-row-without-date\n";
        assert!(validate_lsar_listing(malformed).is_err());
    }

    #[test]
    fn unrar_exit0_non_rar_and_unconditional_target_and_tar_fail_closed() {
        // Real unrar 7.30 exits 0 with "is not RAR archive" on stdout for non-RAR files.
        let non_rar = "\nUNRAR 7.30 freeware      Copyright (c) 1993-2026 Alexander Roshal\n\nfake.rar is not RAR archive\nNo files\n";
        assert!(validate_unrar_lt_listing(non_rar).is_err());
        assert!(check_unrar_lt_stdout(non_rar).is_err());

        // Unconditional Target: validation even without Type: Symlink or Attributes: l
        let sneaky_target = "\
Archive: sneaky.rar
        Name: sub/link
        Type: File
      Target: ../../etc/passwd
";
        assert!(validate_unrar_lt_listing(sneaky_target).is_err());

        // bsdtar 9-field device node and special modes rejected; unparseable tar/bsdtar lines fail closed.
        let bsdtar_dev = "crw-r--r--  0 0      0       1, 3 Jan  1 15:08 dev/null\n";
        assert!(validate_bsdtar_listing(bsdtar_dev).is_err());
        let bsdtar_garbage = "not a valid bsdtar listing line\n";
        assert!(validate_bsdtar_listing(bsdtar_garbage).is_err());
        let tar_garbage = "short\n";
        assert!(validate_tar_listing(tar_garbage).is_err());
        let tar_fifo = "prw-r--r-- user/group 0 2026-01-01 00:00 pipe_node\n";
        assert!(validate_tar_listing(tar_fifo).is_err());
    }
}
