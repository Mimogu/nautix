use std::collections::{BTreeMap, HashMap, HashSet};
#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, OnceLock, RwLock};
use std::time::Duration;

const FONTCONFIG_TIMEOUT: Duration = Duration::from_secs(2);
const TAR_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_FONTCONFIG_STDOUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedApp {
    pub bin: String,
    pub label: String,
}

impl DetectedApp {
    pub fn new(bin: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            bin: bin.into(),
            label: label.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArchiveCaps {
    pub tar: Option<PathBuf>,
    pub bsdtar: Option<PathBuf>,
    pub gzip: Option<PathBuf>,
    pub pigz: Option<PathBuf>,
    pub bzip2: Option<PathBuf>,
    pub pbzip2: Option<PathBuf>,
    pub xz: Option<PathBuf>,
    pub zstd: Option<PathBuf>,
    pub zip: Option<PathBuf>,
    pub unzip: Option<PathBuf>,
    pub seven_z_bin: Option<String>,
    pub seven_z_path: Option<PathBuf>,
    pub unrar: Option<PathBuf>,
    pub unar: Option<PathBuf>,
    pub lsar: Option<PathBuf>,
    pub gui_managers: Vec<DetectedApp>,
}

impl ArchiveCaps {
    pub fn has_gzip(&self) -> bool {
        self.pigz.is_some() || self.gzip.is_some()
    }

    pub fn has_bzip2(&self) -> bool {
        self.pbzip2.is_some() || self.bzip2.is_some()
    }

    pub fn gzip_bin(&self) -> Option<&'static str> {
        if self.pigz.is_some() {
            Some("pigz")
        } else if self.gzip.is_some() {
            Some("gzip")
        } else {
            None
        }
    }

    pub fn bzip2_bin(&self) -> Option<&'static str> {
        if self.pbzip2.is_some() {
            Some("pbzip2")
        } else if self.bzip2.is_some() {
            Some("bzip2")
        } else {
            None
        }
    }

