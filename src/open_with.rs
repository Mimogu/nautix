use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::custom_actions::{
    expand_shell_template, format_many_var_refs_for_ctx, format_var_ref_for_ctx,
};
#[cfg(test)]
use crate::custom_actions::{format_literal_for_ctx, format_many_literals_for_ctx, shell_quote};

const MAX_DESKTOP_SCAN_DEPTH: usize = 8;
const OPEN_WITH_CMD_TIMEOUT: Duration = Duration::from_secs(2);
const SET_DEFAULT_CMD_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_GIO_STDOUT_BYTES: usize = 512 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopApp {
    pub desktop_id: String,
    pub name: String,
    pub generic_name: String,
    pub exec: String,
    pub desktop_path: PathBuf,
    pub mime_types: Vec<String>,
    pub is_default: bool,
    pub is_recommended: bool,
    pub terminal: bool,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct GioMimeInfo {
    default_id: Option<String>,
    recommended: Vec<String>,
    registered: Vec<String>,
}

/// Detect the MIME type of `path` using `gio info -a standard::content-type` (bounded timeout),
/// falling back to a comprehensive extension table if `gio` is unavailable, times out, or fails.
pub fn detect_mime_type(path: &Path) -> String {
    if path.is_dir() {
        return "inode/directory".to_string();
    }

    if !crate::fs_ops::is_gvfs_path(path)
        && let Some(mime) = query_gio_content_type(path)
    {
        return mime;
    }

    detect_mime_type_from_extension(path)
}

fn query_gio_content_type(path: &Path) -> Option<String> {
    query_gio_content_type_with(Path::new("gio"), path, OPEN_WITH_CMD_TIMEOUT)
}

fn query_gio_content_type_with(gio_bin: &Path, path: &Path, timeout: Duration) -> Option<String> {
    let mut cmd = Command::new(gio_bin);
    cmd.env("LC_ALL", "C")
        .args(["info", "-a", "standard::content-type", "--"])
        .arg(path);

    let stdout_bytes =
        crate::fs_ops::run_command_output_with_timeout(&mut cmd, timeout, MAX_GIO_STDOUT_BYTES)?;
    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_gio_info_content_type(&stdout)
}

fn parse_gio_info_content_type(output: &str) -> Option<String> {
    for line in output.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("standard::content-type:") {
            let mime = rest.trim();
            if !mime.is_empty() {
                return Some(mime.to_string());
            }
        }
    }
    None
}

/// Pure extension-based MIME fallback table.
pub fn detect_mime_type_from_extension(path: &Path) -> String {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    let mime = match ext.as_str() {
        // Documents
        "pdf" => "application/pdf",
        "epub" => "application/epub+zip",
        "rtf" => "application/rtf",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "odt" => "application/vnd.oasis.opendocument.text",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ods" => "application/vnd.oasis.opendocument.spreadsheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        "odp" => "application/vnd.oasis.opendocument.presentation",

        // Images
        "png" => "image/png",
        "jpg" | "jpeg" | "jpe" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "svg" | "svgz" => "image/svg+xml",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        "tif" | "tiff" => "image/tiff",
        "avif" => "image/avif",
        "heic" | "heif" => "image/heif",
        "jxl" => "image/jxl",

        // Video
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "wmv" => "video/x-ms-wmv",
        "flv" => "video/x-flv",
        "ogv" => "video/ogg",

        // Audio
        "mp3" => "audio/mpeg",
        "flac" => "audio/flac",
        "ogg" | "oga" => "audio/ogg",
        "opus" => "audio/opus",
        "wav" => "audio/wav",
        "m4a" => "audio/mp4",
        "aac" => "audio/aac",
        "wma" => "audio/x-ms-wma",
        "mid" | "midi" => "audio/midi",

        // Archives
        "zip" => "application/zip",
        "tar" => "application/x-tar",
        "gz" | "tgz" => "application/gzip",
        "bz2" | "tbz2" => "application/x-bzip2",
        "xz" | "txz" => "application/x-xz",
        "zst" => "application/zstd",
        "7z" => "application/x-7z-compressed",
        "rar" => "application/vnd.rar",
        "deb" => "application/vnd.debian.binary-package",
        "rpm" => "application/x-rpm",
        "iso" => "application/x-iso9660-image",

        // Text / Code / Web
        "txt" | "log" | "cfg" | "conf" | "ini" => "text/plain",
        "md" | "markdown" => "text/markdown",
        "rs" => "text/rust",
        "py" | "pyw" => "text/x-python",
        "js" | "mjs" | "cjs" => "application/javascript",
        "ts" | "tsx" | "jsx" => "text/typescript",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/x-yaml",
        "xml" => "application/xml",
        "html" | "htm" => "text/html",
        "css" | "scss" | "sass" => "text/css",
        "csv" => "text/csv",
        "c" | "h" => "text/x-csrc",
        "cpp" | "cc" | "cxx" | "hpp" => "text/x-c++src",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "sh" | "bash" | "zsh" | "fish" => "application/x-shellscript",
        "sql" => "application/sql",
        "lua" => "text/x-lua",
        "rb" => "text/x-ruby",
        "php" => "application/x-php",

        _ => "application/octet-stream",
    };

    mime.to_string()
}

/// Standard categories shown in the Default Applications Manager UI.
pub fn default_app_categories() -> Vec<(&'static str, &'static str)> {
    vec![
        ("PDF", "application/pdf"),
        ("Images", "image/png"),
        ("Videos", "video/mp4"),
        ("Audio", "audio/mpeg"),
        ("Text / Code", "text/plain"),
        ("Archives", "application/zip"),
        ("HTML / Web", "text/html"),
    ]
}

/// Query the current default desktop ID (e.g. `org.gnome.Evince.desktop`) for a MIME type.
pub fn current_default_app(mime: &str) -> Option<String> {
    let mime = mime.trim();
    if mime.is_empty() || mime.starts_with('-') {
        return None;
    }

    if let Some(id) = query_gio_mime(mime).default_id {
        return Some(id);
    }

    let mut cmd = Command::new("xdg-mime");
    cmd.env("LC_ALL", "C").args(["query", "default", mime]);
    let stdout = crate::fs_ops::run_command_output_with_timeout(
        &mut cmd,
        OPEN_WITH_CMD_TIMEOUT,
        MAX_GIO_STDOUT_BYTES,
    )?;

    let id = String::from_utf8_lossy(&stdout).trim().to_string();
    if id.is_empty() { None } else { Some(id) }
}

