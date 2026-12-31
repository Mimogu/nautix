use std::path::Path;

use eframe::egui;

use crate::theme::Palette;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileCategory {
    Folder,
    Image,
    Video,
    Audio,
    Code,
    Document,
    Pdf,
    Archive,
    Executable,
    Generic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiIcon {
    Sidebar,
    Back,
    Forward,
    Up,
    Refresh,
    Split,
    List,
    Grid,
    Compact,
    Search,
    Terminal,
    Home,
    Trash,
    Drive,
    Usb,
    Bookmark,
    Clock,
    Help,
    Eject,
    QuickLook,
    CommandPalette,
    GitBranch,
    DiskUsage,
    Network,
    OpenWith,
    Archive,
    CustomAction,
    DefaultApps,
    Settings,
    Pin,
    MoreVert,
    ChevronDown,
    ZoomIn,
    ZoomOut,
    ResetZoom,
    Close,
    Tag,
    Duplicates,
    Diff,
    CommandDrawer,
    Template,
    ImageTools,
    Checksum,
    SmartSearch,
    Cut,
    Copy,
    Paste,
    Rename,
    Desktop,
    Documents,
    Downloads,
    Pictures,
    Music,
    Videos,
    FolderNew,
    Properties,
}

/// Maps an XDG Places icon hint (`home`, `desktop`, `documents`, `downloads`, `pictures`,
/// `music`, `videos`, `bookmark`) to its corresponding vector `UiIcon`.
pub fn xdg_place_icon(hint: &str) -> Option<UiIcon> {
    match hint.trim().to_ascii_lowercase().as_str() {
        "home" => Some(UiIcon::Home),
        "desktop" => Some(UiIcon::Desktop),
        "documents" => Some(UiIcon::Documents),
        "downloads" => Some(UiIcon::Downloads),
        "pictures" => Some(UiIcon::Pictures),
        "music" => Some(UiIcon::Music),
        "videos" => Some(UiIcon::Videos),
        "bookmark" => Some(UiIcon::Bookmark),
        _ => None,
    }
}

pub fn classify_file(
    path: &Path,
    is_dir: bool,
    mode: u32,
    is_light: bool,
) -> (FileCategory, egui::Color32, &'static str) {
    let pick = |dark: (u8, u8, u8), light: (u8, u8, u8)| {
        let (r, g, b) = if is_light { light } else { dark };
        egui::Color32::from_rgb(r, g, b)
    };

    if is_dir {
        return (
            FileCategory::Folder,
            pick((112, 170, 255), (20, 72, 196)),
            "DIR",
        );
    }

    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();

    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico" | "svg" | "tiff" | "avif"
        | "heic" => (
            FileCategory::Image,
            pick((174, 134, 255), (110, 44, 198)),
            "IMG",
        ),
        "mp4" | "mkv" | "webm" | "mov" | "avi" | "m4v" | "flv" | "wmv" | "ogv" | "mts"
        | "m2ts" | "3gp" | "mpg" | "mpeg" => (
            FileCategory::Video,
            pick((242, 108, 158), (182, 22, 90)),
            "VID",
        ),
        "mp3" | "flac" | "ogg" | "opus" | "wav" | "aac" | "m4a" | "wma" | "aiff" | "wv"
        | "ape" | "alac" | "mid" => (
            FileCategory::Audio,
            pick((58, 212, 178), (8, 114, 92)),
            "AUD",
        ),
        "pdf" => (
            FileCategory::Pdf,
            pick((244, 106, 110), (184, 26, 32)),
            "PDF",
        ),
        "zip" | "tar" | "gz" | "tgz" | "xz" | "zst" | "bz2" | "7z" | "rar" | "lz4" | "deb"
        | "rpm" | "appimage" => (
            FileCategory::Archive,
            pick((240, 172, 74), (150, 74, 4)),
            "ARC",
        ),
        "rs" => (
            FileCategory::Code,
            pick((244, 128, 80), (172, 54, 14)),
            "RS",
        ),
        "py" | "pyi" => (
            FileCategory::Code,
            pick((92, 174, 246), (18, 92, 174)),
            "PY",
        ),
        "js" | "mjs" | "cjs" => (
            FileCategory::Code,
            pick((244, 206, 78), (138, 88, 0)),
            "JS",
        ),
        "ts" | "tsx" | "jsx" => (
            FileCategory::Code,
            pick((84, 162, 246), (20, 84, 180)),
            "TS",
        ),
        "c" | "h" | "cpp" | "cc" | "hpp" | "go" | "java" | "kt" | "swift" | "zig" | "lua"
        | "rb" | "php" | "cs" | "html" | "css" | "scss" | "sql" => (
            FileCategory::Code,
            pick((98, 190, 244), (12, 98, 148)),
            "CODE",
        ),
        "sh" | "bash" | "zsh" | "fish" => (
            FileCategory::Code,
            pick((94, 216, 142), (16, 114, 58)),
            "SH",
        ),
        "json" | "toml" | "yaml" | "yml" | "ini" | "conf" | "cfg" | "xml" | "env" => (
            FileCategory::Code,
            pick((232, 184, 96), (144, 82, 8)),
            "CFG",
        ),
        "md" | "txt" | "rst" | "org" | "doc" | "docx" | "odt" | "rtf" | "csv" | "log" => (
            FileCategory::Document,
            pick((150, 180, 224), (52, 82, 142)),
            "DOC",
        ),
        _ => {
            if (mode & 0o111) != 0 {
                (
                    FileCategory::Executable,
                    pick((94, 216, 142), (16, 114, 58)),
                    "BIN",
                )
            } else {
                (
                    FileCategory::Generic,
                    pick((152, 166, 190), (68, 82, 106)),
                    "FILE",
                )
            }
        }
    }
}

/// Paint a crisp, Material-style rounded vector file/folder icon inside `rect`.
pub fn paint_entry_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    path: &Path,
    is_dir: bool,
    is_symlink: bool,
    mode: u32,
    pal: &Palette,
) {
    let (cat, color, _tag) = classify_file(path, is_dir, mode, pal.is_light);
    let draw_color = if is_dir { pal.folder_color } else { color };

    match cat {
        FileCategory::Folder => paint_modern_folder(painter, rect, draw_color),
        FileCategory::Image => paint_image_icon(painter, rect, draw_color),
        FileCategory::Video => paint_video_icon(painter, rect, draw_color),
        FileCategory::Audio => paint_audio_icon(painter, rect, draw_color),
        FileCategory::Code => paint_code_icon(painter, rect, draw_color),
        FileCategory::Pdf => paint_pdf_icon(painter, rect, draw_color),
        FileCategory::Archive => paint_archive_icon(painter, rect, draw_color),
        FileCategory::Executable => paint_exec_icon(painter, rect, draw_color),
        FileCategory::Document | FileCategory::Generic => {
            paint_doc_icon(painter, rect, draw_color, cat == FileCategory::Document);
        }
    }

    if is_symlink {
        paint_symlink_overlay(painter, rect, pal);
    }
}

