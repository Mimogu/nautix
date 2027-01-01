use std::path::{Path, PathBuf};

use eframe::egui;

use crate::sys_caps::{FontCaps, is_supported_egui_font_path};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThemeId {
    Obsidian,
    Midnight,
    Forest,
    Daylight,
}

impl ThemeId {
    pub fn label(self) -> &'static str {
        match self {
            Self::Obsidian => "Obsidian",
            Self::Midnight => "Midnight",
            Self::Forest => "Emerald",
            Self::Daylight => "Daylight",
        }
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::Obsidian => "obsidian",
            Self::Midnight => "midnight",
            Self::Forest => "forest",
            Self::Daylight => "daylight",
        }
    }

    pub fn from_key(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "midnight" => Self::Midnight,
            "forest" | "emerald" => Self::Forest,
            "daylight" | "light" => Self::Daylight,
            _ => Self::Obsidian,
        }
    }

    pub fn next(self) -> Self {
        match self {
            Self::Obsidian => Self::Midnight,
            Self::Midnight => Self::Forest,
            Self::Forest => Self::Daylight,
            Self::Daylight => Self::Obsidian,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    // Legacy / core surface aliases (preserved for full compatibility)
    pub bg_base: egui::Color32,
    pub bg_panel: egui::Color32,
    pub bg_surface: egui::Color32,
    pub bg_elevated: egui::Color32,
    pub border: egui::Color32,
    pub text_primary: egui::Color32,
    pub text_muted: egui::Color32,
    pub accent: egui::Color32,
    pub on_accent: egui::Color32,
    pub accent_soft: egui::Color32,
    pub folder_color: egui::Color32,
    pub success: egui::Color32,
    pub warning: egui::Color32,
    pub danger: egui::Color32,
    pub is_light: bool,

    // Material 3 tonal surface hierarchy & container tokens
    pub surface_lowest: egui::Color32,
    pub surface_low: egui::Color32,
    pub surface: egui::Color32,
    pub surface_high: egui::Color32,
    pub surface_highest: egui::Color32,
    pub primary_container: egui::Color32,
    pub on_primary_container: egui::Color32,
    pub secondary_container: egui::Color32,
    pub outline: egui::Color32,
    pub outline_variant: egui::Color32,
}

impl Palette {
    /// Readable foreground color for disabled buttons and icons across both Daylight and dark themes.
    /// Guarantees crisp non-text UI contrast (`>= 3.0:1` on `surface_low`) without looking active.
    pub fn disabled_fg(&self) -> egui::Color32 {
        let alpha = if self.is_light { 168 } else { 142 };
        egui::Color32::from_rgba_unmultiplied(
            self.text_muted.r(),
            self.text_muted.g(),
            self.text_muted.b(),
            alpha,
        )
    }
}

/// Returns a readable disabled foreground color for buttons and icons in the given palette.
pub fn disabled_fg(pal: &Palette) -> egui::Color32 {
    pal.disabled_fg()
}

pub fn palette(id: ThemeId) -> Palette {
    match id {
        ThemeId::Obsidian => {
            let surface_lowest = egui::Color32::from_rgb(13, 16, 23);
            let surface_low = egui::Color32::from_rgb(18, 22, 31);
            let surface = egui::Color32::from_rgb(23, 27, 38);
            let surface_high = egui::Color32::from_rgb(31, 36, 50);
            let surface_highest = egui::Color32::from_rgb(41, 48, 66);
            let outline_variant = egui::Color32::from_rgb(48, 56, 76);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(243, 246, 255),
                text_muted: egui::Color32::from_rgb(168, 180, 206),
                accent: egui::Color32::from_rgb(122, 174, 255),
                on_accent: egui::Color32::from_rgb(11, 18, 32),
                accent_soft: egui::Color32::from_rgba_unmultiplied(74, 132, 240, 68),
                folder_color: egui::Color32::from_rgb(134, 186, 255),
                success: egui::Color32::from_rgb(92, 218, 152),
                warning: egui::Color32::from_rgb(246, 194, 84),
                danger: egui::Color32::from_rgb(250, 114, 118),
                is_light: false,
                surface_lowest,
                surface_low,
                surface,
                surface_high,
                surface_highest,
                primary_container: egui::Color32::from_rgb(30, 58, 108),
                on_primary_container: egui::Color32::from_rgb(224, 237, 255),
                secondary_container: egui::Color32::from_rgb(40, 49, 72),
                outline: egui::Color32::from_rgb(92, 102, 130),
                outline_variant,
            }
        }
        ThemeId::Midnight => {
            let surface_lowest = egui::Color32::from_rgb(11, 12, 23);
            let surface_low = egui::Color32::from_rgb(17, 19, 34);
            let surface = egui::Color32::from_rgb(23, 26, 46);
            let surface_high = egui::Color32::from_rgb(32, 36, 62);
            let surface_highest = egui::Color32::from_rgb(42, 48, 79);
            let outline_variant = egui::Color32::from_rgb(52, 58, 92);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(244, 245, 255),
                text_muted: egui::Color32::from_rgb(174, 182, 216),
                accent: egui::Color32::from_rgb(184, 146, 255),
                on_accent: egui::Color32::from_rgb(13, 10, 30),
                accent_soft: egui::Color32::from_rgba_unmultiplied(146, 102, 245, 68),
                folder_color: egui::Color32::from_rgb(194, 164, 255),
                success: egui::Color32::from_rgb(92, 220, 164),
                warning: egui::Color32::from_rgb(246, 196, 92),
                danger: egui::Color32::from_rgb(250, 116, 134),
                is_light: false,
                surface_lowest,
                surface_low,
                surface,
                surface_high,
                surface_highest,
                primary_container: egui::Color32::from_rgb(58, 38, 112),
                on_primary_container: egui::Color32::from_rgb(238, 226, 255),
                secondary_container: egui::Color32::from_rgb(44, 44, 78),
                outline: egui::Color32::from_rgb(98, 104, 142),
                outline_variant,
            }
        }
        ThemeId::Forest => {
            let surface_lowest = egui::Color32::from_rgb(10, 16, 15);
            let surface_low = egui::Color32::from_rgb(16, 23, 21);
            let surface = egui::Color32::from_rgb(22, 31, 28);
            let surface_high = egui::Color32::from_rgb(30, 43, 39);
            let surface_highest = egui::Color32::from_rgb(40, 56, 51);
            let outline_variant = egui::Color32::from_rgb(48, 68, 61);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(240, 252, 247),
                text_muted: egui::Color32::from_rgb(166, 196, 185),
                accent: egui::Color32::from_rgb(74, 226, 168),
                on_accent: egui::Color32::from_rgb(8, 22, 18),
                accent_soft: egui::Color32::from_rgba_unmultiplied(54, 198, 144, 64),
                folder_color: egui::Color32::from_rgb(88, 232, 178),
                success: egui::Color32::from_rgb(86, 232, 162),
                warning: egui::Color32::from_rgb(244, 198, 88),
                danger: egui::Color32::from_rgb(248, 116, 118),
                is_light: false,
                surface_lowest,
                surface_low,
                surface,
                surface_high,
                surface_highest,
                primary_container: egui::Color32::from_rgb(18, 76, 56),
                on_primary_container: egui::Color32::from_rgb(212, 253, 236),
                secondary_container: egui::Color32::from_rgb(34, 58, 50),
                outline: egui::Color32::from_rgb(86, 116, 106),
                outline_variant,
            }
        }
        ThemeId::Daylight => {
            let surface_lowest = egui::Color32::from_rgb(255, 255, 255);
            let surface_low = egui::Color32::from_rgb(247, 249, 253);
            let surface = egui::Color32::from_rgb(239, 244, 250);
            let surface_high = egui::Color32::from_rgb(229, 236, 246);
            let surface_highest = egui::Color32::from_rgb(218, 227, 241);
            let outline_variant = egui::Color32::from_rgb(202, 212, 227);
            Palette {
                bg_base: surface_low,
                bg_panel: surface,
                bg_surface: surface_lowest,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(14, 20, 34),
                text_muted: egui::Color32::from_rgb(66, 80, 102),
                accent: egui::Color32::from_rgb(20, 72, 196),
                on_accent: egui::Color32::from_rgb(255, 255, 255),
                accent_soft: egui::Color32::from_rgba_unmultiplied(37, 99, 235, 38),
                folder_color: egui::Color32::from_rgb(20, 72, 196),
                success: egui::Color32::from_rgb(19, 122, 58),
                warning: egui::Color32::from_rgb(162, 74, 6),
                danger: egui::Color32::from_rgb(185, 28, 28),
                is_light: true,
                surface_lowest,
                surface_low,
                surface,
                surface_high,
                surface_highest,
                primary_container: egui::Color32::from_rgb(214, 228, 255),
                on_primary_container: egui::Color32::from_rgb(12, 36, 98),
                secondary_container: egui::Color32::from_rgb(224, 233, 248),
                outline: egui::Color32::from_rgb(112, 125, 146),
                outline_variant,
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FontOption {
    pub id: String,
    pub label: String,
    pub path: PathBuf,
    pub bold_path: Option<PathBuf>,
}

/// Normalizes a font family name into a stable lowercase kebab-case identifier
/// (e.g. `"IBM Plex Sans"` -> `"ibm-plex-sans"`, `"JetBrains Mono"` -> `"jetbrains-mono"`).
pub fn font_id_for_family(family: &str) -> String {
    let mut out = String::with_capacity(family.len());
    let mut prev_dash = true;
    for ch in family.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

fn find_first_font(dirs: &[PathBuf], filenames: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        for name in filenames {
            let candidate = dir.join(name);
            if candidate.is_file() && is_supported_egui_font_path(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

fn strip_regular_suffix(stem: &str) -> &str {
    for suffix in [
        "-Regular",
        "_Regular",
        " Regular",
        "-regular",
        "_regular",
        " regular",
        "-Book",
        "-Normal",
        "-Roman",
        "-R",
    ] {
        if let Some(prefix) = stem.strip_suffix(suffix)
            && !prefix.is_empty()
        {
            return prefix;
        }
    }
    stem
}

fn bold_companion_rank(filename_lower: &str) -> Option<u8> {
    if filename_lower.contains("italic")
        || filename_lower.contains("oblique")
        || filename_lower.contains("black")
        || filename_lower.contains("extrabold")
        || filename_lower.contains("heavy")
    {
        return None;
    }
    if filename_lower.contains("semibold")
        || filename_lower.contains("semi-bold")
        || filename_lower.contains("smbd")
        || filename_lower.contains("demibold")
    {
        Some(0)
    } else if filename_lower.contains("medium") {
        Some(1)
    } else if filename_lower.contains("bold") || filename_lower.ends_with("-b.ttf") || filename_lower.ends_with("-b.otf") {
        Some(2)
    } else {
        None
    }
}

/// Locates a sibling SemiBold/Medium/Bold `.ttf`/`.otf` face alongside `regular_path`.
fn find_bold_companion(regular_path: &Path) -> Option<PathBuf> {
    let parent = regular_path.parent()?;
    let reg_stem = regular_path.file_stem()?.to_str()?;
    let prefix = strip_regular_suffix(reg_stem).to_ascii_lowercase();
    if prefix.is_empty() {
        return None;
    }

    let rd = std::fs::read_dir(parent).ok()?;
    let mut best: Option<(u8, PathBuf)> = None;
    for entry in rd.flatten() {
        let candidate = entry.path();
        if candidate == regular_path
            || !candidate.is_file()
            || !is_supported_egui_font_path(&candidate)
        {
            continue;
        }
        let Some(fname) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let lower = fname.to_ascii_lowercase();
        if !lower.starts_with(&prefix) {
            continue;
        }
        let Some(rank) = bold_companion_rank(&lower) else {
            continue;
        };
        match &best {
            Some((best_rank, _)) if *best_rank <= rank => {}
            _ => best = Some((rank, candidate)),
        }
    }
    best.map(|(_, p)| p)
}

fn system_font_search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local/share/fonts"));
        dirs.push(home.join(".fonts"));
    }
    for d in [
        "/usr/share/fonts/inter",
        "/usr/share/fonts/TTF",
        "/usr/share/fonts/OTF",
        "/usr/share/fonts/Adwaita",
        "/usr/share/fonts/cantarell",
        "/usr/share/fonts/noto",
        "/usr/share/fonts/OpenSans",
        "/usr/share/fonts/open-sans",
        "/usr/share/fonts/fira",
        "/usr/share/fonts/roboto",
        "/usr/share/fonts/ubuntu",
        "/usr/share/fonts/liberation",
        "/usr/share/fonts/dejavu",
        "/usr/share/fonts/jetbrains-mono",
        "/usr/share/fonts/truetype/inter",
        "/usr/share/fonts/truetype/noto",
        "/usr/share/fonts/truetype/roboto",
        "/usr/share/fonts/truetype/ubuntu",
        "/usr/share/fonts/truetype/dejavu",
        "/usr/share/fonts/truetype/liberation",
        "/usr/share/fonts/truetype/fira",
        "/usr/share/fonts/truetype/hack",
        "/usr/share/fonts/opentype/cantarell",
        "/usr/share/fonts/opentype/fira",
        "/usr/share/fonts/google-noto",
        "/usr/share/fonts",
        "C:\\Windows\\Fonts",
    ] {
        let p = PathBuf::from(d);
        if p.is_dir() && !dirs.contains(&p) {
            dirs.push(p);
        }
    }
    dirs
}

fn discover_fallback_sans_fonts() -> Vec<FontOption> {
    let search_dirs = system_font_search_dirs();
    let sans_specs: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "inter",
            "Inter",
            &["Inter-Regular.ttf", "Inter-Regular.otf", "InterVariable.ttf"],
            &["Inter-SemiBold.ttf", "Inter-Medium.ttf", "Inter-Bold.ttf", "Inter-SemiBold.otf"],
        ),
        (
            "adwaita-sans",
            "Adwaita Sans",
            &["AdwaitaSans-Regular.ttf"],
            &["AdwaitaSans-SemiBold.ttf", "AdwaitaSans-Bold.ttf", "AdwaitaSans-Medium.ttf"],
        ),
        (
            "cantarell",
            "Cantarell",
            &["Cantarell-Regular.otf", "Cantarell-Regular.ttf", "Cantarell-VF.otf"],
            &["Cantarell-Bold.otf", "Cantarell-Bold.ttf"],
        ),
        (
            "noto-sans",
            "Noto Sans",
            &["NotoSans-Regular.ttf"],
            &["NotoSans-SemiBold.ttf", "NotoSans-Medium.ttf", "NotoSans-Bold.ttf"],
        ),
        (
            "open-sans",
            "Open Sans",
            &["OpenSans-Regular.ttf"],
            &["OpenSans-SemiBold.ttf", "OpenSans-Medium.ttf", "OpenSans-Bold.ttf"],
        ),
        (
            "fira-sans",
            "Fira Sans",
            &["FiraSans-Regular.ttf", "FiraSans-Regular.otf"],
            &["FiraSans-SemiBold.ttf", "FiraSans-Medium.ttf", "FiraSans-Bold.ttf", "FiraSans-SemiBold.otf"],
        ),
        (
            "roboto",
            "Roboto",
            &["Roboto-Regular.ttf"],
            &["Roboto-Medium.ttf", "Roboto-Bold.ttf"],
        ),
        (
            "ubuntu",
            "Ubuntu",
            &["Ubuntu-Regular.ttf", "Ubuntu-R.ttf"],
            &["Ubuntu-Medium.ttf", "Ubuntu-Bold.ttf", "Ubuntu-B.ttf"],
        ),
        (
            "dejavu-sans",
            "DejaVu Sans",
            &["DejaVuSans.ttf"],
            &["DejaVuSans-Bold.ttf"],
        ),
        (
            "liberation-sans",
            "Liberation Sans",
            &["LiberationSans-Regular.ttf"],
            &["LiberationSans-Bold.ttf"],
        ),
    ];

    let mut sans = Vec::new();
    for &(id, label, reg_names, bold_names) in sans_specs {
        if let Some(path) = find_first_font(&search_dirs, reg_names) {
            let bold_path = find_first_font(&search_dirs, bold_names)
                .or_else(|| find_bold_companion(&path));
            sans.push(FontOption {
                id: id.to_owned(),
                label: label.to_owned(),
                path,
                bold_path,
            });
        }
    }
    sans
}

fn discover_fallback_mono_fonts() -> Vec<FontOption> {
    let search_dirs = system_font_search_dirs();
    let mono_specs: &[(&str, &str, &[&str], &[&str])] = &[
        (
            "jetbrains-mono",
            "JetBrains Mono",
            &[
                "JetBrainsMono-Regular.ttf",
                "JetBrainsMonoNL-Regular.ttf",
                "JetBrainsMonoNerdFontMono-Regular.ttf",
            ],
            &[
                "JetBrainsMono-SemiBold.ttf",
                "JetBrainsMonoNL-SemiBold.ttf",
                "JetBrainsMono-Bold.ttf",
                "JetBrainsMono-Medium.ttf",
            ],
        ),
        (
            "adwaita-mono",
            "Adwaita Mono",
            &["AdwaitaMono-Regular.ttf"],
            &["AdwaitaMono-Bold.ttf", "AdwaitaMono-SemiBold.ttf"],
        ),
        (
            "fira-code",
            "Fira Code",
            &["FiraCode-Regular.ttf", "FiraCode-Regular.otf"],
            &["FiraCode-SemiBold.ttf", "FiraCode-Medium.ttf", "FiraCode-Bold.ttf"],
        ),
        (
            "hack",
            "Hack",
            &["Hack-Regular.ttf"],
            &["Hack-Bold.ttf"],
        ),
        (
            "cascadia-code",
            "Cascadia Code",
            &[
                "CascadiaCode-Regular.ttf",
                "CascadiaCode.ttf",
                "CaskaydiaCoveNerdFontMono-Regular.ttf",
            ],
            &["CascadiaCode-SemiBold.ttf", "CascadiaCode-Bold.ttf"],
        ),
        (
            "dejavu-sans-mono",
            "DejaVu Sans Mono",
            &["DejaVuSansMono.ttf"],
            &["DejaVuSansMono-Bold.ttf"],
        ),
        (
            "noto-sans-mono",
            "Noto Sans Mono",
            &["NotoSansMono-Regular.ttf"],
            &["NotoSansMono-SemiBold.ttf", "NotoSansMono-Bold.ttf"],
        ),
    ];

    let mut mono = Vec::new();
    for &(id, label, reg_names, bold_names) in mono_specs {
        if let Some(path) = find_first_font(&search_dirs, reg_names) {
            let bold_path = find_first_font(&search_dirs, bold_names)
                .or_else(|| find_bold_companion(&path));
            mono.push(FontOption {
                id: id.to_owned(),
                label: label.to_owned(),
                path,
                bold_path,
            });
        }
    }
    mono
}

fn font_option_from_detected(family: &str, path: &Path) -> Option<FontOption> {
    let label = family.trim();
    if label.is_empty() || !path.is_file() || !is_supported_egui_font_path(path) {
        return None;
    }
    let id = font_id_for_family(label);
    if id.is_empty() {
        return None;
    }
    Some(FontOption {
        id,
        label: label.to_owned(),
        path: path.to_path_buf(),
        bold_path: find_bold_companion(path),
    })
}

/// Converts dynamic `sys_caps::FontCaps` (`fc-match` / `fc-list`, `.ttf`/`.otf`-only) into
/// UI and monospace `FontOption` lists, falling back cleanly to filesystem paths if `fontconfig`
/// is unavailable or has not populated `caps` yet.
pub fn discover_system_fonts_from_caps(caps: &FontCaps) -> (Vec<FontOption>, Vec<FontOption>) {
    let mut sans = Vec::new();
    for f in &caps.ui_fonts {
        if let Some(opt) = font_option_from_detected(&f.family, &f.path)
            && !sans.iter().any(|existing: &FontOption| existing.id == opt.id)
        {
            sans.push(opt);
        }
    }
    if let (Some(fam), Some(path)) = (&caps.auto_ui_family, &caps.auto_ui_path)
        && let Some(opt) = font_option_from_detected(fam, path)
        && !sans.iter().any(|existing| existing.id == opt.id)
    {
        sans.insert(0, opt);
    }
    if sans.is_empty() {
        sans = discover_fallback_sans_fonts();
    }

    let mut mono = Vec::new();
    for f in &caps.mono_fonts {
        if let Some(opt) = font_option_from_detected(&f.family, &f.path)
            && !mono.iter().any(|existing: &FontOption| existing.id == opt.id)
        {
            mono.push(opt);
        }
    }
    if let (Some(fam), Some(path)) = (&caps.auto_mono_family, &caps.auto_mono_path)
        && let Some(opt) = font_option_from_detected(fam, path)
        && !mono.iter().any(|existing| existing.id == opt.id)
    {
        mono.insert(0, opt);
    }
    if mono.is_empty() {
        mono = discover_fallback_mono_fonts();
    }

    (sans, mono)
}

/// Discovers installed Linux sans-serif and monospace fonts via `sys_caps::current().fonts`
/// (dynamic fontconfig discovery) with safe filesystem fallback paths.
#[cfg(test)]
pub fn discover_system_fonts() -> (Vec<FontOption>, Vec<FontOption>) {
    let caps = crate::sys_caps::current();
    discover_system_fonts_from_caps(&caps.fonts)
}

/// Returns the `"Auto (<Family>)"` display label for the resolved UI font from `FontCaps`.
pub fn auto_ui_font_label(caps: &FontCaps) -> String {
    if let Some(ref fam) = caps.auto_ui_family
        && !fam.trim().is_empty()
    {
        return caps.auto_ui_label();
    }
    let (sans, _) = discover_system_fonts_from_caps(caps);
    if let Some(first) = sans.first() {
        format!("Auto ({})", first.label)
    } else {
        "Auto (System Default)".to_owned()
    }
}

/// Returns the `"Auto (<Family>)"` display label for the resolved monospace font from `FontCaps`.
pub fn auto_mono_font_label(caps: &FontCaps) -> String {
    if let Some(ref fam) = caps.auto_mono_family
        && !fam.trim().is_empty()
    {
        return caps.auto_mono_label();
    }
    let (_, mono) = discover_system_fonts_from_caps(caps);
    if let Some(first) = mono.first() {
        format!("Auto ({})", first.label)
    } else {
        "Auto (System Default)".to_owned()
    }
}

/// Resolves the ComboBox display label for a stored font preference (`"auto"`, font id, or family).
pub fn resolve_font_display_label(choice: &str, opts: &[FontOption], auto_label: &str) -> String {
    let trimmed = choice.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        return auto_label.to_owned();
    }
    let norm = font_id_for_family(trimmed);
    opts.iter()
        .find(|o| {
            o.id.eq_ignore_ascii_case(trimmed)
                || o.label.eq_ignore_ascii_case(trimmed)
                || (!norm.is_empty() && o.id == norm)
        })
        .map(|o| o.label.clone())
        .unwrap_or_else(|| trimmed.to_owned())
}

/// Clamps and sanitizes `font_scale` into `[0.85, 1.35]` (defaulting non-finite values to `1.0`).
pub fn sanitize_font_scale(font_scale: f32) -> f32 {
    if font_scale.is_finite() {
        font_scale.clamp(0.85, 1.35)
    } else {
        1.0
    }
}

/// Returns a `FontId` using the dedicated SemiBold/Bold proportional font family.
pub fn semibold_font(size: f32) -> egui::FontId {
    egui::FontId::new(size, egui::FontFamily::Name("semibold".into()))
}

/// Returns a proportional `FontId` scaled by the sanitized user `font_scale`.
pub fn scaled_font(size: f32, scale: f32) -> egui::FontId {
    egui::FontId::proportional(size * sanitize_font_scale(scale))
}

/// Returns a monospace `FontId` scaled by the sanitized user `font_scale`.
pub fn scaled_mono(size: f32, scale: f32) -> egui::FontId {
    egui::FontId::monospace(size * sanitize_font_scale(scale))
}

/// Returns a SemiBold `FontId` scaled by the sanitized user `font_scale`.
pub fn scaled_semibold(size: f32, scale: f32) -> egui::FontId {
    semibold_font(size * sanitize_font_scale(scale))
}

/// Loads crisp native Linux UI & monospace fonts into egui with graceful fallback.
#[cfg(test)]
pub fn install_fonts(ctx: &egui::Context) {
    install_fonts_with_choice(ctx, "auto", "auto");
}

fn pick_font_with_auto(
    opts: &[FontOption],
    choice: &str,
    auto_family: Option<&str>,
    auto_path: Option<&Path>,
) -> Option<FontOption> {
    let resolve_auto = || -> Option<FontOption> {
        if let Some(path) = auto_path
            && path.is_file()
            && is_supported_egui_font_path(path)
        {
            if let Some(existing) = opts.iter().find(|o| o.path == path) {
                return Some(existing.clone());
            }
            let fam = auto_family
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("System Default");
            return Some(FontOption {
                id: font_id_for_family(fam),
                label: fam.to_owned(),
                path: path.to_path_buf(),
                bold_path: find_bold_companion(path),
            });
        }
        if let Some(fam) = auto_family.map(str::trim).filter(|s| !s.is_empty())
            && let Some(found) = opts.iter().find(|o| o.label.eq_ignore_ascii_case(fam))
        {
            return Some(found.clone());
        }
        opts.first().cloned()
    };

    let trimmed = choice.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
        resolve_auto()
    } else {
        let norm = font_id_for_family(trimmed);
        opts.iter()
            .find(|o| {
                o.id.eq_ignore_ascii_case(trimmed)
                    || o.label.eq_ignore_ascii_case(trimmed)
                    || (!norm.is_empty() && o.id == norm)
            })
            .cloned()
            .or_else(resolve_auto)
    }
}