    pub fn seven_z(&self) -> Option<&str> {
        self.seven_z_bin.as_deref()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TerminalCaps {
    pub env_terminal: Option<String>,
    pub installed: Vec<DetectedApp>,
}

impl TerminalCaps {
    /// Precedence: explicit `override_str` > validated `$TERMINAL` > first detected installed terminal.
    pub fn preferred_terminal(&self, override_str: &str) -> Option<String> {
        let trimmed = override_str.trim();
        if !trimmed.is_empty() {
            return Some(trimmed.to_owned());
        }
        if let Some(ref env_t) = self.env_terminal
            && !env_t.trim().is_empty()
        {
            return Some(env_t.trim().to_owned());
        }
        self.installed.first().map(|app| app.bin.clone())
    }

    /// Human-readable display label for the resolved terminal (e.g. `"Foot"`, `"Kitty"`).
    pub fn preferred_terminal_label(&self, override_str: &str) -> Option<String> {
        let bin = self.preferred_terminal(override_str)?;
        let base = terminal_base_name(&bin);
        if let Some(app) = self.installed.iter().find(|a| {
            #[cfg(windows)]
            {
                a.bin.eq_ignore_ascii_case(&base)
            }
            #[cfg(not(windows))]
            {
                a.bin == base
            }
        }) {
            return Some(app.label.clone());
        }
        Some(terminal_label_for_bin(&base).unwrap_or(&base).to_owned())
    }

    /// Command execution flags used when wrapping `Terminal=true` `.desktop` applications.
    pub fn exec_wrapper_flags(bin: &str) -> &'static [&'static str] {
        let base = terminal_base_name(bin);
        match base.as_str() {
            "kitty" | "foot" | "gnome-terminal" => &["--"],
            "wezterm" => &["start", "--"],
            "xfce4-terminal" => &["-x"],
            _ => &["-e"],
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GvfsCaps {
    pub gio: Option<PathBuf>,
    pub udisksctl: Option<PathBuf>,
    pub fusermount: Option<PathBuf>,
    pub schemes: HashSet<String>,
}

impl GvfsCaps {
    pub fn supports_scheme(&self, scheme: &str) -> bool {
        if self.gio.is_none() {
            return false;
        }
        let norm = normalize_scheme(scheme);
        if norm.is_empty() {
            return false;
        }
        self.schemes.contains(&norm)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MediaCaps {
    pub ffmpeg: Option<PathBuf>,
    pub ffprobe: Option<PathBuf>,
    pub ffmpegthumbnailer: Option<PathBuf>,
    pub pdftoppm: Option<PathBuf>,
    pub pdfinfo: Option<PathBuf>,
    pub rsvg_convert: Option<PathBuf>,
    pub magick: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolCaps {
    pub rg: Option<PathBuf>,
    pub fd: Option<PathBuf>,
    pub git: Option<PathBuf>,
    pub sha256sum: Option<PathBuf>,
    pub diff: Option<PathBuf>,
    pub diff_tools: Vec<DetectedApp>,
    pub wl_copy: Option<PathBuf>,
    pub wl_paste: Option<PathBuf>,
    pub xclip: Option<PathBuf>,
    pub xsel: Option<PathBuf>,
    pub xdg_open: Option<PathBuf>,
    pub xdg_mime: Option<PathBuf>,
    pub fc_list: Option<PathBuf>,
    pub fc_match: Option<PathBuf>,
}

impl ToolCaps {
    pub fn preferred_clipboard_copy_cmd(&self, is_wayland: bool) -> Option<&'static str> {
        if is_wayland && self.wl_copy.is_some() {
            return Some("wl-copy");
        }
        if self.xclip.is_some() {
            return Some("xclip -selection clipboard");
        }
        if self.xsel.is_some() {
            return Some("xsel --clipboard --input");
        }
        if self.wl_copy.is_some() {
            return Some("wl-copy");
        }
        None
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedFont {
    pub family: String,
    pub path: PathBuf,
    pub style: String,
    pub is_mono: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FontCaps {
    pub auto_ui_family: Option<String>,
    pub auto_ui_path: Option<PathBuf>,
    pub auto_mono_family: Option<String>,
    pub auto_mono_path: Option<PathBuf>,
    pub ui_fonts: Vec<DetectedFont>,
    pub mono_fonts: Vec<DetectedFont>,
}

impl FontCaps {
    pub fn auto_ui_label(&self) -> String {
        match &self.auto_ui_family {
            Some(fam) if !fam.is_empty() => format!("Auto ({fam})"),
            _ => "Auto (System Default)".to_owned(),
        }
    }

    pub fn auto_mono_label(&self) -> String {
        match &self.auto_mono_family {
            Some(fam) if !fam.is_empty() => format!("Auto ({fam})"),
            _ => "Auto (System Default)".to_owned(),
        }
    }

    pub fn ui_fallback_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref auto) = self.auto_ui_family
            && !auto.is_empty()
        {
            out.push(auto.clone());
        }
        for font in &self.ui_fonts {
            if !out.iter().any(|f| f.eq_ignore_ascii_case(&font.family)) {
                out.push(font.family.clone());
            }
        }
        out
    }

    pub fn mono_fallback_list(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(ref auto) = self.auto_mono_family
            && !auto.is_empty()
        {
            out.push(auto.clone());
        }
        for font in &self.mono_fonts {
            if !out.iter().any(|f| f.eq_ignore_ascii_case(&font.family)) {
                out.push(font.family.clone());
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SystemCapabilities {
    pub archives: ArchiveCaps,
    pub terminals: TerminalCaps,
    pub gvfs: GvfsCaps,
    pub media: MediaCaps,
    pub tools: ToolCaps,
    pub fonts: FontCaps,
    pub path_bins: HashSet<String>,
    pub is_wayland: bool,
    pub has_x11: bool,
    pub desktop_env: String,
}

static GLOBAL_CAPS: OnceLock<RwLock<Arc<SystemCapabilities>>> = OnceLock::new();

fn global_caps_lock() -> &'static RwLock<Arc<SystemCapabilities>> {
    GLOBAL_CAPS.get_or_init(|| RwLock::new(Arc::new(SystemCapabilities::detect_fast())))
}

/// Returns the cached global `SystemCapabilities` snapshot (initialized fast with zero subprocesses).
pub fn current() -> Arc<SystemCapabilities> {
    global_caps_lock()
        .read()
        .map(|g| Arc::clone(&g))
        .unwrap_or_else(|e| Arc::clone(&e.into_inner()))
}

/// Re-runs full capability detection (including bounded fontconfig discovery) and updates the global cache.
pub fn refresh() -> Arc<SystemCapabilities> {
    let fresh = Arc::new(SystemCapabilities::detect());
    update_global(Arc::clone(&fresh));
    fresh
}

/// Installs a freshly probed snapshot into the global cache.
pub fn update_global(caps: Arc<SystemCapabilities>) {
    match global_caps_lock().write() {
        Ok(mut g) => *g = caps,
        Err(e) => *e.into_inner() = caps,
    }
}

const KNOWN_TERMINALS: &[(&str, &str)] = &[
    ("kitty", "Kitty"),
    ("foot", "Foot"),
    ("alacritty", "Alacritty"),
    ("wezterm", "WezTerm"),
    ("ghostty", "Ghostty"),
    ("konsole", "Konsole"),
    ("gnome-terminal", "GNOME Terminal"),
    ("xfce4-terminal", "Xfce Terminal"),
    ("tilix", "Tilix"),
    ("xterm", "XTerm"),
    ("urxvt", "URxvt"),
    ("st", "Simple Terminal (st)"),
];

const KNOWN_GUI_ARCHIVE_MANAGERS: &[(&str, &str)] = &[
    ("ark", "Ark"),
    ("file-roller", "File Roller"),
    ("engrampa", "Engrampa"),
    ("xarchiver", "Xarchiver"),
    ("peazip", "PeaZip"),
];

const KNOWN_GUI_DIFF_TOOLS: &[(&str, &str)] = &[
    ("meld", "Meld"),
    ("kdiff3", "KDiff3"),
    ("code", "VS Code"),
    ("kompare", "Kompare"),
    ("bcompare", "Beyond Compare"),
];

fn terminal_base_name(spec: &str) -> String {
    let tokens = crate::open_with::tokenize_desktop_exec(spec.trim());
    let prog = tokens.first().map(String::as_str).unwrap_or_else(|| spec.trim());
    let base = Path::new(prog)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(prog);
    #[cfg(windows)]
    {
        normalize_windows_bin_name(base, &windows_pathext_list()).0
    }
    #[cfg(not(windows))]
    {
        base.to_owned()
    }
}

fn terminal_label_for_bin(bin: &str) -> Option<&'static str> {
    KNOWN_TERMINALS
        .iter()
        .find(|&&(b, _)| {
            #[cfg(windows)]
            {
                b.eq_ignore_ascii_case(bin)
            }
            #[cfg(not(windows))]
            {
                b == bin
            }
        })
        .map(|&(_, label)| label)
}

impl SystemCapabilities {
    /// Full capability detection using live environment (`$PATH`, `$TERMINAL`, GVFS mounts, and fontconfig).
    pub fn detect() -> Self {
        let path_dirs = env_path_dirs();
        let env_term = std::env::var("TERMINAL").ok();
        let gvfs_dirs = default_gvfs_mount_dirs();
        let mut caps = Self::detect_with(&path_dirs, env_term.as_deref(), &gvfs_dirs, true);
        caps.is_wayland = std::env::var_os("WAYLAND_DISPLAY")
            .is_some_and(|v| !v.is_empty());
        caps.has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        caps.desktop_env = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        caps
    }

    /// Fast, zero-subprocess capability detection (filesystem `$PATH` + `.mount` scan only, ~1–2 ms).
    pub fn detect_fast() -> Self {
        let path_dirs = env_path_dirs();
        let env_term = std::env::var("TERMINAL").ok();
        let gvfs_dirs = default_gvfs_mount_dirs();
        let mut caps = Self::detect_with(&path_dirs, env_term.as_deref(), &gvfs_dirs, false);
        caps.is_wayland = std::env::var_os("WAYLAND_DISPLAY")
            .is_some_and(|v| !v.is_empty());
        caps.has_x11 = std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty());
        caps.desktop_env = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
        caps
    }

    /// Path- and environment-injectable detector for deterministic unit testing and background scans.
    pub fn detect_with(
        path_dirs: &[PathBuf],
        env_terminal: Option<&str>,
        gvfs_mount_dirs: &[PathBuf],
        probe_fonts: bool,
    ) -> Self {
        let resolved_bins = scan_path_executables(path_dirs);
        let path_bins: HashSet<String> = resolved_bins.keys().cloned().collect();
        let find_bin = |name: &str| -> Option<PathBuf> { resolved_bins.get(name).cloned() };

        // Archive CLI + GUI tools
        let (seven_z_bin, seven_z_path) = if let Some(p) = find_bin("7z") {
            (Some("7z".to_owned()), Some(p))
        } else if let Some(p) = find_bin("7zz") {
            (Some("7zz".to_owned()), Some(p))
        } else if let Some(p) = find_bin("7za") {
            (Some("7za".to_owned()), Some(p))
        } else {
            (None, None)
        };

        let gui_managers = KNOWN_GUI_ARCHIVE_MANAGERS
            .iter()
            .filter(|&&(bin, _)| resolved_bins.contains_key(bin))
            .map(|&(bin, label)| DetectedApp::new(bin, label))
            .collect();

        let mut tar = find_bin("tar");
        let mut bsdtar = find_bin("bsdtar");
        if (probe_fonts || cfg!(windows))
            && let Some(ref tar_path) = tar
            && probe_tar_is_bsdtar(tar_path)
        {
            if bsdtar.is_none() {
                bsdtar = Some(tar_path.clone());
            }
            tar = None;
        }

        let archives = ArchiveCaps {
            tar,
            bsdtar,
            gzip: find_bin("gzip"),
            pigz: find_bin("pigz"),
            bzip2: find_bin("bzip2"),
            pbzip2: find_bin("pbzip2"),
            xz: find_bin("xz"),
            zstd: find_bin("zstd"),
            zip: find_bin("zip"),
            unzip: find_bin("unzip"),
            seven_z_bin,
            seven_z_path,
            unrar: find_bin("unrar"),
            unar: find_bin("unar"),
            lsar: find_bin("lsar"),
            gui_managers,
        };

        // Terminals
        let installed_terminals = KNOWN_TERMINALS
            .iter()
            .filter(|&&(bin, _)| resolved_bins.contains_key(bin))
            .map(|&(bin, label)| DetectedApp::new(bin, label))
            .collect();

        let validated_env_terminal = env_terminal
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .filter(|t| {
                let tokens = crate::open_with::tokenize_desktop_exec(t);
                let Some(first_tok) = tokens.first() else {
                    return false;
                };
                let p = Path::new(first_tok);
                if p.is_absolute() || p.components().count() > 1 {
                    is_executable_file(p)
                } else {
                    #[cfg(windows)]
                    let key_owned =
                        normalize_windows_bin_name(first_tok, &windows_pathext_list()).0;
                    #[cfg(windows)]
                    let key = key_owned.as_str();
                    #[cfg(not(windows))]
                    let key = first_tok.as_str();
                    resolved_bins.contains_key(key)
                }
            })
            .map(str::to_owned);

        let terminals = TerminalCaps {
            env_terminal: validated_env_terminal,
            installed: installed_terminals,
        };

        // GVFS & mount descriptors
        let schemes = scan_gvfs_mount_dirs(gvfs_mount_dirs);
        let gvfs = GvfsCaps {
            gio: find_bin("gio"),
            udisksctl: find_bin("udisksctl"),
            fusermount: find_bin("fusermount3").or_else(|| find_bin("fusermount")),
            schemes,
        };

        // Media tools
        let media = MediaCaps {
            ffmpeg: find_bin("ffmpeg"),
            ffprobe: find_bin("ffprobe"),
            ffmpegthumbnailer: find_bin("ffmpegthumbnailer"),
            pdftoppm: find_bin("pdftoppm"),
            pdfinfo: find_bin("pdfinfo"),
            rsvg_convert: find_bin("rsvg-convert"),
            magick: find_bin("magick").or_else(|| find_bin("convert")),
        };

        // Core tools, diff tools, clipboard, fontconfig binaries
        let diff_tools = KNOWN_GUI_DIFF_TOOLS
            .iter()
            .filter(|&&(bin, _)| resolved_bins.contains_key(bin))
            .map(|&(bin, label)| DetectedApp::new(bin, label))
            .collect();

        let fc_list = find_bin("fc-list");
        let fc_match = find_bin("fc-match");

        let tools = ToolCaps {
            rg: find_bin("rg"),
            fd: find_bin("fd"),
            git: find_bin("git"),
            sha256sum: find_bin("sha256sum"),
            diff: find_bin("diff"),
            diff_tools,
            wl_copy: find_bin("wl-copy"),
            wl_paste: find_bin("wl-paste"),
            xclip: find_bin("xclip"),
            xsel: find_bin("xsel"),
            xdg_open: find_bin("xdg-open"),
            xdg_mime: find_bin("xdg-mime"),
            fc_list: fc_list.clone(),
            fc_match: fc_match.clone(),
        };

        let fonts = if probe_fonts {
            probe_font_caps(fc_match.as_deref(), fc_list.as_deref())
        } else {
            FontCaps::default()
        };

        Self {
            archives,
            terminals,
            gvfs,
            media,
            tools,
            fonts,
            path_bins,
            is_wayland: false,
            has_x11: false,
            desktop_env: String::new(),
        }
    }

    /// Fast O(1) check whether a bare binary name (or explicit path) is executable.
    pub fn has_bin(&self, bin: &str) -> bool {
        let trimmed = bin.trim();
        if trimmed.is_empty() {
            return false;
        }
        let p = Path::new(trimmed);
        if p.is_absolute() || p.components().count() > 1 {
            is_executable_file(p)
        } else {
            #[cfg(windows)]
            {
                let key = normalize_windows_bin_name(trimmed, &windows_pathext_list()).0;
                self.path_bins.contains(&key)
            }
            #[cfg(not(windows))]
            {
                self.path_bins.contains(trimmed)
            }
        }
    }
}

fn is_bsdtar_version_output(output: &str) -> bool {
    let lower = output.to_ascii_lowercase();
    lower.contains("bsdtar") || lower.contains("libarchive")
}

fn probe_tar_is_bsdtar(tar_path: &Path) -> bool {
    let mut cmd = Command::new(tar_path);
    cmd.env("LC_ALL", "C").arg("--version");
    let Some(out) =
        crate::fs_ops::run_command_output_with_timeout(&mut cmd, TAR_PROBE_TIMEOUT, 8 * 1024)
    else {
        return false;
    };
    is_bsdtar_version_output(&String::from_utf8_lossy(&out))
}

#[cfg(any(windows, test))]
fn parse_windows_pathext(raw: Option<&str>) -> Vec<String> {
    // Enforce `.com > .exe > .bat > .cmd` precedence, appending any extra PATHEXT entries after.
    let mut list: Vec<String> = vec![
        ".com".to_owned(),
        ".exe".to_owned(),
        ".bat".to_owned(),
        ".cmd".to_owned(),
    ];
    if let Some(raw_val) = raw {
        for part in raw_val.split(';') {
            let trimmed = part.trim().to_ascii_lowercase();
            if trimmed.is_empty() {
                continue;
            }
            let ext = if trimmed.starts_with('.') {
                trimmed
            } else {
                format!(".{trimmed}")
            };
            if !list.contains(&ext) {
                list.push(ext);
            }
        }
    }
    list
}

#[cfg(windows)]
fn windows_pathext_list() -> Vec<String> {
    let raw = std::env::var_os("PATHEXT").and_then(|v| v.into_string().ok());
    parse_windows_pathext(raw.as_deref())
}

#[cfg(any(windows, test))]
fn normalize_windows_bin_name(name: &str, pathext: &[String]) -> (String, Option<usize>) {
    let lower = name.to_ascii_lowercase();
    let mut best: Option<(usize, usize)> = None;
    for (rank, ext) in pathext.iter().enumerate() {
        if lower.ends_with(ext.as_str()) && lower.len() > ext.len() {
            match best {
                Some((_, best_len)) if ext.len() <= best_len => {}
                _ => best = Some((rank, ext.len())),
            }
        }
    }
    if let Some((rank, ext_len)) = best {
        (lower[..lower.len() - ext_len].to_owned(), Some(rank))
    } else {
        (lower, None)
    }
}

#[cfg(any(windows, test))]
fn insert_windows_dir_candidates(
    entries: impl IntoIterator<Item = (String, PathBuf)>,
    pathext: &[String],
    map: &mut HashMap<String, PathBuf>,
) {
    let mut dir_best: HashMap<String, (usize, PathBuf)> = HashMap::new();
    for (name, path) in entries {
        let (stem, Some(rank)) = normalize_windows_bin_name(&name, pathext) else {
            continue;
        };
        if map.contains_key(&stem) {
            continue;
        }
        match dir_best.get(&stem) {
            Some((existing_rank, _)) if *existing_rank <= rank => {}
            _ => {
                dir_best.insert(stem, (rank, path));
            }
        }
    }
    for (stem, (_, path)) in dir_best {
        map.entry(stem).or_insert(path);
    }
}

fn env_path_dirs() -> Vec<PathBuf> {
    match std::env::var_os("PATH") {
        Some(path_env) => std::env::split_paths(&path_env).collect(),
        None => Vec::new(),
    }
}

fn default_gvfs_mount_dirs() -> Vec<PathBuf> {
    vec![
        PathBuf::from("/usr/share/gvfs/mounts"),
        PathBuf::from("/usr/local/share/gvfs/mounts"),
    ]
}

pub fn is_executable_file(path: &Path) -> bool {
    #[cfg(unix)]
    {
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return false;
        }
        let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: `c_path` is a valid NUL-terminated path string; `access` only checks permissions.
        unsafe { libc::access(c_path.as_ptr(), libc::X_OK) == 0 }
    }
    #[cfg(windows)]
    {
        let pathext = windows_pathext_list();
        fs::metadata(path).is_ok_and(|m| m.is_file())
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| normalize_windows_bin_name(n, &pathext).1.is_some())
    }
    #[cfg(not(any(unix, windows)))]
    {
        fs::metadata(path).is_ok_and(|m| {
            m.is_file()
                && path
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "exe" | "cmd" | "bat" | "com"))
        })
    }
}

fn scan_path_executables(path_dirs: &[PathBuf]) -> HashMap<String, PathBuf> {
    let mut map = HashMap::new();
    #[cfg(windows)]
    let pathext = windows_pathext_list();
    for dir in path_dirs {
        // Skip relative `$PATH` directories (including empty/`"."`) to prevent cwd shadowing.
        if !dir.is_absolute() {
            continue;
        }
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        #[cfg(windows)]
        {
            let candidates = rd.flatten().filter_map(|entry| {
                let name = entry.file_name().into_string().ok()?;
                let path = entry.path();
                if fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                    Some((name, path))
                } else {
                    None
                }
            });
            insert_windows_dir_candidates(candidates, &pathext, &mut map);
        }
        #[cfg(not(windows))]
        for entry in rd.flatten() {
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if map.contains_key(name) {
                continue;
            }
            let path = entry.path();
            if is_executable_file(&path) {
                map.insert(name.to_owned(), path);
            }
        }
    }
    map
}

fn normalize_scheme(raw: &str) -> String {
    let trimmed = raw.trim();
    let stripped = trimmed.strip_suffix("://").unwrap_or(trimmed);
    stripped.trim_end_matches(':').to_ascii_lowercase()
}

/// Parses a single GVFS `.mount` INI file (`Type=`, `Scheme=`, `SchemeAliases=`) into supported schemes.
pub fn parse_gvfs_mount_file(content: &str) -> HashSet<String> {
    let mut schemes = HashSet::new();
    let mut in_mount_section = false;

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            in_mount_section = line == "[Mount]";
            continue;
        }
        if !in_mount_section {
            continue;
        }
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        match key {
            "Scheme" | "SchemeAliases" => {
                for tok in val.split([';', ',']) {
                    let norm = normalize_scheme(tok);
                    if !norm.is_empty() {
                        schemes.insert(norm);
                    }
                }
            }
            "Type" => {
                let norm = normalize_scheme(val);
                if !norm.is_empty() {
                    // Normalize `smb-share` -> `smb` in addition to recording exact type.
                    if norm == "smb-share" {
                        schemes.insert("smb".to_owned());
                    } else {
                        schemes.insert(norm);
                    }
                }
            }
            _ => {}
        }
    }
    schemes
}

fn scan_gvfs_mount_dirs(dirs: &[PathBuf]) -> HashSet<String> {
    let mut schemes = HashSet::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else {
            continue;
        };
        for entry in rd.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("mount") {
                continue;
            }
            if let Ok(content) = fs::read_to_string(&path) {
                schemes.extend(parse_gvfs_mount_file(&content));
            }
        }
    }
    schemes
}

