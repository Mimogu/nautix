//! Dolphin Metadata Engine:
//! 1. Linux xattr ratings (`user.baloo.rating`, 0..=10) and comments (`user.xdg.comment`)
//!    with automatic transparent INI sidecar fallback (`metadata.ini`) on filesystems without xattrs.
//! 2. Per-folder color store (`folder_colors.ini`) with Material-harmonious presets.
//! 3. Pure-Rust JPEG (`APP1 Exif\0\0`) & TIFF EXIF parser (zero new crates, hardened against
//!    truncated/malformed/cyclic IFD offsets).
//! 4. FreeDesktop `recently-used.xbel` reader (`load_recent_files`).

use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io::{self, Read};
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use chrono::{DateTime, FixedOffset};
use eframe::egui;

use crate::fs_ops;

pub const XATTR_RATING: &str = "user.baloo.rating";
pub const XATTR_COMMENT: &str = "user.xdg.comment";

/// Converts a 0..=5 whole-star rating to the KDE Baloo 0..=10 integer scale.
pub fn stars_to_baloo(stars: u8) -> u8 {
    stars.min(5) * 2
}

/// Converts a KDE Baloo 0..=10 rating into whole stars (0..=5), rounding half-stars up.
pub fn baloo_to_stars(rating: u8) -> u8 {
    rating.min(10).div_ceil(2)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FileMetaSidecar {
    pub rating: u8,
    pub comment: String,
}

/// Manages file ratings (`0..=10` Baloo scale) and free-text comments (`user.xdg.comment`)
/// using Linux extended attributes when supported, transparently falling back to an INI sidecar
/// (`metadata.ini`) on filesystems that lack xattr support (FAT/exFAT/NTFS/GVFS).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MetadataStore {
    sidecar: HashMap<PathBuf, FileMetaSidecar>,
    /// Populated when an existing metadata file could not be loaded (unreadable / invalid UTF-8)
    /// so subsequent `save_to` calls to the same path refuse to silently wipe the file.
    load_error: Option<(PathBuf, String)>,
}

impl MetadataStore {
    pub fn default_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|d| d.join("metadata.ini"))
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_ref().map(|(_, msg)| msg.as_str())
    }

    pub fn try_load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!(
                    "Failed to read metadata file {}: {e}",
                    path.display()
                ));
            }
        };
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            format!(
                "Metadata file {} contains invalid UTF-8: {e}",
                path.display()
            )
        })?;
        Ok(parse_metadata_ini(content))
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

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        if let Some((ref failed_path, ref reason)) = self.load_error
            && failed_path == path
        {
            return Err(format!(
                "Refusing to overwrite {}: previous load failed ({reason})",
                path.display()
            ));
        }
        let mut out = String::from("# nautix metadata sidecar (ratings & comments fallback)\n\n");
        let mut entries: Vec<(&PathBuf, &FileMetaSidecar)> = self.sidecar.iter().collect();
        entries.sort_by_key(|(a, _)| *a);

        for (idx, (p, meta)) in entries.into_iter().enumerate() {
            if meta.rating == 0 && meta.comment.is_empty() {
                continue;
            }
            out.push_str(&format!("[entry-{}]\n", idx + 1));
            out.push_str("path=");
            out.push_str(&escape_path_ini_lossless(p));
            out.push('\n');
            if meta.rating > 0 {
                out.push_str(&format!("rating={}\n", meta.rating.min(10)));
            }
            if !meta.comment.is_empty() {
                out.push_str("comment=");
                out.push_str(&escape_ini_lossless(&meta.comment));
                out.push('\n');
            }
            out.push('\n');
        }

        fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write metadata file {}: {e}", path.display()))
    }

    /// Reads the rating (`0..=10`) for `path`: checks `user.baloo.rating` xattr first on local
    /// paths, falling back to the INI sidecar.
    pub fn get_rating(&self, path: &Path) -> u8 {
        if !fs_ops::is_gvfs_path(path)
            && let Ok(Some(bytes)) = read_xattr(path, XATTR_RATING)
            && let Ok(s) = std::str::from_utf8(&bytes)
            && let Ok(v) = s.trim().parse::<u8>()
        {
            return v.min(10);
        }
        self.sidecar.get(path).map(|m| m.rating.min(10)).unwrap_or(0)
    }

    /// Writes a rating (`0..=10`, where `0` clears the rating) to xattrs when supported,
    /// transparently falling back to the in-memory sidecar (call `save_to` to persist).
    /// Returns `Ok(used_sidecar)` where `true` means the sidecar was updated and should be saved.
    pub fn set_rating(&mut self, path: &Path, rating: u8) -> Result<bool, String> {
        let clamped = rating.min(10);
        if !fs_ops::is_gvfs_path(path) {
            let xattr_res = if clamped == 0 {
                remove_xattr(path, XATTR_RATING)
            } else {
                write_xattr(path, XATTR_RATING, clamped.to_string().as_bytes())
            };
            match xattr_res {
                Ok(()) => {
                    let changed = self.clear_sidecar_rating(path);
                    return Ok(changed);
                }
                Err(e) if is_xattr_unsupported(&e) => {
                    // Transparent fallback to INI sidecar
                }
                Err(e) => {
                    return Err(format!(
                        "Failed to set rating xattr on {}: {e}",
                        path.display()
                    ));
                }
            }
        }

        self.set_sidecar_rating(path, clamped);
        Ok(true)
    }

    /// Reads the comment (`user.xdg.comment`) for `path`, falling back to the INI sidecar.
    pub fn get_comment(&self, path: &Path) -> String {
        if !fs_ops::is_gvfs_path(path)
            && let Ok(Some(bytes)) = read_xattr(path, XATTR_COMMENT)
        {
            return String::from_utf8_lossy(&bytes).into_owned();
        }
        self.sidecar
            .get(path)
            .map(|m| m.comment.clone())
            .unwrap_or_default()
    }

    /// Writes a comment (`""` clears it) to `user.xdg.comment`, transparently falling back to
    /// the INI sidecar when xattrs are unsupported.
    /// Returns `Ok(used_sidecar)` where `true` means the sidecar was modified.
    pub fn set_comment(&mut self, path: &Path, comment: &str) -> Result<bool, String> {
        let clean = comment.trim_end_matches('\0');
        if !fs_ops::is_gvfs_path(path) {
            let xattr_res = if clean.is_empty() {
                remove_xattr(path, XATTR_COMMENT)
            } else {
                write_xattr(path, XATTR_COMMENT, clean.as_bytes())
            };
            match xattr_res {
                Ok(()) => {
                    let changed = self.clear_sidecar_comment(path);
                    return Ok(changed);
                }
                Err(e) if is_xattr_unsupported(&e) => {}
                Err(e) => {
                    return Err(format!(
                        "Failed to set comment xattr on {}: {e}",
                        path.display()
                    ));
                }
            }
        }

        self.set_sidecar_comment(path, clean);
        Ok(true)
    }

    /// Forces storing rating in sidecar directly (useful for tests or explicit sidecar writes).
    pub fn set_sidecar_rating(&mut self, path: &Path, rating: u8) {
        let clamped = rating.min(10);
        if clamped == 0 {
            self.clear_sidecar_rating(path);
        } else {
            self.sidecar
                .entry(path.to_path_buf())
                .or_default()
                .rating = clamped;
        }
    }

    /// Forces storing comment in sidecar directly.
    pub fn set_sidecar_comment(&mut self, path: &Path, comment: &str) {
        if comment.is_empty() {
            self.clear_sidecar_comment(path);
        } else {
            self.sidecar
                .entry(path.to_path_buf())
                .or_default()
                .comment = comment.to_owned();
        }
    }

    fn clear_sidecar_rating(&mut self, path: &Path) -> bool {
        let mut remove_entry = false;
        let mut changed = false;
        if let Some(entry) = self.sidecar.get_mut(path) {
            if entry.rating != 0 {
                entry.rating = 0;
                changed = true;
            }
            if entry.comment.is_empty() {
                remove_entry = true;
            }
        }
        if remove_entry {
            self.sidecar.remove(path);
        }
        changed
    }

    fn clear_sidecar_comment(&mut self, path: &Path) -> bool {
        let mut remove_entry = false;
        let mut changed = false;
        if let Some(entry) = self.sidecar.get_mut(path) {
            if !entry.comment.is_empty() {
                entry.comment.clear();
                changed = true;
            }
            if entry.rating == 0 {
                remove_entry = true;
            }
        }
        if remove_entry {
            self.sidecar.remove(path);
        }
        changed
    }

    pub fn rename_path(&mut self, from: &Path, to: &Path) {
        if let Some(val) = self.sidecar.remove(from) {
            self.sidecar.insert(to.to_path_buf(), val);
        }
    }

    pub fn remove_path(&mut self, path: &Path) {
        self.sidecar.remove(path);
    }
}