fn find_symbol_fallback_path(caps: &FontCaps) -> Option<PathBuf> {
    // 1. Dynamic fontconfig symbol font match (strictly .ttf/.otf)
    for needle in [
        "symbols nerd font",
        "noto sans symbols 2",
        "noto sans symbols",
        "dejavu sans",
    ] {
        for f in caps.ui_fonts.iter().chain(caps.mono_fonts.iter()) {
            if f.family.to_ascii_lowercase().contains(needle)
                && f.path.is_file()
                && is_supported_egui_font_path(&f.path)
            {
                return Some(f.path.clone());
            }
        }
    }

    // 2. Safe static fallback paths when fontconfig is unavailable
    let symbol_candidates = [
        "/usr/share/fonts/TTF/SymbolsNerdFont-Regular.ttf",
        "/usr/share/fonts/TTF/SymbolsNerdFontMono-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSansSymbols2-Regular.ttf",
        "/usr/share/fonts/google-noto/NotoSansSymbols-Regular.ttf",
        "/usr/share/fonts/google-noto-vf/NotoSansSymbols[wght].ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
        "/usr/share/fonts/dejavu-sans-fonts/DejaVuSans.ttf",
    ];
    for path in symbol_candidates {
        let p = Path::new(path);
        if p.is_file() && is_supported_egui_font_path(p) {
            return Some(p.to_path_buf());
        }
    }
    None
}

