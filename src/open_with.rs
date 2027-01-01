use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const MAX_DESKTOP_SCAN_DEPTH: usize = 8;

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
}

#[derive(Debug, Default, PartialEq, Eq)]
struct GioMimeInfo {
    default_id: Option<String>,
    recommended: Vec<String>,
    registered: Vec<String>,
}

/// Detect the MIME type of `path` using `gio info -a standard::content-type`,
/// falling back to a comprehensive extension table if `gio` is unavailable or fails.
pub fn detect_mime_type(path: &Path) -> String {
    if path.is_dir() {
        return "inode/directory".to_string();
    }

    if let Some(mime) = query_gio_content_type(path) {
        return mime;
    }

    detect_mime_type_from_extension(path)
}

fn query_gio_content_type(path: &Path) -> Option<String> {
    let output = Command::new("gio")
        .env("LC_ALL", "C")
        .args(["info", "-a", "standard::content-type", "--"])
        .arg(path)
        .stdin(Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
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
        "rb" => "application/x-ruby",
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

    let output = Command::new("xdg-mime")
        .env("LC_ALL", "C")
        .args(["query", "default", mime])
        .stdin(Stdio::null())
        .output()
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let id = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if id.is_empty() { None } else { Some(id) }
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

    let gio_res = Command::new("gio")
        .env("LC_ALL", "C")
        .args(["mime", "--", mime, desktop_id])
        .stdin(Stdio::null())
        .output();

    match gio_res {
        Ok(out) if out.status.success() => return Ok(()),
        _ => {}
    }

    let xdg_res = Command::new("xdg-mime")
        .env("LC_ALL", "C")
        .args(["default", desktop_id, mime])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run gio/xdg-mime: {e}"))?;

    if xdg_res.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&xdg_res.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            format!("Failed to set default app {desktop_id} for {mime}")
        } else {
            format!("Failed to set default app: {stderr}")
        })
    }
}

/// Discover installed desktop applications for `mime`.
/// Current default and recommended apps appear first, followed by all other
/// non-NoDisplay apps sorted alphabetically.
pub fn discover_apps_for_mime(mime: &str) -> Vec<DesktopApp> {
    let dirs = application_search_dirs();
    let gio_info = query_gio_mime(mime);
    let mut apps = scan_desktop_dirs(&dirs);
    classify_and_sort_apps(&mut apps, mime, &gio_info);
    apps
}

fn application_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/share/applications"));
        dirs.push(home.join(".local/share/flatpak/exports/share/applications"));
    }
    dirs.push(PathBuf::from("/usr/local/share/applications"));
    dirs.push(PathBuf::from("/usr/share/applications"));
    dirs.push(PathBuf::from(
        "/var/lib/flatpak/exports/share/applications",
    ));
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
    if !visited_dirs.insert((dir_meta.dev(), dir_meta.ino())) {
        return;
    }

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

fn parse_desktop_entry(content: &str, desktop_id: &str, desktop_path: &Path) -> Option<DesktopApp> {
    let mut in_desktop_entry = false;
    let mut entry_type: Option<String> = None;
    let mut name: Option<String> = None;
    let mut generic_name = String::new();
    let mut exec: Option<String> = None;
    let mut mime_types = Vec::new();
    let mut no_display = false;
    let mut hidden = false;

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
            "NoDisplay" => no_display = value.eq_ignore_ascii_case("true"),
            "Hidden" => hidden = value.eq_ignore_ascii_case("true"),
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
    })
}

fn query_gio_mime(mime: &str) -> GioMimeInfo {
    let mime = mime.trim();
    if mime.is_empty() || mime.starts_with('-') {
        return GioMimeInfo::default();
    }

    let Ok(output) = Command::new("gio")
        .env("LC_ALL", "C")
        .args(["mime", "--", mime])
        .stdin(Stdio::null())
        .output()
    else {
        return GioMimeInfo::default();
    };

    if !output.status.success() {
        return GioMimeInfo::default();
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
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

/// Launch `paths` with `app`, preferring `gio launch <desktop_path> <paths...>`
/// (which natively handles Flatpak `--file-forwarding @@u %U @@` and paths with spaces),
/// falling back to direct `Exec=` tokenization if `gio` cannot be spawned.
///
/// Always launches detached via `fs_ops::spawn_detached` so external apps or slow
/// D-Bus activations never block the UI thread or accumulate zombies.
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

        if crate::fs_ops::spawn_detached(&mut cmd).is_ok() {
            return Ok(());
        }
    }

    let args = build_exec_fallback_args(app, paths)?;
    let (program, rest) = args
        .split_first()
        .ok_or_else(|| format!("Empty Exec command for {}", app.name))?;

    let mut fallback = Command::new(program);
    fallback
        .args(rest)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::fs_ops::spawn_detached(&mut fallback)
        .map_err(|e| format!("Failed to launch {}: {e}", app.name))?;

    Ok(())
}