#[cfg(unix)]
fn is_xattr_unsupported(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EOPNOTSUPP | libc::ENOSYS | libc::EROFS | libc::EPERM | libc::EACCES)
    )
}

#[cfg(not(unix))]
fn is_xattr_unsupported(_err: &io::Error) -> bool {
    true
}

#[cfg(unix)]
fn read_xattr(path: &Path, name: &str) -> io::Result<Option<Vec<u8>>> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in xattr name"))?;

    let mut size = 256usize;
    for _ in 0..4 {
        let mut buf = vec![0u8; size];
        let rc = unsafe {
            libc::getxattr(
                c_path.as_ptr(),
                c_name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if rc >= 0 {
            buf.truncate(rc as usize);
            return Ok(Some(buf));
        }
        let err = io::Error::last_os_error();
        match err.raw_os_error() {
            Some(libc::ENODATA | libc::ENOENT) => return Ok(None),
            Some(libc::ERANGE) => {
                let needed = unsafe {
                    libc::getxattr(c_path.as_ptr(), c_name.as_ptr(), std::ptr::null_mut(), 0)
                };
                if needed < 0 {
                    return Err(io::Error::last_os_error());
                }
                const MAX_XATTR_BYTES: usize = 64 * 1024;
                if size >= MAX_XATTR_BYTES {
                    return Err(io::Error::other("xattr value grew too large"));
                }
                size = (needed as usize).max(size.saturating_mul(2)).min(MAX_XATTR_BYTES);
            }
            _ => return Err(err),
        }
    }
    Err(io::Error::other("xattr value grew too large"))
}

#[cfg(not(unix))]
fn read_xattr(_path: &Path, _name: &str) -> io::Result<Option<Vec<u8>>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "xattr unavailable"))
}

#[cfg(unix)]
fn write_xattr(path: &Path, name: &str, value: &[u8]) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in xattr name"))?;

    let rc = unsafe {
        libc::setxattr(
            c_path.as_ptr(),
            c_name.as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn write_xattr(_path: &Path, _name: &str, _value: &[u8]) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "xattr unavailable"))
}

#[cfg(unix)]
fn remove_xattr(path: &Path, name: &str) -> io::Result<()> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in path"))?;
    let c_name = CString::new(name)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "NUL in xattr name"))?;

    let rc = unsafe { libc::removexattr(c_path.as_ptr(), c_name.as_ptr()) };
    if rc == 0 {
        Ok(())
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ENODATA) {
            Ok(())
        } else {
            Err(err)
        }
    }
}

#[cfg(not(unix))]
fn remove_xattr(_path: &Path, _name: &str) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, "xattr unavailable"))
}

fn parse_metadata_ini(content: &str) -> MetadataStore {
    let mut sidecar = HashMap::new();
    let mut cur_path: Option<PathBuf> = None;
    let mut cur_meta = FileMetaSidecar::default();

    let flush = |sidecar: &mut HashMap<PathBuf, FileMetaSidecar>,
                 p: &mut Option<PathBuf>,
                 m: &mut FileMetaSidecar| {
        if let Some(path) = p.take()
            && !path.as_os_str().is_empty()
            && (m.rating > 0 || !m.comment.is_empty())
        {
            sidecar.insert(path, std::mem::take(m));
        } else {
            *m = FileMetaSidecar::default();
        }
    };

    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            flush(&mut sidecar, &mut cur_path, &mut cur_meta);
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            match k.trim().to_ascii_lowercase().as_str() {
                "path" => cur_path = Some(unescape_path_ini_lossless(v)),
                "rating" => {
                    cur_meta.rating = v.trim().parse::<u8>().unwrap_or(0).min(10);
                }
                "comment" => cur_meta.comment = unescape_ini_lossless(v),
                _ => {}
            }
        }
    }
    flush(&mut sidecar, &mut cur_path, &mut cur_meta);

    MetadataStore {
        sidecar,
        load_error: None,
    }
}

// ---------------------------------------------------------------------------
// 2. Folder Color Store (`folder_colors.ini`)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FolderColor {
    Default,
    Blue,
    Cyan,
    Green,
    Yellow,
    Orange,
    Red,
    Purple,
    Pink,
    Gray,
}

