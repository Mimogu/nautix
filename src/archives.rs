use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::{OsStr, OsString};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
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

fn c_utf8_locale() -> &'static str {
    static LOCALE: OnceLock<&'static str> = OnceLock::new();
    LOCALE.get_or_init(|| {
        #[cfg(unix)]
        {
            let mut cmd = Command::new("locale");
            cmd.arg("-a");
            if let Some(out) = crate::fs_ops::run_command_output_with_timeout(
                &mut cmd,
                std::time::Duration::from_millis(500),
                128 * 1024,
            ) {
                let text = String::from_utf8_lossy(&out);
                for line in text.lines() {
                    let t = line.trim();
                    if t.eq_ignore_ascii_case("C.UTF-8") {
                        return "C.UTF-8";
                    }
                    if t.eq_ignore_ascii_case("C.utf8") {
                        return "C.utf8";
                    }
                }
            }
            if Path::new("/usr/lib/locale/C.utf8").is_dir() {
                return "C.utf8";
            }
            if Path::new("/usr/lib/locale/C.UTF-8").is_dir() {
                return "C.UTF-8";
            }
        }
        "C"
    })
}

fn sync_path_nonfatal(path: &Path) {
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.sync_all();
    }
}

fn shell_quote_os(s: &OsStr) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        let raw = s.as_bytes();
        let mut out = Vec::with_capacity(raw.len() + 2);
        out.push(b'\'');
        for &b in raw {
            if b == b'\'' {
                out.extend_from_slice(b"'\\''");
            } else {
                out.push(b);
            }
        }
        out.push(b'\'');
        OsString::from_vec(out)
    }
    #[cfg(not(unix))]
    {
        s.to_os_string()
    }
}

fn tar_compressor_arg(explicit: Option<&Path>, fallback_name: &str) -> OsString {
    match explicit {
        Some(p) => shell_quote_os(p.as_os_str()),
        None => OsString::from(fallback_name),
    }
}

#[cfg(test)]
fn archive_dest_cli_arg(dest: &Path) -> PathBuf {
    // Pass basename relative to `.current_dir(parent_dir)` so relative `parent_dir` is never double-prefixed.
    safe_cli_path(dest.file_name().map(Path::new).unwrap_or(dest))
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

    let stage_guard = StagingDirGuard::new(create_staging_dir(parent_dir)?);
    let stage_dir_name = stage_guard
        .path()
        .file_name()
        .ok_or_else(|| "Invalid staging directory name".to_owned())?;
    let staged_filename = format!("{clean_base}.{}", format.extension());
    let staged_archive = stage_guard.path().join(&staged_filename);
    let safe_dest = safe_cli_path(&Path::new(stage_dir_name).join(&staged_filename));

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

    let output = output_res?;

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

    sync_path_nonfatal(&staged_archive);
    let dest = move_staged_archive_no_replace(
        &staged_archive,
        parent_dir,
        &clean_base,
        format.extension(),
    )?;
    sync_path_nonfatal(&dest);
    sync_path_nonfatal(parent_dir);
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
        .env("LC_ALL", c_utf8_locale())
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
    cmd.env("LC_ALL", c_utf8_locale()).arg("--force-local");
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
        .env("LC_ALL", c_utf8_locale())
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
        .env("LC_ALL", c_utf8_locale())
        .args(["l", "-slt", "-p-", "--"])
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
        .env("LC_ALL", c_utf8_locale())
        .args(["lt", "-p-", "-@", "--"])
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
        .env("LC_ALL", c_utf8_locale())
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

fn parse_lsar_line(line: &str) -> Option<(&str, Option<&str>, Option<u64>, &str)> {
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
    let posix_mode = if fields.len() == 6 {
        Some(fields[3])
    } else {
        None
    };
    let size = fields[1].parse::<u64>().ok();
    Some((flags, posix_mode, size, name))
}

fn parse_lsar_list(output: &str, limit: usize) -> Vec<ArchiveEntry> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let Some((flags, mode, size, name)) = parse_lsar_line(line) else {
            continue;
        };
        let is_dir = flags.starts_with('d')
            || flags.contains('D')
            || mode.is_some_and(|m| m.starts_with('d'))
            || name.ends_with('/');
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

pub(crate) fn validate_7z_slt_listing(output: &str) -> Result<(), String> {
    let mut in_entries = false;
    let mut block_has_fields = false;
    let mut cur_path: Option<String> = None;
    let mut cur_symlink: Option<String> = None;
    let mut cur_hardlink: Option<String> = None;
    let mut cur_mode_symlink = false;

    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut symlink_map: HashMap<String, String> = HashMap::new();
    let mut symlink_entries: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    let flush = |block_has_fields: &mut bool,
                 cur_path: &mut Option<String>,
                 cur_symlink: &mut Option<String>,
                 cur_hardlink: &mut Option<String>,
                 cur_mode_symlink: &mut bool,
                 symlink_paths: &mut HashSet<String>,
                 symlink_map: &mut HashMap<String, String>,
                 symlink_entries: &mut Vec<(String, Vec<String>, String)>,
                 all_members: &mut Vec<(String, Vec<String>)>|
     -> Result<(), String> {
        if let Some(member) = cur_path.take() {
            let parts = validate_member_path(&member)?;
            let owned_parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
            if let Some(target) = cur_symlink.take() {
                validate_symlink_target(&member, &target)?;
                let key = normalize_symlink_key(&owned_parts);
                symlink_paths.insert(key.clone());
                symlink_map.insert(key, target.clone());
                symlink_entries.push((member.clone(), owned_parts.clone(), target));
            } else if *cur_mode_symlink {
                return Err(format!(
                    "Rejected unverifiable symlink in 7z archive: {member}"
                ));
            }
            if let Some(hl_target) = cur_hardlink.take() {
                let hl_parts: Vec<String> = validate_member_path(&hl_target)?
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                all_members.push((hl_target, hl_parts));
            }
            all_members.push((member, owned_parts));
        } else if *block_has_fields {
            return Err("Rejected malformed 7z member block missing Path".to_owned());
        }
        *block_has_fields = false;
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
                &mut block_has_fields,
                &mut cur_path,
                &mut cur_symlink,
                &mut cur_hardlink,
                &mut cur_mode_symlink,
                &mut symlink_paths,
                &mut symlink_map,
                &mut symlink_entries,
                &mut all_members,
            )?;
            continue;
        }
        let Some((key, val)) = trimmed
            .split_once(" = ")
            .or_else(|| trimmed.strip_suffix(" =").map(|k| (k, "")))
        else {
            return Err(format!("Rejected malformed 7z listing line: {trimmed}"));
        };
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'-' || b == b'_')
        {
            return Err(format!("Rejected malformed 7z listing key: {trimmed}"));
        }
        block_has_fields = true;
        match key {
            "Path" => {
                if cur_path.is_some() {
                    return Err(format!(
                        "Rejected malformed 7z member block with duplicate Path: {trimmed}"
                    ));
                }
                cur_path = Some(val.to_owned());
            }
            "Symbolic Link" => {
                cur_symlink = Some(val.to_owned());
            }
            "Hard Link" => {
                cur_hardlink = Some(val.to_owned());
            }
            "Mode" => {
                if val.starts_with('l') {
                    cur_mode_symlink = true;
                }
            }
            "Attributes"
                if val
                    .split_whitespace()
                    .any(|tok| tok.starts_with('l') || tok.contains('L')) =>
            {
                cur_mode_symlink = true;
            }
            _ => {}
        }
    }
    if !in_entries {
        return Err("Rejected malformed 7z listing missing entry separator".to_owned());
    }
    flush(
        &mut block_has_fields,
        &mut cur_path,
        &mut cur_symlink,
        &mut cur_hardlink,
        &mut cur_mode_symlink,
        &mut symlink_paths,
        &mut symlink_map,
        &mut symlink_entries,
        &mut all_members,
    )?;

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
        validate_symlink_chains(&symlink_entries, &symlink_map)?;
    }
    Ok(())
}