/// Paint a large, crisp Material 3 tonal vector card icon for Grid View when no thumbnail is available.
pub fn paint_grid_vector_icon(
    painter: &egui::Painter,
    area: egui::Rect,
    path: &Path,
    is_dir: bool,
    is_symlink: bool,
    mode: u32,
    pal: &Palette,
) {
    let (cat, color, default_tag) = classify_file(path, is_dir, mode, pal.is_light);
    let side = area.width().min(area.height()) * 0.74;
    let icon_rect = egui::Rect::from_center_size(area.center(), egui::vec2(side, side));

    if is_dir {
        paint_modern_folder(painter, icon_rect, pal.folder_color);
    } else {
        // Material 3 / Dolphin soft tonal rounded card with WCAG AA badge contrast
        let tint_alpha = if pal.is_light { 18 } else { 30 };
        let border_alpha = if pal.is_light { 74 } else { 86 };
        let tint = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), tint_alpha);
        let card = egui::Rect::from_center_size(
            area.center(),
            egui::vec2(side * 1.06, side * 0.98),
        );
        painter.rect_filled(card, 12.0, tint);
        painter.rect_stroke(
            card,
            12.0,
            egui::Stroke::new(
                1.0,
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), border_alpha),
            ),
            egui::StrokeKind::Inside,
        );

        let inner = egui::Rect::from_center_size(
            egui::pos2(card.center().x, card.center().y - side * 0.11),
            egui::vec2(side * 0.48, side * 0.48),
        );
        match cat {
            FileCategory::Image => paint_image_icon(painter, inner, color),
            FileCategory::Video => paint_video_icon(painter, inner, color),
            FileCategory::Audio => paint_audio_icon(painter, inner, color),
            FileCategory::Code => paint_code_icon(painter, inner, color),
            FileCategory::Pdf => paint_pdf_icon(painter, inner, color),
            FileCategory::Archive => paint_archive_icon(painter, inner, color),
            FileCategory::Executable => paint_exec_icon(painter, inner, color),
            _ => paint_doc_icon(painter, inner, color, cat == FileCategory::Document),
        }

        let ext_label = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_uppercase())
            .filter(|e| !e.is_empty() && e.len() <= 5)
            .unwrap_or_else(|| default_tag.to_owned());

        painter.text(
            egui::pos2(card.center().x, card.bottom() - side * 0.15),
            egui::Align2::CENTER_CENTER,
            ext_label,
            egui::FontId::monospace((side * 0.17).clamp(9.5, 13.0)),
            color,
        );
    }

    if is_symlink {
        paint_symlink_overlay(painter, icon_rect, pal);
    }
}

pub fn paint_modern_folder(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.0);
    let back_color = darken(color, 0.76);
    let tab_rect = egui::Rect::from_min_max(
        egui::pos2(r.min.x, r.min.y + r.height() * 0.08),
        egui::pos2(r.min.x + r.width() * 0.46, r.min.y + r.height() * 0.36),
    );
    let back_body = egui::Rect::from_min_max(
        egui::pos2(r.min.x, r.min.y + r.height() * 0.18),
        egui::pos2(r.max.x, r.max.y - r.height() * 0.04),
    );
    let front_body = egui::Rect::from_min_max(
        egui::pos2(r.min.x, r.min.y + r.height() * 0.31),
        egui::pos2(r.max.x, r.max.y - r.height() * 0.04),
    );
    let rad = (r.height() * 0.16).clamp(2.5, 7.0);
    painter.rect_filled(tab_rect, rad * 0.85, back_color);
    painter.rect_filled(back_body, rad, back_color);
    painter.rect_filled(front_body, rad, color);
    // Subtle top rim highlight on the front flap
    let hl = lighten(color, 1.18);
    painter.line_segment(
        [
            egui::pos2(front_body.min.x + rad * 0.65, front_body.min.y + 0.9),
            egui::pos2(front_body.max.x - rad * 0.65, front_body.min.y + 0.9),
        ],
        egui::Stroke::new(1.0, hl),
    );
}

fn paint_doc_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: egui::Color32,
    with_lines: bool,
) {
    let r = rect.shrink2(egui::vec2(rect.width() * 0.14, rect.height() * 0.08));
    let rad = (r.height() * 0.15).clamp(2.0, 4.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 34);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    if with_lines {
        let pad_x = r.width() * 0.22;
        for (i, frac) in [0.36, 0.56, 0.74].iter().enumerate() {
            let y = r.min.y + r.height() * frac;
            let right = if i == 2 {
                r.max.x - pad_x * 1.6
            } else {
                r.max.x - pad_x
            };
            painter.line_segment(
                [egui::pos2(r.min.x + pad_x, y), egui::pos2(right, y)],
                egui::Stroke::new(1.3, color),
            );
        }
    }
}

fn paint_image_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.5);
    let rad = (r.height() * 0.18).clamp(2.5, 5.0);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    painter.circle_filled(
        egui::pos2(r.min.x + r.width() * 0.32, r.min.y + r.height() * 0.34),
        (r.width() * 0.10).max(1.4),
        color,
    );
    let pts = vec![
        egui::pos2(r.min.x + r.width() * 0.14, r.max.y - r.height() * 0.16),
        egui::pos2(r.min.x + r.width() * 0.44, r.min.y + r.height() * 0.48),
        egui::pos2(r.min.x + r.width() * 0.63, r.min.y + r.height() * 0.66),
        egui::pos2(r.min.x + r.width() * 0.78, r.min.y + r.height() * 0.46),
        egui::pos2(r.max.x - r.width() * 0.12, r.max.y - r.height() * 0.16),
    ];
    painter.add(egui::Shape::line(pts, egui::Stroke::new(1.5, color)));
}

fn paint_video_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.5);
    let rad = (r.height() * 0.18).clamp(2.5, 5.0);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    let c = r.center();
    let s = r.height() * 0.24;
    let pts = vec![
        egui::pos2(c.x - s * 0.62, c.y - s),
        egui::pos2(c.x - s * 0.62, c.y + s),
        egui::pos2(c.x + s * 1.08, c.y),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

fn paint_audio_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(2.0);
    let stroke = egui::Stroke::new(1.6, color);
    let x1 = r.min.x + r.width() * 0.34;
    let x2 = r.min.x + r.width() * 0.74;
    let top_y1 = r.min.y + r.height() * 0.22;
    let top_y2 = r.min.y + r.height() * 0.14;
    let bot_y1 = r.max.y - r.height() * 0.22;
    let bot_y2 = r.max.y - r.height() * 0.28;
    painter.line_segment([egui::pos2(x1, bot_y1), egui::pos2(x1, top_y1)], stroke);
    painter.line_segment([egui::pos2(x2, bot_y2), egui::pos2(x2, top_y2)], stroke);
    painter.line_segment(
        [egui::pos2(x1, top_y1), egui::pos2(x2, top_y2)],
        egui::Stroke::new(2.2, color),
    );
    let rad = (r.width() * 0.14).max(1.9);
    painter.circle_filled(egui::pos2(x1 - rad * 0.45, bot_y1), rad, color);
    painter.circle_filled(egui::pos2(x2 - rad * 0.45, bot_y2), rad, color);
}

fn paint_code_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(2.0);
    let stroke = egui::Stroke::new(1.75, color);
    let cy = r.center().y;
    let h = r.height() * 0.27;
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.min.x + r.width() * 0.36, cy - h),
            egui::pos2(r.min.x + r.width() * 0.10, cy),
            egui::pos2(r.min.x + r.width() * 0.36, cy + h),
        ],
        stroke,
    ));
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.max.x - r.width() * 0.36, cy - h),
            egui::pos2(r.max.x - r.width() * 0.10, cy),
            egui::pos2(r.max.x - r.width() * 0.36, cy + h),
        ],
        stroke,
    ));
    painter.line_segment(
        [
            egui::pos2(r.center().x + r.width() * 0.08, cy - h * 1.15),
            egui::pos2(r.center().x - r.width() * 0.08, cy + h * 1.15),
        ],
        egui::Stroke::new(1.5, color),
    );
}

fn paint_pdf_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink2(egui::vec2(rect.width() * 0.12, rect.height() * 0.08));
    let rad = (r.height() * 0.15).clamp(2.0, 4.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 40);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    let band = egui::Rect::from_min_max(
        egui::pos2(r.min.x, r.center().y - r.height() * 0.14),
        egui::pos2(r.max.x, r.center().y + r.height() * 0.18),
    );
    painter.rect_filled(band, 1.5, color);
}