/// Run a short control command (`gio mime` / `xdg-mime default`) with a strict process-group
/// timeout so a stalled D-Bus or filesystem call never freezes the UI thread.
fn run_status_cmd_with_timeout(cmd: &mut Command, timeout: Duration) -> Result<(), String> {
    #[cfg(unix)]
    use std::os::unix::process::CommandExt;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);

    let mut child = cmd.spawn().map_err(|e| format!("{e}"))?;

    #[cfg(unix)]
    let pid = child.id() as libc::pid_t;
    let deadline = Instant::now() + timeout;
    let mut sleep_ms = 5u64;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                return if status.success() {
                    Ok(())
                } else {
                    Err(format!(
                        "exited with status {}",
                        status
                            .code()
                            .map(|c| c.to_string())
                            .unwrap_or_else(|| "signal".to_owned())
                    ))
                };
            }
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    #[cfg(unix)]
                    if pid > 0 {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                            libc::kill(pid, libc::SIGKILL);
                        }
                    }
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("command timed out".to_owned());
                }
                let rem = deadline.saturating_duration_since(now);
                thread::sleep(Duration::from_millis(sleep_ms).min(rem));
                sleep_ms = (sleep_ms + 5).min(25);
            }
            Err(e) => return Err(format!("{e}")),
        }
    }
}

/// Persist the default application for `mime` via `gio mime`, with `xdg-mime default` fallback.
pub fn set_default_app(mime: &str, desktop_id: &str) -> Result<(), String> {
    let mime = mime.trim();
    let desktop_id = desktop_id.trim();
    if mime.is_empty() || mime.starts_with('-') {
        return Err("MIME type is empty or invalid".to_string());
    }
    if desktop_id.is_empty() || desktop_id.starts_with('-') {
        return Err("Desktop application ID is empty or invalid".to_string());
    }

    let mut gio_cmd = Command::new("gio");
    gio_cmd.env("LC_ALL", "C").args(["mime", "--", mime, desktop_id]);
    if run_status_cmd_with_timeout(&mut gio_cmd, SET_DEFAULT_CMD_TIMEOUT).is_ok() {
        return Ok(());
    }

    let mut xdg_cmd = Command::new("xdg-mime");
    xdg_cmd
        .env("LC_ALL", "C")
        .args(["default", desktop_id, mime]);
    run_status_cmd_with_timeout(&mut xdg_cmd, SET_DEFAULT_CMD_TIMEOUT)
        .map_err(|e| format!("Failed to set default app {desktop_id} for {mime}: {e}"))
}

/// Discover installed desktop applications for `mime`.
/// Current default and recommended apps appear first, followed by all other
/// non-NoDisplay apps sorted alphabetically.
pub fn discover_apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    let dirs = application_search_dirs();
    let mut gio_info = query_gio_mime(mime);
    if gio_info.default_id.is_none() && gio_info.recommended.is_empty() {
        gio_info = query_mimeapps_list(mime);
    }
    let mut apps = scan_desktop_dirs(&dirs);
    classify_and_sort_apps(&mut apps, mime, &gio_info);
    apps
}

/// Pure-Rust `mimeapps.list` fallback when `gio` is unavailable (e.g. minimal X11 Linux).
fn query_mimeapps_list(mime: &str) -> GioMimeInfo {
    let mut candidates = Vec::new();
    if let Some(cfg) = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        candidates.push(cfg.join("mimeapps.list"));
    } else if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".config/mimeapps.list"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/share/applications/mimeapps.list"));
    }
    candidates.push(PathBuf::from("/usr/share/applications/mimeapps.list"));

    let mut info = GioMimeInfo::default();
    for path in candidates {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        parse_mimeapps_list_into(&content, mime, &mut info);
    }
    info
}

fn parse_mimeapps_list_into(content: &str, target_mime: &str, info: &mut GioMimeInfo) {
    let mut section = "";
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            section = inner.trim();
            continue;
        }
        let Some((k, v)) = trimmed.split_once('=') else {
            continue;
        };
        if !k.trim().eq_ignore_ascii_case(target_mime) {
            continue;
        }
        for id in v.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            match section {
                "Default Applications" => {
                    if info.default_id.is_none() {
                        info.default_id = Some(id.to_owned());
                    }
                    if !info.recommended.iter().any(|r| r == id) {
                        info.recommended.push(id.to_owned());
                    }
                }
                "Added Associations" => {
                    if !info.recommended.iter().any(|r| r == id) {
                        info.recommended.push(id.to_owned());
                    }
                }
                _ => {}
            }
        }
    }
}

fn application_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if !dirs.contains(&p) {
            dirs.push(p);
        }
    };

    // Respect XDG_DATA_HOME (default ~/.local/share).
    if let Some(xdg_home) = std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
    {
        push_unique(xdg_home.join("applications"));
    } else if let Some(home) = dirs::home_dir() {
        push_unique(home.join(".local/share/applications"));
    }

    if let Some(home) = dirs::home_dir() {
        push_unique(home.join(".local/share/flatpak/exports/share/applications"));
    }

    // Respect XDG_DATA_DIRS, and always include standard system application dirs as fallbacks
    // so custom XDG_DATA_DIRS (e.g. AppImage/Flatpak/Nix/minimal X11) never hide system apps.
    if let Some(raw_dirs) = std::env::var_os("XDG_DATA_DIRS").filter(|v| !v.is_empty()) {
        for base in std::env::split_paths(&raw_dirs) {
            if base.is_absolute() {
                push_unique(base.join("applications"));
            }
        }
    }
    push_unique(PathBuf::from("/usr/local/share/applications"));
    push_unique(PathBuf::from("/usr/share/applications"));
    push_unique(PathBuf::from(
        "/var/lib/flatpak/exports/share/applications",
    ));
    push_unique(PathBuf::from("/var/lib/snapd/desktop/applications"));
    dirs
}

fn scan_desktop_dirs(search_dirs: &[PathBuf]) -> Vec<DesktopApp> {
    let mut seen_ids = HashSet::new();
    let mut visited_dirs = HashSet::new();
    let mut apps = Vec::new();

    for root in search_dirs {
        if !root.is_dir() {
            continue;
        }
        collect_desktop_files(root, root, 0, &mut visited_dirs, &mut seen_ids, &mut apps);
    }

    apps
}