/// Returns `true` strictly for `.ttf` and `.otf` font paths (skipping `.woff`, `.woff2`, `.pcf.gz`, `.ttc`, etc.).
pub fn is_supported_egui_font_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.ends_with(".ttf") || lower.ends_with(".otf")
}

/// Parses `fc-match --format='%{file}\t%{family}\n'` output, accepting strictly `.ttf`/`.otf` fonts.
pub fn parse_fc_match_output(output: &str) -> Option<(PathBuf, String)> {
    for raw_line in output.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let Some((file_str, fam_str)) = line.split_once('\t') else {
            continue;
        };
        let path = PathBuf::from(file_str.trim());
        if !is_supported_egui_font_path(&path) {
            continue;
        }
        let primary_family = fam_str
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        return Some((path, primary_family.to_owned()));
    }
    None
}

fn has_camel_word_code(family: &str) -> bool {
    let mut word = String::new();
    let mut prev_lower_or_digit = false;
    let flush = |w: &mut String| -> bool {
        let matched = matches!(w.as_str(), "code" | "coder");
        w.clear();
        matched
    };
    for ch in family.chars() {
        if !ch.is_ascii_alphanumeric() {
            if flush(&mut word) {
                return true;
            }
            prev_lower_or_digit = false;
            continue;
        }
        if ch.is_ascii_uppercase() && prev_lower_or_digit && flush(&mut word) {
            return true;
        }
        prev_lower_or_digit = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        word.push(ch.to_ascii_lowercase());
    }
    flush(&mut word)
}