/// Loads user-selected (or `"auto"`) system sans-serif, semibold, and monospace fonts into egui
/// using the supplied `FontCaps` (with safe filesystem fallbacks).
pub fn install_fonts_with_caps(
    ctx: &egui::Context,
    sans_id: &str,
    mono_id: &str,
    caps: &FontCaps,
) {
    let mut fonts = egui::FontDefinitions::default();
    let (sans_opts, mono_opts) = discover_system_fonts_from_caps(caps);

    // Always register the dedicated "semibold" family with egui's default proportional fallbacks
    let mut semibold_chain = fonts
        .families
        .get(&egui::FontFamily::Proportional)
        .cloned()
        .unwrap_or_default();

    if let Some(sans) = pick_font_with_auto(
        &sans_opts,
        sans_id,
        caps.auto_ui_family.as_deref(),
        caps.auto_ui_path.as_deref(),
    ) {
        if let Ok(bytes) = std::fs::read(&sans.path) {
            fonts.font_data.insert(
                "ui_sans".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "ui_sans".to_owned());
            semibold_chain.insert(0, "ui_sans".to_owned());
        }

        if let Some(ref bp) = sans.bold_path
            && let Ok(bytes) = std::fs::read(bp)
        {
            fonts.font_data.insert(
                "ui_semibold".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            semibold_chain.insert(0, "ui_semibold".to_owned());
        }
    }

    fonts
        .families
        .insert(egui::FontFamily::Name("semibold".into()), semibold_chain);

    if let Some(mono) = pick_font_with_auto(
        &mono_opts,
        mono_id,
        caps.auto_mono_family.as_deref(),
        caps.auto_mono_path.as_deref(),
    ) && let Ok(bytes) = std::fs::read(&mono.path)
    {
        fonts.font_data.insert(
            "ui_mono".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .insert(0, "ui_mono".to_owned());
    }

    if let Some(sym_path) = find_symbol_fallback_path(caps)
        && let Ok(bytes) = std::fs::read(&sym_path)
    {
        fonts.font_data.insert(
            "ui_symbols".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(bytes)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .push("ui_symbols".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Name("semibold".into()))
            .or_default()
            .push("ui_symbols".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("ui_symbols".to_owned());
    }

    ctx.set_fonts(fonts);
}

/// Loads user-selected (or `"auto"`) system sans-serif, semibold, and monospace fonts into egui.
#[cfg(test)]
pub fn install_fonts_with_choice(ctx: &egui::Context, sans_id: &str, mono_id: &str) {
    let caps = crate::sys_caps::current();
    install_fonts_with_caps(ctx, sans_id, mono_id, &caps.fonts);
}

pub fn apply_theme(ctx: &egui::Context, id: ThemeId) {
    apply_theme_scaled(ctx, id, 1.0);
}

pub fn apply_theme_scaled(ctx: &egui::Context, id: ThemeId, font_scale: f32) {
    let scale = sanitize_font_scale(font_scale);
    let p = palette(id);
    let mut visuals = if p.is_light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };

    // Material 3 / Dolphin Breeze tonal surface roles
    visuals.panel_fill = p.bg_base;
    visuals.window_fill = if p.is_light {
        p.surface_lowest
    } else {
        p.surface
    };
    visuals.extreme_bg_color = p.bg_surface;
    visuals.faint_bg_color = p.bg_panel;
    visuals.override_text_color = Some(p.text_primary);
    visuals.weak_text_alpha = if p.is_light { 0.72 } else { 0.64 };
    visuals.hyperlink_color = p.accent;
    visuals.warn_fg_color = p.warning;
    visuals.error_fg_color = p.danger;
    visuals.slider_trailing_fill = true;
    visuals.handle_shape = egui::style::HandleShape::Circle;

    // Crisp Material 3 rounding (14px dialogs, 12px menus/cards)
    visuals.window_corner_radius = egui::CornerRadius::same(14);
    visuals.menu_corner_radius = egui::CornerRadius::same(12);
    visuals.window_stroke = egui::Stroke::new(0.85, p.outline_variant);

    // Soft Material 3 elevation shadows
    let shadow_alpha = if p.is_light { 24 } else { 108 };
    visuals.window_shadow = egui::Shadow {
        offset: [0, 10],
        blur: 28,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 20,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
    };

    // Selection styling
    visuals.selection.bg_fill = p.primary_container;
    visuals.selection.stroke = egui::Stroke::new(1.0, p.accent);

    // Clean Dolphin/Breeze widget states (8px controls, crisp Material 3 borders & hover/active).
    // Note: egui sliders paint their unfilled rail with `widgets.inactive.bg_fill`, checkboxes
    // & radio buttons use `bg_fill` + `bg_stroke`, and standard buttons use `weak_bg_fill`.
    // Using `surface_highest` in Daylight (and `surface_high` on dark themes) keeps unfilled
    // slider tracks clearly visible on `m3_card_frame` (`surface_low`), dialogs, and status bars.
    let subtle_stroke = egui::Stroke::new(0.75, p.outline_variant);
    let control_stroke = egui::Stroke::new(1.25, p.outline);
    let inactive_control_fill = if p.is_light {
        p.surface_highest
    } else {
        p.surface_high
    };
    let hovered_control_fill = if p.is_light {
        p.outline_variant
    } else {
        p.surface_highest
    };
    let inactive_btn_fill = if p.is_light {
        p.surface
    } else {
        p.surface_high
    };

    visuals.widgets.noninteractive.bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.bg_stroke = subtle_stroke;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = inactive_control_fill;
    visuals.widgets.inactive.weak_bg_fill = inactive_btn_fill;
    visuals.widgets.inactive.bg_stroke = control_stroke;
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = hovered_control_fill;
    visuals.widgets.hovered.weak_bg_fill = p.surface_highest;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.hovered.expansion = 0.0;

    visuals.widgets.active.bg_fill = p.primary_container;
    visuals.widgets.active.weak_bg_fill = p.primary_container;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.25, p.accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, p.on_primary_container);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.open.bg_fill = p.secondary_container;
    visuals.widgets.open.weak_bg_fill = p.secondary_container;
    visuals.widgets.open.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.open.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.open.corner_radius = egui::CornerRadius::same(8);

    let egui_theme = if p.is_light {
        egui::Theme::Light
    } else {
        egui::Theme::Dark
    };
    ctx.set_theme(egui_theme);
    ctx.set_visuals_of(egui_theme, visuals);

    let is_light = p.is_light;
    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 5.5);
        style.spacing.button_padding = egui::vec2(11.0, 5.5);
        style.spacing.window_margin = egui::Margin::same(16);
        style.spacing.menu_margin = egui::Margin::same(7);
        style.spacing.indent = 18.0;
        style.spacing.interact_size = egui::vec2(36.0, 26.0);

        // Smooth floating Dolphin / Breeze scrollbars with crisp dark & light contrast,
        // disabled edge fade (so top/bottom list rows stay crisp), and desktop non-bounce bounds.
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: true,
            bar_width: 9.0,
            handle_min_length: 36.0,
            bar_inner_margin: 3.0,
            bar_outer_margin: 2.0,
            floating_width: 5.0,
            floating_allocated_width: 0.0,
            foreground_color: true,
            dormant_background_opacity: 0.0,
            active_background_opacity: if is_light { 0.24 } else { 0.28 },
            interact_background_opacity: if is_light { 0.38 } else { 0.46 },
            dormant_handle_opacity: if is_light { 0.32 } else { 0.26 },
            active_handle_opacity: if is_light { 0.66 } else { 0.62 },
            interact_handle_opacity: 0.92,
            fade: egui::style::ScrollFadeStyle {
                strength: 0.0,
                size: 0.0,
            },
            kinetic: egui::style::KineticScrollStyle {
                rubber_band: false,
                ..egui::style::KineticScrollStyle::default()
            },
            ..egui::style::ScrollStyle::floating()
        };
        style.scroll_animation =
            egui::style::ScrollAnimation::new(1600.0, egui::Rangef::new(0.09, 0.20));

        // Crisp Material 3 typography scale (scaled by user font_scale 0.85..=1.35)
        style.text_styles.insert(
            egui::TextStyle::Heading,
            egui::FontId::proportional(19.0 * scale),
        );
        style.text_styles.insert(
            egui::TextStyle::Body,
            egui::FontId::proportional(14.0 * scale),
        );
        style.text_styles.insert(
            egui::TextStyle::Button,
            egui::FontId::proportional(13.5 * scale),
        );
        style.text_styles.insert(
            egui::TextStyle::Monospace,
            egui::FontId::monospace(12.5 * scale),
        );
        style.text_styles.insert(
            egui::TextStyle::Small,
            egui::FontId::proportional(11.5 * scale),
        );
    });
}