fn paint_archive_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.5);
    let rad = (r.height() * 0.18).clamp(2.5, 5.0);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 34);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    let cx = r.center().x;
    for step in 0..4 {
        let y = r.min.y + r.height() * (0.20 + step as f32 * 0.18);
        let offset = if step % 2 == 0 { -1.3 } else { 1.3 };
        painter.line_segment(
            [egui::pos2(cx + offset - 1.3, y), egui::pos2(cx + offset + 1.3, y)],
            egui::Stroke::new(1.5, color),
        );
    }
}

fn paint_exec_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    let r = rect.shrink(1.5);
    let rad = (r.height() * 0.18).clamp(2.5, 5.0);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.6, color), egui::StrokeKind::Inside);
    let stroke = egui::Stroke::new(1.65, color);
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.min.x + r.width() * 0.22, r.min.y + r.height() * 0.32),
            egui::pos2(r.min.x + r.width() * 0.46, r.center().y),
            egui::pos2(r.min.x + r.width() * 0.22, r.max.y - r.height() * 0.32),
        ],
        stroke,
    ));
    painter.line_segment(
        [
            egui::pos2(r.min.x + r.width() * 0.54, r.max.y - r.height() * 0.30),
            egui::pos2(r.max.x - r.width() * 0.20, r.max.y - r.height() * 0.30),
        ],
        stroke,
    );
}

fn paint_symlink_overlay(painter: &egui::Painter, rect: egui::Rect, pal: &Palette) {
    let badge_r = (rect.width() * 0.22).clamp(3.5, 8.0);
    let center = egui::pos2(rect.right() - badge_r * 0.85, rect.bottom() - badge_r * 0.85);
    painter.circle_filled(center, badge_r, pal.bg_surface);
    painter.circle_stroke(center, badge_r, egui::Stroke::new(1.1, pal.accent));
    let s = badge_r * 0.50;
    painter.line_segment(
        [egui::pos2(center.x - s, center.y + s), egui::pos2(center.x + s, center.y - s)],
        egui::Stroke::new(1.3, pal.accent),
    );
}