fn validate_7z_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let (mut cmd, bin) = resolve_7z_cmd(caps)?;
    let safe_archive = safe_cli_path(archive_path);
    let output = cmd
        .env("LC_ALL", c_utf8_locale())
        .args(["l", "-slt", "-p-", "--"])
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

pub(crate) fn validate_unrar_lt_listing(output: &str) -> Result<(), String> {
    check_unrar_lt_stdout(output)?;
    let mut cur_name: Option<String> = None;
    let mut cur_type: Option<String> = None;
    let mut cur_target: Option<String> = None;
    let mut cur_mode_symlink = false;

    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut symlink_map: HashMap<String, String> = HashMap::new();
    let mut symlink_entries: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    let flush = |cur_name: &mut Option<String>,
                 cur_type: &mut Option<String>,
                 cur_target: &mut Option<String>,
                 cur_mode_symlink: &mut bool,
                 symlink_paths: &mut HashSet<String>,
                 symlink_map: &mut HashMap<String, String>,
                 symlink_entries: &mut Vec<(String, Vec<String>, String)>,
                 all_members: &mut Vec<(String, Vec<String>)>|
     -> Result<(), String> {
        if let Some(member) = cur_name.take() {
            let parts = validate_member_path(&member)?;
            let owned_parts: Vec<String> = parts.into_iter().map(str::to_owned).collect();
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
                let key = normalize_symlink_key(&owned_parts);
                symlink_paths.insert(key.clone());
                symlink_map.insert(key, target.clone());
                symlink_entries.push((member.clone(), owned_parts.clone(), target));
            } else if is_hard {
                let target = cur_target.take().ok_or_else(|| {
                    format!("Rejected unverifiable hardlink in RAR archive: {member}")
                })?;
                let hl_parts: Vec<String> = validate_member_path(&target)?
                    .into_iter()
                    .map(str::to_owned)
                    .collect();
                all_members.push((target, hl_parts));
            } else if let Some(target) = cur_target.take() {
                validate_symlink_target(&member, &target)?;
                let key = normalize_symlink_key(&owned_parts);
                symlink_paths.insert(key.clone());
                symlink_map.insert(key, target.clone());
                symlink_entries.push((member.clone(), owned_parts.clone(), target));
            }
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
                &mut symlink_map,
                &mut symlink_entries,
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
                &mut symlink_map,
                &mut symlink_entries,
                &mut all_members,
            )?;
            let n = val.trim();
            if n.is_empty() {
                return Err("Rejected malformed unrar listing with empty Name".to_owned());
            }
            cur_name = Some(n.to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Type:") {
            if cur_name.is_none() {
                return Err(format!(
                    "Rejected malformed unrar listing field outside member block: {trimmed}"
                ));
            }
            cur_type = Some(val.trim().to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Target:") {
            if cur_name.is_none() {
                return Err(format!(
                    "Rejected malformed unrar listing field outside member block: {trimmed}"
                ));
            }
            cur_target = Some(val.trim().to_owned());
        } else if let Some(val) = trimmed.strip_prefix("Attributes:") {
            if cur_name.is_none() {
                return Err(format!(
                    "Rejected malformed unrar listing field outside member block: {trimmed}"
                ));
            }
            if val.trim().starts_with('l') {
                cur_mode_symlink = true;
            }
        } else if cur_name.is_some() {
            let Some((key, _)) = trimmed.split_once(':') else {
                return Err(format!(
                    "Rejected malformed unrar listing line inside member block: {trimmed}"
                ));
            };
            let key_t = key.trim();
            if key_t.is_empty()
                || !key_t
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b' ' || b == b'-' || b == b'_')
            {
                return Err(format!(
                    "Rejected malformed unrar listing key inside member block: {trimmed}"
                ));
            }
        }
    }
    flush(
        &mut cur_name,
        &mut cur_type,
        &mut cur_target,
        &mut cur_mode_symlink,
        &mut symlink_paths,
        &mut symlink_map,
        &mut symlink_entries,
        &mut all_members,
    )?;

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
        validate_symlink_chains(&symlink_entries, &symlink_map)?;
    }
    Ok(())
}