/// Reusable Material 3 tonal card container (`12px` radius, `surface_low` fill,
/// `1px` `outline_variant` border, `14px × 12px` inner margin).
pub fn m3_card_frame(pal: &Palette) -> egui::Frame {
    egui::Frame::NONE
        .fill(pal.surface_low)
        .stroke(egui::Stroke::new(1.0, pal.outline_variant))
        .corner_radius(egui::CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 12))
}

/// Compact, well-proportioned button (`min_size >= 22px` height, `6px` corner radius)
/// that avoids the vertically crushed oval capsule look of `ui.small_button`.
pub fn compact_button(label: impl Into<egui::WidgetText>) -> egui::Button<'static> {
    egui::Button::new(label)
        .min_size(egui::vec2(0.0, 22.0))
        .corner_radius(egui::CornerRadius::same(6))
}

/// Renders a `compact_button` with crisp `(8.0, 3.0)` button padding and comfortable `22px` height.
pub fn compact_button_ui(
    ui: &mut egui::Ui,
    label: impl Into<egui::WidgetText>,
) -> egui::Response {
    let prev_pad = ui.spacing().button_padding;
    ui.spacing_mut().button_padding = egui::vec2(8.0, 3.0);
    let resp = ui.add(compact_button(label));
    ui.spacing_mut().button_padding = prev_pad;
    resp
}

