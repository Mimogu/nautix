use eframe::egui;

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

pub fn palette(id: ThemeId) -> Palette {
    match id {
        ThemeId::Obsidian => {
            let surface_lowest = egui::Color32::from_rgb(11, 14, 20);
            let surface_low = egui::Color32::from_rgb(17, 20, 28);
            let surface = egui::Color32::from_rgb(22, 26, 36);
            let surface_high = egui::Color32::from_rgb(30, 35, 48);
            let surface_highest = egui::Color32::from_rgb(39, 45, 62);
            let outline_variant = egui::Color32::from_rgb(46, 53, 72);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(242, 246, 255),
                text_muted: egui::Color32::from_rgb(168, 179, 204),
                accent: egui::Color32::from_rgb(122, 174, 255),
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
                on_primary_container: egui::Color32::from_rgb(220, 234, 255),
                secondary_container: egui::Color32::from_rgb(40, 49, 72),
                outline: egui::Color32::from_rgb(90, 99, 126),
                outline_variant,
            }
        }
        ThemeId::Midnight => {
            let surface_lowest = egui::Color32::from_rgb(10, 11, 21);
            let surface_low = egui::Color32::from_rgb(16, 18, 32);
            let surface = egui::Color32::from_rgb(22, 25, 44);
            let surface_high = egui::Color32::from_rgb(31, 35, 60);
            let surface_highest = egui::Color32::from_rgb(41, 46, 76);
            let outline_variant = egui::Color32::from_rgb(50, 56, 88);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(244, 245, 255),
                text_muted: egui::Color32::from_rgb(172, 180, 214),
                accent: egui::Color32::from_rgb(182, 142, 255),
                accent_soft: egui::Color32::from_rgba_unmultiplied(146, 102, 245, 68),
                folder_color: egui::Color32::from_rgb(192, 162, 255),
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
                on_primary_container: egui::Color32::from_rgb(236, 224, 255),
                secondary_container: egui::Color32::from_rgb(44, 44, 78),
                outline: egui::Color32::from_rgb(96, 102, 140),
                outline_variant,
            }
        }
        ThemeId::Forest => {
            let surface_lowest = egui::Color32::from_rgb(10, 15, 14);
            let surface_low = egui::Color32::from_rgb(15, 22, 20);
            let surface = egui::Color32::from_rgb(21, 30, 27);
            let surface_high = egui::Color32::from_rgb(29, 42, 38);
            let surface_highest = egui::Color32::from_rgb(39, 55, 50);
            let outline_variant = egui::Color32::from_rgb(46, 66, 59);
            Palette {
                bg_base: surface_lowest,
                bg_panel: surface_low,
                bg_surface: surface,
                bg_elevated: surface_high,
                border: outline_variant,
                text_primary: egui::Color32::from_rgb(240, 252, 247),
                text_muted: egui::Color32::from_rgb(166, 196, 185),
                accent: egui::Color32::from_rgb(74, 226, 168),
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
                on_primary_container: egui::Color32::from_rgb(208, 252, 234),
                secondary_container: egui::Color32::from_rgb(34, 58, 50),
                outline: egui::Color32::from_rgb(84, 114, 104),
                outline_variant,
            }
        }
        ThemeId::Daylight => {
            let surface_lowest = egui::Color32::from_rgb(255, 255, 255);
            let surface_low = egui::Color32::from_rgb(246, 249, 253);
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
                text_muted: egui::Color32::from_rgb(68, 82, 104),
                accent: egui::Color32::from_rgb(26, 84, 212),
                accent_soft: egui::Color32::from_rgba_unmultiplied(37, 99, 235, 38),
                folder_color: egui::Color32::from_rgb(26, 84, 212),
                success: egui::Color32::from_rgb(19, 122, 58),
                warning: egui::Color32::from_rgb(168, 76, 6),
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

/// Loads crisp native Linux UI & monospace fonts into egui with graceful fallback.
pub fn install_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();

    let proportional_candidates = [
        "/usr/share/fonts/inter/Inter-Regular.ttf",
        "/usr/share/fonts/TTF/Inter-Regular.ttf",
        "/usr/share/fonts/truetype/inter/Inter-Regular.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaSans-Regular.ttf",
        "/usr/share/fonts/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/truetype/noto/NotoSans-Regular.ttf",
        "/usr/share/fonts/TTF/OpenSans-Regular.ttf",
        "/usr/share/fonts/OpenSans/OpenSans-Regular.ttf",
        "/usr/share/fonts/TTF/FiraSans-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSans.ttf",
    ];
    for path in proportional_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(
                "ui_sans".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "ui_sans".to_owned());
            break;
        }
    }

    let mono_candidates = [
        "/usr/share/fonts/TTF/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/TTF/JetBrainsMonoNL-Regular.ttf",
        "/usr/share/fonts/jetbrains-mono/JetBrainsMono-Regular.ttf",
        "/usr/share/fonts/Adwaita/AdwaitaMono-Regular.ttf",
        "/usr/share/fonts/TTF/Hack-Regular.ttf",
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
    ];
    for path in mono_candidates {
        if let Ok(bytes) = std::fs::read(path) {
            fonts.font_data.insert(
                "ui_mono".to_owned(),
                std::sync::Arc::new(egui::FontData::from_owned(bytes)),
            );
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "ui_mono".to_owned());
            break;
        }
    }

    // Optional Nerd Font / Unicode symbol fallback for crisp glyphs
    let symbol_candidates = [
        "/usr/share/fonts/TTF/SymbolsNerdFont-Regular.ttf",
        "/usr/share/fonts/noto/NotoSansSymbols2-Regular.ttf",
    ];
    for path in symbol_candidates {
        if let Ok(bytes) = std::fs::read(path) {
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
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .push("ui_symbols".to_owned());
            break;
        }
    }

    ctx.set_fonts(fonts);
}