fn build_exec_fallback_args(app: &DesktopApp, paths: &[PathBuf]) -> Result<Vec<String>, String> {
    let tokens = tokenize_desktop_exec(&app.exec);
    if tokens.is_empty() {
        return Err(format!("Invalid Exec line for {}", app.name));
    }

    let mut out = Vec::new();
    let mut consumed_paths = false;

    for token in tokens {
        // Strip Flatpak file-forwarding delimiters on fallback.
        if token == "@@" || token == "@@u" {
            continue;
        }

        match token.as_str() {
            "%f" => {
                consumed_paths = true;
                if let Some(first) = paths.first() {
                    out.push(first.to_string_lossy().into_owned());
                }
            }
            "%F" => {
                consumed_paths = true;
                for p in paths {
                    out.push(p.to_string_lossy().into_owned());
                }
            }
            "%u" => {
                consumed_paths = true;
                if let Some(first) = paths.first() {
                    out.push(path_to_file_uri(first));
                }
            }
            "%U" => {
                consumed_paths = true;
                for p in paths {
                    out.push(path_to_file_uri(p));
                }
            }
            "%c" => out.push(app.name.clone()),
            "%k" => out.push(app.desktop_path.to_string_lossy().into_owned()),
            "%i" | "%d" | "%D" | "%n" | "%N" | "%v" | "%m" => {}
            _ => {
                let expanded = expand_inline_desktop_codes(&token, app, paths, &mut consumed_paths);
                if !expanded.is_empty() {
                    out.push(expanded);
                }
            }
        }
    }

    if !consumed_paths {
        for p in paths {
            out.push(p.to_string_lossy().into_owned());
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

fn path_to_file_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let mut encoded = String::from("file://");
    for byte in raw.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                encoded.push(*byte as char);
            }
            b => encoded.push_str(&format!("%{b:02X}")),
        }
    }
    encoded
}

use crate::custom_actions::{shell_quote, shell_quote_inner};

fn format_custom_placeholder(
    code: char,
    paths: &[PathBuf],
    in_single: bool,
    in_double: bool,
) -> String {
    let quote_one = |val: &str| -> String {
        if in_single {
            shell_quote_inner(val)
        } else if in_double {
            format!("\"{}\"", shell_quote(val))
        } else {
            shell_quote(val)
        }
    };
    let quote_many = |vals: Vec<String>| -> String {
        if in_single {
            vals.iter()
                .map(|v| shell_quote_inner(v))
                .collect::<Vec<_>>()
                .join("' '")
        } else if in_double {
            let joined = vals
                .iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ");
            format!("\"{joined}\"")
        } else {
            vals.iter()
                .map(|v| shell_quote(v))
                .collect::<Vec<_>>()
                .join(" ")
        }
    };

    match code {
        'f' => paths
            .first()
            .map(|p| quote_one(&p.to_string_lossy()))
            .unwrap_or_default(),
        'F' => quote_many(
            paths
                .iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect(),
        ),
        'u' => paths
            .first()
            .map(|p| quote_one(&path_to_file_uri(p)))
            .unwrap_or_default(),
        'U' => quote_many(paths.iter().map(|p| path_to_file_uri(p)).collect()),
        _ => String::new(),
    }
}