/// Sleek Material 3 pill toggle switch with smooth animated circular thumb.
pub fn m3_switch(ui: &mut egui::Ui, on: &mut bool, pal: &Palette) -> egui::Response {
    let desired_size = egui::vec2(40.0, 22.0);
    let (rect, mut response) = ui.allocate_exact_size(desired_size, egui::Sense::click());
    if response.clicked() {
        *on = !*on;
        response.mark_changed();
    }
    response.widget_info(|| {
        egui::WidgetInfo::selected(egui::Role::Switch, ui.is_enabled(), *on, "")
    });

    if ui.is_rect_visible(rect) {
        let how_on = ui.ctx().animate_bool_responsive(response.id, *on);
        let radius = rect.height() * 0.5;
        let hovered = response.hovered();
        let enabled = ui.is_enabled();

        let track_fill = if *on {
            if enabled {
                pal.accent
            } else {
                egui::Color32::from_rgba_unmultiplied(pal.accent.r(), pal.accent.g(), pal.accent.b(), 110)
            }
        } else {
            pal.surface_highest
        };
        let track_stroke = if *on {
            egui::Stroke::new(if hovered { 1.2 } else { 0.8 }, pal.accent)
        } else {
            egui::Stroke::new(1.25, if hovered { pal.accent } else { pal.outline })
        };
        ui.painter().rect_filled(rect, radius, track_fill);
        ui.painter()
            .rect_stroke(rect, radius, track_stroke, egui::StrokeKind::Inside);

        let thumb_r = egui::lerp(6.2..=8.2, how_on) + if response.is_pointer_button_down_on() { 0.7 } else { 0.0 };
        let cx = egui::lerp((rect.left() + radius)..=(rect.right() - radius), how_on);
        let center = egui::pos2(cx, rect.center().y);

        // Subtle shadow beneath thumb
        ui.painter().circle_filled(
            center + egui::vec2(0.0, 0.9),
            thumb_r,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, if pal.is_light { 36 } else { 72 }),
        );
        let thumb_col = if *on {
            pal.on_accent
        } else if hovered {
            pal.text_primary
        } else {
            pal.outline
        };
        ui.painter().circle_filled(center, thumb_r, thumb_col);
    }

    response
}

/// Crisp Material 3 tonal pill chip with compact padding and full pill radius.
/// Allocated as a single atomic unbreakable pill so `ui.horizontal_wrapped` wraps whole chips
/// cleanly to the next line without ever splitting characters vertically.
pub fn m3_chip(ui: &mut egui::Ui, text: &str, bg: egui::Color32, fg: egui::Color32) {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_owned(), font, fg);
    let desired = egui::vec2(galley.size().x + 16.0, (galley.size().y + 5.0).max(20.0));
    let (rect, _) = ui.allocate_exact_size(desired, egui::Sense::hover());
    if ui.is_rect_visible(rect) {
        let radius = rect.height() * 0.5;
        let border = egui::Color32::from_rgba_unmultiplied(fg.r(), fg.g(), fg.b(), 42);
        let painter = ui.painter();
        painter.rect_filled(rect, radius, bg);
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(0.75, border),
            egui::StrokeKind::Inside,
        );
        let text_pos = egui::pos2(
            rect.center().x - galley.size().x * 0.5,
            rect.center().y - galley.size().y * 0.5,
        );
        painter.galley(text_pos, galley, fg);
    }
}

/// Smooth rounded Material 3 storage capacity track with dynamic accent/warning/danger fill.
pub fn paint_storage_bar(
    painter: &egui::Painter,
    rect: egui::Rect,
    used_ratio: f32,
    pal: &Palette,
) {
    let ratio = if used_ratio.is_finite() {
        used_ratio.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let radius = rect.height() * 0.5;
    painter.rect_filled(rect, radius, pal.surface_highest);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(
            0.65,
            egui::Color32::from_rgba_unmultiplied(
                pal.outline_variant.r(),
                pal.outline_variant.g(),
                pal.outline_variant.b(),
                180,
            ),
        ),
        egui::StrokeKind::Inside,
    );

    if ratio > 0.0 && rect.width() > 1.0 {
        let fill_col = if ratio >= 0.90 {
            pal.danger
        } else if ratio >= 0.75 {
            pal.warning
        } else {
            pal.accent
        };
        let fill_w = (rect.width() * ratio).max(rect.height().min(rect.width())).min(rect.width());
        let fill_rect = egui::Rect::from_min_size(rect.min, egui::vec2(fill_w, rect.height()));
        painter.rect_filled(fill_rect, radius, fill_col);
        if rect.height() >= 5.0 && fill_w > radius * 2.0 {
            painter.line_segment(
                [
                    egui::pos2(fill_rect.left() + radius, fill_rect.top() + 1.0),
                    egui::pos2(fill_rect.right() - radius, fill_rect.top() + 1.0),
                ],
                egui::Stroke::new(
                    0.8,
                    egui::Color32::from_rgba_unmultiplied(255, 255, 255, if pal.is_light { 75 } else { 52 }),
                ),
            );
        }
    }
}

/// Paint a Material 3 tonal surface card at the requested elevation tier (0..=4).
pub fn paint_tonal_card(
    painter: &egui::Painter,
    rect: egui::Rect,
    pal: &Palette,
    elevation: u8,
    rounding: f32,
) {
    let fill = match elevation {
        0 => pal.surface_lowest,
        1 => pal.surface_low,
        2 => pal.surface,
        3 => pal.surface_high,
        _ => pal.surface_highest,
    };
    let r = rounding.max(0.0);
    painter.rect_filled(rect, r, fill);
    painter.rect_stroke(
        rect,
        r,
        egui::Stroke::new(0.75, pal.outline_variant),
        egui::StrokeKind::Inside,
    );
}