fn collect_desktop_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    visited_dirs: &mut HashSet<(u64, u64)>,
    seen_ids: &mut HashSet<String>,
    out: &mut Vec<DesktopApp>,
) {
    if depth > MAX_DESKTOP_SCAN_DEPTH {
        return;
    }
    let Ok(dir_meta) = fs::metadata(dir) else {
        return;
    };
    #[cfg(unix)]
    if !visited_dirs.insert((dir_meta.dev(), dir_meta.ino())) {
        return;
    }
    #[cfg(not(unix))]
    let _ = (&dir_meta, &visited_dirs);

    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_desktop_files(root, &path, depth + 1, visited_dirs, seen_ids, out);
            continue;
        }

        if path.extension().and_then(|e| e.to_str()) != Some("desktop") {
            continue;
        }

        let Some(desktop_id) = desktop_id_from_path(root, &path) else {
            continue;
        };

        // Higher-priority directories (e.g. ~/.local/share/applications) shadow lower ones.
        if !seen_ids.insert(desktop_id.clone()) {
            continue;
        }

        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };

        if let Some(app) = parse_desktop_entry(&content, &desktop_id, &path) {
            out.push(app);
        }
    }
}

fn desktop_id_from_path(root: &Path, path: &Path) -> Option<String> {
    let rel = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("-"))
    }
}

fn is_executable_file(path: &Path) -> bool {
    crate::sys_caps::is_executable_file(path)
}

fn try_exec_available(try_exec: &str) -> bool {
    let trimmed = try_exec.trim();
    if trimmed.is_empty() {
        return true;
    }
    let p = Path::new(trimmed);
    if p.components().count() > 1 || p.is_absolute() {
        return is_executable_file(p);
    }
    if let Some(path_env) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_env) {
            if is_executable_file(&dir.join(trimmed)) {
                return true;
            }
        }
    }
    false
}

fn parse_desktop_entry(content: &str, desktop_id: &str, desktop_path: &Path) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut entry_type: Option<String> = None;
    let mut name: Option<String> = None;
    let mut generic_name = String::new();
    let mut exec: Option<String> = None;
    let mut try_exec: Option<String> = None;
    let mut mime_types = Vec::new();
    let mut no_display = false;
    let mut hidden = false;
    let mut terminal = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }

        if line.starts_with('[') && line.ends_with(']') {
            if line == "[Desktop Entry]" {
                in_desktop_entry = true;
            } else if in_desktop_entry {
                break;
            }
            continue;
        }

        if !in_desktop_entry {
            continue;
        }

        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();

        match key {
            "Type" => entry_type = Some(value.to_string()),
            "Name" => name = Some(value.to_string()),
            "GenericName" => generic_name = value.to_string(),
            "Exec" => exec = Some(value.to_string()),
            "TryExec" => try_exec = Some(value.to_string()),
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
            "Terminal" => terminal = value.eq_ignore_ascii_case("true"),
            "MimeType" => {
                mime_types = value
                    .split(';')
                    .map(str::trim)
                    .filter(|m| !m.is_empty())
                    .map(ToString::to_string)
                    .collect();
            }
            _ => {}
        }
    }

    if no_display || hidden {
        return None;
    }

    if let Some(ref t) = entry_type
        && t != "Application"
    {
        return None;
    }

    if let Some(ref te) = try_exec
        && !try_exec_available(te)
    {
        return None;
    }

    let name = name.filter(|s| !s.is_empty())?;
    let exec = exec.filter(|s| !s.is_empty())?;

    Some(DesktopApp {
        desktop_id: desktop_id.to_string(),
        name,
        generic_name,
        exec,
        desktop_path: desktop_path.to_path_buf(),
        mime_types,
        is_default: false,
        is_recommended: false,
        terminal,
    })
}

fn query_gio_mime(mime: &str) -> GioMimeInfo {
    let mime = mime.trim();
    if mime.is_empty() || mime.starts_with('-') {
        return GioMimeInfo::default();
    }

    let mut cmd = Command::new("gio");
    cmd.env("LC_ALL", "C").args(["mime", "--", mime]);
    let Some(stdout_bytes) = crate::fs_ops::run_command_output_with_timeout(
        &mut cmd,
        OPEN_WITH_CMD_TIMEOUT,
        MAX_GIO_STDOUT_BYTES,
    ) else {
        return GioMimeInfo::default();
    };

    let stdout = String::from_utf8_lossy(&stdout_bytes);
    parse_gio_mime_output(&stdout)
}

fn parse_gio_mime_output(output: &str) -> GioMimeInfo {
    #[derive(Copy, Clone, PartialEq, Eq)]
    enum Section {
        None,
        Registered,
        Recommended,
    }

    let mut info = GioMimeInfo::default();
    let mut section = Section::None;

    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if trimmed.starts_with("Default application") {
            if let Some((_, rhs)) = trimmed.split_once(':') {
                let id = rhs.trim();
                if !id.is_empty() && id.ends_with(".desktop") {
                    info.default_id = Some(id.to_string());
                }
            }
            section = Section::None;
        } else if trimmed.starts_with("Registered applications") {
            section = Section::Registered;
        } else if trimmed.starts_with("Recommended applications") {
            section = Section::Recommended;
        } else if raw_line.starts_with('\t') || raw_line.starts_with(' ') {
            if trimmed.ends_with(".desktop") {
                match section {
                    Section::Registered => info.registered.push(trimmed.to_string()),
                    Section::Recommended => info.recommended.push(trimmed.to_string()),
                    Section::None => {}
                }
            }
        } else {
            section = Section::None;
        }
    }

    info
}

fn app_supports_mime(app: &DesktopApp, mime: &str) -> bool {
    if mime.is_empty() {
        return false;
    }
    let mime_lower = mime.to_ascii_lowercase();
    let major_wildcard = mime_lower
        .split_once('/')
        .map(|(major, _)| format!("{major}/*"));

    app.mime_types.iter().any(|m| {
        let m_lower = m.to_ascii_lowercase();
        m_lower == mime_lower
            || major_wildcard.as_deref() == Some(m_lower.as_str())
            || m_lower == "*/*"
    })
}