impl FolderColor {
    pub const ALL: [Self; 10] = [
        Self::Default,
        Self::Blue,
        Self::Cyan,
        Self::Green,
        Self::Yellow,
        Self::Orange,
        Self::Red,
        Self::Purple,
        Self::Pink,
        Self::Gray,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Blue => "blue",
            Self::Cyan => "cyan",
            Self::Green => "green",
            Self::Yellow => "yellow",
            Self::Orange => "orange",
            Self::Red => "red",
            Self::Purple => "purple",
            Self::Pink => "pink",
            Self::Gray => "gray",
        }
    }

    pub fn from_key(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "blue" => Some(Self::Blue),
            "cyan" => Some(Self::Cyan),
            "green" => Some(Self::Green),
            "yellow" => Some(Self::Yellow),
            "orange" => Some(Self::Orange),
            "red" => Some(Self::Red),
            "purple" => Some(Self::Purple),
            "pink" => Some(Self::Pink),
            "gray" | "grey" => Some(Self::Gray),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "Default",
            Self::Blue => "Blue",
            Self::Cyan => "Cyan",
            Self::Green => "Green",
            Self::Yellow => "Yellow",
            Self::Orange => "Orange",
            Self::Red => "Red",
            Self::Purple => "Purple",
            Self::Pink => "Pink",
            Self::Gray => "Gray",
        }
    }

    /// Returns `(base_color, accent_color)` tuned for dark or light themes.
    /// `None` for `FolderColor::Default` (use theme's default `pal.folder_color`).
    pub fn palette_pair(self, is_light: bool) -> Option<(egui::Color32, egui::Color32)> {
        let pick = |dark: ((u8, u8, u8), (u8, u8, u8)), light: ((u8, u8, u8), (u8, u8, u8))| {
            let ((br, bg, bb), (ar, ag, ab)) = if is_light { light } else { dark };
            (
                egui::Color32::from_rgb(br, bg, bb),
                egui::Color32::from_rgb(ar, ag, ab),
            )
        };
        Some(match self {
            Self::Default => return None,
            Self::Blue => pick(((96, 165, 250), (62, 118, 198)), ((42, 112, 224), (24, 78, 174))),
            Self::Cyan => pick(((56, 206, 212), (34, 148, 158)), ((18, 152, 166), (10, 108, 122))),
            Self::Green => pick(((88, 204, 134), (54, 148, 92)), ((38, 152, 86), (24, 108, 60))),
            Self::Yellow => pick(((242, 202, 76), (186, 148, 38)), ((204, 154, 24), (154, 110, 12))),
            Self::Orange => pick(((244, 148, 72), (188, 104, 42)), ((214, 106, 32), (162, 74, 18))),
            Self::Red => pick(((238, 102, 110), (178, 66, 74)), ((202, 54, 66), (150, 34, 44))),
            Self::Purple => pick(((176, 132, 248), (124, 86, 192)), ((128, 76, 208), (90, 48, 158))),
            Self::Pink => pick(((240, 124, 182), (182, 82, 134)), ((198, 68, 134), (148, 44, 96))),
            Self::Gray => pick(((154, 164, 180), (108, 116, 132)), ((116, 126, 142), (82, 90, 106))),
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FolderColorStore {
    colors: HashMap<PathBuf, FolderColor>,
    /// Populated when an existing folder colors file could not be loaded (unreadable / invalid
    /// UTF-8) so subsequent `save_to` calls to the same path refuse to silently wipe the file.
    load_error: Option<(PathBuf, String)>,
}

impl FolderColorStore {
    pub fn default_path() -> Option<PathBuf> {
        crate::fs_ops::app_config_dir().map(|d| d.join("folder_colors.ini"))
    }

    #[cfg(test)]
    pub fn load_error(&self) -> Option<&str> {
        self.load_error.as_ref().map(|(_, msg)| msg.as_str())
    }

    pub fn try_load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => {
                return Err(format!(
                    "Failed to read folder colors {}: {e}",
                    path.display()
                ));
            }
        };
        let content = std::str::from_utf8(&bytes).map_err(|e| {
            format!(
                "Folder colors file {} contains invalid UTF-8: {e}",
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
        let mut colors = HashMap::new();
        let mut cur_path: Option<PathBuf> = None;
        let mut cur_color: Option<FolderColor> = None;

        let flush = |map: &mut HashMap<PathBuf, FolderColor>,
                     p: &mut Option<PathBuf>,
                     c: &mut Option<FolderColor>| {
            if let (Some(path), Some(col)) = (p.take(), c.take())
                && !path.as_os_str().is_empty()
                && col != FolderColor::Default
            {
                map.insert(path, col);
            }
        };

        for raw_line in content.lines() {
            let line = raw_line.trim_end_matches(['\r', '\n']);
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with(';') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') {
                flush(&mut colors, &mut cur_path, &mut cur_color);
                continue;
            }
            if let Some((k, v)) = line.split_once('=') {
                match k.trim().to_ascii_lowercase().as_str() {
                    "path" => cur_path = Some(unescape_path_ini_lossless(v)),
                    "color" => cur_color = FolderColor::from_key(v),
                    _ => {}
                }
            }
        }
        flush(&mut colors, &mut cur_path, &mut cur_color);

        Self {
            colors,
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
        let mut out = String::from("# nautix folder colors\n\n");
        let mut entries: Vec<(&PathBuf, &FolderColor)> = self.colors.iter().collect();
        entries.sort_by_key(|(a, _)| *a);

        for (idx, (p, col)) in entries.into_iter().enumerate() {
            if *col == FolderColor::Default {
                continue;
            }
            out.push_str(&format!("[folder-{}]\n", idx + 1));
            out.push_str("path=");
            out.push_str(&escape_path_ini_lossless(p));
            out.push('\n');
            out.push_str("color=");
            out.push_str(col.key());
            out.push_str("\n\n");
        }

        fs_ops::atomic_write_file(path, out.as_bytes())
            .map_err(|e| format!("Failed to write folder colors {}: {e}", path.display()))
    }

    pub fn get(&self, path: &Path) -> Option<FolderColor> {
        self.colors.get(path).copied()
    }

    pub fn set(&mut self, path: &Path, color: FolderColor) {
        if color == FolderColor::Default {
            self.colors.remove(path);
        } else {
            self.colors.insert(path.to_path_buf(), color);
        }
    }

    pub fn clear(&mut self, path: &Path) {
        self.colors.remove(path);
    }

    pub fn rename_path(&mut self, from: &Path, to: &Path) {
        if let Some(col) = self.colors.remove(from) {
            self.colors.insert(to.to_path_buf(), col);
        }
    }

    pub fn remove_path(&mut self, path: &Path) {
        self.colors.remove(path);
    }
}

// ---------------------------------------------------------------------------
// 3. Pure-Rust JPEG (`APP1 Exif\0\0`) & TIFF EXIF Parser
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ExifInfo {
    pub camera_make: Option<String>,
    pub camera_model: Option<String>,
    pub date_time_original: Option<String>,
    pub exposure_time: Option<String>,
    pub f_number: Option<String>,
    pub iso: Option<u32>,
    pub focal_length: Option<String>,
    pub orientation: Option<u16>,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

impl ExifInfo {
    pub fn is_empty(&self) -> bool {
        self.camera_make.is_none()
            && self.camera_model.is_none()
            && self.date_time_original.is_none()
            && self.exposure_time.is_none()
            && self.f_number.is_none()
            && self.iso.is_none()
            && self.focal_length.is_none()
            && self.orientation.is_none()
            && self.width.is_none()
            && self.height.is_none()
    }

    /// Returns human-readable `(label, value)` rows for the Information Panel.
    pub fn summary_pairs(&self) -> Vec<(&'static str, String)> {
        let mut out = Vec::new();
        match (&self.camera_make, &self.camera_model) {
            (Some(make), Some(model)) => {
                if model.to_ascii_lowercase().starts_with(&make.to_ascii_lowercase()) {
                    out.push(("Camera", model.clone()));
                } else {
                    out.push(("Camera", format!("{make} {model}")));
                }
            }
            (Some(make), None) => out.push(("Camera", make.clone())),
            (None, Some(model)) => out.push(("Camera", model.clone())),
            (None, None) => {}
        }
        if let Some(ref dt) = self.date_time_original {
            out.push(("Taken", dt.clone()));
        }
        if let (Some(w), Some(h)) = (self.width, self.height) {
            out.push(("Dimensions", format!("{w} × {h}")));
        }
        if let Some(ref exp) = self.exposure_time {
            out.push(("Exposure", exp.clone()));
        }
        if let Some(ref ap) = self.f_number {
            out.push(("Aperture", ap.clone()));
        }
        if let Some(iso) = self.iso {
            out.push(("ISO", iso.to_string()));
        }
        if let Some(ref fl) = self.focal_length {
            out.push(("Focal Length", fl.clone()));
        }
        if let Some(orient) = self.orientation {
            out.push(("Orientation", orient.to_string()));
        }
        out
    }
}

/// Safely reads up to 256 KiB from a regular local file and parses JPEG/TIFF EXIF metadata.
/// Skips GVFS paths and non-regular files (e.g. FIFOs) to guarantee zero blocking.
pub fn parse_exif_from_file(path: &Path) -> Option<ExifInfo> {
    if fs_ops::is_gvfs_path(path) {
        return None;
    }
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() < 12 {
        return None;
    }
    const MAX_EXIF_READ: usize = 256 * 1024;
    let to_read = meta.len().min(MAX_EXIF_READ as u64) as usize;
    let mut file = File::open(path).ok()?;
    let mut buf = vec![0u8; to_read];
    let mut filled = 0usize;
    while filled < buf.len() {
        match file.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
    buf.truncate(filled);
    parse_exif_from_bytes(&buf)
}

/// Parses EXIF metadata from raw JPEG or TIFF bytes.
/// Completely bounds-checked and cycle-safe against malformed inputs.
pub fn parse_exif_from_bytes(data: &[u8]) -> Option<ExifInfo> {
    if data.len() < 8 {
        return None;
    }

    // Direct TIFF header: "II\x2a\x00" or "MM\x00\x2a"
    if is_tiff_header(data) {
        let info = parse_tiff_exif(data)?;
        return (!info.is_empty()).then_some(info);
    }

    // JPEG header: 0xFF 0xD8
    if data[0] == 0xFF && data[1] == 0xD8 {
        return parse_jpeg_exif(data);
    }

    None
}

fn is_tiff_header(data: &[u8]) -> bool {
    data.len() >= 8
        && ((data[0] == b'I' && data[1] == b'I' && data[2] == 0x2A && data[3] == 0x00)
            || (data[0] == b'M' && data[1] == b'M' && data[2] == 0x00 && data[3] == 0x2A))
}

fn parse_jpeg_exif(data: &[u8]) -> Option<ExifInfo> {
    let mut pos = 2usize;
    let mut exif_info: Option<ExifInfo> = None;
    let mut sof_dims: Option<(u32, u32)> = None;
    let mut segments_scanned = 0usize;

    while pos + 4 <= data.len() && segments_scanned < 256 {
        segments_scanned += 1;
        // Skip fill 0xFF bytes
        while pos < data.len() && data[pos] == 0xFF {
            pos += 1;
        }
        if pos >= data.len() {
            break;
        }
        let marker = data[pos];
        pos += 1;

        // End of Image / Start of Scan -> stop scanning metadata headers
        if marker == 0xD9 || marker == 0xDA {
            break;
        }
        // Standalone markers without payload length
        if (0xD0..=0xD8).contains(&marker) || marker == 0x01 {
            continue;
        }

        if pos + 2 > data.len() {
            break;
        }
        let seg_len = u16::from_be_bytes([data[pos], data[pos + 1]]) as usize;
        if seg_len < 2 {
            break;
        }
        let seg_end = pos.saturating_add(seg_len);
        if seg_end > data.len() {
            // Still try to parse APP1 if we have enough bytes inside truncated buffer
            if marker == 0xE1 && pos + 8 <= data.len() {
                let payload = &data[pos + 2..];
                if let Some(tiff) = payload.strip_prefix(b"Exif\0\0")
                    && exif_info.is_none()
                {
                    exif_info = parse_tiff_exif(tiff);
                }
            }
            break;
        }

        let payload = &data[pos + 2..seg_end];
        if marker == 0xE1
            && let Some(tiff) = payload.strip_prefix(b"Exif\0\0")
            && exif_info.is_none()
        {
            exif_info = parse_tiff_exif(tiff);
        } else if matches!(
            marker,
            0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
        ) && payload.len() >= 5
            && sof_dims.is_none()
        {
            let h = u16::from_be_bytes([payload[1], payload[2]]) as u32;
            let w = u16::from_be_bytes([payload[3], payload[4]]) as u32;
            if w > 0 && h > 0 {
                sof_dims = Some((w, h));
            }
        }

        pos = seg_end;
        if exif_info.is_some() && sof_dims.is_some() {
            break;
        }
    }

    let mut info = exif_info.unwrap_or_default();
    if let Some((w, h)) = sof_dims {
        if info.width.is_none() {
            info.width = Some(w);
        }
        if info.height.is_none() {
            info.height = Some(h);
        }
    }
    (!info.is_empty()).then_some(info)
}

#[derive(Clone, Copy)]
struct TiffReader<'a> {
    data: &'a [u8],
    little_endian: bool,
}

impl<'a> TiffReader<'a> {
    fn new(data: &'a [u8]) -> Option<Self> {
        if !is_tiff_header(data) {
            return None;
        }
        Some(Self {
            data,
            little_endian: data[0] == b'I',
        })
    }

    fn u16_at(&self, off: usize) -> Option<u16> {
        let bytes = self.data.get(off..off.checked_add(2)?)?;
        Some(if self.little_endian {
            u16::from_le_bytes([bytes[0], bytes[1]])
        } else {
            u16::from_be_bytes([bytes[0], bytes[1]])
        })
    }

    fn u32_at(&self, off: usize) -> Option<u32> {
        let bytes = self.data.get(off..off.checked_add(4)?)?;
        Some(if self.little_endian {
            u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        })
    }

    fn read_ascii(&self, value_off: usize, count: usize) -> Option<String> {
        let len = count.min(256);
        if len == 0 {
            return None;
        }
        let slice = if len <= 4 {
            self.data.get(value_off..value_off.checked_add(len)?)?
        } else {
            let ptr = self.u32_at(value_off)? as usize;
            self.data.get(ptr..ptr.checked_add(len)?)?
        };
        let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
        let s = String::from_utf8_lossy(&slice[..end]).trim().to_owned();
        (!s.is_empty()).then_some(s)
    }

    fn read_u16_or_u32(&self, field_type: u16, value_off: usize) -> Option<u32> {
        match field_type {
            3 => self.u16_at(value_off).map(u32::from), // SHORT
            4 => self.u32_at(value_off),                // LONG
            _ => None,
        }
    }

    fn read_rational(&self, value_off: usize) -> Option<(u32, u32)> {
        let ptr = self.u32_at(value_off)? as usize;
        let num = self.u32_at(ptr)?;
        let den = self.u32_at(ptr.checked_add(4)?)?;
        if den == 0 {
            return None;
        }
        Some((num, den))
    }
}

fn parse_tiff_exif(tiff: &[u8]) -> Option<ExifInfo> {
    let reader = TiffReader::new(tiff)?;
    let ifd0_off = reader.u32_at(4)? as usize;
    let mut info = ExifInfo::default();
    let mut visited = HashSet::new();
    let mut exif_ifd_off: Option<usize> = None;
    let mut fallback_datetime: Option<String> = None;

    parse_ifd(
        &reader,
        ifd0_off,
        false,
        &mut visited,
        &mut info,
        &mut exif_ifd_off,
        &mut fallback_datetime,
    );

    if let Some(sub_off) = exif_ifd_off {
        parse_ifd(
            &reader,
            sub_off,
            true,
            &mut visited,
            &mut info,
            &mut None,
            &mut fallback_datetime,
        );
    }

    if info.date_time_original.is_none() {
        info.date_time_original = fallback_datetime;
    }

    Some(info)
}

fn parse_ifd(
    reader: &TiffReader<'_>,
    ifd_off: usize,
    is_exif_sub_ifd: bool,
    visited: &mut HashSet<usize>,
    info: &mut ExifInfo,
    exif_ifd_out: &mut Option<usize>,
    fallback_datetime: &mut Option<String>,
) {
    if visited.len() >= 8 || !visited.insert(ifd_off) {
        return;
    }
    let Some(entry_count) = reader.u16_at(ifd_off) else {
        return;
    };
    let count = (entry_count as usize).min(256);

    for i in 0..count {
        let Some(entry_off) = ifd_off
            .checked_add(2)
            .and_then(|o| o.checked_add(i * 12))
        else {
            break;
        };
        let Some(tag) = reader.u16_at(entry_off) else {
            break;
        };
        let Some(field_type) = reader.u16_at(entry_off + 2) else {
            break;
        };
        let Some(val_count) = reader.u32_at(entry_off + 4) else {
            break;
        };
        let val_off = entry_off + 8;

        if !is_exif_sub_ifd {
            match tag {
                0x0100 => {
                    if info.width.is_none() {
                        info.width = reader.read_u16_or_u32(field_type, val_off);
                    }
                }
                0x0101 => {
                    if info.height.is_none() {
                        info.height = reader.read_u16_or_u32(field_type, val_off);
                    }
                }
                0x010F if field_type == 2 => {
                    info.camera_make = reader.read_ascii(val_off, val_count as usize);
                }
                0x0110 if field_type == 2 => {
                    info.camera_model = reader.read_ascii(val_off, val_count as usize);
                }
                0x0112 => {
                    if let Some(v) = reader.read_u16_or_u32(field_type, val_off)
                        && (1..=8).contains(&v)
                    {
                        info.orientation = Some(v as u16);
                    }
                }
                0x0132 if field_type == 2 => {
                    *fallback_datetime = reader.read_ascii(val_off, val_count as usize);
                }
                0x8769 => {
                    if let Some(ptr) = reader.read_u16_or_u32(field_type, val_off) {
                        *exif_ifd_out = Some(ptr as usize);
                    }
                }
                _ => {}
            }
        } else {
            match tag {
                0x829A if field_type == 5 => {
                    if let Some((num, den)) = reader.read_rational(val_off) {
                        info.exposure_time = Some(format_exposure_time(num, den));
                    }
                }
                0x829D if field_type == 5 => {
                    if let Some((num, den)) = reader.read_rational(val_off) {
                        let f = num as f64 / den as f64;
                        info.f_number = Some(format_f_number(f));
                    }
                }
                0x8827 => {
                    if let Some(iso) = reader.read_u16_or_u32(field_type, val_off)
                        && iso > 0
                    {
                        info.iso = Some(iso);
                    }
                }
                0x9003 if field_type == 2 => {
                    info.date_time_original = reader.read_ascii(val_off, val_count as usize);
                }
                0x920A if field_type == 5 => {
                    if let Some((num, den)) = reader.read_rational(val_off) {
                        let mm = num as f64 / den as f64;
                        info.focal_length = Some(format_focal_length(mm));
                    }
                }
                0xA002 => {
                    if let Some(w) = reader.read_u16_or_u32(field_type, val_off)
                        && w > 0
                    {
                        info.width = Some(w);
                    }
                }
                0xA003 => {
                    if let Some(h) = reader.read_u16_or_u32(field_type, val_off)
                        && h > 0
                    {
                        info.height = Some(h);
                    }
                }
                _ => {}
            }
        }
    }
}

fn format_exposure_time(num: u32, den: u32) -> String {
    if num == 0 || den == 0 {
        return "0 s".to_owned();
    }
    if num < den {
        let denom = (den as f64 / num as f64).round().max(1.0) as u64;
        format!("1/{denom} s")
    } else if num.is_multiple_of(den) {
        format!("{} s", num / den)
    } else {
        format!("{:.2} s", num as f64 / den as f64)
    }
}

fn format_f_number(f: f64) -> String {
    if (f - f.round()).abs() < 0.05 {
        format!("f/{:.0}", f.round())
    } else {
        format!("f/{f:.1}")
    }
}

fn format_focal_length(mm: f64) -> String {
    if (mm - mm.round()).abs() < 0.05 {
        format!("{:.0} mm", mm.round())
    } else {
        format!("{mm:.1} mm")
    }
}

// ---------------------------------------------------------------------------
// 4. FreeDesktop `recently-used.xbel` Reader
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecentFileEntry {
    pub path: PathBuf,
    pub mime_type: String,
    pub timestamp_rfc3339: String,
    pub timestamp_secs: i64,
}

/// Resolves the FreeDesktop `recently-used.xbel` path respecting `XDG_DATA_HOME`.
pub fn default_recently_used_path() -> Option<PathBuf> {
    if let Some(xdg) = std::env::var_os("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        return Some(PathBuf::from(xdg).join("recently-used.xbel"));
    }
    dirs::data_local_dir().map(|d| d.join("recently-used.xbel"))
}

/// Loads up to `limit` existing recently-used local files sorted newest-first,
/// respecting `XDG_DATA_HOME`.
pub fn load_recent_files(limit: usize) -> Vec<RecentFileEntry> {
    let Some(xbel_path) = default_recently_used_path() else {
        return Vec::new();
    };
    load_recent_files_from(&xbel_path, limit)
}

const MAX_XBEL_BYTES: u64 = 8 * 1024 * 1024;

/// Loads up to `limit` existing recently-used local files from a specific `.xbel` file.
pub fn load_recent_files_from(xbel_path: &Path, limit: usize) -> Vec<RecentFileEntry> {
    if limit == 0 {
        return Vec::new();
    }
    let Ok(meta) = fs::metadata(xbel_path) else {
        return Vec::new();
    };
    if !meta.is_file() {
        return Vec::new();
    }
    let Ok(file) = File::open(xbel_path) else {
        return Vec::new();
    };
    let mut bytes = Vec::new();
    if file.take(MAX_XBEL_BYTES).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let content = String::from_utf8_lossy(&bytes);
    parse_recently_used_xbel(&content, limit, true)
}

fn parse_recently_used_xbel(
    xml: &str,
    limit: usize,
    require_exists: bool,
) -> Vec<RecentFileEntry> {
    let mut candidates: Vec<RecentFileEntry> = Vec::new();
    let mut rest = xml;

    while let Some(start) = rest.find("<bookmark") {
        let after_tag = &rest[start + 9..];
        // Ensure `<bookmark` is followed by whitespace or `>` (not `<bookmarks`)
        if !after_tag
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_whitespace() || *b == b'>')
        {
            rest = after_tag;
            continue;
        }
        let Some(open_end) = after_tag.find('>') else {
            break;
        };
        let attrs_str = &after_tag[..open_end];
        let self_closing = attrs_str.trim_end().ends_with('/');
        let body_and_rest = &after_tag[open_end + 1..];

        let (body, next_rest) = if self_closing {
            ("", body_and_rest)
        } else if let Some(close_idx) = body_and_rest.find("</bookmark>") {
            (&body_and_rest[..close_idx], &body_and_rest[close_idx + 11..])
        } else {
            (body_and_rest, "")
        };
        rest = next_rest;

        let Some(href_raw) = extract_xml_attr(attrs_str, "href") else {
            continue;
        };
        let href = decode_xml_entities(&href_raw);
        let Some(path) = decode_file_uri(&href) else {
            continue;
        };
        if fs_ops::is_gvfs_path(&path) {
            continue;
        }

        let mime_type = extract_mime_type(body).unwrap_or_default();
        let visited = extract_xml_attr(attrs_str, "visited");
        let modified = extract_xml_attr(attrs_str, "modified");
        let added = extract_xml_attr(attrs_str, "added");

        let best_ts = [visited, modified, added]
            .into_iter()
            .flatten()
            .max_by_key(|ts| parse_rfc3339_secs(ts).unwrap_or(i64::MIN))
            .unwrap_or_default();
        let timestamp_secs = parse_rfc3339_secs(&best_ts).unwrap_or(0);

        candidates.push(RecentFileEntry {
            path,
            mime_type,
            timestamp_rfc3339: best_ts,
            timestamp_secs,
        });
    }

    // Sort newest-first before touching the filesystem so `exists()` stops once `limit` valid
    // entries are collected and deduplication retains the newest timestamp per path.
    candidates.sort_by(|a, b| {
        b.timestamp_secs
            .cmp(&a.timestamp_secs)
            .then_with(|| b.timestamp_rfc3339.cmp(&a.timestamp_rfc3339))
            .then_with(|| a.path.cmp(&b.path))
    });

    let mut results = Vec::with_capacity(limit.min(candidates.len()));
    let mut seen: HashSet<PathBuf> = HashSet::new();
    for entry in candidates {
        if !seen.insert(entry.path.clone()) {
            continue;
        }
        if require_exists && !entry.path.exists() {
            continue;
        }
        results.push(entry);
        if results.len() >= limit {
            break;
        }
    }
    results
}

fn parse_rfc3339_secs(ts: &str) -> Option<i64> {
    DateTime::<FixedOffset>::parse_from_rfc3339(ts.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

fn extract_mime_type(body: &str) -> Option<String> {
    let idx = body.find("mime-type")?;
    let after = &body[idx..];
    let end = after.find('>')?;
    let tag_slice = &after[..end];
    extract_xml_attr(tag_slice, "type").map(|s| decode_xml_entities(&s))
}

fn extract_xml_attr(tag_attrs: &str, name: &str) -> Option<String> {
    let bytes = tag_attrs.as_bytes();
    let name_bytes = name.as_bytes();
    let mut i = 0usize;

    while i + name_bytes.len() < bytes.len() {
        if bytes[i..].starts_with(name_bytes) {
            let boundary_before = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let mut j = i + name_bytes.len();
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            if boundary_before && j < bytes.len() && bytes[j] == b'=' {
                j += 1;
                while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j < bytes.len() && (bytes[j] == b'"' || bytes[j] == b'\'') {
                    let quote = bytes[j];
                    let val_start = j + 1;
                    if let Some(rel_end) = bytes[val_start..].iter().position(|&b| b == quote) {
                        return Some(tag_attrs[val_start..val_start + rel_end].to_owned());
                    }
                }
            }
        }
        i += 1;
    }
    None
}

pub(crate) fn decode_xml_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let after = &rest[amp + 1..];
        if let Some(semi) = after.find(';') {
            let entity = &after[..semi];
            match entity {
                "amp" => out.push('&'),
                "lt" => out.push('<'),
                "gt" => out.push('>'),
                "quot" => out.push('"'),
                "apos" => out.push('\''),
                _ if entity.starts_with('#') => {
                    let code = if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        entity[1..].parse::<u32>().ok()
                    };
                    if let Some(ch) = code.filter(|&c| c != 0).and_then(char::from_u32) {
                        out.push(ch);
                    } else {
                        out.push('&');
                        out.push_str(entity);
                        out.push(';');
                    }
                }
                _ => {
                    out.push('&');
                    out.push_str(entity);
                    out.push(';');
                }
            }
            rest = &after[semi + 1..];
        } else {
            out.push('&');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

fn percent_decode_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(v) = u8::from_str_radix(hex, 16)
        {
            decoded.push(v);
            i += 3;
            continue;
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    if decoded.contains(&0) {
        return None;
    }
    Some(decoded)
}

#[cfg(any(windows, test))]
fn decode_windows_file_uri_str(uri: &str) -> Option<String> {
    let after_scheme = uri.strip_prefix("file://")?;
    let (is_unc, raw_path) = if let Some(local) = after_scheme.strip_prefix("localhost/") {
        (false, format!("/{local}"))
    } else if after_scheme.starts_with('/') {
        (false, after_scheme.to_owned())
    } else {
        (true, after_scheme.to_owned())
    };
    let decoded = percent_decode_bytes(raw_path.as_bytes())?;
    let text = String::from_utf8(decoded).ok()?;
    if is_unc {
        if !text.contains('/') || text.starts_with('/') {
            return None;
        }
        return Some(format!(r"\\{}", text.replace('/', "\\")));
    }
    let bytes = text.as_bytes();
    if bytes.len() >= 3
        && bytes[0] == b'/'
        && bytes[1].is_ascii_alphabetic()
        && bytes[2] == b':'
        && (bytes.len() == 3 || bytes[3] == b'/')
    {
        return Some(text[1..].replace('/', "\\"));
    }
    Some(text.replace('/', "\\"))
}

fn decode_file_uri(uri: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        decode_windows_file_uri_str(uri).map(PathBuf::from)
    }
    #[cfg(not(windows))]
    {
        let rest = if let Some(r) = uri.strip_prefix("file://localhost") {
            r
        } else {
            uri.strip_prefix("file://")?
        };
        if !rest.starts_with('/') {
            return None;
        }
        let decoded = percent_decode_bytes(rest.as_bytes())?;
        #[cfg(unix)]
        {
            Some(PathBuf::from(OsString::from_vec(decoded)))
        }
        #[cfg(not(unix))]
        {
            String::from_utf8(decoded).ok().map(PathBuf::from)
        }
    }
}

// ---------------------------------------------------------------------------
// Shared Lossless INI Escaping (preserves trailing spaces, newlines, backslashes)
// ---------------------------------------------------------------------------

fn escape_path_ini_lossless(path: &Path) -> String {
    #[cfg(unix)]
    {
        let raw = path.as_os_str().as_bytes();
        let mut out = String::with_capacity(raw.len());
        for chunk in raw.utf8_chunks() {
            out.push_str(&escape_ini_lossless(chunk.valid()));
            for &b in chunk.invalid() {
                out.push_str(&format!("\\x{b:02X}"));
            }
        }
        out
    }
    #[cfg(not(unix))]
    {
        escape_ini_lossless(&path.to_string_lossy())
    }
}

fn unescape_path_ini_lossless(s: &str) -> PathBuf {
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
                        let rem = chars.as_str();
                        if rem.len() >= 2
                            && rem.is_char_boundary(2)
                            && let Ok(byte) = u8::from_str_radix(&rem[..2], 16)
                        {
                            out.push(byte);
                            let _ = chars.next();
                            let _ = chars.next();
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
        PathBuf::from(OsString::from_vec(out))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(unescape_ini_lossless(s))
    }
}

fn escape_ini_lossless(s: &str) -> String {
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

fn unescape_ini_lossless(s: &str) -> String {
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
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-meta-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn rating_and_comment_xattr_and_sidecar_roundtrip() {
        let dir = unique_temp_dir("xattr");
        let file = dir.join("photo.jpg");
        fs::write(&file, b"hello").unwrap();
        let ini = dir.join("metadata.ini");

        assert_eq!(stars_to_baloo(4), 8);
        assert_eq!(baloo_to_stars(7), 4);
        assert_eq!(baloo_to_stars(10), 5);

        // 1. Live set/get (uses xattr on ext4/tmpfs or transparently falls back to sidecar)
        let mut store = MetadataStore::default();
        store.set_rating(&file, 8).expect("set rating");
        assert_eq!(store.get_rating(&file), 8);
        store
            .set_comment(&file, "Line 1\nLine 2 with trailing space ")
            .expect("set comment");
        assert_eq!(store.get_comment(&file), "Line 1\nLine 2 with trailing space ");

        // Clearing resets to 0 / empty
        store.set_rating(&file, 0).expect("clear rating");
        store.set_comment(&file, "").expect("clear comment");
        assert_eq!(store.get_rating(&file), 0);
        assert_eq!(store.get_comment(&file), "");

        // 2. Explicit INI sidecar round-trip (including trailing spaces & newlines)
        let gvfs_like = PathBuf::from("/run/user/1000/gvfs/sftp:host=box/my dir ");
        let mut sidecar_store = MetadataStore::default();
        assert_eq!(sidecar_store.set_rating(&gvfs_like, 10), Ok(true));
        assert_eq!(
            sidecar_store.set_comment(&gvfs_like, "Important\nNote "),
            Ok(true)
        );
        sidecar_store.save_to(&ini).expect("save metadata.ini");

        let reloaded = MetadataStore::load_from(&ini);
        assert_eq!(reloaded.get_rating(&gvfs_like), 10);
        assert_eq!(reloaded.get_comment(&gvfs_like), "Important\nNote ");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn folder_color_store_roundtrip_and_palette() {
        let dir = unique_temp_dir("colors");
        let ini = dir.join("folder_colors.ini");
        let f1 = dir.join("Projects");
        let f2 = dir.join("Space End ");

        let mut store = FolderColorStore::default();
        store.set(&f1, FolderColor::Purple);
        store.set(&f2, FolderColor::Green);
        store.save_to(&ini).expect("save folder_colors.ini");

        let reloaded = FolderColorStore::load_from(&ini);
        assert_eq!(reloaded.get(&f1), Some(FolderColor::Purple));
        assert_eq!(reloaded.get(&f2), Some(FolderColor::Green));
        assert!(FolderColor::Purple.palette_pair(false).is_some());
        assert!(FolderColor::Purple.palette_pair(true).is_some());
        assert!(FolderColor::Default.palette_pair(false).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    fn build_synthetic_jpeg_with_exif() -> Vec<u8> {
        // Construct a valid little-endian TIFF block inside a JPEG APP1 Exif\0\0 segment.
        let mut tiff = Vec::new();
        // Header: "II", 42, IFD0 offset = 8
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());

        // IFD0 at offset 8: 4 entries -> 2 + 4*12 + 4 = 54 bytes (ends at 62)
        // Strings/data area starts at offset 62:
        let make_bytes = b"Canon\0"; // 6 bytes at 62..68
        let model_bytes = b"EOS R6\0"; // 7 bytes at 68..75 -> pad to 76
        let exif_ifd_off = 76u32;
        // ExifIFD at 76: 6 entries -> 2 + 6*12 + 4 = 78 bytes (ends at 154)
        let exp_off = 154u32; // 8 bytes (1/250) -> 154..162
        let fnum_off = 162u32; // 8 bytes (28/10 = f/2.8) -> 162..170
        let focal_off = 170u32; // 8 bytes (50/1 = 50 mm) -> 170..178
        let dt_off = 178u32; // 20 bytes ("2026:07:14 18:30:00\0")

        let push_entry = |buf: &mut Vec<u8>, tag: u16, ftype: u16, count: u32, val: u32| {
            buf.extend_from_slice(&tag.to_le_bytes());
            buf.extend_from_slice(&ftype.to_le_bytes());
            buf.extend_from_slice(&count.to_le_bytes());
            buf.extend_from_slice(&val.to_le_bytes());
        };

        // IFD0
        tiff.extend_from_slice(&4u16.to_le_bytes());
        push_entry(&mut tiff, 0x010F, 2, make_bytes.len() as u32, 62); // Make
        push_entry(&mut tiff, 0x0110, 2, model_bytes.len() as u32, 68); // Model
        push_entry(&mut tiff, 0x0112, 3, 1, 1); // Orientation = 1
        push_entry(&mut tiff, 0x8769, 4, 1, exif_ifd_off); // ExifIFD pointer
        tiff.extend_from_slice(&0u32.to_le_bytes()); // next IFD = 0

        assert_eq!(tiff.len(), 62);
        tiff.extend_from_slice(make_bytes);
        tiff.extend_from_slice(model_bytes);
        tiff.push(0); // align to 76
        assert_eq!(tiff.len(), exif_ifd_off as usize);

        // ExifIFD (6 entries)
        tiff.extend_from_slice(&6u16.to_le_bytes());
        push_entry(&mut tiff, 0x829A, 5, 1, exp_off); // ExposureTime
        push_entry(&mut tiff, 0x829D, 5, 1, fnum_off); // FNumber
        push_entry(&mut tiff, 0x8827, 3, 1, 400); // ISO 400
        push_entry(&mut tiff, 0x9003, 2, 20, dt_off); // DateTimeOriginal
        push_entry(&mut tiff, 0x920A, 5, 1, focal_off); // FocalLength
        push_entry(&mut tiff, 0xA002, 4, 1, 5472); // PixelXDimension
        tiff.extend_from_slice(&0u32.to_le_bytes());

        assert_eq!(tiff.len(), exp_off as usize);
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&250u32.to_le_bytes());
        tiff.extend_from_slice(&28u32.to_le_bytes());
        tiff.extend_from_slice(&10u32.to_le_bytes());
        tiff.extend_from_slice(&50u32.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(b"2026:07:14 18:30:00\0");

        // Wrap in JPEG SOI + APP1 + SOF0 (for height fallback) + EOI
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        let app1_len = (2 + 6 + tiff.len()) as u16;
        jpeg.extend_from_slice(&app1_len.to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);

        // SOF0 segment with height=3648, width=5472
        jpeg.extend_from_slice(&[0xFF, 0xC0, 0x00, 0x0B, 0x08]);
        jpeg.extend_from_slice(&3648u16.to_be_bytes());
        jpeg.extend_from_slice(&5472u16.to_be_bytes());
        jpeg.extend_from_slice(&[0x03, 0x01, 0x11, 0x00]);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    #[test]
    fn exif_parser_extracts_all_fields_and_survives_malformed_cyclic_ifd() {
        let jpeg = build_synthetic_jpeg_with_exif();
        let info = parse_exif_from_bytes(&jpeg).expect("valid synthetic EXIF");
        assert_eq!(info.camera_make.as_deref(), Some("Canon"));
        assert_eq!(info.camera_model.as_deref(), Some("EOS R6"));
        assert_eq!(info.date_time_original.as_deref(), Some("2026:07:14 18:30:00"));
        assert_eq!(info.exposure_time.as_deref(), Some("1/250 s"));
        assert_eq!(info.f_number.as_deref(), Some("f/2.8"));
        assert_eq!(info.iso, Some(400));
        assert_eq!(info.focal_length.as_deref(), Some("50 mm"));
        assert_eq!(info.orientation, Some(1));
        assert_eq!(info.width, Some(5472));
        assert_eq!(info.height, Some(3648));
        assert!(!info.summary_pairs().is_empty());

        // Malformed / truncated / cyclic IFD must NEVER panic or infinite-loop
        let mut cyclic_tiff = Vec::new();
        cyclic_tiff.extend_from_slice(b"II");
        cyclic_tiff.extend_from_slice(&42u16.to_le_bytes());
        cyclic_tiff.extend_from_slice(&8u32.to_le_bytes()); // IFD0 at 8
        cyclic_tiff.extend_from_slice(&1u16.to_le_bytes()); // 1 entry
        cyclic_tiff.extend_from_slice(&0x8769u16.to_le_bytes()); // ExifIFD points back to 8!
        cyclic_tiff.extend_from_slice(&4u16.to_le_bytes());
        cyclic_tiff.extend_from_slice(&1u32.to_le_bytes());
        cyclic_tiff.extend_from_slice(&8u32.to_le_bytes());
        cyclic_tiff.extend_from_slice(&8u32.to_le_bytes());
        assert!(parse_exif_from_bytes(&cyclic_tiff).is_none());

        for bad in [&b""[..], &b"\xFF\xD8\xFF\xE1\x00\x02"[..], &b"MM\x00\x2A\xFF\xFF\xFF\xFF"[..]] {
            let _ = parse_exif_from_bytes(bad);
        }
    }

    #[test]
    fn recently_used_xbel_parses_sorts_decodes_and_filters_missing() {
        let dir = unique_temp_dir("xbel");
        let older = dir.join("old notes.txt");
        let newer = dir.join("rock & roll.mp3");
        let missing = dir.join("deleted.pdf");
        fs::write(&older, "old").unwrap();
        fs::write(&newer, "new").unwrap();

        let xbel = dir.join("recently-used.xbel");
        let xml = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<xbel version="1.0" xmlns:mime="http://www.freedesktop.org/standards/shared-mime-info">
  <bookmark href="file://{}/old%20notes.txt" added="2026-01-01T10:00:00Z" modified="2026-01-01T10:00:00Z" visited="2026-01-01T10:05:00Z">
    <info><metadata><mime:mime-type type="text/plain"/></metadata></info>
  </bookmark>
  <bookmark href="file://{}/deleted.pdf" added="2026-06-01T10:00:00Z" modified="2026-06-01T10:00:00Z" visited="2026-06-01T10:00:00Z">
    <info><metadata><mime:mime-type type="application/pdf"/></metadata></info>
  </bookmark>
  <bookmark href="file://localhost{}/rock%20%26amp%3B%20roll.mp3" added="2026-05-01T12:00:00Z" modified="2026-05-01T12:00:00Z" visited="2026-05-01T12:00:00Z">
    <info><metadata><mime:mime-type type="audio/mpeg"/></metadata></info>
  </bookmark>
  <bookmark href="file://{}/rock%20&amp;%20roll.mp3" added="2026-05-02T12:00:00Z" modified="2026-05-02T12:00:00Z" visited="2026-05-02T12:00:00Z">
    <info><metadata><mime:mime-type type="audio/mpeg"/></metadata></info>
  </bookmark>
</xbel>"#,
            dir.display(),
            dir.display(),
            dir.display(),
            dir.display(),
        );
        fs::write(&xbel, xml).unwrap();
        assert!(!missing.exists());

        let loaded = load_recent_files_from(&xbel, 10);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].path, newer);
        assert_eq!(loaded[0].mime_type, "audio/mpeg");
        assert_eq!(loaded[1].path, older);
        assert_eq!(loaded[1].mime_type, "text/plain");

        // Respect limit
        let limited = load_recent_files_from(&xbel, 1);
        assert_eq!(limited.len(), 1);
        assert_eq!(limited[0].path, newer);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_error_guards_metadata_and_folder_color_stores_and_preserves_non_utf8_paths() {
        let dir = unique_temp_dir("load-err-and-raw");
        let meta_ini = dir.join("metadata.ini");
        let color_ini = dir.join("folder_colors.ini");

        let invalid = b"[entry-1]\npath=/tmp/\xff\nrating=8\n";
        fs::write(&meta_ini, invalid).unwrap();
        let mut bad_meta = MetadataStore::load_from(&meta_ini);
        assert!(bad_meta.load_error().is_some());
        bad_meta.set_sidecar_rating(Path::new("/tmp/other.txt"), 6);
        assert!(bad_meta.save_to(&meta_ini).is_err());
        assert_eq!(fs::read(&meta_ini).unwrap(), invalid);

        fs::write(&color_ini, invalid).unwrap();
        let mut bad_color = FolderColorStore::load_from(&color_ini);
        assert!(bad_color.load_error().is_some());
        bad_color.set(Path::new("/tmp/other"), FolderColor::Blue);
        assert!(bad_color.save_to(&color_ini).is_err());
        assert_eq!(fs::read(&color_ini).unwrap(), invalid);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if unsafe { libc::geteuid() } != 0 {
                let ro_meta = dir.join("ro_meta.ini");
                let ro_color = dir.join("ro_color.ini");
                let valid = b"[entry-1]\npath=/tmp/a\nrating=4\n";
                fs::write(&ro_meta, valid).unwrap();
                fs::write(&ro_color, valid).unwrap();
                fs::set_permissions(&ro_meta, fs::Permissions::from_mode(0o000)).unwrap();
                fs::set_permissions(&ro_color, fs::Permissions::from_mode(0o000)).unwrap();
                assert!(MetadataStore::load_from(&ro_meta).save_to(&ro_meta).is_err());
                assert!(FolderColorStore::load_from(&ro_color).save_to(&ro_color).is_err());
                fs::set_permissions(&ro_meta, fs::Permissions::from_mode(0o644)).unwrap();
                fs::set_permissions(&ro_color, fs::Permissions::from_mode(0o644)).unwrap();
                assert_eq!(fs::read(&ro_meta).unwrap(), valid);
                assert_eq!(fs::read(&ro_color).unwrap(), valid);
            }

            let raw_path = PathBuf::from(OsString::from_vec(b"/tmp/raw_\xff_\xfe.bin".to_vec()));
            let lit_escape = PathBuf::from(r"/tmp/literal\xFF.bin");
            let mut m = MetadataStore::default();
            m.set_sidecar_rating(&raw_path, 8);
            m.set_sidecar_comment(&lit_escape, "keep");
            let m_path = dir.join("round_meta.ini");
            m.save_to(&m_path).unwrap();
            let m_re = MetadataStore::load_from(&m_path);
            assert_eq!(m_re.get_rating(&raw_path), 8);
            assert_eq!(m_re.get_comment(&lit_escape), "keep");

            let mut fc = FolderColorStore::default();
            fc.set(&raw_path, FolderColor::Cyan);
            fc.set(&lit_escape, FolderColor::Red);
            let fc_path = dir.join("round_color.ini");
            fc.save_to(&fc_path).unwrap();
            let fc_re = FolderColorStore::load_from(&fc_path);
            assert_eq!(fc_re.get(&raw_path), Some(FolderColor::Cyan));
            assert_eq!(fc_re.get(&lit_escape), Some(FolderColor::Red));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn xml_entity_rejects_nul_and_windows_file_uris_decode_cleanly() {
        assert_eq!(decode_xml_entities("a&#0;b&#x00;c&amp;d"), "a&#0;b&#x00;c&d");
        assert_eq!(
            decode_windows_file_uri_str("file:///C:/Users/Alice/my%20doc.txt").as_deref(),
            Some(r"C:\Users\Alice\my doc.txt")
        );
        assert_eq!(
            decode_windows_file_uri_str("file://localhost/D:/data/a.bin").as_deref(),
            Some(r"D:\data\a.bin")
        );
        assert_eq!(
            decode_windows_file_uri_str("file://server/share/dir/file%201.txt").as_deref(),
            Some(r"\\server\share\dir\file 1.txt")
        );
        assert!(decode_windows_file_uri_str("file:///C:/bad%00file.txt").is_none());
        assert!(decode_windows_file_uri_str("file://server").is_none());
    }
}