/// Paint a Material 3 Navigation Drawer / Rail pill selection indicator.
pub fn paint_pill_indicator(
    painter: &egui::Painter,
    rect: egui::Rect,
    pal: &Palette,
    active: bool,
) {
    let radius = rect.height() * 0.5;
    if active {
        painter.rect_filled(rect, radius, pal.primary_container);
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(0.85, pal.accent),
            egui::StrokeKind::Inside,
        );
    } else {
        painter.rect_filled(rect, radius, pal.secondary_container);
    }
}

/// Paint a compact Material 3 rounded chip (e.g. git branch badge, filter pill, file tag).
pub fn paint_chip(
    painter: &egui::Painter,
    rect: egui::Rect,
    text: &str,
    bg: egui::Color32,
    fg: egui::Color32,
    border: Option<egui::Color32>,
) {
    let radius = (rect.height() * 0.42).clamp(6.0, 12.0);
    painter.rect_filled(rect, radius, bg);
    if let Some(stroke_col) = border {
        painter.rect_stroke(
            rect,
            radius,
            egui::Stroke::new(0.85, stroke_col),
            egui::StrokeKind::Inside,
        );
    }
    painter.text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        text,
        egui::FontId::proportional((rect.height() * 0.54).clamp(10.5, 13.0)),
        fg,
    );
}

/// Paint a sleek translucent video play badge in the bottom-right corner of a thumbnail.
pub fn paint_video_play_badge(painter: &egui::Painter, img_rect: egui::Rect) {
    let radius = (img_rect.height() * 0.16).clamp(9.0, 15.0);
    let center = egui::pos2(
        img_rect.right() - radius - 4.0,
        img_rect.bottom() - radius - 4.0,
    );
    painter.circle_filled(
        center,
        radius,
        egui::Color32::from_rgba_unmultiplied(10, 12, 18, 195),
    );
    painter.circle_stroke(
        center,
        radius,
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 160)),
    );
    let tri = radius * 0.48;
    let pts = vec![
        egui::pos2(center.x - tri * 0.65, center.y - tri),
        egui::pos2(center.x - tri * 0.65, center.y + tri),
        egui::pos2(center.x + tri * 1.1, center.y),
    ];
    painter.add(egui::Shape::convex_polygon(
        pts,
        egui::Color32::WHITE,
        egui::Stroke::NONE,
    ));
}

/// Paint a sleek translucent audio disc/note badge in the bottom-right corner of album art.
pub fn paint_audio_badge(painter: &egui::Painter, img_rect: egui::Rect) {
    let radius = (img_rect.height() * 0.145).clamp(8.5, 13.5);
    let center = egui::pos2(
        img_rect.right() - radius - 4.0,
        img_rect.bottom() - radius - 4.0,
    );
    painter.circle_filled(
        center,
        radius,
        egui::Color32::from_rgba_unmultiplied(10, 12, 18, 200),
    );
    painter.circle_stroke(
        center,
        radius,
        egui::Stroke::new(1.0, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 155)),
    );
    let s = radius * 0.52;
    let x1 = center.x - s * 0.35;
    let x2 = center.x + s * 0.52;
    let top1 = center.y - s * 0.55;
    let top2 = center.y - s * 0.78;
    let bot1 = center.y + s * 0.45;
    let bot2 = center.y + s * 0.26;
    let stroke = egui::Stroke::new(1.35, egui::Color32::WHITE);
    painter.line_segment([egui::pos2(x1, bot1), egui::pos2(x1, top1)], stroke);
    painter.line_segment([egui::pos2(x2, bot2), egui::pos2(x2, top2)], stroke);
    painter.line_segment(
        [egui::pos2(x1, top1), egui::pos2(x2, top2)],
        egui::Stroke::new(1.9, egui::Color32::WHITE),
    );
    let head_r = (radius * 0.21).max(1.7);
    painter.circle_filled(egui::pos2(x1 - head_r * 0.45, bot1), head_r, egui::Color32::WHITE);
    painter.circle_filled(egui::pos2(x2 - head_r * 0.45, bot2), head_r, egui::Color32::WHITE);
}

/// Paint a sleek translucent dark duration pill in the bottom-left corner of a video thumbnail.
pub fn paint_duration_badge(painter: &egui::Painter, img_rect: egui::Rect, duration: &str) {
    let text = duration.trim();
    if text.is_empty() {
        return;
    }
    let margin = 5.0;
    let max_pill_w = (img_rect.width() - margin * 2.0).max(0.0);
    let max_pill_h = (img_rect.height() - margin * 2.0).max(0.0);
    if max_pill_w <= 2.0 || max_pill_h <= 2.0 {
        return;
    }

    let font_size = (img_rect.height() * 0.125).clamp(9.5, 11.5);
    let font = egui::FontId::monospace(font_size);
    let galley = painter.layout_no_wrap(text.to_owned(), font, egui::Color32::WHITE);
    let pill_w = (galley.size().x + 10.0).min(max_pill_w).max(0.0);
    let pill_h = (galley.size().y + 5.0).clamp(15.0, 20.0).min(max_pill_h).max(0.0);
    if pill_w <= 2.0 || pill_h <= 2.0 {
        return;
    }

    let pill_rect = egui::Rect::from_min_size(
        egui::pos2(img_rect.left() + margin, img_rect.bottom() - pill_h - margin),
        egui::vec2(pill_w, pill_h),
    );
    painter.rect_filled(
        pill_rect,
        5.0,
        egui::Color32::from_rgba_unmultiplied(10, 12, 18, 212),
    );
    painter.rect_stroke(
        pill_rect,
        5.0,
        egui::Stroke::new(0.75, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 56)),
        egui::StrokeKind::Inside,
    );
    let text_pos = egui::pos2(
        (pill_rect.center().x - galley.size().x * 0.5).max(pill_rect.left() + 3.0),
        pill_rect.center().y - galley.size().y * 0.5,
    );
    let clipped = painter.with_clip_rect(pill_rect.intersect(painter.clip_rect()));
    clipped.galley(text_pos, galley, egui::Color32::WHITE);
}