fn validate_unrar_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unrar.as_deref(), "unrar")
        .env("LC_ALL", c_utf8_locale())
        .args(["lt", "-p-", "-@", "--"])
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

pub(crate) fn validate_lsar_listing(output: &str) -> Result<(), String> {
    for line in output.lines() {
        if !is_lsar_index_line(line) {
            continue;
        }
        let Some((flags, mode, _, name)) = parse_lsar_line(line) else {
            return Err(format!(
                "Rejected unparseable lsar archive entry: {}",
                line.trim()
            ));
        };
        if flags.starts_with('l')
            || flags.contains('L')
            || mode.is_some_and(|m| m.starts_with('l'))
        {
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
        .env("LC_ALL", c_utf8_locale())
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

fn has_windows_drive_prefix(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':'
}

fn has_ascii_control(s: &str) -> bool {
    s.bytes().any(|b| b < 0x20 || b == 0x7F)
}

pub(crate) fn validate_member_path(member: &str) -> Result<Vec<&str>, String> {
    if member.is_empty() || has_ascii_control(member) {
        return Err("Archive contains empty or control-character member path".to_owned());
    }
    if member.starts_with('/') || member.starts_with('\\') || has_windows_drive_prefix(member) {
        return Err(format!("Rejected unsafe absolute/drive archive path: {member}"));
    }
    let mut parts = Vec::new();
    for seg in member.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg == ".." {
            return Err(format!("Rejected unsafe archive path traversal: {member}"));
        }
        if seg.contains(':') {
            return Err(format!("Rejected unsafe archive path with colon/ADS: {member}"));
        }
        parts.push(seg);
    }
    Ok(parts)
}

pub(crate) fn validate_symlink_target(member: &str, target: &str) -> Result<(), String> {
    let member_parts = validate_member_path(member)?;
    if target.is_empty() || has_ascii_control(target) {
        return Err(format!("Rejected invalid symlink target for {member}"));
    }
    if target.starts_with('/') || target.starts_with('\\') || has_windows_drive_prefix(target) {
        return Err(format!(
            "Rejected absolute/drive symlink in archive: {member} -> {target}"
        ));
    }
    let mut depth = member_parts.len().saturating_sub(1);
    for seg in target.split(['/', '\\']) {
        if seg.is_empty() || seg == "." {
            continue;
        }
        if seg.contains(':') {
            return Err(format!(
                "Rejected unsafe symlink target with colon/ADS: {member} -> {target}"
            ));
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

fn normalize_symlink_key(parts: &[String]) -> String {
    parts.join("/").to_lowercase()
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
        prefix.push_str(&seg.to_lowercase());
        if symlinks.contains(&prefix) {
            return Err(format!(
                "Rejected archive entry traversing symlink directory: {member}"
            ));
        }
    }
    Ok(())
}

fn validate_symlink_chains(
    symlink_entries: &[(String, Vec<String>, String)],
    symlink_map: &HashMap<String, String>,
) -> Result<(), String> {
    const MAX_SYMLINK_HOPS: usize = 16;
    const MAX_RESOLVE_STEPS: usize = 128;

    for (member, parts, target) in symlink_entries {
        let mut cur: Vec<String> = parts
            .iter()
            .take(parts.len().saturating_sub(1))
            .map(|s| s.to_lowercase())
            .collect();
        let mut remaining: VecDeque<String> = target
            .split(['/', '\\'])
            .filter(|seg| !seg.is_empty() && *seg != ".")
            .map(str::to_owned)
            .collect();
        let mut hops = 0usize;
        let mut steps = 0usize;

        while let Some(seg) = remaining.pop_front() {
            steps += 1;
            if steps > MAX_RESOLVE_STEPS {
                return Err(format!(
                    "Rejected excessive symlink chain in archive: {member} -> {target}"
                ));
            }
            if seg == ".." {
                if cur.is_empty() {
                    return Err(format!(
                        "Rejected escaping symlink chain in archive: {member} -> {target}"
                    ));
                }
                cur.pop();
                continue;
            }
            if seg.contains(':') {
                return Err(format!(
                    "Rejected unsafe symlink chain with colon/ADS: {member} -> {target}"
                ));
            }
            cur.push(seg.to_lowercase());
            let key = cur.join("/");
            if let Some(next_target) = symlink_map.get(&key) {
                hops += 1;
                if hops > MAX_SYMLINK_HOPS {
                    return Err(format!(
                        "Rejected symlink loop or excessive chain in archive: {member} -> {target}"
                    ));
                }
                cur.pop();
                for next_seg in next_target
                    .split(['/', '\\'])
                    .filter(|s| !s.is_empty() && *s != ".")
                    .rev()
                {
                    remaining.push_front(next_seg.to_owned());
                }
            }
        }
    }
    Ok(())
}

fn validate_tar_like_entries<'a, I>(entries: I) -> Result<(), String>
where
    I: Iterator<Item = (&'a str, &'a str)>,
{
    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut symlink_map: HashMap<String, String> = HashMap::new();
    let mut symlink_entries: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    for (mode, payload) in entries {
        if mode.starts_with('b') || mode.starts_with('c') || mode.starts_with('p') {
            return Err(format!(
                "Rejected unsafe special file (device/FIFO) in archive: {payload}"
            ));
        }
        if mode.starts_with('l') {
            if payload.matches(" -> ").count() != 1 {
                return Err(format!(
                    "Rejected ambiguous or malformed symlink entry in archive: {payload}"
                ));
            }
            let Some((link_name, target)) = payload.split_once(" -> ") else {
                return Err(format!(
                    "Rejected malformed symlink entry in archive: {payload}"
                ));
            };
            validate_symlink_target(link_name, target)?;
            let owned_parts: Vec<String> = validate_member_path(link_name)?
                .into_iter()
                .map(str::to_owned)
                .collect();
            let key = normalize_symlink_key(&owned_parts);
            symlink_paths.insert(key.clone());
            symlink_map.insert(key, target.to_owned());
            symlink_entries.push((link_name.to_owned(), owned_parts.clone(), target.to_owned()));
            all_members.push((link_name.to_owned(), owned_parts));
        } else if mode.starts_with('h') {
            if payload.matches(" link to ").count() != 1 {
                return Err(format!(
                    "Rejected ambiguous or malformed hardlink entry in archive: {payload}"
                ));
            }
            let Some((link_name, target)) = payload.split_once(" link to ") else {
                return Err(format!(
                    "Rejected malformed hardlink entry in archive: {payload}"
                ));
            };
            let owned_parts: Vec<String> = validate_member_path(link_name)?
                .into_iter()
                .map(str::to_owned)
                .collect();
            let target_parts: Vec<String> = validate_member_path(target)?
                .into_iter()
                .map(str::to_owned)
                .collect();
            all_members.push((link_name.to_owned(), owned_parts));
            all_members.push((target.to_owned(), target_parts));
        } else {
            let owned_parts: Vec<String> = validate_member_path(payload)?
                .into_iter()
                .map(str::to_owned)
                .collect();
            all_members.push((payload.to_owned(), owned_parts));
        }
    }

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
        validate_symlink_chains(&symlink_entries, &symlink_map)?;
    }
    Ok(())
}

pub(crate) fn validate_tar_listing(output: &str) -> Result<(), String> {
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

pub(crate) fn validate_bsdtar_listing(output: &str) -> Result<(), String> {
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
    cmd.env("LC_ALL", c_utf8_locale()).arg("--force-local");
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
        .env("LC_ALL", c_utf8_locale())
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

fn is_zipinfo_summary_line(trimmed: &str) -> bool {
    let Some((files_part, rest)) = trimmed
        .split_once(" files, ")
        .or_else(|| trimmed.split_once(" file, "))
    else {
        return false;
    };
    if files_part.is_empty() || !files_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some((uncomp_part, rest)) = rest.split_once(" bytes uncompressed, ") else {
        return false;
    };
    if uncomp_part.is_empty() || !uncomp_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let Some((comp_part, _)) = rest.split_once(" bytes compressed:") else {
        return false;
    };
    !comp_part.is_empty() && comp_part.bytes().all(|b| b.is_ascii_digit())
}

fn parse_zipinfo_entries(output: &str) -> Result<Vec<(&str, &str)>, String> {
    let mut entries = Vec::new();
    for line in output.lines() {
        let trimmed = line.trim_end();
        if trimmed.is_empty()
            || trimmed.starts_with("Archive:")
            || trimmed.starts_with("Zip file size:")
            || is_zipinfo_summary_line(trimmed)
            || trimmed == "Empty zipfile."
            || trimmed == "Empty zipfile"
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
            return Err(format!(
                "Rejected unparseable zipinfo archive listing entry: {trimmed}"
            ));
        }
        let name = cursor.trim_start();
        if name.is_empty() {
            return Err(format!(
                "Rejected unparseable zipinfo archive listing entry: {trimmed}"
            ));
        }
        entries.push((fields[0], name));
    }
    Ok(entries)
}

fn check_no_duplicate_zip_members(parsed: &[(&str, &str)]) -> Result<(), String> {
    let mut seen: HashSet<String> = HashSet::with_capacity(parsed.len());
    for &(_, name) in parsed {
        let parts: Vec<String> = validate_member_path(name)?
            .into_iter()
            .map(str::to_owned)
            .collect();
        let key = normalize_symlink_key(&parts);
        if !seen.insert(key) {
            return Err(format!("Rejected duplicate member in zip archive: {name}"));
        }
    }
    Ok(())
}

fn validate_zip_members(archive_path: &Path, caps: &ArchiveCaps) -> Result<(), String> {
    let safe_archive = safe_cli_path(archive_path);
    let output = resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
        .env("LC_ALL", c_utf8_locale())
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
    let parsed = parse_zipinfo_entries(&stdout)?;
    check_no_duplicate_zip_members(&parsed)?;
    let mut symlink_paths: HashSet<String> = HashSet::new();
    let mut symlink_map: HashMap<String, String> = HashMap::new();
    let mut symlink_entries: Vec<(String, Vec<String>, String)> = Vec::new();
    let mut all_members: Vec<(String, Vec<String>)> = Vec::new();

    for (mode, name) in parsed {
        let owned_parts: Vec<String> = validate_member_path(name)?
            .into_iter()
            .map(str::to_owned)
            .collect();
        if mode.starts_with('l') {
            let escaped_name = escape_unzip_glob(name);
            let target_out = resolve_tool_cmd(caps.unzip.as_deref(), "unzip")
                .env("LC_ALL", c_utf8_locale())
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
            let clean_target = target.trim_end_matches('\0');
            validate_symlink_target(name, clean_target)?;
            let key = normalize_symlink_key(&owned_parts);
            symlink_paths.insert(key.clone());
            symlink_map.insert(key, clean_target.to_owned());
            symlink_entries.push((name.to_owned(), owned_parts.clone(), clean_target.to_owned()));
        }
        all_members.push((name.to_owned(), owned_parts));
    }

    if !symlink_paths.is_empty() {
        for (member, parts) in &all_members {
            let refs: Vec<&str> = parts.iter().map(String::as_str).collect();
            check_no_symlink_parent(member, &refs, &symlink_paths)?;
        }
        validate_symlink_chains(&symlink_entries, &symlink_map)?;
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
            .args(["-q", "-n", "-d"])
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
            cmd.args(["x", "-y", "-p-"])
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
            let abs_archive = crate::fs_ops::strip_windows_verbatim_path(
                std::fs::canonicalize(archive).unwrap_or_else(|_| archive.to_path_buf()),
            );
            let safe_abs = safe_cli_path(&abs_archive);
            resolve_tool_cmd(caps.unrar.as_deref(), "unrar")
                .current_dir(target_dir)
                .args(["x", "-y", "-p-", "-o+", "-@", "--"])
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

struct StagingDirGuard(Option<PathBuf>);

impl StagingDirGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }

    fn path(&self) -> &Path {
        self.0.as_deref().unwrap_or_else(|| Path::new(""))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingDirGuard {
    fn drop(&mut self) {
        if let Some(dir) = self.0.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn random_staging_token() -> u64 {
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};

    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    hasher.write_u64(EXTRACT_STAGE_SEQ.fetch_add(1, Ordering::Relaxed));
    if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
        hasher.write_u128(dur.as_nanos());
    }
    hasher.finish()
}

fn move_staged_archive_no_replace(
    staged_archive: &Path,
    parent_dir: &Path,
    clean_base: &str,
    ext: &str,
) -> Result<PathBuf, String> {
    for _ in 0..64 {
        let dest = unique_archive_path(parent_dir, clean_base, ext);
        match crate::fs_ops::rename_no_replace(staged_archive, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to finalize archive: {e}")),
        }
    }
    for _ in 0..32 {
        let token = random_staging_token();
        let dest = parent_dir.join(format!("{clean_base}-{token:016x}.{ext}"));
        match crate::fs_ops::rename_no_replace(staged_archive, &dest) {
            Ok(()) => return Ok(dest),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Failed to finalize archive: {e}")),
        }
    }
    Err("Failed to finalize archive: could not allocate unique filename".to_owned())
}

fn create_staging_dir(base_dir: &Path) -> Result<PathBuf, String> {
    std::fs::create_dir_all(base_dir).map_err(|e| {
        format!(
            "Cannot create destination directory {}: {e}",
            base_dir.display()
        )
    })?;
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut b = std::fs::DirBuilder::new();
        b.mode(0o700);
        b
    };
    #[cfg(not(unix))]
    let builder = std::fs::DirBuilder::new();
    for _ in 0..64 {
        let token = random_staging_token();
        let cand = base_dir.join(format!(
            ".nautix-stage-{}-{token:016x}",
            std::process::id()
        ));
        match builder.create(&cand) {
            Ok(()) => return Ok(cand),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("Cannot create extraction staging dir: {e}")),
        }
    }
    Err("Could not allocate extraction staging directory".to_owned())
}

fn open_archive_for_snapshot(archive: &Path) -> Result<std::fs::File, String> {
    let sym_meta = std::fs::symlink_metadata(archive)
        .map_err(|e| format!("Cannot inspect archive {}: {e}", archive.display()))?;
    if sym_meta.file_type().is_symlink() {
        return Err(format!(
            "Refusing to extract symlinked archive: {}",
            archive.display()
        ));
    }
    if !sym_meta.is_file() {
        return Err(format!(
            "Archive is not a regular file: {}",
            archive.display()
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let file = opts
        .open(archive)
        .map_err(|e| format!("Cannot open archive {}: {e}", archive.display()))?;
    let meta = file
        .metadata()
        .map_err(|e| format!("Cannot inspect opened archive {}: {e}", archive.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "Archive is not a regular file: {}",
            archive.display()
        ));
    }
    Ok(file)
}

fn snapshot_archive_into_staging(
    archive: &Path,
    fname: &str,
    stage_parent: &Path,
) -> Result<(StagingDirGuard, PathBuf), String> {
    use std::io::Write;

    let mut src_file = open_archive_for_snapshot(archive)?;
    let snapshot_dir = StagingDirGuard::new(create_staging_dir(stage_parent)?);
    let snapshot_path = snapshot_dir.path().join(fname);

    let mut dst_opts = std::fs::OpenOptions::new();
    dst_opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        dst_opts.mode(0o600);
    }
    let mut dst_file = dst_opts
        .open(&snapshot_path)
        .map_err(|e| format!("Cannot create archive snapshot: {e}"))?;
    std::io::copy(&mut src_file, &mut dst_file)
        .map_err(|e| format!("Cannot snapshot archive bytes: {e}"))?;
    dst_file
        .flush()
        .map_err(|e| format!("Cannot flush archive snapshot: {e}"))?;
    drop(dst_file);
    Ok((snapshot_dir, snapshot_path))
}

fn is_archive_metadata_junk(name: &str) -> bool {
    name == "__MACOSX" || name == ".DS_Store" || name.eq_ignore_ascii_case("Thumbs.db")
}

fn unique_destination_os(target_dir: &Path, file_name: &OsStr) -> PathBuf {
    if let Some(s) = file_name.to_str() {
        return crate::fs_ops::unique_destination(target_dir, s);
    }
    let candidate = target_dir.join(file_name);
    if std::fs::symlink_metadata(&candidate).is_err() {
        return candidate;
    }
    for n in 1u32..10_000 {
        let mut next_name = file_name.to_os_string();
        if n == 1 {
            next_name.push(" (copy)");
        } else {
            next_name.push(format!(" (copy {n})"));
        }
        let next = target_dir.join(&next_name);
        if std::fs::symlink_metadata(&next).is_err() {
            return next;
        }
    }
    let mut fallback = file_name.to_os_string();
    fallback.push(".copy");
    target_dir.join(fallback)
}

fn move_staged_entries_into(staging: &Path, dest_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let mut moved = Vec::new();
    let entries: Vec<_> = std::fs::read_dir(staging)
        .map_err(|e| format!("Cannot read staging dir: {e}"))?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| format!("Cannot read staging entry: {e}"))?;

    for entry in entries {
        let src = entry.path();
        let name_os = entry.file_name();
        let dst = unique_destination_os(dest_dir, &name_os);
        crate::fs_ops::move_item(&src, &dst).map_err(|e| {
            format!(
                "Failed moving extracted entry {}: {e}",
                name_os.to_string_lossy()
            )
        })?;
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

    let stage_parent = match &mode {
        ExtractMode::IntoDir(dest) => dest.as_path(),
        ExtractMode::Here | ExtractMode::AutodetectSubfolder => parent,
    };

    // Snapshot the opened archive bytes into a private 0700 staging dir once so both
    // validation and extraction operate on the exact same immutable bytes (no TOCTOU swap).
    let (_snapshot_guard, snapshot_path) =
        snapshot_archive_into_staging(archive, &fname, stage_parent)?;
    validate_with_backend(&snapshot_path, backend, caps)?;

    let mut staging_guard = StagingDirGuard::new(create_staging_dir(stage_parent)?);
    let staging = staging_guard.path().to_path_buf();

    run_extract_to_dir(&snapshot_path, &staging, backend, caps)?;

    match mode {
        ExtractMode::Here => {
            move_staged_entries_into(&staging, parent)?;
            drop(staging_guard);
            sync_path_nonfatal(parent);
            Ok(parent.to_path_buf())
        }
        ExtractMode::IntoDir(dest) => {
            move_staged_entries_into(&staging, &dest)?;
            drop(staging_guard);
            sync_path_nonfatal(&dest);
            Ok(dest)
        }
        ExtractMode::AutodetectSubfolder => {
            let top_entries: Vec<_> = std::fs::read_dir(&staging)
                .map_err(|e| format!("Cannot inspect extracted contents: {e}"))?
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
                let name_os = only.file_name();
                let dst = unique_destination_os(parent, &name_os);
                crate::fs_ops::move_item(&only.path(), &dst).map_err(|e| {
                    format!(
                        "Failed moving extracted entry {}: {e}",
                        name_os.to_string_lossy()
                    )
                })?;
                drop(staging_guard);
                sync_path_nonfatal(parent);
                Ok(dst)
            } else {
                let (stem, _) = crate::fs_ops::split_stem_and_ext(&fname);
                let target_dir = crate::fs_ops::unique_destination(parent, stem);
                crate::fs_ops::rename_no_replace(&staging, &target_dir)
                    .map_err(|err| format!("Failed finalizing extraction folder: {err}"))?;
                staging_guard.disarm();
                sync_path_nonfatal(&target_dir);
                sync_path_nonfatal(parent);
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

    #[test]
    fn rejects_windows_drives_ads_zipinfo_bypass_multihop_chains_and_ambiguous_links() {
        // Windows drive prefixes & NTFS ADS rejected on all platforms with specific diagnostic.
        for bad in [
            r"C:\Windows\System32\evil.dll",
            "C:/evil.txt",
            "c:relative.txt",
        ] {
            let err = validate_member_path(bad).unwrap_err();
            assert!(
                err.contains("absolute/drive"),
                "expected drive-prefix rejection for {bad}, got: {err}"
            );
            let sym_err = validate_symlink_target("ok/link", bad).unwrap_err();
            assert!(
                sym_err.contains("absolute/drive"),
                "expected drive-prefix symlink rejection for {bad}, got: {sym_err}"
            );
        }
        for bad in ["dir/file.txt:Zone.Identifier", "stream:hidden"] {
            assert!(validate_member_path(bad).is_err(), "must reject {bad}");
            assert!(
                validate_symlink_target("ok/link", bad).is_err(),
                "must reject symlink target {bad}"
            );
        }

        // Empty and `.` segments are stripped cleanly from member paths and cannot mask escapes.
        assert_eq!(
            validate_member_path("./a//./b/").unwrap(),
            vec!["a", "b"]
        );
        assert!(validate_symlink_target("link", "a/b/../ok.txt").is_ok());
        assert!(validate_symlink_target("sub/link", "././../../escape").is_err());
        assert!(validate_symlink_target("sub/link", "a//../../../escape").is_err());
        assert!(validate_symlink_target("link", "a/../../esc.txt").is_err());

        // zipinfo summary bypass & <8 fields fail-closed.
        let spoof_zip = "\
Archive:  test.zip
Zip file size: 123 bytes, number of entries: 1
-rw-r--r--  3.0 unx        5 tx defN 26-Jan-01 00:00 ../evil bytes uncompressed, fake
1 file, 5 bytes uncompressed, 7 bytes compressed:  0.0%
";
        let entries = parse_zipinfo_entries(spoof_zip).expect("spoofed filename must NOT be skipped");
        assert_eq!(entries.len(), 1);
        assert!(validate_member_path(entries[0].1).is_err());
        assert!(parse_zipinfo_entries("unparseable short line\n").is_err());

        // Multi-hop symlink chain escape.
        let multihop_tar = "\
lrwxrwxrwx u/g 0 2026-01-01 00:00 a/sym1 -> ..
lrwxrwxrwx u/g 0 2026-01-01 00:00 x/y/sym2 -> ../../a/sym1/..
";
        assert!(validate_tar_listing(multihop_tar).is_err());

        // Case-insensitive symlink_paths matching & hardlink target symlink-parent check.
        let ci_tar = "\
lrwxrwxrwx u/g 0 2026-01-01 00:00 Sub/Sym -> ..
hrw-r--r-- u/g 0 2026-01-01 00:00 ok.txt link to sub/sym/secret
";
        assert!(validate_tar_listing(ci_tar).is_err());

        // Ambiguous symlink / hardlink delimiters rejected.
        let amb_sym = "lrwxrwxrwx u/g 0 2026-01-01 00:00 a -> b -> /etc/passwd\n";
        assert!(validate_tar_listing(amb_sym).is_err());
        let amb_hl = "hrw-r--r-- u/g 0 2026-01-01 00:00 a link to b link to c\n";
        assert!(validate_tar_listing(amb_hl).is_err());

        // 7z uppercase 'L' in Attributes rejected when Target missing.
        let sevenz_cap_l = "----------\nPath = link\nAttributes = AL\n";
        assert!(validate_7z_slt_listing(sevenz_cap_l).is_err());

        // lsar 6-column POSIX mode starting with 'l' rejected even if flags column lacks 'l'/'L'.
        let lsar_mode_l = "  0: .....        0     -   lrwxrwxrwx 2026-01-01 12:34  sneaky_sym\n";
        assert!(validate_lsar_listing(lsar_mode_l).is_err());

        // tar -I compressor path shell-quoting.
        assert_eq!(
            tar_compressor_arg(Some(Path::new("/opt/my tool's/zstd")), "zstd"),
            OsString::from("'/opt/my tool'\\''s/zstd'")
        );

        // Relative parent_dir dest arg uses basename (no double-prefix) and protects leading '-'.
        assert_eq!(
            archive_dest_cli_arg(Path::new("rel/sub/pack.tar")),
            PathBuf::from("pack.tar")
        );
        assert_eq!(
            archive_dest_cli_arg(Path::new("rel/sub/-weird.tar")),
            PathBuf::from("./-weird.tar")
        );

        // Non-UTF-8 OsStr collision handling.
        let dir = unique_temp_dir("osstr-dest");
        let raw_name = OsStr::from_bytes(b"bad\xffname");
        std::fs::write(dir.join(raw_name), b"1").unwrap();
        let next = unique_destination_os(&dir, raw_name);
        assert_ne!(next, dir.join(raw_name));
        assert!(next.file_name().unwrap().as_bytes().starts_with(b"bad\xffname"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn issue3_hardening_toctou_snapshot_two_link_chain_control_chars_dups_and_private_staging() {
        // 1. Exact 2-link chain `d/a -> ..` and `d/b -> a/../../outside` must be rejected.
        let two_link_tar = "\
lrwxrwxrwx u/g 0 2026-01-01 00:00 d/a -> ..
lrwxrwxrwx u/g 0 2026-01-01 00:00 d/b -> a/../../outside
";
        assert!(
            validate_tar_listing(two_link_tar).is_err(),
            "2-link escaping chain d/a -> .. and d/b -> a/../../outside must be rejected"
        );

        // 2. ASCII control characters rejected in member paths and symlink targets.
        for bad in ["foo\nbar", "foo\rbar", "foo\0bar", "foo\x07bar", "foo\x7fbar"] {
            assert!(
                validate_member_path(bad).is_err(),
                "control char member must be rejected: {bad:?}"
            );
            assert!(
                validate_symlink_target("ok/link", bad).is_err(),
                "control char symlink target must be rejected: {bad:?}"
            );
        }

        // 3. Duplicate zip members rejected.
        let dup_zip = "\
Archive:  dup.zip
Zip file size: 123 bytes, number of entries: 2
-rw-r--r--  3.0 unx        5 tx defN 26-Jan-01 00:00 same.txt
-rw-r--r--  3.0 unx        5 tx defN 26-Jan-01 00:00 same.txt
2 files, 10 bytes uncompressed, 14 bytes compressed:  0.0%
";
        let parsed_dup = parse_zipinfo_entries(dup_zip).unwrap();
        assert!(
            check_no_duplicate_zip_members(&parsed_dup).is_err(),
            "duplicate zip members must be rejected"
        );

        // 4. Malformed 7z and unrar listings fail closed instead of silently skipping.
        let malformed_7z = "----------\nPath = ok.txt\nunexpected garbage line without equals\n";
        assert!(validate_7z_slt_listing(malformed_7z).is_err());
        let missing_path_7z = "----------\nSize = 10\nFolder = -\n";
        assert!(validate_7z_slt_listing(missing_path_7z).is_err());
        let no_sep_7z = "Path = ok.txt\nSize = 10\n";
        assert!(validate_7z_slt_listing(no_sep_7z).is_err());

        let malformed_unrar = "Archive: a.rar\nName: ok.txt\ngarbage line without colon\n";
        assert!(validate_unrar_lt_listing(malformed_unrar).is_err());
        let empty_name_unrar = "Archive: a.rar\nName:   \nType: File\n";
        assert!(validate_unrar_lt_listing(empty_name_unrar).is_err());
        let orphan_target_unrar = "Archive: a.rar\nTarget: /etc/passwd\n";
        assert!(validate_unrar_lt_listing(orphan_target_unrar).is_err());

        // 5. Private 0700 staging dir & symlinked archive rejection + TOCTOU snapshot isolation.
        let dir = unique_temp_dir("issue3-hardening");
        let stage = create_staging_dir(&dir).expect("create_staging_dir failed");
        let stage_mode = std::fs::symlink_metadata(&stage).unwrap().permissions().mode() & 0o777;
        assert_eq!(stage_mode, 0o700, "staging dir must be private 0700");
        let _ = std::fs::remove_dir_all(&stage);

        let real_payload = dir.join("hello.txt");
        std::fs::write(&real_payload, b"hello").unwrap();

        if ArchiveFormat::Tar.is_available() {
            // Pre-existing file at target archive path must NEVER be overwritten.
            let preexisting = dir.join("pack.tar");
            std::fs::write(&preexisting, b"DO NOT OVERWRITE").unwrap();
            let created = create_archive(&dir, std::slice::from_ref(&real_payload), "pack", ArchiveFormat::Tar)
                .expect("create_archive should pick non-colliding name");
            assert_ne!(created, preexisting);
            assert_eq!(std::fs::read(&preexisting).unwrap(), b"DO NOT OVERWRITE");

            // Symlink pointing to archive is rejected (O_NOFOLLOW / symlink_metadata).
            let sym_archive = dir.join("link_pack.tar");
            std::os::unix::fs::symlink(&created, &sym_archive).unwrap();
            let sym_res = extract_archive_with_mode(&sym_archive, ExtractMode::AutodetectSubfolder);
            assert!(sym_res.is_err(), "symlinked archive must be rejected");

            // Snapshot captures immutable bytes independent of subsequent on-disk replacement.
            let (_guard, snap) = snapshot_archive_into_staging(&created, "pack.tar", &dir).unwrap();
            let orig_bytes = std::fs::read(&created).unwrap();
            std::fs::write(&created, b"TAMPERED AFTER SNAPSHOT").unwrap();
            assert_eq!(
                std::fs::read(&snap).unwrap(),
                orig_bytes,
                "snapshot must retain original bytes after on-disk swap"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn symlink_chain_boundaries_and_dot_empty_filtering() {
        let mk_chain = |len: usize| {
            let mut entries = Vec::with_capacity(len + 1);
            let mut map = HashMap::new();
            for i in 0..len {
                let member = format!("d/s{i}");
                let target = format!("s{}", i + 1);
                let parts = vec!["d".to_owned(), format!("s{i}")];
                map.insert(format!("d/s{i}"), target.clone());
                entries.push((member, parts, target));
            }
            let last_member = format!("d/s{len}");
            let last_parts = vec!["d".to_owned(), format!("s{len}")];
            let last_target = "real_file".to_owned();
            map.insert(format!("d/s{len}"), last_target.clone());
            entries.push((last_member, last_parts, last_target));
            (entries, map)
        };

        // `mk_chain(16)`: s0 targets s1 -> ... -> s16 -> real_file triggers exactly 16 lookups (MAX_SYMLINK_HOPS = 16).
        let (ok_entries, ok_map) = mk_chain(16);
        assert!(
            validate_symlink_chains(&ok_entries, &ok_map).is_ok(),
            "exactly 16 symlink hops must succeed"
        );
        // 17 hops must fail (exceeds MAX_SYMLINK_HOPS = 16).
        let (too_many_entries, too_many_map) = mk_chain(17);
        assert!(
            validate_symlink_chains(&too_many_entries, &too_many_map).is_err(),
            "17 symlink hops must fail"
        );

        // Exact 128 resolve steps must succeed; 129 resolve steps must fail.
        let ok_target = (0..128).map(|i| format!("a{i}")).collect::<Vec<_>>().join("/");
        let ok_step_entry = vec![(
            "d/long".to_owned(),
            vec!["d".to_owned(), "long".to_owned()],
            ok_target.clone(),
        )];
        assert!(
            validate_symlink_chains(&ok_step_entry, &HashMap::new()).is_ok(),
            "exactly 128 resolve steps must succeed"
        );
        let over_target = format!("{ok_target}/extra");
        let over_step_entry = vec![(
            "d/long".to_owned(),
            vec!["d".to_owned(), "long".to_owned()],
            over_target,
        )];
        assert!(
            validate_symlink_chains(&over_step_entry, &HashMap::new()).is_err(),
            "129 resolve steps must fail"
        );

        // Dot and empty segments in BOTH initial target and expanded symlink target must be filtered
        // so they cannot inflate path depth and mask a `..` escape.
        for bad_target in ["./../../outside", "sub//../../../outside"] {
            let direct = vec![(
                "d/a".to_owned(),
                vec!["d".to_owned(), "a".to_owned()],
                bad_target.to_owned(),
            )];
            assert!(
                validate_symlink_chains(&direct, &HashMap::new()).is_err(),
                "direct target {bad_target:?} must fail"
            );

            let mut map = HashMap::new();
            map.insert("d/a".to_owned(), bad_target.to_owned());
            let chained = vec![(
                "d/b".to_owned(),
                vec!["d".to_owned(), "b".to_owned()],
                "a".to_owned(),
            )];
            assert!(
                validate_symlink_chains(&chained, &map).is_err(),
                "chained target {bad_target:?} must fail"
            );
        }

        // Colon/ADS inside expanded chain target must also be rejected.
        let mut ads_map = HashMap::new();
        ads_map.insert("d/a".to_owned(), "foo:stream".to_owned());
        let ads_chain = vec![(
            "d/b".to_owned(),
            vec!["d".to_owned(), "b".to_owned()],
            "a".to_owned(),
        )];
        assert!(validate_symlink_chains(&ads_chain, &ads_map).is_err());
    }
}