pub fn apply_theme(ctx: &egui::Context, id: ThemeId) {
    apply_theme_scaled(ctx, id, 1.0);
}

pub fn apply_theme_scaled(ctx: &egui::Context, id: ThemeId, font_scale: f32) {
    let scale = font_scale.clamp(0.85, 1.35);
    let p = palette(id);
    let mut visuals = if p.is_light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };

    // Material 3 tonal surface roles
    visuals.panel_fill = p.bg_base;
    visuals.window_fill = if p.is_light {
        p.surface_lowest
    } else {
        p.surface_high
    };
    visuals.extreme_bg_color = p.bg_surface;
    visuals.faint_bg_color = p.bg_panel;
    visuals.override_text_color = Some(p.text_primary);

    // Material 3 comfortable rounding
    visuals.window_corner_radius = egui::CornerRadius::same(12);
    visuals.menu_corner_radius = egui::CornerRadius::same(10);
    visuals.window_stroke = egui::Stroke::new(0.75, p.outline_variant);

    // Soft Material elevation shadows
    let shadow_alpha = if p.is_light { 30 } else { 96 };
    visuals.window_shadow = egui::Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
    };
    visuals.popup_shadow = egui::Shadow {
        offset: [0, 4],
        blur: 14,
        spread: 0,
        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
    };

    // Selection styling
    visuals.selection.bg_fill = p.primary_container;
    visuals.selection.stroke = egui::Stroke::new(1.0, p.accent);

    // Subtle tonal widget states (8px buttons/inputs, subtle borders instead of harsh outlines)
    let subtle_stroke = egui::Stroke::new(0.75, p.outline_variant);
    let inactive_fill = if p.is_light {
        p.surface
    } else {
        p.surface_high
    };

    visuals.widgets.noninteractive.bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.bg_stroke = subtle_stroke;
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.inactive.bg_fill = inactive_fill;
    visuals.widgets.inactive.weak_bg_fill = inactive_fill;
    visuals.widgets.inactive.bg_stroke = subtle_stroke;
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(8);

    visuals.widgets.hovered.bg_fill = p.surface_highest;
    visuals.widgets.hovered.weak_bg_fill = p.surface_highest;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(8);
    visuals.widgets.hovered.expansion = 0.5;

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

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(12.0, 6.0);
        style.spacing.window_margin = egui::Margin::same(16);
        style.spacing.menu_margin = egui::Margin::same(8);
        style.spacing.indent = 18.0;
        style.spacing.interact_size = egui::vec2(36.0, 26.0);

        // Sleek floating Material 3 scrollbars
        style.spacing.scroll = egui::style::ScrollStyle {
            floating: true,
            bar_width: 7.0,
            handle_min_length: 28.0,
            bar_inner_margin: 3.0,
            bar_outer_margin: 2.0,
            floating_width: 4.5,
            floating_allocated_width: 0.0,
            foreground_color: true,
            dormant_background_opacity: 0.0,
            active_background_opacity: 0.28,
            interact_background_opacity: 0.45,
            dormant_handle_opacity: 0.18,
            active_handle_opacity: 0.55,
            interact_handle_opacity: 0.85,
            ..egui::style::ScrollStyle::floating()
        };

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

/// Paint a Material 3 Floating Action Button (FAB) squircle container.
pub fn paint_fab(painter: &egui::Painter, rect: egui::Rect, pal: &Palette, hovered: bool) {
    let radius = (rect.height() * 0.32).clamp(10.0, 16.0);
    let fill = if hovered {
        pal.accent
    } else {
        pal.primary_container
    };
    let shadow_rect = rect.translate(egui::vec2(0.0, 2.0));
    painter.rect_filled(
        shadow_rect,
        radius,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, if pal.is_light { 36 } else { 90 }),
    );
    painter.rect_filled(rect, radius, fill);
    painter.rect_stroke(
        rect,
        radius,
        egui::Stroke::new(1.0, pal.accent),
        egui::StrokeKind::Inside,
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
            assert_eq!(style.visuals.window_corner_radius, egui::CornerRadius::same(12));
            assert_eq!(style.visuals.menu_corner_radius, egui::CornerRadius::same(10));
            assert_eq!(style.visuals.widgets.inactive.corner_radius, egui::CornerRadius::same(8));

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
    }
}