fn expand_custom_command(cmd_template: &str, paths: &[PathBuf]) -> String {
    let mut out = String::with_capacity(cmd_template.len() + 32);
    let chars: Vec<char> = cmd_template.chars().collect();
    let mut i = 0usize;
    let mut used_placeholder = false;
    let mut in_single = false;
    let mut in_double = false;

    while i < chars.len() {
        let ch = chars[i];

        if !in_single
            && !in_double
            && (ch == '"' || ch == '\'')
            && i + 3 < chars.len()
            && chars[i + 1] == '%'
            && matches!(chars[i + 2], 'f' | 'F' | 'u' | 'U')
            && chars[i + 3] == ch
        {
            used_placeholder = true;
            out.push_str(&format_custom_placeholder(chars[i + 2], paths, false, false));
            i += 4;
            continue;
        }

        if ch == '\\' && !in_single && i + 1 < chars.len() {
            out.push(ch);
            out.push(chars[i + 1]);
            i += 2;
            continue;
        }

        if ch == '\'' && !in_double {
            in_single = !in_single;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '"' && !in_single {
            in_double = !in_double;
            out.push(ch);
            i += 1;
            continue;
        }

        if ch == '%' && i + 1 < chars.len() {
            let next = chars[i + 1];
            match next {
                '%' => {
                    out.push('%');
                    i += 2;
                    continue;
                }
                'f' | 'F' | 'u' | 'U' => {
                    used_placeholder = true;
                    out.push_str(&format_custom_placeholder(next, paths, in_single, in_double));
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }

        out.push(ch);
        i += 1;
    }

    if !used_placeholder && !paths.is_empty() {
        for p in paths {
            out.push(' ');
            out.push_str(&shell_quote(&p.to_string_lossy()));
        }
    }

    out
}

/// Launch `paths` using a user-supplied command template (supporting `%f`/`%F` or appending paths).
pub fn launch_with_custom_command(cmd_template: &str, paths: &[PathBuf]) -> Result<(), String> {
    let trimmed = cmd_template.trim();
    if trimmed.is_empty() {
        return Err("Custom command cannot be empty".to_string());
    }

    let expanded = expand_custom_command(trimmed, paths);
    let mut cmd = Command::new("sh");
    cmd.arg("-c")
        .arg(&expanded)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::fs_ops::spawn_detached(&mut cmd)
        .map_err(|e| format!("Failed to launch custom command: {e}"))?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn parse_desktop_entry_extracts_fields_and_stops_at_next_section() {
        let content = "\
[Desktop Entry]
Type=Application
Name=Visual Studio Code
GenericName=Text Editor
Exec=/usr/bin/code --new-window %F
MimeType=text/plain;inode/directory;
NoDisplay=false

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
    }

    #[test]
    fn parse_desktop_entry_skips_nodisplay_and_hidden() {
        let nodisplay = "[Desktop Entry]\nType=Application\nName=Helper\nExec=helper %f\nNoDisplay=true\n";
        assert!(parse_desktop_entry(nodisplay, "h.desktop", Path::new("/tmp/h.desktop")).is_none());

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
    fn exec_fallback_handles_flatpak_and_spaces() {
        let app = DesktopApp {
            desktop_id: "org.videolan.VLC.desktop".into(),
            name: "VLC".into(),
            generic_name: "Media Player".into(),
            exec: "/usr/bin/flatpak run --branch=stable --file-forwarding org.videolan.VLC @@u %U @@"
                .into(),
            desktop_path: PathBuf::from("/var/lib/flatpak/exports/share/applications/org.videolan.VLC.desktop"),
            mime_types: vec!["video/mp4".into()],
            is_default: false,
            is_recommended: true,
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
                "file:///media/My%20USB/movie%201.mp4",
            ]
        );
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
    fn custom_command_quoted_placeholders_block_injection() {
        let paths = vec![PathBuf::from("/tmp/$(id).txt")];
        let expanded = expand_custom_command(r#"echo "%f" '%f' "%u" "%U""#, &paths);
        assert_eq!(
            expanded,
            "echo '/tmp/$(id).txt' '/tmp/$(id).txt' 'file:///tmp/%24%28id%29.txt' 'file:///tmp/%24%28id%29.txt'"
        );

        let out = Command::new("sh")
            .arg("-c")
            .arg(expand_custom_command(r#"printf '%s' "%f""#, &paths))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "/tmp/$(id).txt");
    }

    #[test]
    fn desktop_scanner_handles_cyclic_symlinks_without_stack_overflow() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-openwith-cycle-{}-{nanos}",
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
    fn launch_with_desktop_app_is_non_blocking_and_falls_back_when_gio_missing() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-openwith-nonblock-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();

        let desktop_file = dir.join("slow.desktop");
        fs::write(
            &desktop_file,
            "[Desktop Entry]\nType=Application\nName=SlowApp\nExec=true %f\n",
        )
        .unwrap();

        // Fake `gio` that takes 2s before exiting: launch must return immediately (non-blocking).
        let slow_gio = dir.join("fake-gio.sh");
        let gio_marker = dir.join("gio-called");
        fs::write(
            &slow_gio,
            format!(
                "#!/bin/sh\necho \"$@\" > '{}'\nsleep 2\n",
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

        // Wait briefly for the detached fake `gio` to write its marker so we know it ran.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !gio_marker.exists() {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(gio_marker.exists(), "detached gio launch should have executed");

        // When `gio` binary is missing, falls back cleanly to Exec= tokenization (non-blocking).
        let fallback_marker = dir.join("fallback-called");
        let fallback_app = DesktopApp {
            desktop_id: "fallback.desktop".into(),
            desktop_path: desktop_file,
            name: "FallbackApp".into(),
            generic_name: String::new(),
            exec: format!("sh -c 'echo \"$1\" > \"{}\"' sh %f", fallback_marker.display()),
            mime_types: Vec::new(),
            is_default: false,
            is_recommended: false,
        };
        let missing_gio = dir.join("does-not-exist-gio");
        launch_with_desktop_app_using(&missing_gio, &fallback_app, std::slice::from_ref(&target))
            .expect("Exec fallback should succeed when gio is unavailable");

        let deadline2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline2 && !fallback_marker.exists() {
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            fallback_marker.exists(),
            "Exec fallback should have executed when gio was missing"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