/// Paint a crisp Material-style rounded monochrome UI icon (1.75px stroke) for toolbars & sidebar.
pub fn paint_ui_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: UiIcon,
    color: egui::Color32,
) {
    let r = rect.shrink(2.0);
    let stroke = egui::Stroke::new(1.75, color);
    let thin_stroke = egui::Stroke::new(1.4, color);
    let c = r.center();
    let rad_box = (r.height() * 0.18).clamp(2.0, 4.0);

    match icon {
        UiIcon::Back => {
            painter.line_segment([egui::pos2(r.max.x, c.y), egui::pos2(r.min.x, c.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.18),
                    egui::pos2(r.min.x, c.y),
                    egui::pos2(r.min.x + r.width() * 0.42, r.max.y - r.height() * 0.18),
                ],
                stroke,
            ));
        }
        UiIcon::Forward => {
            painter.line_segment([egui::pos2(r.min.x, c.y), egui::pos2(r.max.x, c.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - r.width() * 0.42, r.min.y + r.height() * 0.18),
                    egui::pos2(r.max.x, c.y),
                    egui::pos2(r.max.x - r.width() * 0.42, r.max.y - r.height() * 0.18),
                ],
                stroke,
            ));
        }
        UiIcon::Up => {
            painter.line_segment([egui::pos2(c.x, r.max.y), egui::pos2(c.x, r.min.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.18, r.min.y + r.height() * 0.42),
                    egui::pos2(c.x, r.min.y),
                    egui::pos2(r.max.x - r.width() * 0.18, r.min.y + r.height() * 0.42),
                ],
                stroke,
            ));
        }
        UiIcon::Refresh => {
            let rad = r.width().min(r.height()) * 0.42;
            let mut pts = Vec::with_capacity(14);
            for i in 0..=12 {
                let angle = -0.35 + (i as f32 / 12.0) * std::f32::consts::TAU * 0.78;
                pts.push(egui::pos2(c.x + rad * angle.cos(), c.y + rad * angle.sin()));
            }
            painter.add(egui::Shape::line(pts, stroke));
            let tip = egui::pos2(c.x + rad * (-0.35f32).cos(), c.y + rad * (-0.35f32).sin());
            painter.line_segment([tip, tip + egui::vec2(-3.6, -1.0)], stroke);
            painter.line_segment([tip, tip + egui::vec2(-0.5, -3.8)], stroke);
        }
        UiIcon::Sidebar => {
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            let split_x = r.min.x + r.width() * 0.36;
            painter.line_segment(
                [egui::pos2(split_x, r.min.y), egui::pos2(split_x, r.max.y)],
                stroke,
            );
        }
        UiIcon::Split => {
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment([egui::pos2(c.x, r.min.y), egui::pos2(c.x, r.max.y)], stroke);
        }
        UiIcon::List => {
            for frac in [0.22, 0.50, 0.78] {
                let y = r.min.y + r.height() * frac;
                painter.line_segment([egui::pos2(r.min.x, y), egui::pos2(r.max.x, y)], stroke);
            }
        }
        UiIcon::Grid => {
            let half_w = r.width() * 0.42;
            let half_h = r.height() * 0.42;
            for dx in [0.0, r.width() - half_w] {
                for dy in [0.0, r.height() - half_h] {
                    let cell = egui::Rect::from_min_size(
                        egui::pos2(r.min.x + dx, r.min.y + dy),
                        egui::vec2(half_w, half_h),
                    );
                    painter.rect_stroke(cell, 2.0, stroke, egui::StrokeKind::Inside);
                }
            }
        }
        UiIcon::Compact => {
            let col_w = r.width() * 0.42;
            for col_x in [r.min.x, r.max.x - col_w] {
                for frac in [0.20, 0.50, 0.80] {
                    let y = r.min.y + r.height() * frac;
                    painter.line_segment(
                        [egui::pos2(col_x, y), egui::pos2(col_x + col_w, y)],
                        stroke,
                    );
                }
            }
        }
        UiIcon::Search => {
            let rad = r.width().min(r.height()) * 0.31;
            let lens_c = egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.42);
            painter.circle_stroke(lens_c, rad, stroke);
            painter.line_segment(
                [
                    lens_c + egui::vec2(rad * 0.72, rad * 0.72),
                    egui::pos2(r.max.x, r.max.y),
                ],
                stroke,
            );
        }
        UiIcon::Terminal => paint_exec_icon(painter, rect, color),
        UiIcon::Home => {
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, c.y),
                    egui::pos2(c.x, r.min.y),
                    egui::pos2(r.max.x, c.y),
                ],
                stroke,
            ));
            let base = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.18, c.y),
                egui::pos2(r.max.x - r.width() * 0.18, r.max.y),
            );
            painter.rect_stroke(base, 1.8, stroke, egui::StrokeKind::Inside);
        }
        UiIcon::Trash => {
            let lid_y = r.min.y + r.height() * 0.24;
            painter.line_segment([egui::pos2(r.min.x, lid_y), egui::pos2(r.max.x, lid_y)], stroke);
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.18, r.min.y + 0.8),
                    egui::pos2(c.x + r.width() * 0.18, r.min.y + 0.8),
                ],
                stroke,
            );
            let bin = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.16, lid_y),
                egui::pos2(r.max.x - r.width() * 0.16, r.max.y),
            );
            painter.rect_stroke(bin, 2.0, stroke, egui::StrokeKind::Inside);
        }
        UiIcon::Drive | UiIcon::Usb => {
            let box_r = egui::Rect::from_min_max(
                egui::pos2(r.min.x, r.min.y + r.height() * 0.18),
                egui::pos2(r.max.x, r.max.y - r.height() * 0.18),
            );
            painter.rect_stroke(box_r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.circle_filled(egui::pos2(box_r.max.x - 3.6, box_r.center().y), 1.5, color);
        }
        UiIcon::Bookmark => {
            let b = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.20, r.min.y),
                egui::pos2(r.max.x - r.width() * 0.20, r.max.y),
            );
            painter.add(egui::Shape::line(
                vec![
                    b.left_bottom(),
                    b.left_top(),
                    b.right_top(),
                    b.right_bottom(),
                    egui::pos2(b.center().x, b.bottom() - b.height() * 0.28),
                    b.left_bottom(),
                ],
                stroke,
            ));
        }
        UiIcon::Clock => {
            let rad = r.width().min(r.height()) * 0.45;
            painter.circle_stroke(c, rad, stroke);
            painter.line_segment([c, egui::pos2(c.x, c.y - rad * 0.54)], stroke);
            painter.line_segment([c, egui::pos2(c.x + rad * 0.44, c.y)], stroke);
        }
        UiIcon::Help => {
            painter.circle_stroke(c, r.width().min(r.height()) * 0.45, stroke);
            painter.text(
                c,
                egui::Align2::CENTER_CENTER,
                "?",
                egui::FontId::proportional(r.height() * 0.72),
                color,
            );
        }
        UiIcon::Eject => {
            let tri = vec![
                egui::pos2(c.x, r.min.y + r.height() * 0.14),
                egui::pos2(r.max.x - r.width() * 0.14, c.y + r.height() * 0.08),
                egui::pos2(r.min.x + r.width() * 0.14, c.y + r.height() * 0.08),
            ];
            painter.add(egui::Shape::convex_polygon(tri, color, egui::Stroke::NONE));
            painter.line_segment(
                [
                    egui::pos2(r.min.x + r.width() * 0.14, r.max.y - r.height() * 0.14),
                    egui::pos2(r.max.x - r.width() * 0.14, r.max.y - r.height() * 0.14),
                ],
                egui::Stroke::new(2.0, color),
            );
        }
        UiIcon::QuickLook => {
            // Material rounded eye (upper/lower almond curves + iris)
            let w = r.width();
            let h = r.height() * 0.34;
            let top = vec![
                egui::pos2(r.min.x, c.y),
                egui::pos2(r.min.x + w * 0.25, c.y - h * 0.85),
                egui::pos2(c.x, c.y - h),
                egui::pos2(r.max.x - w * 0.25, c.y - h * 0.85),
                egui::pos2(r.max.x, c.y),
            ];
            let bot = vec![
                egui::pos2(r.min.x, c.y),
                egui::pos2(r.min.x + w * 0.25, c.y + h * 0.85),
                egui::pos2(c.x, c.y + h),
                egui::pos2(r.max.x - w * 0.25, c.y + h * 0.85),
                egui::pos2(r.max.x, c.y),
            ];
            painter.add(egui::Shape::line(top, stroke));
            painter.add(egui::Shape::line(bot, stroke));
            painter.circle_filled(c, (r.height() * 0.15).max(1.8), color);
        }
        UiIcon::CommandPalette => {
            // Material 4-point spark / command star
            let outer = r.width().min(r.height()) * 0.46;
            let inner = outer * 0.28;
            let pts = vec![
                egui::pos2(c.x, c.y - outer),
                egui::pos2(c.x + inner, c.y - inner),
                egui::pos2(c.x + outer, c.y),
                egui::pos2(c.x + inner, c.y + inner),
                egui::pos2(c.x, c.y + outer),
                egui::pos2(c.x - inner, c.y + inner),
                egui::pos2(c.x - outer, c.y),
                egui::pos2(c.x - inner, c.y - inner),
                egui::pos2(c.x, c.y - outer),
            ];
            painter.add(egui::Shape::line(pts, stroke));
            painter.circle_filled(c, (outer * 0.18).max(1.2), color);
        }
        UiIcon::GitBranch => {
            // Stem + curved branch fork + 3 rounded nodes
            let node_r = (r.width().min(r.height()) * 0.14).max(1.6);
            let left_x = r.min.x + r.width() * 0.26;
            let right_x = r.max.x - r.width() * 0.24;
            let top_y = r.min.y + node_r + 0.5;
            let bot_y = r.max.y - node_r - 0.5;
            let fork_y = r.min.y + r.height() * 0.34;
            painter.line_segment([egui::pos2(left_x, top_y + node_r), egui::pos2(left_x, bot_y - node_r)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(left_x, bot_y - node_r * 1.2),
                    egui::pos2(left_x, c.y + r.height() * 0.06),
                    egui::pos2(right_x, c.y - r.height() * 0.04),
                    egui::pos2(right_x, fork_y + node_r),
                ],
                stroke,
            ));
            painter.circle_stroke(egui::pos2(left_x, top_y), node_r, stroke);
            painter.circle_stroke(egui::pos2(left_x, bot_y), node_r, stroke);
            painter.circle_stroke(egui::pos2(right_x, fork_y), node_r, stroke);
        }
        UiIcon::DiskUsage => {
            // Material pie chart with clean wedge cut
            let rad = r.width().min(r.height()) * 0.45;
            painter.circle_stroke(c, rad, stroke);
            painter.line_segment([c, egui::pos2(c.x, c.y - rad)], stroke);
            painter.line_segment([c, egui::pos2(c.x + rad * 0.86, c.y + rad * 0.50)], stroke);
            painter.line_segment([c, egui::pos2(c.x - rad * 0.72, c.y + rad * 0.68)], thin_stroke);
        }
        UiIcon::Network => {
            // Clean globe with equator and meridian arcs
            let rad = r.width().min(r.height()) * 0.46;
            painter.circle_stroke(c, rad, stroke);
            painter.line_segment([egui::pos2(c.x - rad, c.y), egui::pos2(c.x + rad, c.y)], thin_stroke);
            painter.line_segment([egui::pos2(c.x, c.y - rad), egui::pos2(c.x, c.y + rad)], thin_stroke);
            // Subtle inner meridian curve
            let mx = rad * 0.48;
            let mut left_arc = Vec::with_capacity(9);
            let mut right_arc = Vec::with_capacity(9);
            for i in 0..=8 {
                let t = -std::f32::consts::FRAC_PI_2 + (i as f32 / 8.0) * std::f32::consts::PI;
                let y = c.y + rad * t.sin();
                let dx = mx * t.cos();
                left_arc.push(egui::pos2(c.x - dx, y));
                right_arc.push(egui::pos2(c.x + dx, y));
            }
            painter.add(egui::Shape::line(left_arc, thin_stroke));
            painter.add(egui::Shape::line(right_arc, thin_stroke));
        }
        UiIcon::OpenWith => {
            // Rounded square with breakout arrow to top-right
            let box_r = egui::Rect::from_min_max(
                egui::pos2(r.min.x, r.min.y + r.height() * 0.16),
                egui::pos2(r.max.x - r.width() * 0.16, r.max.y),
            );
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(box_r.center().x, box_r.min.y),
                    box_r.left_top(),
                    box_r.left_bottom(),
                    box_r.right_bottom(),
                    egui::pos2(box_r.max.x, box_r.center().y),
                ],
                stroke,
            ));
            // Arrow shaft + chevron
            painter.line_segment([c, egui::pos2(r.max.x, r.min.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - r.width() * 0.36, r.min.y),
                    egui::pos2(r.max.x, r.min.y),
                    egui::pos2(r.max.x, r.min.y + r.height() * 0.36),
                ],
                stroke,
            ));
        }
        UiIcon::Archive => {
            // Rounded archive box with top lid and handle slot
            let lid = egui::Rect::from_min_max(
                r.min,
                egui::pos2(r.max.x, r.min.y + r.height() * 0.30),
            );
            let body = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.08, lid.max.y),
                egui::pos2(r.max.x - r.width() * 0.08, r.max.y),
            );
            painter.rect_stroke(lid, 2.0, stroke, egui::StrokeKind::Inside);
            painter.rect_stroke(body, 2.0, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.18, body.center().y),
                    egui::pos2(c.x + r.width() * 0.18, body.center().y),
                ],
                stroke,
            );
        }
        UiIcon::CustomAction => {
            // Crisp Material lightning bolt
            let pts = vec![
                egui::pos2(c.x + r.width() * 0.12, r.min.y),
                egui::pos2(r.min.x + r.width() * 0.14, c.y + r.height() * 0.06),
                egui::pos2(c.x + r.width() * 0.04, c.y + r.height() * 0.06),
                egui::pos2(c.x - r.width() * 0.12, r.max.y),
                egui::pos2(r.max.x - r.width() * 0.14, c.y - r.height() * 0.06),
                egui::pos2(c.x - r.width() * 0.04, c.y - r.height() * 0.06),
                egui::pos2(c.x + r.width() * 0.12, r.min.y),
            ];
            painter.add(egui::Shape::line(pts, stroke));
        }
        UiIcon::DefaultApps => {
            // 3 horizontal slider tracks with staggered circular thumbs
            let knob_r = (r.height() * 0.12).max(1.8);
            for (frac, knob_frac) in [(0.22, 0.34), (0.50, 0.68), (0.78, 0.42)] {
                let y = r.min.y + r.height() * frac;
                let kx = r.min.x + r.width() * knob_frac;
                painter.line_segment([egui::pos2(r.min.x, y), egui::pos2(kx - knob_r, y)], stroke);
                painter.line_segment([egui::pos2(kx + knob_r, y), egui::pos2(r.max.x, y)], stroke);
                painter.circle_filled(egui::pos2(kx, y), knob_r, color);
            }
        }
        UiIcon::Settings => {
            // Crisp Material 3 gear icon (inner hub, outer ring, 8 rounded radial teeth)
            let dim = r.width().min(r.height());
            let r_hub = (dim * 0.16).max(1.8);
            let r_ring = dim * 0.33;
            let r_outer = dim * 0.48;
            painter.circle_stroke(c, r_hub, stroke);
            painter.circle_stroke(c, r_ring, stroke);
            for i in 0..8 {
                let angle = (i as f32) * std::f32::consts::FRAC_PI_4;
                let dir = egui::vec2(angle.cos(), angle.sin());
                painter.line_segment([c + dir * r_ring, c + dir * r_outer], stroke);
            }
        }
        UiIcon::Pin => {
            // Material pushpin: top cap, tapered body, shoulder bar, needle tip
            let top_y = r.min.y + r.height() * 0.12;
            let mid_y = r.min.y + r.height() * 0.58;
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.24, top_y),
                    egui::pos2(c.x + r.width() * 0.24, top_y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.16, top_y),
                    egui::pos2(c.x - r.width() * 0.28, mid_y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x + r.width() * 0.16, top_y),
                    egui::pos2(c.x + r.width() * 0.28, mid_y),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.36, mid_y),
                    egui::pos2(c.x + r.width() * 0.36, mid_y),
                ],
                stroke,
            );
            painter.line_segment([egui::pos2(c.x, mid_y), egui::pos2(c.x, r.max.y)], stroke);
        }
        UiIcon::MoreVert => {
            // 3 vertical Material overflow dots
            let dot_r = (r.width().min(r.height()) * 0.11).max(1.5);
            for frac in [0.20, 0.50, 0.80] {
                painter.circle_filled(
                    egui::pos2(c.x, r.min.y + r.height() * frac),
                    dot_r,
                    color,
                );
            }
        }
        UiIcon::ChevronDown => {
            // Crisp downward Material chevron
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.16, c.y - r.height() * 0.14),
                    egui::pos2(c.x, c.y + r.height() * 0.20),
                    egui::pos2(r.max.x - r.width() * 0.16, c.y - r.height() * 0.14),
                ],
                stroke,
            ));
        }
        UiIcon::ZoomIn => {
            let rad = r.width().min(r.height()) * 0.32;
            let lens_c = egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.42);
            painter.circle_stroke(lens_c, rad, stroke);
            painter.line_segment(
                [
                    lens_c + egui::vec2(rad * 0.72, rad * 0.72),
                    egui::pos2(r.max.x, r.max.y),
                ],
                stroke,
            );
            let arm = rad * 0.48;
            painter.line_segment(
                [egui::pos2(lens_c.x - arm, lens_c.y), egui::pos2(lens_c.x + arm, lens_c.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(lens_c.x, lens_c.y - arm), egui::pos2(lens_c.x, lens_c.y + arm)],
                thin_stroke,
            );
        }
        UiIcon::ZoomOut => {
            let rad = r.width().min(r.height()) * 0.32;
            let lens_c = egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.42);
            painter.circle_stroke(lens_c, rad, stroke);
            painter.line_segment(
                [
                    lens_c + egui::vec2(rad * 0.72, rad * 0.72),
                    egui::pos2(r.max.x, r.max.y),
                ],
                stroke,
            );
            let arm = rad * 0.48;
            painter.line_segment(
                [egui::pos2(lens_c.x - arm, lens_c.y), egui::pos2(lens_c.x + arm, lens_c.y)],
                thin_stroke,
            );
        }
        UiIcon::ResetZoom => {
            // Fit-to-frame 4 corner brackets with center dot
            let arm = r.width().min(r.height()) * 0.28;
            // Top-left
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, r.min.y + arm),
                    r.left_top(),
                    egui::pos2(r.min.x + arm, r.min.y),
                ],
                stroke,
            ));
            // Top-right
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - arm, r.min.y),
                    r.right_top(),
                    egui::pos2(r.max.x, r.min.y + arm),
                ],
                stroke,
            ));
            // Bottom-left
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, r.max.y - arm),
                    r.left_bottom(),
                    egui::pos2(r.min.x + arm, r.max.y),
                ],
                stroke,
            ));
            // Bottom-right
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - arm, r.max.y),
                    r.right_bottom(),
                    egui::pos2(r.max.x, r.max.y - arm),
                ],
                stroke,
            ));
            painter.circle_filled(c, 1.6, color);
        }
        UiIcon::Close => {
            let inset = r.width().min(r.height()) * 0.14;
            let cr = r.shrink(inset);
            painter.line_segment([cr.left_top(), cr.right_bottom()], stroke);
            painter.line_segment([cr.right_top(), cr.left_bottom()], stroke);
        }
        UiIcon::Tag => {
            // Material label tag polygon + eyelet dot
            let pts = vec![
                egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.08),
                egui::pos2(r.min.x + r.width() * 0.50, r.min.y + r.height() * 0.08),
                egui::pos2(r.max.x - r.width() * 0.06, c.y + r.height() * 0.04),
                egui::pos2(c.x + r.width() * 0.04, r.max.y - r.height() * 0.06),
                egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.50),
                egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.08),
            ];
            painter.add(egui::Shape::line(pts, stroke));
            let hole_r = (r.width().min(r.height()) * 0.09).max(1.3);
            painter.circle_filled(
                egui::pos2(r.min.x + r.width() * 0.28, r.min.y + r.height() * 0.28),
                hole_r,
                color,
            );
        }
        UiIcon::Duplicates => {
            // Layered overlapping rounded sheets
            let front = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.28, r.min.y + r.height() * 0.28),
                r.max,
            );
            painter.rect_stroke(front, 2.0, stroke, egui::StrokeKind::Inside);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y + r.height() * 0.24),
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y),
                    r.left_top(),
                    egui::pos2(r.min.x, r.min.y + r.height() * 0.72),
                    egui::pos2(r.min.x + r.width() * 0.24, r.min.y + r.height() * 0.72),
                ],
                stroke,
            ));
        }
        UiIcon::Diff => {
            // Split compare columns with left '-' and right '+' marks
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment([egui::pos2(c.x, r.min.y), egui::pos2(c.x, r.max.y)], stroke);
            let lx = r.min.x + r.width() * 0.25;
            let rx = r.min.x + r.width() * 0.75;
            let arm = (r.width() * 0.12).max(1.8);
            painter.line_segment(
                [egui::pos2(lx - arm, c.y), egui::pos2(lx + arm, c.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(rx - arm, c.y), egui::pos2(rx + arm, c.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(rx, c.y - arm), egui::pos2(rx, c.y + arm)],
                thin_stroke,
            );
        }
        UiIcon::CommandDrawer => {
            // Rounded window with bottom terminal drawer split + prompt chevron
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            let split_y = r.min.y + r.height() * 0.48;
            painter.line_segment(
                [egui::pos2(r.min.x, split_y), egui::pos2(r.max.x, split_y)],
                stroke,
            );
            let py = (split_y + r.max.y) * 0.5;
            let ph = (r.max.y - split_y) * 0.24;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.22, py - ph),
                    egui::pos2(r.min.x + r.width() * 0.38, py),
                    egui::pos2(r.min.x + r.width() * 0.22, py + ph),
                ],
                thin_stroke,
            ));
            painter.line_segment(
                [
                    egui::pos2(r.min.x + r.width() * 0.48, py + ph),
                    egui::pos2(r.max.x - r.width() * 0.22, py + ph),
                ],
                thin_stroke,
            );
        }
        UiIcon::Template => {
            // Document with folded top-right corner and crisp '+' badge inside
            let doc = r.shrink2(egui::vec2(r.width() * 0.12, 0.0));
            let fold = doc.width() * 0.32;
            painter.add(egui::Shape::line(
                vec![
                    doc.left_top(),
                    egui::pos2(doc.max.x - fold, doc.min.y),
                    egui::pos2(doc.max.x, doc.min.y + fold),
                    doc.right_bottom(),
                    doc.left_bottom(),
                    doc.left_top(),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(doc.max.x - fold, doc.min.y),
                    egui::pos2(doc.max.x - fold, doc.min.y + fold),
                    egui::pos2(doc.max.x, doc.min.y + fold),
                ],
                thin_stroke,
            ));
            let pc = egui::pos2(doc.center().x, doc.min.y + doc.height() * 0.64);
            let arm = (doc.width() * 0.22).max(2.0);
            painter.line_segment([egui::pos2(pc.x - arm, pc.y), egui::pos2(pc.x + arm, pc.y)], thin_stroke);
            painter.line_segment([egui::pos2(pc.x, pc.y - arm), egui::pos2(pc.x, pc.y + arm)], thin_stroke);
        }
        UiIcon::ImageTools => {
            // Rounded image frame with sun dot and diagonal edit wand/sparkle
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.circle_filled(
                egui::pos2(r.min.x + r.width() * 0.30, r.min.y + r.height() * 0.32),
                (r.width() * 0.09).max(1.3),
                color,
            );
            let wand_start = egui::pos2(r.min.x + r.width() * 0.24, r.max.y - r.height() * 0.22);
            let wand_tip = egui::pos2(r.max.x - r.width() * 0.24, r.min.y + r.height() * 0.30);
            painter.line_segment([wand_start, wand_tip], stroke);
            let sp = (r.width() * 0.11).max(1.6);
            painter.line_segment(
                [egui::pos2(wand_tip.x - sp, wand_tip.y), egui::pos2(wand_tip.x + sp, wand_tip.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(wand_tip.x, wand_tip.y - sp), egui::pos2(wand_tip.x, wand_tip.y + sp)],
                thin_stroke,
            );
        }
        UiIcon::Checksum => {
            // Shield outline with crisp inner checkmark
            let pts = vec![
                egui::pos2(c.x, r.min.y),
                egui::pos2(r.max.x - r.width() * 0.08, r.min.y + r.height() * 0.16),
                egui::pos2(r.max.x - r.width() * 0.12, c.y + r.height() * 0.08),
                egui::pos2(c.x, r.max.y),
                egui::pos2(r.min.x + r.width() * 0.12, c.y + r.height() * 0.08),
                egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.16),
                egui::pos2(c.x, r.min.y),
            ];
            painter.add(egui::Shape::line(pts, stroke));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - r.width() * 0.18, c.y),
                    egui::pos2(c.x - r.width() * 0.03, c.y + r.height() * 0.16),
                    egui::pos2(c.x + r.width() * 0.20, c.y - r.height() * 0.14),
                ],
                stroke,
            ));
        }
        UiIcon::SmartSearch => {
            // Funnel filter with crisp sparkle star in bottom-right
            let top_y = r.min.y + r.height() * 0.10;
            let neck_y = c.y + r.height() * 0.04;
            let neck_w = r.width() * 0.11;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.06, top_y),
                    egui::pos2(r.max.x - r.width() * 0.06, top_y),
                    egui::pos2(c.x + neck_w, neck_y),
                    egui::pos2(c.x + neck_w, r.max.y - r.height() * 0.08),
                    egui::pos2(c.x - neck_w, r.max.y - r.height() * 0.16),
                    egui::pos2(c.x - neck_w, neck_y),
                    egui::pos2(r.min.x + r.width() * 0.06, top_y),
                ],
                stroke,
            ));
            let sc = egui::pos2(r.max.x - r.width() * 0.18, r.max.y - r.height() * 0.22);
            let sr = (r.width() * 0.14).max(1.8);
            painter.line_segment([egui::pos2(sc.x - sr, sc.y), egui::pos2(sc.x + sr, sc.y)], thin_stroke);
            painter.line_segment([egui::pos2(sc.x, sc.y - sr), egui::pos2(sc.x, sc.y + sr)], thin_stroke);
        }
        UiIcon::Cut => {
            // Crisp scissors: two handle rings on the left + crossing blades to the right
            let ring_r = (r.width().min(r.height()) * 0.16).max(1.8);
            let top_ring = egui::pos2(r.min.x + ring_r + 0.4, r.min.y + ring_r + 0.6);
            let bot_ring = egui::pos2(r.min.x + ring_r + 0.4, r.max.y - ring_r - 0.6);
            painter.circle_stroke(top_ring, ring_r, stroke);
            painter.circle_stroke(bot_ring, ring_r, stroke);
            painter.line_segment(
                [
                    egui::pos2(top_ring.x + ring_r * 0.75, top_ring.y + ring_r * 0.65),
                    egui::pos2(r.max.x, r.max.y - r.height() * 0.18),
                ],
                stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(bot_ring.x + ring_r * 0.75, bot_ring.y - ring_r * 0.65),
                    egui::pos2(r.max.x, r.min.y + r.height() * 0.18),
                ],
                stroke,
            );
        }
        UiIcon::Copy => {
            // Two overlapping rounded sheets
            let front = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.28, r.min.y + r.height() * 0.28),
                r.max,
            );
            painter.rect_stroke(front, 2.0, stroke, egui::StrokeKind::Inside);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y + r.height() * 0.22),
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y),
                    r.left_top(),
                    egui::pos2(r.min.x, r.min.y + r.height() * 0.72),
                    egui::pos2(r.min.x + r.width() * 0.22, r.min.y + r.height() * 0.72),
                ],
                stroke,
            ));
        }
        UiIcon::Paste => {
            // Clipboard board with top clip and subtle text lines
            let board = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.10, r.min.y + r.height() * 0.18),
                egui::pos2(r.max.x - r.width() * 0.10, r.max.y),
            );
            let clip = egui::Rect::from_min_max(
                egui::pos2(c.x - r.width() * 0.20, r.min.y),
                egui::pos2(c.x + r.width() * 0.20, r.min.y + r.height() * 0.24),
            );
            painter.rect_stroke(board, 2.0, stroke, egui::StrokeKind::Inside);
            painter.rect_stroke(clip, 1.5, stroke, egui::StrokeKind::Inside);
            let lx = board.min.x + board.width() * 0.22;
            let rx = board.max.x - board.width() * 0.22;
            painter.line_segment(
                [
                    egui::pos2(lx, board.min.y + board.height() * 0.44),
                    egui::pos2(rx, board.min.y + board.height() * 0.44),
                ],
                thin_stroke,
            );
            painter.line_segment(
                [
                    egui::pos2(lx, board.min.y + board.height() * 0.68),
                    egui::pos2(rx - board.width() * 0.16, board.min.y + board.height() * 0.68),
                ],
                thin_stroke,
            );
        }
        UiIcon::Rename => {
            // Crisp diagonal edit pencil with rename baseline
            let tip = egui::pos2(r.min.x + r.width() * 0.14, r.max.y - r.height() * 0.22);
            let top = egui::pos2(r.max.x - r.width() * 0.22, r.min.y + r.height() * 0.08);
            let top_r = egui::pos2(r.max.x - r.width() * 0.06, r.min.y + r.height() * 0.24);
            let mid_b = egui::pos2(r.min.x + r.width() * 0.30, r.max.y - r.height() * 0.06);
            painter.add(egui::Shape::line(
                vec![tip, top, top_r, mid_b, tip],
                stroke,
            ));
            painter.line_segment(
                [
                    egui::pos2(r.min.x + r.width() * 0.10, r.max.y),
                    egui::pos2(r.max.x - r.width() * 0.08, r.max.y),
                ],
                thin_stroke,
            );
        }
        UiIcon::Desktop => {
            // Clean monitor display with stand
            let screen = egui::Rect::from_min_max(
                r.min,
                egui::pos2(r.max.x, r.max.y - r.height() * 0.26),
            );
            painter.rect_stroke(screen, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment([egui::pos2(c.x, screen.max.y), egui::pos2(c.x, r.max.y)], stroke);
            painter.line_segment(
                [
                    egui::pos2(c.x - r.width() * 0.26, r.max.y),
                    egui::pos2(c.x + r.width() * 0.26, r.max.y),
                ],
                stroke,
            );
        }
        UiIcon::Documents => {
            // Rounded document sheet with clean text lines
            let doc = r.shrink2(egui::vec2(r.width() * 0.12, 0.0));
            painter.rect_stroke(doc, rad_box, stroke, egui::StrokeKind::Inside);
            let lx = doc.min.x + doc.width() * 0.24;
            let rx = doc.max.x - doc.width() * 0.24;
            for (idx, frac) in [0.34, 0.54, 0.74].iter().enumerate() {
                let y = doc.min.y + doc.height() * frac;
                let end_x = if idx == 2 { rx - doc.width() * 0.18 } else { rx };
                painter.line_segment([egui::pos2(lx, y), egui::pos2(end_x, y)], thin_stroke);
            }
        }
        UiIcon::Downloads => {
            // Downward arrow into clean tray
            let tray_y = r.max.y - r.height() * 0.24;
            painter.line_segment(
                [egui::pos2(c.x, r.min.y), egui::pos2(c.x, tray_y - r.height() * 0.08)],
                stroke,
            );
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - r.width() * 0.26, tray_y - r.height() * 0.30),
                    egui::pos2(c.x, tray_y - r.height() * 0.06),
                    egui::pos2(c.x + r.width() * 0.26, tray_y - r.height() * 0.30),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, tray_y),
                    egui::pos2(r.min.x, r.max.y),
                    egui::pos2(r.max.x, r.max.y),
                    egui::pos2(r.max.x, tray_y),
                ],
                stroke,
            ));
        }
        UiIcon::Pictures => {
            // Rounded image frame with sun dot and mountain ridge
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.circle_filled(
                egui::pos2(r.min.x + r.width() * 0.30, r.min.y + r.height() * 0.32),
                (r.width() * 0.10).max(1.4),
                color,
            );
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.12, r.max.y - r.height() * 0.16),
                    egui::pos2(r.min.x + r.width() * 0.44, r.min.y + r.height() * 0.50),
                    egui::pos2(r.min.x + r.width() * 0.64, r.min.y + r.height() * 0.68),
                    egui::pos2(r.min.x + r.width() * 0.80, r.min.y + r.height() * 0.46),
                    egui::pos2(r.max.x - r.width() * 0.10, r.max.y - r.height() * 0.16),
                ],
                thin_stroke,
            ));
        }
        UiIcon::Music => {
            // Clean beamed eighth-note pair
            let x1 = r.min.x + r.width() * 0.34;
            let x2 = r.min.x + r.width() * 0.78;
            let top1 = r.min.y + r.height() * 0.20;
            let top2 = r.min.y + r.height() * 0.08;
            let bot1 = r.max.y - r.height() * 0.18;
            let bot2 = r.max.y - r.height() * 0.26;
            painter.line_segment([egui::pos2(x1, bot1), egui::pos2(x1, top1)], stroke);
            painter.line_segment([egui::pos2(x2, bot2), egui::pos2(x2, top2)], stroke);
            painter.line_segment(
                [egui::pos2(x1, top1), egui::pos2(x2, top2)],
                egui::Stroke::new(2.1, color),
            );
            let head_r = (r.width() * 0.15).max(1.8);
            painter.circle_filled(egui::pos2(x1 - head_r * 0.45, bot1), head_r, color);
            painter.circle_filled(egui::pos2(x2 - head_r * 0.45, bot2), head_r, color);
        }
        UiIcon::Videos => {
            // Rounded film/video frame with inner play triangle
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            let s = r.height() * 0.25;
            let pts = vec![
                egui::pos2(c.x - s * 0.55, c.y - s),
                egui::pos2(c.x - s * 0.55, c.y + s),
                egui::pos2(c.x + s * 1.05, c.y),
            ];
            painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
        }
        UiIcon::FolderNew => {
            // Folder outline with centered '+'
            let tab_y = r.min.y + r.height() * 0.24;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, r.max.y),
                    egui::pos2(r.min.x, r.min.y + r.height() * 0.08),
                    egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.08),
                    egui::pos2(r.min.x + r.width() * 0.54, tab_y),
                    egui::pos2(r.max.x, tab_y),
                    egui::pos2(r.max.x, r.max.y),
                    egui::pos2(r.min.x, r.max.y),
                ],
                stroke,
            ));
            let pc = egui::pos2(c.x, c.y + r.height() * 0.12);
            let arm = (r.width() * 0.19).max(2.0);
            painter.line_segment([egui::pos2(pc.x - arm, pc.y), egui::pos2(pc.x + arm, pc.y)], thin_stroke);
            painter.line_segment([egui::pos2(pc.x, pc.y - arm), egui::pos2(pc.x, pc.y + arm)], thin_stroke);
        }
        UiIcon::Properties => {
            // Info circle with dot and stem
            let rad = r.width().min(r.height()) * 0.46;
            painter.circle_stroke(c, rad, stroke);
            painter.circle_filled(
                egui::pos2(c.x, c.y - rad * 0.42),
                (rad * 0.14).max(1.2),
                color,
            );
            painter.line_segment(
                [egui::pos2(c.x, c.y - rad * 0.10), egui::pos2(c.x, c.y + rad * 0.48)],
                stroke,
            );
        }
    }
}