/// Paint a crisp Windows 11 Files / Material 3 hybrid breadcrumb & address bar container.
pub fn paint_win11_breadcrumb_bar(
    painter: &egui::Painter,
    rect: egui::Rect,
    pal: &Palette,
    focused: bool,
) {
    let rounding = 10.0;
    let fill = if focused {
        if pal.is_light {
            pal.surface_lowest
        } else {
            pal.surface_highest
        }
    } else if pal.is_light {
        pal.surface_lowest
    } else {
        pal.surface_high
    };
    painter.rect_filled(rect, rounding, fill);

    if focused {
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(1.5, pal.accent),
            egui::StrokeKind::Inside,
        );
        // Subtle Win11-inspired bottom focus accent bar
        let inset = rounding * 0.75;
        painter.line_segment(
            [
                egui::pos2(rect.left() + inset, rect.bottom() - 1.0),
                egui::pos2(rect.right() - inset, rect.bottom() - 1.0),
            ],
            egui::Stroke::new(2.0, pal.accent),
        );
    } else {
        painter.rect_stroke(
            rect,
            rounding,
            egui::Stroke::new(0.9, pal.outline_variant),
            egui::StrokeKind::Inside,
        );
        if !pal.is_light {
            // Subtle top specular rim highlight for elevated dark glass feel
            let inset = rounding * 0.8;
            painter.line_segment(
                [
                    egui::pos2(rect.left() + inset, rect.top() + 0.8),
                    egui::pos2(rect.right() - inset, rect.top() + 0.8),
                ],
                egui::Stroke::new(0.75, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 18)),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn relative_luminance(c: egui::Color32) -> f64 {
        let chan = |v: u8| {
            let s = f64::from(v) / 255.0;
            if s <= 0.03928 {
                s / 12.92
            } else {
                ((s + 0.055) / 1.055).powf(2.4)
            }
        };
        0.2126 * chan(c.r()) + 0.7152 * chan(c.g()) + 0.0722 * chan(c.b())
    }

    fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
        let l1 = relative_luminance(a);
        let l2 = relative_luminance(b);
        let (hi, lo) = if l1 > l2 { (l1, l2) } else { (l2, l1) };
        (hi + 0.05) / (lo + 0.05)
    }

    #[test]
    fn all_themes_roundtrip_keys_and_have_strong_text_contrast() {
        let themes = [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ];
        let mut cur = ThemeId::Obsidian;
        for &t in &themes {
            assert_eq!(cur, t);
            assert_eq!(ThemeId::from_key(t.key()), t);
            assert!(!t.label().is_empty());

            let p = palette(t);
            let primary_base = contrast_ratio(p.text_primary, p.bg_base);
            let primary_surface = contrast_ratio(p.text_primary, p.bg_surface);
            let muted_surface = contrast_ratio(p.text_muted, p.bg_surface);
            let folder_surface = contrast_ratio(p.folder_color, p.bg_surface);

            assert!(
                primary_base >= 12.0,
                "{:?} primary/bg_base contrast too low: {primary_base:.2}",
                t
            );
            assert!(
                primary_surface >= 10.0,
                "{:?} primary/bg_surface contrast too low: {primary_surface:.2}",
                t
            );
            assert!(
                muted_surface >= 4.5,
                "{:?} muted/bg_surface contrast too low: {muted_surface:.2}",
                t
            );
            assert!(
                folder_surface >= 4.5,
                "{:?} folder/bg_surface contrast too low: {folder_surface:.2}",
                t
            );

            let ctx = egui::Context::default();
            apply_theme(&ctx, t);
            let egui_theme = if p.is_light {
                egui::Theme::Light
            } else {
                egui::Theme::Dark
            };
            let style = ctx.style_of(egui_theme);
            let body_size = style.text_styles[&egui::TextStyle::Body].size;
            assert!(body_size >= 14.0, "body font size should be >= 14.0");
            assert_eq!(style.visuals.window_corner_radius, egui::CornerRadius::same(14));
            assert_eq!(style.visuals.menu_corner_radius, egui::CornerRadius::same(12));
            assert_eq!(style.visuals.widgets.inactive.corner_radius, egui::CornerRadius::same(8));
            // Dolphin/Breeze floating scrollbar invariants
            let sc = style.spacing.scroll;
            assert!(sc.floating);
            assert_eq!(sc.bar_width, 9.0);
            assert_eq!(sc.floating_width, 5.0);
            assert_eq!(sc.handle_min_length, 36.0);
            assert_eq!(sc.fade.strength, 0.0);
            assert_eq!(sc.fade.size, 0.0);
            assert!(!sc.kinetic.rubber_band);
            assert!(sc.dormant_handle_opacity >= 0.25);
            assert!(sc.interact_handle_opacity >= 0.90);
            assert!((style.scroll_animation.duration.min - 0.09).abs() < 0.001);
            assert!((style.scroll_animation.duration.max - 0.20).abs() < 0.001);

            cur = cur.next();
        }
        assert_eq!(cur, ThemeId::Obsidian);
    }

    #[test]
    fn material3_tonal_hierarchy_and_wcag_aa_aaa_checks() {
        for t in [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            let p = palette(t);

            // Check strict tonal surface progression
            let tiers = [
                relative_luminance(p.surface_lowest),
                relative_luminance(p.surface_low),
                relative_luminance(p.surface),
                relative_luminance(p.surface_high),
                relative_luminance(p.surface_highest),
            ];
            for pair in tiers.windows(2) {
                if p.is_light {
                    assert!(
                        pair[0] > pair[1],
                        "{:?} light tonal tiers must darken monotonically: {:?}",
                        t,
                        tiers
                    );
                } else {
                    assert!(
                        pair[0] < pair[1],
                        "{:?} dark tonal tiers must brighten monotonically: {:?}",
                        t,
                        tiers
                    );
                }
            }

            // WCAG AAA (>= 7.0) for primary text across all tonal surfaces
            for (name, bg) in [
                ("surface_lowest", p.surface_lowest),
                ("surface_low", p.surface_low),
                ("surface", p.surface),
                ("surface_high", p.surface_high),
                ("surface_highest", p.surface_highest),
            ] {
                let cr = contrast_ratio(p.text_primary, bg);
                assert!(
                    cr >= 7.0,
                    "{:?} text_primary on {name} failed WCAG AAA: {cr:.2}",
                    t
                );
            }

            // WCAG AAA (>= 7.0) for on_primary_container on primary_container
            let container_cr = contrast_ratio(p.on_primary_container, p.primary_container);
            assert!(
                container_cr >= 7.0,
                "{:?} on_primary_container/primary_container failed WCAG AAA: {container_cr:.2}",
                t
            );

            // WCAG AAA (>= 7.0) for on_accent on accent (checkbox checkmarks, hovered FABs)
            let on_accent_cr = contrast_ratio(p.on_accent, p.accent);
            assert!(
                on_accent_cr >= 7.0,
                "{:?} on_accent/accent failed WCAG AAA: {on_accent_cr:.2}",
                t
            );

            // WCAG AA (>= 4.5) for semantic accents and muted text on surface
            for (name, fg) in [
                ("accent", p.accent),
                ("success", p.success),
                ("warning", p.warning),
                ("danger", p.danger),
                ("text_muted", p.text_muted),
            ] {
                let cr = contrast_ratio(fg, p.bg_surface);
                assert!(
                    cr >= 4.5,
                    "{:?} {name} on bg_surface failed WCAG AA: {cr:.2}",
                    t
                );
            }
        }
    }

    #[test]
    fn apply_theme_scaled_clamps_and_scales_text_styles() {
        let ctx = egui::Context::default();

        // Low clamp: 0.5 -> 0.85
        apply_theme_scaled(&ctx, ThemeId::Obsidian, 0.5);
        let style_low = ctx.style_of(egui::Theme::Dark);
        assert!((style_low.text_styles[&egui::TextStyle::Body].size - 14.0 * 0.85).abs() < 0.01);
        assert!((style_low.text_styles[&egui::TextStyle::Heading].size - 19.0 * 0.85).abs() < 0.01);
        assert!((style_low.text_styles[&egui::TextStyle::Monospace].size - 12.5 * 0.85).abs() < 0.01);

        // Normal: 1.15
        apply_theme_scaled(&ctx, ThemeId::Daylight, 1.15);
        let style_mid = ctx.style_of(egui::Theme::Light);
        assert!((style_mid.text_styles[&egui::TextStyle::Body].size - 14.0 * 1.15).abs() < 0.01);
        assert!((style_mid.text_styles[&egui::TextStyle::Button].size - 13.5 * 1.15).abs() < 0.01);
        assert!((style_mid.text_styles[&egui::TextStyle::Small].size - 11.5 * 1.15).abs() < 0.01);

        // High clamp: 2.0 -> 1.35
        apply_theme_scaled(&ctx, ThemeId::Midnight, 2.0);
        let style_hi = ctx.style_of(egui::Theme::Dark);
        assert!((style_hi.text_styles[&egui::TextStyle::Body].size - 14.0 * 1.35).abs() < 0.01);
        assert!((style_hi.text_styles[&egui::TextStyle::Heading].size - 19.0 * 1.35).abs() < 0.01);

        // Non-finite font scales (NaN / ±Infinity) must safely fall back to 1.0 instead of NaN.
        for bad_scale in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            apply_theme_scaled(&ctx, ThemeId::Obsidian, bad_scale);
            let style = ctx.style_of(egui::Theme::Dark);
            let body = style.text_styles[&egui::TextStyle::Body].size;
            assert!(body.is_finite(), "body font size must be finite for scale {bad_scale:?}");
            assert!((body - 14.0).abs() < 0.01);
        }
    }

    #[test]
    fn m3_chip_respects_font_scale_and_duration_badge_handles_small_rects() {
        let ctx = egui::Context::default();
        let pal = palette(ThemeId::Obsidian);

        apply_theme_scaled(&ctx, ThemeId::Obsidian, 0.85);
        let mut small_h = 0.0f32;
        let mut out1 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let before = ui.cursor().min.y;
            m3_chip(ui, "Sample", pal.primary_container, pal.on_primary_container);
            small_h = ui.min_rect().bottom() - before;
        });
        out1.textures_delta.clear();

        apply_theme_scaled(&ctx, ThemeId::Obsidian, 1.35);
        let mut large_h = 0.0f32;
        let mut out2 = ctx.run_ui(egui::RawInput::default(), |ui| {
            let before = ui.cursor().min.y;
            m3_chip(ui, "Sample", pal.primary_container, pal.on_primary_container);
            large_h = ui.min_rect().bottom() - before;

            // Exercise paint_duration_badge across normal, narrow, and tiny/zero rects.
            for rect in [
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(160.0, 120.0)),
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(48.0, 48.0)),
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(8.0, 8.0)),
                egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(0.0, 0.0)),
            ] {
                paint_duration_badge(ui.painter(), rect, "12:34:56");
            }
        });
        out2.textures_delta.clear();

        assert!(
            large_h > small_h,
            "m3_chip height must scale with font_scale (0.85 -> {small_h}, 1.35 -> {large_h})"
        );
    }

    #[test]
    fn discover_system_fonts_and_install_with_choice_work_cleanly() {
        let (sans, mono) = discover_system_fonts();
        for opt in sans.iter().chain(mono.iter()) {
            assert!(!opt.id.is_empty());
            assert!(!opt.label.is_empty());
            assert!(opt.path.is_file(), "font path should exist: {:?}", opt.path);
            if let Some(ref bp) = opt.bold_path {
                assert!(bp.is_file(), "bold font path should exist: {:?}", bp);
            }
        }

        let ctx = egui::Context::default();
        install_fonts_with_choice(&ctx, "auto", "auto");
        if let Some(first_sans) = sans.first() {
            install_fonts_with_choice(&ctx, &first_sans.id, "nonexistent-mono");
        }

        let sb = semibold_font(15.0);
        assert_eq!(sb.size, 15.0);
        assert_eq!(sb.family, egui::FontFamily::Name("semibold".into()));
    }

    #[test]
    fn dynamic_font_caps_discovery_labels_and_ttf_otf_filtering() {
        use crate::sys_caps::DetectedFont;
        let dir = std::env::temp_dir().join(format!(
            "nautix-theme-font-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let reg_otf = dir.join("AcmeSans-Regular.otf");
        let semi_otf = dir.join("AcmeSans-SemiBold.otf");
        let mono_ttf = dir.join("AcmeMono-Regular.ttf");
        let bad_woff2 = dir.join("SkipWeb-Regular.woff2");
        let bad_ttc = dir.join("SkipCjk.ttc");
        for p in [&reg_otf, &semi_otf, &mono_ttf, &bad_woff2, &bad_ttc] {
            std::fs::write(p, b"fake-font-bytes").unwrap();
        }

        let caps = FontCaps {
            auto_ui_family: Some("Acme Sans".to_owned()),
            auto_ui_path: Some(reg_otf.clone()),
            auto_mono_family: Some("Acme Mono".to_owned()),
            auto_mono_path: Some(mono_ttf.clone()),
            ui_fonts: vec![
                DetectedFont {
                    family: "SkipWeb".to_owned(),
                    path: bad_woff2,
                    style: "Regular".to_owned(),
                    is_mono: false,
                },
                DetectedFont {
                    family: "SkipCjk".to_owned(),
                    path: bad_ttc,
                    style: "Regular".to_owned(),
                    is_mono: false,
                },
                DetectedFont {
                    family: "Acme Sans".to_owned(),
                    path: reg_otf.clone(),
                    style: "Regular".to_owned(),
                    is_mono: false,
                },
            ],
            mono_fonts: vec![DetectedFont {
                family: "Acme Mono".to_owned(),
                path: mono_ttf.clone(),
                style: "Regular".to_owned(),
                is_mono: true,
            }],
        };

        let (sans, mono) = discover_system_fonts_from_caps(&caps);
        assert_eq!(sans.len(), 1);
        assert_eq!(sans[0].id, "acme-sans");
        assert_eq!(sans[0].label, "Acme Sans");
        assert_eq!(sans[0].path, reg_otf);
        assert_eq!(sans[0].bold_path.as_deref(), Some(semi_otf.as_path()));

        assert_eq!(mono.len(), 1);
        assert_eq!(mono[0].id, "acme-mono");
        assert_eq!(mono[0].label, "Acme Mono");
        assert_eq!(mono[0].path, mono_ttf);

        assert_eq!(auto_ui_font_label(&caps), "Auto (Acme Sans)");
        assert_eq!(auto_mono_font_label(&caps), "Auto (Acme Mono)");
        assert_eq!(
            resolve_font_display_label("auto", &sans, "Auto (Acme Sans)"),
            "Auto (Acme Sans)"
        );
        assert_eq!(
            resolve_font_display_label("acme-sans", &sans, "Auto (Acme Sans)"),
            "Acme Sans"
        );
        assert_eq!(
            resolve_font_display_label("Acme Sans", &sans, "Auto (Acme Sans)"),
            "Acme Sans"
        );

        let ctx = egui::Context::default();
        install_fonts_with_caps(&ctx, "auto", "acme-mono", &caps);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn daylight_slider_track_disabled_fg_scaled_fonts_and_compact_button() {
        let ctx = egui::Context::default();

        // 1. Daylight unfilled slider rail must contrast cleanly against m3_card_frame (`surface_low`).
        apply_theme(&ctx, ThemeId::Daylight);
        let light_pal = palette(ThemeId::Daylight);
        let light_style = ctx.style_of(egui::Theme::Light);
        let rail_fill = light_style.visuals.widgets.inactive.bg_fill;
        assert_ne!(
            rail_fill, light_pal.surface_lowest,
            "Daylight slider rail must not be pure white on light cards"
        );
        assert_eq!(rail_fill, light_pal.surface_highest);
        assert!(
            relative_luminance(light_pal.surface_low) - relative_luminance(rail_fill) >= 0.12,
            "Daylight slider rail must stand out clearly on m3_card_frame"
        );

        // 2. Disabled foreground color meets WCAG 2.1 non-text UI contrast (>= 3.0:1) on all themes.
        // Note: egui::Color32 stores premultiplied RGBA, so Porter-Duff source-over is `fg + bg * (1 - a)`.
        for tid in [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            let pal = palette(tid);
            let fg = disabled_fg(&pal);
            let inv_a = 1.0 - f32::from(fg.a()) / 255.0;
            let blended = egui::Color32::from_rgb(
                (f32::from(fg.r()) + f32::from(pal.surface_low.r()) * inv_a).round() as u8,
                (f32::from(fg.g()) + f32::from(pal.surface_low.g()) * inv_a).round() as u8,
                (f32::from(fg.b()) + f32::from(pal.surface_low.b()) * inv_a).round() as u8,
            );
            let cr = contrast_ratio(blended, pal.surface_low);
            assert!(
                cr >= 3.0,
                "{tid:?} disabled_fg contrast on surface_low too low: {cr:.2}"
            );
        }

        // 3. Scaled font helpers clamp and sanitize identically to apply_theme_scaled.
        assert!((scaled_font(14.0, 1.25).size - 17.5).abs() < 0.01);
        assert!((scaled_mono(12.0, 0.5).size - 12.0 * 0.85).abs() < 0.01);
        assert!((scaled_semibold(13.0, 2.0).size - 13.0 * 1.35).abs() < 0.01);
        assert!((scaled_font(14.0, f32::NAN).size - 14.0).abs() < 0.01);
        assert_eq!(
            scaled_semibold(13.0, 1.0).family,
            egui::FontFamily::Name("semibold".into())
        );

        // 4. Compact button helper renders at >= 22px vertical height and restores button_padding.
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let before_pad = ui.spacing().button_padding;
            let resp = compact_button_ui(ui, "Copy");
            assert!(
                resp.rect.height() >= 22.0,
                "compact_button_ui height should be >= 22.0, got {}",
                resp.rect.height()
            );
            assert_eq!(ui.spacing().button_padding, before_pad);
        });
        out.textures_delta.clear();
    }

    #[test]
    fn material3_helpers_card_switch_chip_and_storage_bar() {
        let ctx = egui::Context::default();
        for tid in [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            let pal = palette(tid);
            let card = m3_card_frame(&pal);
            assert_eq!(card.fill, pal.surface_low);
            assert_eq!(card.corner_radius, egui::CornerRadius::same(12));
            assert_eq!(card.inner_margin, egui::Margin::symmetric(14, 12));

            let mut toggled = false;
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                card.show(ui, |ui| {
                    let r1 = m3_switch(ui, &mut toggled, &pal);
                    assert_eq!(r1.rect.size(), egui::vec2(40.0, 22.0));
                    toggled = true;
                    let r2 = m3_switch(ui, &mut toggled, &pal);
                    assert_eq!(r2.rect.size(), egui::vec2(40.0, 22.0));
                    m3_chip(ui, "ext4", pal.primary_container, pal.on_primary_container);
                    // Narrow horizontal_wrapped must wrap whole chips to the next row (never 1 char/line).
                    ui.allocate_ui(egui::vec2(140.0, 80.0), |ui| {
                        ui.horizontal_wrapped(|ui| {
                            for lbl in ["00:02", "MP3", "64 kbps", "44.1 kHz", "Mono"] {
                                let before = ui.cursor().min;
                                m3_chip(ui, lbl, pal.secondary_container, pal.text_primary);
                                let used = ui.min_rect();
                                assert!(
                                    used.bottom() - before.y < 60.0,
                                    "chip {lbl} should not wrap vertically letter-by-letter"
                                );
                            }
                        });
                    });
                    for ratio in [-0.2, 0.0, 0.42, 0.80, 0.94, 1.5, f32::NAN] {
                        let bar = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(160.0, 7.0));
                        paint_storage_bar(ui.painter(), bar, ratio, &pal);
                    }
                });
            });
            out.textures_delta.clear();
        }
    }
}