fn classify_and_sort_apps(apps: &mut [DesktopApp], mime: &str, gio_info: &GioMimeInfo) {
    let rec_rank: HashMap<&str, usize> = gio_info
        .recommended
        .iter()
        .enumerate()
        .map(|(idx, id)| (id.as_str(), idx))
        .collect();
    let reg_set: HashSet<&str> = gio_info.registered.iter().map(String::as_str).collect();

    for app in apps.iter_mut() {
        app.is_default = gio_info.default_id.as_deref() == Some(app.desktop_id.as_str());
        app.is_recommended = app.is_default
            || rec_rank.contains_key(app.desktop_id.as_str())
            || reg_set.contains(app.desktop_id.as_str())
            || app_supports_mime(app, mime);
    }

    apps.sort_by(|a, b| {
        b.is_default
            .cmp(&a.is_default)
            .then_with(|| b.is_recommended.cmp(&a.is_recommended))
            .then_with(|| {
                let ra = rec_rank.get(a.desktop_id.as_str()).copied().unwrap_or(usize::MAX);
                let rb = rec_rank.get(b.desktop_id.as_str()).copied().unwrap_or(usize::MAX);
                ra.cmp(&rb)
            })
            .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            .then_with(|| a.desktop_id.cmp(&b.desktop_id))
    });
}

fn find_terminal_wrapper() -> Option<(String, &'static [&'static str])> {
    let caps = crate::sys_caps::current();
    if let Some(bin) = caps.terminals.preferred_terminal("") {
        let flags = crate::sys_caps::TerminalCaps::exec_wrapper_flags(&bin);
        return Some((bin, flags));
    }
    if try_exec_available("x-terminal-emulator") {
        return Some(("x-terminal-emulator".to_owned(), &["-e"]));
    }
    None
}

fn spawn_exec_fallback(app: &DesktopApp, paths: &[PathBuf]) -> Result<(), String> {
    let args = build_exec_fallback_os_args(app, paths)?;
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| format!("Empty Exec command for {}", app.name))?;

    let mut fallback = if app.terminal
        && let Some((term_bin, term_flags)) = find_terminal_wrapper()
    {
        let mut c = Command::new(&term_bin);
        c.args(term_flags).arg(program).args(rest);
        c
    } else {
        let mut c = Command::new(program);
        c.args(rest);
        c
    };

    if let Some(cwd) = first_target_parent_dir(paths) {
        fallback.current_dir(cwd);
    }

    fallback
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::fs_ops::spawn_detached(&mut fallback)
        .map_err(|e| format!("Failed to launch {}: {e}", app.name))?;

    Ok(())
}

/// Launch `paths` with `app`, preferring `gio launch <desktop_path> <paths...>`
/// (which natively handles Flatpak `--file-forwarding @@u %U @@` and paths with spaces),
/// falling back to direct `Exec=` tokenization if `gio` cannot be spawned OR exits non-zero.
///
/// Always returns immediately without blocking the UI thread.
pub fn launch_with_desktop_app(app: &DesktopApp, paths: &[PathBuf]) -> Result<(), String> {
    launch_with_desktop_app_using(Path::new("gio"), app, paths)
}

fn launch_with_desktop_app_using(
    gio_bin: &Path,
    app: &DesktopApp,
    paths: &[PathBuf],
) -> Result<(), String> {
    if app.desktop_path.is_file() {
        let mut cmd = Command::new(gio_bin);
        cmd.args(["launch", "--"])
            .arg(&app.desktop_path)
            .args(paths)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        if let Some(cwd) = first_target_parent_dir(paths) {
            cmd.current_dir(cwd);
        }

        if let Ok(mut child) = cmd.spawn() {
            // Monitor `gio launch` off-thread: reap it cleanly and automatically fall back
            // to `Exec=` if `gio launch` exits non-zero.
            let app_clone = app.clone();
            let paths_clone = paths.to_vec();
            let _ = thread::Builder::new()
                .name("nautix-gio-launch".to_owned())
                .spawn(move || {
                    if let Ok(status) = child.wait()
                        && !status.success()
                    {
                        let _ = spawn_exec_fallback(&app_clone, &paths_clone);
                    }
                });
            return Ok(());
        }
    }

    spawn_exec_fallback(app, paths)
}

fn build_exec_fallback_os_args(
    app: &DesktopApp,
    paths: &[PathBuf],
) -> Result<Vec<OsString>, String> {
    let tokens = tokenize_desktop_exec(&app.exec);
    if tokens.is_empty() {
        return Err(format!("Invalid Exec line for {}", app.name));
    }

    let has_file_forwarding = tokens.iter().any(|t| t == "--file-forwarding");
    let mut out: Vec<OsString> = Vec::new();
    let mut consumed_paths = false;

    for token in tokens {
        // Preserve Flatpak `--file-forwarding` `@@`/`@@u` delimiters when forwarding paths;
        // drop them only when `--file-forwarding` is absent or there are no paths to forward.
        if token == "@@" || token == "@@u" {
            if has_file_forwarding && !paths.is_empty() {
                out.push(OsString::from(token));
            }
            continue;
        }

        match token.as_str() {
            "%f" => {
                consumed_paths = true;
                if let Some(first) = paths.first() {
                    out.push(first.as_os_str().to_os_string());
                }
            }
            "%F" => {
                consumed_paths = true;
                for p in paths {
                    out.push(p.as_os_str().to_os_string());
                }
            }
            "%u" => {
                consumed_paths = true;
                if let Some(first) = paths.first() {
                    out.push(OsString::from(path_to_file_uri(first)));
                }
            }
            "%U" => {
                consumed_paths = true;
                for p in paths {
                    out.push(OsString::from(path_to_file_uri(p)));
                }
            }
            "%c" => out.push(OsString::from(&app.name)),
            "%k" => out.push(app.desktop_path.as_os_str().to_os_string()),
            "%i" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            _ => {
                let expanded =
                    expand_inline_desktop_codes(&token, app, paths, &mut consumed_paths);
                if !expanded.is_empty() {
                    out.push(OsString::from(expanded));
                }
            }
        }
    }

    if !consumed_paths {
        for p in paths {
            out.push(p.as_os_str().to_os_string());
        }
    }

    Ok(out)
}

fn expand_inline_desktop_codes(
    token: &str,
    app: &DesktopApp,
    paths: &[PathBuf],
    consumed_paths: &mut bool,
) -> String {
    let mut result = String::with_capacity(token.len());
    let mut chars = token.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '%' {
            if let Some(&next) = chars.peek() {
                chars.next();
                match next {
                    '%' => result.push('%'),
                    'f' => {
                        *consumed_paths = true;
                        if let Some(first) = paths.first() {
                            result.push_str(&first.to_string_lossy());
                        }
                    }
                    'u' => {
                        *consumed_paths = true;
                        if let Some(first) = paths.first() {
                            result.push_str(&path_to_file_uri(first));
                        }
                    }
                    'c' => result.push_str(&app.name),
                    'k' => result.push_str(&app.desktop_path.to_string_lossy()),
                    'F' | 'U' | 'i' | 'd' | 'D' | 'n' | 'N' | 'v' | 'm' => {}
                    other => {
                        result.push('%');
                        result.push(other);
                    }
                }
            } else {
                result.push('%');
            }
        } else {
            result.push(ch);
        }
    }

    result
}