fn darken(c: egui::Color32, factor: f32) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        (c.r() as f32 * factor).clamp(0.0, 255.0) as u8,
        (c.g() as f32 * factor).clamp(0.0, 255.0) as u8,
        (c.b() as f32 * factor).clamp(0.0, 255.0) as u8,
        c.a(),
    )
}

fn lighten(c: egui::Color32, factor: f32) -> egui::Color32 {
    egui::Color32::from_rgba_unmultiplied(
        (c.r() as f32 * factor).clamp(0.0, 255.0) as u8,
        (c.g() as f32 * factor).clamp(0.0, 255.0) as u8,
        (c.b() as f32 * factor).clamp(0.0, 255.0) as u8,
        c.a(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{self, ThemeId};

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

    fn blend_over(fg: egui::Color32, alpha: u8, bg: egui::Color32) -> egui::Color32 {
        let a = f32::from(alpha) / 255.0;
        let inv = 1.0 - a;
        egui::Color32::from_rgb(
            (f32::from(fg.r()) * a + f32::from(bg.r()) * inv).round() as u8,
            (f32::from(fg.g()) * a + f32::from(bg.g()) * inv).round() as u8,
            (f32::from(fg.b()) * a + f32::from(bg.b()) * inv).round() as u8,
        )
    }

    #[test]
    fn classify_file_maps_common_extensions_and_executables() {
        for is_light in [false, true] {
            assert_eq!(classify_file(Path::new("/tmp/dir"), true, 0o755, is_light).0, FileCategory::Folder);
            assert_eq!(classify_file(Path::new("photo.png"), false, 0o644, is_light).0, FileCategory::Image);
            assert_eq!(classify_file(Path::new("clip.mp4"), false, 0o644, is_light).0, FileCategory::Video);
            assert_eq!(classify_file(Path::new("song.flac"), false, 0o644, is_light).0, FileCategory::Audio);
            assert_eq!(classify_file(Path::new("track.aiff"), false, 0o644, is_light).0, FileCategory::Audio);
            assert_eq!(classify_file(Path::new("lossless.wv"), false, 0o644, is_light).0, FileCategory::Audio);
            assert_eq!(classify_file(Path::new("main.rs"), false, 0o644, is_light).0, FileCategory::Code);
            assert_eq!(classify_file(Path::new("paper.pdf"), false, 0o644, is_light).0, FileCategory::Pdf);
            assert_eq!(classify_file(Path::new("backup.tar.gz"), false, 0o644, is_light).0, FileCategory::Archive);
            assert_eq!(classify_file(Path::new("app.AppImage"), false, 0o755, is_light).0, FileCategory::Archive);
            assert_eq!(classify_file(Path::new("readme.md"), false, 0o644, is_light).0, FileCategory::Document);
            assert_eq!(classify_file(Path::new("mytool"), false, 0o755, is_light).0, FileCategory::Executable);
            assert_eq!(classify_file(Path::new("data.unknown"), false, 0o644, is_light).0, FileCategory::Generic);
        }
    }

    #[test]
    fn all_category_colors_meet_wcag_aa_on_daylight_and_dark_themes() {
        let samples: &[(&str, bool, u32)] = &[
            ("/tmp/dir", true, 0o755),
            ("photo.png", false, 0o644),
            ("clip.mp4", false, 0o644),
            ("song.mp3", false, 0o644),
            ("paper.pdf", false, 0o644),
            ("backup.zip", false, 0o644),
            ("main.rs", false, 0o644),
            ("script.py", false, 0o644),
            ("app.js", false, 0o644),
            ("index.ts", false, 0o644),
            ("lib.cpp", false, 0o644),
            ("run.sh", false, 0o644),
            ("Cargo.toml", false, 0o644),
            ("notes.md", false, 0o644),
            ("mytool", false, 0o755),
            ("data.unknown", false, 0o644),
        ];

        for tid in [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            let pal = theme::palette(tid);
            let tint_alpha = if pal.is_light { 18 } else { 30 };
            for &(name, is_dir, mode) in samples {
                let (_cat, color, _tag) = classify_file(Path::new(name), is_dir, mode, pal.is_light);
                let cr_surface = contrast_ratio(color, pal.bg_surface);
                assert!(
                    cr_surface >= 4.5,
                    "{tid:?} {name} icon color {color:?} vs bg_surface failed WCAG AA: {cr_surface:.2}"
                );
                let card_bg = blend_over(color, tint_alpha, pal.bg_surface);
                let cr_card = contrast_ratio(color, card_bg);
                assert!(
                    cr_card >= 4.5,
                    "{tid:?} {name} badge ink {color:?} vs tinted grid card failed WCAG AA: {cr_card:.2}"
                );
            }
        }
    }

    #[test]
    fn xdg_place_icon_maps_standard_places() {
        assert_eq!(xdg_place_icon("home"), Some(UiIcon::Home));
        assert_eq!(xdg_place_icon("desktop"), Some(UiIcon::Desktop));
        assert_eq!(xdg_place_icon("documents"), Some(UiIcon::Documents));
        assert_eq!(xdg_place_icon("downloads"), Some(UiIcon::Downloads));
        assert_eq!(xdg_place_icon("pictures"), Some(UiIcon::Pictures));
        assert_eq!(xdg_place_icon("music"), Some(UiIcon::Music));
        assert_eq!(xdg_place_icon("videos"), Some(UiIcon::Videos));
        assert_eq!(xdg_place_icon("bookmark"), Some(UiIcon::Bookmark));
        assert_eq!(xdg_place_icon("custom"), None);
    }

    #[test]
    fn all_ui_icons_are_distinct_and_supported() {
        let icons = [
            UiIcon::Sidebar,
            UiIcon::Back,
            UiIcon::Forward,
            UiIcon::Up,
            UiIcon::Refresh,
            UiIcon::Split,
            UiIcon::List,
            UiIcon::Grid,
            UiIcon::Compact,
            UiIcon::Search,
            UiIcon::Terminal,
            UiIcon::Home,
            UiIcon::Trash,
            UiIcon::Drive,
            UiIcon::Usb,
            UiIcon::Bookmark,
            UiIcon::Clock,
            UiIcon::Help,
            UiIcon::Eject,
            UiIcon::QuickLook,
            UiIcon::CommandPalette,
            UiIcon::GitBranch,
            UiIcon::DiskUsage,
            UiIcon::Network,
            UiIcon::OpenWith,
            UiIcon::Archive,
            UiIcon::CustomAction,
            UiIcon::DefaultApps,
            UiIcon::Settings,
            UiIcon::Pin,
            UiIcon::MoreVert,
            UiIcon::ChevronDown,
            UiIcon::ZoomIn,
            UiIcon::ZoomOut,
            UiIcon::ResetZoom,
            UiIcon::Close,
            UiIcon::Tag,
            UiIcon::Duplicates,
            UiIcon::Diff,
            UiIcon::CommandDrawer,
            UiIcon::Template,
            UiIcon::ImageTools,
            UiIcon::Checksum,
            UiIcon::SmartSearch,
            UiIcon::Cut,
            UiIcon::Copy,
            UiIcon::Paste,
            UiIcon::Rename,
            UiIcon::Desktop,
            UiIcon::Documents,
            UiIcon::Downloads,
            UiIcon::Pictures,
            UiIcon::Music,
            UiIcon::Videos,
            UiIcon::FolderNew,
            UiIcon::Properties,
        ];
        assert_eq!(icons.len(), 56);
        for i in 0..icons.len() {
            for j in (i + 1)..icons.len() {
                assert_ne!(icons[i], icons[j]);
            }
        }
    }
}
