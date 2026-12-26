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

#[derive(Clone, Copy)]
pub struct Palette {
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
    pub is_light: bool,
}

pub fn palette(id: ThemeId) -> Palette {
    match id {
        ThemeId::Obsidian => Palette {
            bg_base: egui::Color32::from_rgb(13, 15, 22),
            bg_panel: egui::Color32::from_rgb(18, 20, 29),
            bg_surface: egui::Color32::from_rgb(24, 27, 38),
            bg_elevated: egui::Color32::from_rgb(33, 37, 52),
            border: egui::Color32::from_rgb(44, 49, 68),
            text_primary: egui::Color32::from_rgb(235, 239, 248),
            text_muted: egui::Color32::from_rgb(139, 149, 172),
            accent: egui::Color32::from_rgb(99, 155, 255),
            accent_soft: egui::Color32::from_rgba_premultiplied(52, 86, 150, 95),
            folder_color: egui::Color32::from_rgb(112, 168, 255),
            is_light: false,
        },
        ThemeId::Midnight => Palette {
            bg_base: egui::Color32::from_rgb(11, 13, 24),
            bg_panel: egui::Color32::from_rgb(16, 19, 34),
            bg_surface: egui::Color32::from_rgb(23, 27, 46),
            bg_elevated: egui::Color32::from_rgb(32, 38, 64),
            border: egui::Color32::from_rgb(47, 54, 86),
            text_primary: egui::Color32::from_rgb(234, 238, 252),
            text_muted: egui::Color32::from_rgb(142, 152, 184),
            accent: egui::Color32::from_rgb(157, 112, 255),
            accent_soft: egui::Color32::from_rgba_premultiplied(94, 62, 168, 95),
            folder_color: egui::Color32::from_rgb(167, 139, 250),
            is_light: false,
        },
        ThemeId::Forest => Palette {
            bg_base: egui::Color32::from_rgb(12, 17, 16),
            bg_panel: egui::Color32::from_rgb(17, 24, 22),
            bg_surface: egui::Color32::from_rgb(23, 33, 30),
            bg_elevated: egui::Color32::from_rgb(32, 46, 42),
            border: egui::Color32::from_rgb(45, 65, 59),
            text_primary: egui::Color32::from_rgb(232, 245, 240),
            text_muted: egui::Color32::from_rgb(138, 168, 158),
            accent: egui::Color32::from_rgb(52, 211, 153),
            accent_soft: egui::Color32::from_rgba_premultiplied(28, 118, 86, 95),
            folder_color: egui::Color32::from_rgb(52, 211, 153),
            is_light: false,
        },
        ThemeId::Daylight => Palette {
            bg_base: egui::Color32::from_rgb(248, 250, 252),
            bg_panel: egui::Color32::from_rgb(239, 243, 249),
            bg_surface: egui::Color32::from_rgb(255, 255, 255),
            bg_elevated: egui::Color32::from_rgb(226, 232, 242),
            border: egui::Color32::from_rgb(203, 213, 225),
            text_primary: egui::Color32::from_rgb(18, 24, 38),
            text_muted: egui::Color32::from_rgb(100, 116, 139),
            accent: egui::Color32::from_rgb(37, 99, 235),
            accent_soft: egui::Color32::from_rgba_premultiplied(191, 219, 254, 180),
            folder_color: egui::Color32::from_rgb(37, 99, 235),
            is_light: true,
        },
    }
}

pub fn apply_theme(ctx: &egui::Context, id: ThemeId) {
    let p = palette(id);
    let mut visuals = if p.is_light {
        egui::Visuals::light()
    } else {
        egui::Visuals::dark()
    };

    visuals.panel_fill = p.bg_base;
    visuals.window_fill = p.bg_panel;
    visuals.extreme_bg_color = p.bg_surface;
    visuals.faint_bg_color = p.bg_panel;
    visuals.override_text_color = Some(p.text_primary);

    visuals.window_corner_radius = egui::CornerRadius::same(10);
    visuals.menu_corner_radius = egui::CornerRadius::same(8);
    visuals.window_stroke = egui::Stroke::new(1.0, p.border);

    visuals.selection.bg_fill = p.accent_soft;
    visuals.selection.stroke = egui::Stroke::new(1.0, p.accent);

    visuals.widgets.noninteractive.bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.weak_bg_fill = p.bg_panel;
    visuals.widgets.noninteractive.bg_stroke = egui::Stroke::new(1.0, p.border);
    visuals.widgets.noninteractive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.noninteractive.corner_radius = egui::CornerRadius::same(6);

    visuals.widgets.inactive.bg_fill = p.bg_surface;
    visuals.widgets.inactive.weak_bg_fill = p.bg_surface;
    visuals.widgets.inactive.bg_stroke = egui::Stroke::new(1.0, p.border);
    visuals.widgets.inactive.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.inactive.corner_radius = egui::CornerRadius::same(6);

    visuals.widgets.hovered.bg_fill = p.bg_elevated;
    visuals.widgets.hovered.weak_bg_fill = p.bg_elevated;
    visuals.widgets.hovered.bg_stroke = egui::Stroke::new(1.0, p.accent);
    visuals.widgets.hovered.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.hovered.corner_radius = egui::CornerRadius::same(6);

    visuals.widgets.active.bg_fill = p.accent_soft;
    visuals.widgets.active.weak_bg_fill = p.accent_soft;
    visuals.widgets.active.bg_stroke = egui::Stroke::new(1.2, p.accent);
    visuals.widgets.active.fg_stroke = egui::Stroke::new(1.0, p.text_primary);
    visuals.widgets.active.corner_radius = egui::CornerRadius::same(6);

    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(6.0, 4.0);
        style.spacing.button_padding = egui::vec2(8.0, 4.0);
        style.spacing.window_margin = egui::Margin::same(12);
        style.spacing.menu_margin = egui::Margin::same(6);
    });
}

/// Paint a crisp monochrome folder vector icon inside `rect`.
pub fn paint_folder_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.5);
    let tab_rect = egui::Rect::from_min_max(
        r.min,
        egui::pos2(r.min.x + r.width() * 0.44, r.min.y + r.height() * 0.28),
    );
    let body_rect = egui::Rect::from_min_max(
        egui::pos2(r.min.x, r.min.y + r.height() * 0.20),
        r.max,
    );
    painter.rect_filled(tab_rect, 2.0, color);
    painter.rect_filled(body_rect, 2.5, color);
}

/// Paint a crisp monochrome file vector icon with folded corner inside `rect`.
pub fn paint_file_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink2(egui::vec2(2.5, 1.5));
    let stroke = egui::Stroke::new(1.4, color);
    painter.rect_stroke(r, 2.0, stroke, egui::StrokeKind::Inside);
    let y1 = r.min.y + r.height() * 0.42;
    let y2 = r.min.y + r.height() * 0.68;
    painter.line_segment(
        [egui::pos2(r.min.x + 2.5, y1), egui::pos2(r.max.x - 2.5, y1)],
        egui::Stroke::new(1.1, color),
    );
    painter.line_segment(
        [egui::pos2(r.min.x + 2.5, y2), egui::pos2(r.max.x - 4.0, y2)],
        egui::Stroke::new(1.1, color),
    );
}