fn tokenize_desktop_exec(exec: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_token = false;

    for ch in exec.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            has_token = true;
            continue;
        }

        match ch {
            '\\' if !in_single => {
                escaped = true;
                has_token = true;
            }
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    tokens.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }

    if has_token {
        tokens.push(current);
    }

    tokens
}

/// Convert `path` to an RFC 8089 `file://` URI using raw OS bytes (preserving non-UTF-8 paths).
fn path_to_file_uri(path: &Path) -> String {
    #[cfg(unix)]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Borrowed(path.as_os_str().as_bytes());
    #[cfg(not(unix))]
    let raw_bytes: std::borrow::Cow<'_, [u8]> =
        std::borrow::Cow::Owned(path.to_string_lossy().replace('\\', "/").into_bytes());
    let bytes = raw_bytes.as_ref();
    let mut encoded = String::from("file://");
    for &byte in bytes {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(byte as char);
            }
            b => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    encoded
}

fn first_target_parent_dir(paths: &[PathBuf]) -> Option<PathBuf> {
    let first = paths.first()?;
    if let Some(parent) = first.parent()
        && !parent.as_os_str().is_empty()
        && parent.is_dir()
    {
        return Some(parent.to_path_buf());
    }
    if first.is_dir() {
        return Some(first.clone());
    }
    None
}

/// Build an injection-proof `sh -c` `Command` for `launch_with_custom_command`, passing paths
/// and URIs via positional args (`"$@"`) and `OsString` environment variables rather than
/// interpolating untrusted path bytes into the shell script.
fn build_custom_sh_command(cmd_template: &str, paths: &[PathBuf]) -> Command {
    let mut uri_vars = Vec::with_capacity(paths.len());
    let mut envs: Vec<(String, OsString)> = Vec::new();

    if let Some(first) = paths.first() {
        envs.push(("_NAUTIX_F".to_owned(), first.as_os_str().to_os_string()));
        envs.push((
            "_NAUTIX_U".to_owned(),
            OsString::from(path_to_file_uri(first)),
        ));
    }

    for (idx, p) in paths.iter().enumerate() {
        let var = format!("_NAUTIX_U_{idx}");
        uri_vars.push(var.clone());
        envs.push((var, OsString::from(path_to_file_uri(p))));
    }

    let has_first = !paths.is_empty();
    let (mut script, used_placeholder) =
        expand_shell_template(cmd_template, &['f', 'F', 'u', 'U'], |code, ctx| match code {
            'f' => {
                if has_first {
                    format_var_ref_for_ctx("_NAUTIX_F", ctx)
                } else {
                    String::new()
                }
            }
            'F' => {
                if has_first {
                    format_many_var_refs_for_ctx(&[], true, ctx)
                } else {
                    String::new()
                }
            }
            'u' => {
                if has_first {
                    format_var_ref_for_ctx("_NAUTIX_U", ctx)
                } else {
                    String::new()
                }
            }
            'U' => format_many_var_refs_for_ctx(&uri_vars, false, ctx),
            _ => String::new(),
        });

    if !used_placeholder && has_first {
        script.push_str(" \"$@\"");
    }

    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&script)
        .arg("nautix-open-with")
        .args(paths)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    if let Some(cwd) = first_target_parent_dir(paths) {
        cmd.current_dir(cwd);
    }
    cmd
}

/// Launch `paths` using a user-supplied command template (supporting `%f`/`%F`/`%u`/`%U`
/// or appending paths safely via positional arguments).
pub fn launch_with_custom_command(cmd_template: &str, paths: &[PathBuf]) -> Result<(), String> {
    let trimmed = cmd_template.trim();
    if trimmed.is_empty() {
        return Err("Custom command cannot be empty".to_string());
    }

    let mut cmd = build_custom_sh_command(trimmed, paths);
    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to launch custom command: {e}"))?;

    Ok(())
}

/// Ensures relative `-`-prefixed paths cannot be parsed as CLI flags by external tools.
fn safe_external_path(path: &Path) -> PathBuf {
    if !path.is_absolute()
        && let Some(first) = path.as_os_str().to_str()
        && first.starts_with('-')
    {
        return Path::new(".").join(path);
    }
    path.to_path_buf()
}

/// Launch an external GUI tool (e.g. `ark`, `file-roller`, `meld`, `kdiff3`, `code`) detached
/// with optional extra arguments, `paths`, and working directory.
pub fn launch_external_tool_with_args(
    bin: &str,
    extra_args: &[&str],
    paths: &[PathBuf],
    cwd: Option<&Path>,
) -> Result<(), String> {
    let trimmed = bin.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') {
        return Err("External tool command is empty or invalid".to_owned());
    }

    let safe_paths: Vec<PathBuf> = paths.iter().map(|p| safe_external_path(p)).collect();
    let mut cmd = Command::new(trimmed);
    cmd.args(extra_args);
    if !safe_paths.is_empty() {
        cmd.arg("--").args(&safe_paths);
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(dir) = cwd.filter(|d| d.is_dir()) {
        cmd.current_dir(dir);
    } else if let Some(dir) = first_target_parent_dir(paths) {
        cmd.current_dir(dir);
    }

    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to launch {trimmed}: {e}"))?;
    Ok(())
}

/// Launch an external GUI tool (e.g. GUI archive manager `ark` or diff tool `meld`) detached.
pub fn launch_external_tool(
    bin: &str,
    paths: &[PathBuf],
    cwd: Option<&Path>,
) -> Result<(), String> {
    launch_external_tool_with_args(bin, &[], paths, cwd)
}