fn is_monospace_font(family: &str, spacing_str: &str) -> bool {
    if let Ok(spacing) = spacing_str.trim().parse::<u32>()
        && spacing >= 90
    {
        return true;
    }
    let lower = family.to_ascii_lowercase();
    lower.contains("mono")
        || has_camel_word_code(family)
        || lower.contains("console")
        || lower.contains("courier")
        || lower.contains("fixed")
        || lower.contains("inconsolata")
        || lower.contains("hack")
        || lower.contains("iosevka")
        || lower.contains("jetbrains")
}

fn style_preference_rank(style: &str) -> u8 {
    let lower = style.to_ascii_lowercase();
    if lower == "regular" || lower == "book" || lower == "normal" || lower == "roman" {
        0
    } else if lower.contains("regular") && !lower.contains("italic") {
        1
    } else if lower == "medium" {
        2
    } else if !lower.contains("italic") && !lower.contains("oblique") && !lower.contains("bold") {
        3
    } else if !lower.contains("italic") && !lower.contains("oblique") {
        4
    } else {
        5
    }
}

/// Parses `fc-list --format='%{file}\t%{family}\t%{style}\t%{spacing}\n'` into deduplicated
/// `(ui_fonts, mono_fonts)` lists containing **strictly `.ttf` and `.otf`** files.
pub fn parse_fc_list_output(output: &str) -> (Vec<DetectedFont>, Vec<DetectedFont>) {
    let mut ui_by_family: BTreeMap<String, (u8, DetectedFont)> = BTreeMap::new();
    let mut mono_by_family: BTreeMap<String, (u8, DetectedFont)> = BTreeMap::new();

    for raw_line in output.lines() {
        let line = raw_line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split('\t');
        let Some(file_str) = parts.next().map(str::trim) else {
            continue;
        };
        let Some(fam_raw) = parts.next().map(str::trim) else {
            continue;
        };
        let style_raw = parts.next().map(str::trim).unwrap_or("");
        let spacing_raw = parts.next().map(str::trim).unwrap_or("");

        let path = PathBuf::from(file_str);
        if !is_supported_egui_font_path(&path) {
            continue;
        }
        let Some(family) = fam_raw
            .split(',')
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let primary_style = style_raw
            .split(',')
            .next()
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let is_mono = is_monospace_font(family, spacing_raw);
        let rank = style_preference_rank(&primary_style);
        let key = family.to_ascii_lowercase();
        let font = DetectedFont {
            family: family.to_owned(),
            path,
            style: primary_style,
            is_mono,
        };

        let target = if is_mono {
            &mut mono_by_family
        } else {
            &mut ui_by_family
        };

        match target.get(&key) {
            Some((existing_rank, _)) if *existing_rank <= rank => {}
            _ => {
                target.insert(key, (rank, font));
            }
        }
    }

    let ui_fonts = ui_by_family.into_values().map(|(_, f)| f).collect();
    let mono_fonts = mono_by_family.into_values().map(|(_, f)| f).collect();
    (ui_fonts, mono_fonts)
}