/// Launch an external diff tool comparing `left` and `right` (passing `--diff` for VS Code/Codium).
pub fn launch_external_diff(
    bin: &str,
    left: &Path,
    right: &Path,
    cwd: Option<&Path>,
) -> Result<(), String> {
    let base = Path::new(bin.trim())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(bin.trim());
    let extra: &[&str] = match base {
        "code" | "codium" => &["--diff"],
        _ => &[],
    };
    launch_external_tool_with_args(bin, extra, &[left.to_path_buf(), right.to_path_buf()], cwd)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::ffi::OsStr;

    fn build_exec_fallback_args(app: &DesktopApp, paths: &[PathBuf]) -> Result<Vec<String>, String> {
        let os_args = build_exec_fallback_os_args(app, paths)?;
        Ok(os_args
            .into_iter()
            .map(|s| s.to_string_lossy().into_owned())
            .collect())
    }

    fn expand_custom_command(cmd_template: &str, paths: &[PathBuf]) -> String {
        let (mut out, used_placeholder) =
            expand_shell_template(cmd_template, &['f', 'F', 'u', 'U'], |code, ctx| match code {
                'f' => paths
                    .first()
                    .map(|p| format_literal_for_ctx(&p.to_string_lossy(), ctx))
                    .unwrap_or_default(),
                'F' => {
                    let vals: Vec<String> = paths
                        .iter()
                        .map(|p| p.to_string_lossy().into_owned())
                        .collect();
                    format_many_literals_for_ctx(&vals, ctx)
                }
                'u' => paths
                    .first()
                    .map(|p| format_literal_for_ctx(&path_to_file_uri(p), ctx))
                    .unwrap_or_default(),
                'U' => {
                    let vals: Vec<String> = paths.iter().map(|p| path_to_file_uri(p)).collect();
                    format_many_literals_for_ctx(&vals, ctx)
                }
                _ => String::new(),
            });

        if !used_placeholder && !paths.is_empty() {
            for p in paths {
                out.push(' ');
                out.push_str(&shell_quote(&p.to_string_lossy()));
            }
        }

        out
    }

    #[test]
    fn mime_extension_fallback_covers_common_types() {
        assert_eq!(
            detect_mime_type_from_extension(Path::new("/tmp/doc.PDF")),
            "application/pdf"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("photo.jpg")),
            "image/jpeg"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("clip.mkv")),
            "video/x-matroska"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("song.flac")),
            "audio/flac"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("archive.7z")),
            "application/x-7z-compressed"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("main.rs")),
            "text/rust"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("index.html")),
            "text/html"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("data.json")),
            "application/json"
        );
        assert_eq!(
            detect_mime_type_from_extension(Path::new("unknown.xyz123")),
            "application/octet-stream"
        );
    }

    #[test]
    fn parse_gio_info_extracts_content_type() {
        let sample = "\
uri: file:///home/user/Cargo.toml
local path: /home/user/Cargo.toml
attributes:
  standard::content-type: application/toml
";
        assert_eq!(
            parse_gio_info_content_type(sample).as_deref(),
            Some("application/toml")
        );
    }

    #[test]
    fn query_gio_content_type_times_out_cleanly() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-openwith-timeout-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let hung_gio = dir.join("hung-gio.sh");
        fs::write(&hung_gio, "#!/bin/sh\nsleep 30\n").unwrap();
        fs::set_permissions(&hung_gio, fs::Permissions::from_mode(0o755)).unwrap();
        let sample = dir.join("doc.txt");
        fs::write(&sample, b"hi").unwrap();

        let t0 = Instant::now();
        let res = query_gio_content_type_with(&hung_gio, &sample, Duration::from_millis(120));
        assert!(res.is_none());
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "hung gio must time out quickly, took {:?}",
            t0.elapsed()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_gio_mime_handles_default_registered_and_recommended() {
        let sample = "\
Default application for \u{201c}text/plain\u{201d}: geany.desktop
Registered applications:
\tgeany.desktop
\tvim.desktop
Recommended applications:
\tgeany.desktop
\tmicro.desktop
";
        let info = parse_gio_mime_output(sample);
        assert_eq!(info.default_id.as_deref(), Some("geany.desktop"));
        assert_eq!(info.registered, vec!["geany.desktop", "vim.desktop"]);
        assert_eq!(info.recommended, vec!["geany.desktop", "micro.desktop"]);
    }

    #[test]
    fn parse_desktop_entry_extracts_fields_respects_tryexec_and_terminal() {
        let content = "\
[Desktop Entry]
Type=Application
Name=Visual Studio Code
GenericName=Text Editor
Exec=/usr/bin/code --new-window %F
MimeType=text/plain;inode/directory;
NoDisplay=false
Terminal=true

[Desktop Action new-empty-window]
Name=New Empty Window
Exec=/usr/bin/code --new-window
";
        let app = parse_desktop_entry(
            content,
            "code.desktop",
            Path::new("/usr/share/applications/code.desktop"),
        )
        .expect("should parse valid desktop entry");

        assert_eq!(app.desktop_id, "code.desktop");
        assert_eq!(app.name, "Visual Studio Code");
        assert_eq!(app.generic_name, "Text Editor");
        assert_eq!(app.exec, "/usr/bin/code --new-window %F");
        assert_eq!(app.mime_types, vec!["text/plain", "inode/directory"]);
        assert!(app.terminal);

        // Missing TryExec must filter out the desktop entry.
        let missing_try = "\
[Desktop Entry]
Type=Application
Name=GhostApp
TryExec=/definitely/missing/binary/nautix_nope
Exec=/definitely/missing/binary/nautix_nope %f
";
        assert!(
            parse_desktop_entry(
                missing_try,
                "ghost.desktop",
                Path::new("/tmp/ghost.desktop")
            )
            .is_none()
        );

        // Present TryExec (e.g. `sh`) keeps the entry.
        let present_try = "\
[Desktop Entry]
Type=Application
Name=ShellApp
TryExec=sh
Exec=sh -c true
";
        assert!(
            parse_desktop_entry(
                present_try,
                "shell.desktop",
                Path::new("/tmp/shell.desktop")
            )
            .is_some()
        );
    }

    #[test]
    fn parse_desktop_entry_skips_nodisplay_and_hidden() {
        let nodisplay =
            "[Desktop Entry]\nType=Application\nName=Helper\nExec=helper %f\nNoDisplay=true\n";
        assert!(
            parse_desktop_entry(nodisplay, "h.desktop", Path::new("/tmp/h.desktop")).is_none()
        );

        let hidden = "[Desktop Entry]\nType=Application\nName=Hidden\nExec=hidden\nHidden=true\n";
        assert!(parse_desktop_entry(hidden, "x.desktop", Path::new("/tmp/x.desktop")).is_none());
    }

    #[test]
    fn classify_and_sort_orders_default_then_recommended_then_alpha() {
        let mut apps = vec![
            DesktopApp {
                desktop_id: "zeta.desktop".into(),
                name: "Zeta".into(),
                generic_name: String::new(),
                exec: "zeta %f".into(),
                desktop_path: PathBuf::from("/usr/share/applications/zeta.desktop"),
                mime_types: vec![],
                is_default: false,
                is_recommended: false,
                terminal: false,
            },
            DesktopApp {
                desktop_id: "alpha.desktop".into(),
                name: "Alpha".into(),
                generic_name: String::new(),
                exec: "alpha %f".into(),
                desktop_path: PathBuf::from("/usr/share/applications/alpha.desktop"),
                mime_types: vec![],
                is_default: false,
                is_recommended: false,
                terminal: false,
            },
            DesktopApp {
                desktop_id: "rec.desktop".into(),
                name: "Viewer".into(),
                generic_name: String::new(),
                exec: "viewer %f".into(),
                desktop_path: PathBuf::from("/usr/share/applications/rec.desktop"),
                mime_types: vec!["image/*".into()],
                is_default: false,
                is_recommended: false,
                terminal: false,
            },
            DesktopApp {
                desktop_id: "def.desktop".into(),
                name: "DefaultApp".into(),
                generic_name: String::new(),
                exec: "def %f".into(),
                desktop_path: PathBuf::from("/usr/share/applications/def.desktop"),
                mime_types: vec!["image/png".into()],
                is_default: false,
                is_recommended: false,
                terminal: false,
            },
        ];

        let gio_info = GioMimeInfo {
            default_id: Some("def.desktop".into()),
            recommended: vec!["def.desktop".into(), "rec.desktop".into()],
            registered: vec![],
        };

        classify_and_sort_apps(&mut apps, "image/png", &gio_info);

        let ids: Vec<&str> = apps.iter().map(|a| a.desktop_id.as_str()).collect();
        assert_eq!(
            ids,
            vec!["def.desktop", "rec.desktop", "alpha.desktop", "zeta.desktop"]
        );
        assert!(apps[0].is_default && apps[0].is_recommended);
        assert!(!apps[1].is_default && apps[1].is_recommended);
        assert!(!apps[2].is_default && !apps[2].is_recommended);
    }

    #[test]
    fn exec_fallback_preserves_flatpak_file_forwarding_delimiters() {
        let app = DesktopApp {
            desktop_id: "org.videolan.VLC.desktop".into(),
            name: "VLC".into(),
            generic_name: "Media Player".into(),
            exec:
                "/usr/bin/flatpak run --branch=stable --file-forwarding org.videolan.VLC @@u %U @@"
                    .into(),
            desktop_path: PathBuf::from(
                "/var/lib/flatpak/exports/share/applications/org.videolan.VLC.desktop",
            ),
            mime_types: vec!["video/mp4".into()],
            is_default: false,
            is_recommended: true,
            terminal: false,
        };

        let args = build_exec_fallback_args(&app, &[PathBuf::from("/media/My USB/movie 1.mp4")])
            .expect("should build args");

        assert_eq!(
            args,
            vec![
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--file-forwarding",
                "org.videolan.VLC",
                "@@u",
                "file:///media/My%20USB/movie%201.mp4",
                "@@",
            ]
        );

        // When no paths are passed, drop `@@u` / `@@`.
        let empty_args = build_exec_fallback_args(&app, &[]).expect("should build empty args");
        assert_eq!(
            empty_args,
            vec![
                "/usr/bin/flatpak",
                "run",
                "--branch=stable",
                "--file-forwarding",
                "org.videolan.VLC",
            ]
        );
    }

    #[test]
    fn path_to_file_uri_preserves_non_utf8_bytes() {
        let raw_path = Path::new(OsStr::from_bytes(b"/tmp/raw\xffbyte.txt"));
        assert_eq!(path_to_file_uri(raw_path), "file:///tmp/raw%FFbyte.txt");
    }

    #[test]
    fn custom_command_expansion_supports_placeholders_and_appending() {
        let paths = vec![
            PathBuf::from("/tmp/a b.txt"),
            PathBuf::from("/tmp/it's.txt"),
        ];

        let with_f = expand_custom_command("mpv --fs %f", &paths);
        assert_eq!(with_f, "mpv --fs '/tmp/a b.txt'");

        let with_big_f = expand_custom_command("code %F", &paths);
        assert_eq!(with_big_f, "code '/tmp/a b.txt' '/tmp/it'\\''s.txt'");

        let appended = expand_custom_command("geany", &paths);
        assert_eq!(appended, "geany '/tmp/a b.txt' '/tmp/it'\\''s.txt'");
    }

    #[test]
    fn default_categories_include_expected_mimes() {
        let cats = default_app_categories();
        assert!(cats.iter().any(|(_, m)| *m == "application/pdf"));
        assert!(cats.iter().any(|(_, m)| *m == "image/png"));
        assert!(cats.iter().any(|(_, m)| *m == "video/mp4"));
        assert!(cats.iter().any(|(_, m)| *m == "audio/mpeg"));
        assert!(cats.iter().any(|(_, m)| *m == "text/plain"));
        assert!(cats.iter().any(|(_, m)| *m == "application/zip"));
        assert!(cats.iter().any(|(_, m)| *m == "text/html"));
    }

    #[test]
    fn custom_command_quoted_and_subshell_placeholders_block_injection_and_set_cwd() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let paths = vec![PathBuf::from("/tmp/$(id).txt")];
        let expanded = expand_custom_command(r#"echo "%f" '%f' "%u" "%U""#, &paths);
        assert_eq!(
            expanded,
            "echo '/tmp/$(id).txt' '/tmp/$(id).txt' 'file:///tmp/%24%28id%29.txt' 'file:///tmp/%24%28id%29.txt'"
        );

        let cases: &[(&str, &str)] = &[
            (r#"printf '%s' "%f""#, "/tmp/$(id).txt"),
            (r#"printf '%s' "$(basename %f)""#, "$(id).txt"),
            (r#"printf '%s' "$(basename "%f")""#, "$(id).txt"),
            (r#"printf '%s' "${UNSET:-%f}""#, "/tmp/$(id).txt"),
            ("printf '%s' \"`basename %f`\"", "$(id).txt"),
        ];
        for &(tpl, expected) in cases {
            let mut cmd = build_custom_sh_command(tpl, &paths);
            cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
            let out = cmd.output().unwrap();
            assert_eq!(
                String::from_utf8_lossy(&out.stdout),
                expected,
                "custom command injection check failed for `{tpl}`"
            );
        }

        // Verify `build_custom_sh_command` sets current_dir to first target's parent directory.
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-openwith-cwd-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("item.txt");
        fs::write(&file, b"ok").unwrap();

        let mut cwd_cmd = build_custom_sh_command("pwd", std::slice::from_ref(&file));
        cwd_cmd.stdout(Stdio::piped());
        let out = cwd_cmd.output().unwrap();
        let canon = fs::canonicalize(&dir).unwrap_or(dir.clone());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            canon.to_string_lossy()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn desktop_scanner_handles_cyclic_symlinks_without_stack_overflow() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-openwith-cycle-{}-{nanos}",
            std::process::id()
        ));
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        std::os::unix::fs::symlink(&dir, sub.join("loop_back")).unwrap();
        fs::write(
            sub.join("demo.desktop"),
            "[Desktop Entry]\nType=Application\nName=DemoApp\nExec=demo %f\n",
        )
        .unwrap();

        let apps = scan_desktop_dirs(std::slice::from_ref(&dir));
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].name, "DemoApp");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_with_desktop_app_is_non_blocking_and_falls_back_on_missing_or_failing_gio() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-openwith-nonblock-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let desktop_file = dir.join("slow.desktop");
        fs::write(
            &desktop_file,
            "[Desktop Entry]\nType=Application\nName=SlowApp\nExec=true %f\n",
        )
        .unwrap();

        // Fake `gio` that takes 1s before exiting 0: launch must return immediately (non-blocking).
        let slow_gio = dir.join("fake-gio.sh");
        let gio_marker = dir.join("gio-called");
        fs::write(
            &slow_gio,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nsleep 1\nexit 0\n",
                gio_marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&slow_gio, fs::Permissions::from_mode(0o755)).unwrap();

        let app = DesktopApp {
            desktop_id: "slow.desktop".into(),
            desktop_path: desktop_file.clone(),
            name: "SlowApp".into(),
            generic_name: String::new(),
            exec: "true %f".into(),
            mime_types: Vec::new(),
            is_default: false,
            is_recommended: false,
            terminal: false,
        };
        let target = dir.join("sample.txt");
        fs::write(&target, b"hello").unwrap();

        let start = Instant::now();
        launch_with_desktop_app_using(&slow_gio, &app, std::slice::from_ref(&target))
            .expect("detached gio launch should succeed immediately");
        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(500),
            "launch_with_desktop_app must not block UI thread; took {elapsed:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !gio_marker.exists() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(gio_marker.exists(), "detached gio launch should have executed");

        // When `gio` exits non-zero, background watcher must fall back to Exec= tokenization!
        let failing_gio = dir.join("fail-gio.sh");
        fs::write(&failing_gio, "#!/bin/sh\nexit 1\n").unwrap();
        fs::set_permissions(&failing_gio, fs::Permissions::from_mode(0o755)).unwrap();

        let fail_fallback_marker = dir.join("fail-fallback-called");
        let fail_fallback_app = DesktopApp {
            desktop_id: "fail-fallback.desktop".into(),
            desktop_path: desktop_file.clone(),
            name: "FailFallbackApp".into(),
            generic_name: String::new(),
            exec: format!(
                "sh -c 'echo \"$1\" > \"{}\"' sh %f",
                fail_fallback_marker.display()
            ),
            mime_types: Vec::new(),
            is_default: false,
            is_recommended: false,
            terminal: false,
        };
        launch_with_desktop_app_using(
            &failing_gio,
            &fail_fallback_app,
            std::slice::from_ref(&target),
        )
        .expect("launch with failing gio should succeed and fall back");

        let deadline_fail = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline_fail && !fail_fallback_marker.exists() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            fail_fallback_marker.exists(),
            "Exec fallback should have executed when gio exited non-zero"
        );

        // When `gio` binary is missing, falls back cleanly to Exec= tokenization (non-blocking).
        let fallback_marker = dir.join("fallback-called");
        let fallback_app = DesktopApp {
            desktop_id: "fallback.desktop".into(),
            desktop_path: desktop_file,
            name: "FallbackApp".into(),
            generic_name: String::new(),
            exec: format!(
                "sh -c 'echo \"$1\" > \"{}\"' sh %f",
                fallback_marker.display()
            ),
            mime_types: Vec::new(),
            is_default: false,
            is_recommended: false,
            terminal: false,
        };
        let missing_gio = dir.join("does-not-exist-gio");
        launch_with_desktop_app_using(&missing_gio, &fallback_app, std::slice::from_ref(&target))
            .expect("Exec fallback should succeed when gio is unavailable");

        let deadline2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline2 && !fallback_marker.exists() {
            thread::sleep(Duration::from_millis(15));
        }
        assert!(
            fallback_marker.exists(),
            "Exec fallback should have executed when gio was missing"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn launch_external_tool_and_diff_spawn_detached_with_paths_and_cwd() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-openwith-exttool-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let marker = dir.join("out.txt");
        let marker_tmp = dir.join("invoked.tmp");
        let fake_tool = dir.join("code");
        fs::write(
            &fake_tool,
            format!(
                "#!/bin/sh\npwd > '{}'\nprintf '%s\\n' \"$@\" >> '{}'\nmv '{}' '{}'\n",
                marker_tmp.display(),
                marker_tmp.display(),
                marker_tmp.display(),
                marker.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&fake_tool, fs::Permissions::from_mode(0o755)).unwrap();

        let left = dir.join("a.txt");
        let right = dir.join("b.txt");
        fs::write(&left, b"1").unwrap();
        fs::write(&right, b"2").unwrap();

        assert!(launch_external_tool("", &[], None).is_err());
        assert!(launch_external_tool("-bad", &[], None).is_err());

        launch_external_diff(
            &fake_tool.to_string_lossy(),
            &left,
            &right,
            Some(&dir),
        )
        .expect("external diff spawn should succeed");

        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !marker.exists() {
            thread::sleep(Duration::from_millis(15));
        }
        let body = fs::read_to_string(&marker).unwrap_or_default();
        assert!(body.contains("--diff"), "code diff must pass --diff: {body}");
        assert!(body.contains("a.txt") && body.contains("b.txt"));

        let _ = fs::remove_dir_all(&dir);
    }
}