fn run_fc_match(fc_match_bin: &Path, pattern: &str) -> Option<(PathBuf, String)> {
    let mut cmd = Command::new(fc_match_bin);
    cmd.env("LC_ALL", "C")
        .args(["--format=%{file}\t%{family}\n", pattern]);
    let out = crate::fs_ops::run_command_output_with_timeout(
        &mut cmd,
        FONTCONFIG_TIMEOUT,
        64 * 1024,
    )?;
    let text = String::from_utf8_lossy(&out);
    if let Some(matched) = parse_fc_match_output(&text) {
        return Some(matched);
    }

    // If top match was e.g. `.ttc`/`.pcf.gz`, walk `fc-match -s` fallback chain for first `.ttf`/`.otf`.
    let mut cmd_s = Command::new(fc_match_bin);
    cmd_s
        .env("LC_ALL", "C")
        .args(["-s", "--format=%{file}\t%{family}\n", pattern]);
    let out_s = crate::fs_ops::run_command_output_with_timeout(
        &mut cmd_s,
        FONTCONFIG_TIMEOUT,
        512 * 1024,
    )?;
    let text_s = String::from_utf8_lossy(&out_s);
    parse_fc_match_output(&text_s)
}

fn probe_font_caps(fc_match_bin: Option<&Path>, fc_list_bin: Option<&Path>) -> FontCaps {
    let mut caps = FontCaps::default();

    if let Some(bin) = fc_match_bin {
        if let Some((path, fam)) = run_fc_match(bin, "sans-serif") {
            caps.auto_ui_path = Some(path);
            caps.auto_ui_family = Some(fam);
        }
        if let Some((path, fam)) = run_fc_match(bin, "monospace") {
            caps.auto_mono_path = Some(path);
            caps.auto_mono_family = Some(fam);
        }
    }

    if let Some(bin) = fc_list_bin {
        let mut cmd = Command::new(bin);
        cmd.env("LC_ALL", "C")
            .arg("--format=%{file}\t%{family}\t%{style}\t%{spacing}\n");
        if let Some(out) = crate::fs_ops::run_command_output_with_timeout(
            &mut cmd,
            FONTCONFIG_TIMEOUT,
            MAX_FONTCONFIG_STDOUT_BYTES,
        ) {
            let text = String::from_utf8_lossy(&out);
            let (ui_fonts, mono_fonts) = parse_fc_list_output(&text);
            caps.ui_fonts = ui_fonts;
            caps.mono_fonts = mono_fonts;
        }
    }

    caps
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nautix-syscaps-test-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_exec(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, body).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn detect_with_mock_path_archives_terminals_tools_and_7za_fallback() {
        let dir = unique_temp_dir("mock-path");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();

        for name in [
            "bsdtar",
            "7za",
            "unrar",
            "ark",
            "peazip",
            "foot",
            "kitty",
            "st",
            "gio",
            "udisksctl",
            "fusermount3",
            "ffmpeg",
            "pdftoppm",
            "rsvg-convert",
            "convert",
            "rg",
            "git",
            "meld",
            "code",
            "xsel",
            "xdg-open",
        ] {
            make_exec(&bin_dir, name, "#!/bin/sh\nexit 0\n");
        }
        // Non-executable file must be ignored.
        let non_exec = bin_dir.join("zip");
        fs::write(&non_exec, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();

        let caps = SystemCapabilities::detect_with(
            std::slice::from_ref(&bin_dir),
            Some("st"),
            &[],
            false,
        );

        // Archives
        assert!(caps.archives.bsdtar.is_some());
        assert!(caps.archives.tar.is_none());
        assert!(caps.archives.zip.is_none());
        assert_eq!(caps.archives.seven_z_bin.as_deref(), Some("7za"));
        assert!(caps.archives.unrar.is_some());
        let gui_bins: Vec<&str> = caps
            .archives
            .gui_managers
            .iter()
            .map(|a| a.bin.as_str())
            .collect();
        assert_eq!(gui_bins, vec!["ark", "peazip"]);

        // Terminals + precedence: explicit override > $TERMINAL > installed[0]
        let term_bins: Vec<&str> = caps
            .terminals
            .installed
            .iter()
            .map(|t| t.bin.as_str())
            .collect();
        assert_eq!(term_bins, vec!["kitty", "foot", "st"]);
        assert_eq!(caps.terminals.preferred_terminal("").as_deref(), Some("st"));
        assert_eq!(
            caps.terminals.preferred_terminal("alacritty").as_deref(),
            Some("alacritty")
        );
        assert_eq!(
            caps.terminals.preferred_terminal_label("").as_deref(),
            Some("Simple Terminal (st)")
        );

        // Invalid $TERMINAL falls back to first installed terminal
        let caps_bad_env = SystemCapabilities::detect_with(
            std::slice::from_ref(&bin_dir),
            Some("nonexistent-term"),
            &[],
            false,
        );
        assert!(caps_bad_env.terminals.env_terminal.is_none());
        assert_eq!(
            caps_bad_env.terminals.preferred_terminal("").as_deref(),
            Some("kitty")
        );

        // Media, GVFS, Tools
        assert!(caps.gvfs.gio.is_some());
        assert!(caps.gvfs.udisksctl.is_some());
        assert!(caps.gvfs.fusermount.is_some());
        assert!(caps.media.ffmpeg.is_some());
        assert!(caps.media.pdftoppm.is_some());
        assert!(caps.media.rsvg_convert.is_some());
        assert!(caps.media.magick.is_some()); // fallback to `convert`
        assert!(caps.tools.rg.is_some());
        assert!(caps.tools.git.is_some());
        assert!(caps.tools.xsel.is_some());
        assert_eq!(
            caps.tools.preferred_clipboard_copy_cmd(true),
            Some("xsel --clipboard --input")
        );
        let diff_bins: Vec<&str> = caps
            .tools
            .diff_tools
            .iter()
            .map(|d| d.bin.as_str())
            .collect();
        assert_eq!(diff_bins, vec!["meld", "code"]);
        assert!(caps.has_bin("rg"));
        assert!(!caps.has_bin("zip"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_gvfs_mount_files_handles_type_scheme_and_aliases() {
        let dir = unique_temp_dir("gvfs-mounts");
        let bin_dir = dir.join("bin");
        let mounts_dir = dir.join("mounts");
        fs::create_dir_all(&bin_dir).unwrap();
        fs::create_dir_all(&mounts_dir).unwrap();
        make_exec(&bin_dir, "gio", "#!/bin/sh\nexit 0\n");

        fs::write(
            mounts_dir.join("sftp.mount"),
            "[Mount]\nType=sftp\nScheme=sftp\nSchemeAliases=ssh\n",
        )
        .unwrap();
        fs::write(
            mounts_dir.join("smb.mount"),
            "[Mount]\nType=smb-share\nScheme=smb\n",
        )
        .unwrap();
        fs::write(
            mounts_dir.join("ftp.mount"),
            "[Mount]\nType=ftp\nScheme=ftp\nSchemeAliases=ftps;ftpis\n",
        )
        .unwrap();
        fs::write(
            mounts_dir.join("mtp.mount"),
            "[Mount]\nType=mtp\nScheme=mtp\n",
        )
        .unwrap();

        let caps = SystemCapabilities::detect_with(
            std::slice::from_ref(&bin_dir),
            None,
            std::slice::from_ref(&mounts_dir),
            false,
        );
        assert!(caps.gvfs.supports_scheme("sftp"));
        assert!(caps.gvfs.supports_scheme("ssh://"));
        assert!(caps.gvfs.supports_scheme("SMB"));
        assert!(caps.gvfs.supports_scheme("ftp"));
        assert!(caps.gvfs.supports_scheme("ftps"));
        assert!(caps.gvfs.supports_scheme("mtp"));
        assert!(!caps.gvfs.supports_scheme("dav"));
        assert!(!caps.gvfs.supports_scheme("afc"));

        // Without `gio` binary, supports_scheme must return false even if .mount files exist.
        let no_gio = SystemCapabilities::detect_with(
            &[],
            None,
            std::slice::from_ref(&mounts_dir),
            false,
        );
        assert!(!no_gio.gvfs.supports_scheme("sftp"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fc_list_and_fc_match_strictly_filter_to_ttf_and_otf() {
        assert!(is_supported_egui_font_path(Path::new("/usr/share/fonts/Inter.otf")));
        assert!(is_supported_egui_font_path(Path::new("/usr/share/fonts/NotoSans.TTF")));
        assert!(!is_supported_egui_font_path(Path::new("/fonts/ibm.woff")));
        assert!(!is_supported_egui_font_path(Path::new("/fonts/ibm.woff2")));
        assert!(!is_supported_egui_font_path(Path::new("/fonts/fixed.pcf.gz")));
        assert!(!is_supported_egui_font_path(Path::new("/fonts/NotoCJK.ttc")));

        let sample_list = "\
/fonts/IBM.woff2\tIBM Plex Sans\tRegular\t\n\
/fonts/Old.pcf.gz\tFixedBitmap\tRegular\t100\n\
/fonts/CJK.ttc\tNoto Sans CJK\tRegular\t\n\
/fonts/Inter-Italic.otf\tInter\tItalic\t\n\
/fonts/Inter-Regular.otf\tInter\tRegular\t\n\
/fonts/JetBrainsMono-Regular.ttf\tJetBrains Mono,JetBrains Mono Regular\tRegular\t100\n\
/fonts/FiraCode-Bold.ttf\tFira Code\tBold\t100\n\
/fonts/IBM-SemiBold.otf\tIBM Plex Sans,IBM Plex Sans SmBld\tSemiBold,Regular\t\n";

        let (ui, mono) = parse_fc_list_output(sample_list);
        let ui_names: Vec<&str> = ui.iter().map(|f| f.family.as_str()).collect();
        let mono_names: Vec<&str> = mono.iter().map(|f| f.family.as_str()).collect();
        assert_eq!(ui_names, vec!["IBM Plex Sans", "Inter"]);
        assert_eq!(mono_names, vec!["Fira Code", "JetBrains Mono"]);
        // Regular style must beat Italic for Inter.
        let inter = ui.iter().find(|f| f.family == "Inter").unwrap();
        assert_eq!(inter.path, PathBuf::from("/fonts/Inter-Regular.otf"));

        // Mock fc-match / fc-list binaries in temp $PATH
        let dir = unique_temp_dir("mock-fc");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        make_exec(
            &bin_dir,
            "fc-match",
            "#!/bin/sh\n\
             case \"$*\" in\n\
               *monospace*) printf '/fonts/JetBrainsMono-Regular.ttf\\tJetBrains Mono\\n' ;;\n\
               *) printf '/fonts/Inter-Regular.otf\\tInter\\n' ;;\n\
             esac\n",
        );
        make_exec(
            &bin_dir,
            "fc-list",
            "#!/bin/sh\n\
             printf '/fonts/Skip.woff2\\tSkipWeb\\tRegular\\t\\n'\n\
             printf '/fonts/Skip.pcf.gz\\tSkipBmp\\tRegular\\t100\\n'\n\
             printf '/fonts/Inter-Regular.otf\\tInter\\tRegular\\t\\n'\n\
             printf '/fonts/JetBrainsMono-Regular.ttf\\tJetBrains Mono\\tRegular\\t100\\n'\n",
        );

        let caps = SystemCapabilities::detect_with(
            std::slice::from_ref(&bin_dir),
            None,
            &[],
            true,
        );
        assert_eq!(caps.fonts.auto_ui_label(), "Auto (Inter)");
        assert_eq!(caps.fonts.auto_mono_label(), "Auto (JetBrains Mono)");
        assert_eq!(caps.fonts.ui_fallback_list(), vec!["Inter"]);
        assert_eq!(caps.fonts.mono_fallback_list(), vec!["JetBrains Mono"]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_pathext_precedence_bsdtar_probe_multi_token_terminal_and_mono_word_match() {
        // PATHEXT precedence: .com > .exe > .bat > .cmd and case-insensitive normalization.
        let pathext = parse_windows_pathext(Some(".CMD;.BAT;.EXE;.COM;.PS1"));
        assert_eq!(&pathext[..4], &[".com", ".exe", ".bat", ".cmd"]);
        let mut map = HashMap::new();
        insert_windows_dir_candidates(
            vec![
                ("Git.CMD".to_owned(), PathBuf::from(r"C:\bin\Git.CMD")),
                ("git.exe".to_owned(), PathBuf::from(r"C:\bin\git.exe")),
                ("tool.cmd".to_owned(), PathBuf::from(r"C:\bin\tool.cmd")),
                ("tool.bat".to_owned(), PathBuf::from(r"C:\bin\tool.bat")),
                ("tool.com".to_owned(), PathBuf::from(r"C:\bin\tool.com")),
                ("tool.exe".to_owned(), PathBuf::from(r"C:\bin\tool.exe")),
            ],
            &pathext,
            &mut map,
        );
        assert_eq!(map.get("git"), Some(&PathBuf::from(r"C:\bin\git.exe")));
        assert_eq!(map.get("tool"), Some(&PathBuf::from(r"C:\bin\tool.com")));
        assert_eq!(
            normalize_windows_bin_name("Kitty.EXE", &pathext),
            ("kitty".to_owned(), Some(1))
        );

        // bsdtar/libarchive detection routes `tar` -> `caps.bsdtar`.
        assert!(is_bsdtar_version_output("bsdtar 3.7.7 - libarchive 3.7.7"));
        assert!(!is_bsdtar_version_output("tar (GNU tar) 1.35"));
        let dir = unique_temp_dir("syscaps-fixes");
        let term_dir = dir.join("my term");
        fs::create_dir_all(&term_dir).unwrap();
        let mock_kitty = make_exec(&term_dir, "kitty", "#!/bin/sh\nexit 0\n");
        let bin_dir = dir.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        make_exec(&bin_dir, "tar", "#!/bin/sh\necho 'bsdtar 3.7.7 - libarchive 3.7.7'\n");

        let quoted_env = format!("\"{}\" --single-instance", mock_kitty.display());
        let caps = SystemCapabilities::detect_with(
            &[PathBuf::from("relative/skip"), bin_dir.clone()],
            Some(&quoted_env),
            &[],
            true,
        );
        assert!(caps.archives.tar.is_none(), "bsdtar masquerading as tar must not populate caps.tar");
        assert_eq!(caps.archives.bsdtar, Some(bin_dir.join("tar")));
        assert_eq!(
            caps.terminals.preferred_terminal_label("").as_deref(),
            Some("Kitty")
        );
        assert_eq!(TerminalCaps::exec_wrapper_flags(&quoted_env), &["--"]);
        assert!(is_executable_file(&mock_kitty));
        assert!(!is_executable_file(&term_dir));

        // Relative $PATH dir must be ignored.
        let rel_bins = scan_path_executables(&[PathBuf::from(".")]);
        assert!(rel_bins.is_empty());

        // Monospace word matching rejects "Unicode" and "Encode", accepts Code/FiraCode/SourceCodePro.
        assert!(!is_monospace_font("Noto Sans Unicode", ""));
        assert!(!is_monospace_font("Encode Sans", ""));
        assert!(is_monospace_font("Fira Code", ""));
        assert!(is_monospace_font("FiraCode", ""));
        assert!(is_monospace_font("SourceCodePro-Regular", ""));
        assert!(is_monospace_font("JetBrains Mono", ""));

        let _ = fs::remove_dir_all(&dir);
    }
}
