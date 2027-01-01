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
    Smartphone,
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
    OpenFile,
    Link,
    Info,
    Shield,
    SelectAll,
    NewTab,
    Duplicate,
    InvertSelection,
    Filter,
    Hidden,
    Lock,
    Star,
    StarFilled,
    DeleteForever,
    Edit,
    SwapPanes,
    ChevronLeft,
    ChevronRight,
    CheckCircle,
    Plus,
    Minus,
    FolderTree,
    StarOutline,
    Palette,
    FilterType,
    SplitSync,
    Extract,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FolderEmblem {
    Desktop,
    Documents,
    Downloads,
    Pictures,
    Music,
    Videos,
    Code,
    Git,
}

/// Recognizes standard XDG / developer folder names for subtle folder watermark emblems.
pub(crate) fn folder_emblem_for_path(path: &Path) -> Option<FolderEmblem> {
    let name = path.file_name()?.to_str()?.trim();
    if name.eq_ignore_ascii_case(".git") {
        return Some(FolderEmblem::Git);
    }
    match name.to_ascii_lowercase().as_str() {
        "desktop" => Some(FolderEmblem::Desktop),
        "documents" | "docs" => Some(FolderEmblem::Documents),
        "downloads" => Some(FolderEmblem::Downloads),
        "pictures" | "photos" | "images" => Some(FolderEmblem::Pictures),
        "music" | "audio" => Some(FolderEmblem::Music),
        "videos" | "movies" => Some(FolderEmblem::Videos),
        "projects" | "code" | "src" | "dev" | "repos" | "github" | "github-projects" => {
            Some(FolderEmblem::Code)
        }
        _ => None,
    }
}

/// Maps an XDG Places icon hint (`home`, `desktop`, `documents`, `downloads`, `pictures`,
/// `music`, `videos`, `bookmark`, plus custom place icon keys) to its corresponding vector `UiIcon`.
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
        "star" => Some(UiIcon::Star),
        "terminal" => Some(UiIcon::Terminal),
        "drive" => Some(UiIcon::Drive),
        "network" => Some(UiIcon::Network),
        "tag" => Some(UiIcon::Tag),
        "clock" => Some(UiIcon::Clock),
        "archive" => Some(UiIcon::Archive),
        "tree" | "folder_tree" => Some(UiIcon::FolderTree),
        "palette" => Some(UiIcon::Palette),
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
        "exe" | "msi" | "bat" | "cmd" | "ps1" | "com" => (
            FileCategory::Executable,
            pick((94, 216, 142), (16, 114, 58)),
            "BIN",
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
        FileCategory::Folder => paint_folder_icon(painter, rect, path, draw_color),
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
    let side = area.width().min(area.height()) * 0.76;
    let icon_rect = egui::Rect::from_center_size(area.center(), egui::vec2(side, side));

    if is_dir {
        paint_folder_icon(painter, icon_rect, path, pal.folder_color);
    } else {
        // Material 3 elevated tonal rounded card with WCAG AA badge contrast
        let tint_alpha = if pal.is_light { 18 } else { 30 };
        let border_alpha = if pal.is_light { 74 } else { 88 };
        let tint = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), tint_alpha);
        let card = egui::Rect::from_center_size(
            area.center(),
            egui::vec2(side * 1.06, side * 0.98),
        );
        // Subtle Material 3 elevation shadow under the document card
        let shadow_alpha = if pal.is_light { 22 } else { 64 };
        painter.rect_filled(
            card.translate(egui::vec2(0.0, 2.0)),
            12.0,
            egui::Color32::from_rgba_unmultiplied(0, 0, 0, shadow_alpha),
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
        // Subtle top inner sheen on dark themes
        if !pal.is_light {
            painter.line_segment(
                [
                    egui::pos2(card.left() + 10.0, card.top() + 1.0),
                    egui::pos2(card.right() - 10.0, card.top() + 1.0),
                ],
                egui::Stroke::new(0.9, egui::Color32::from_rgba_unmultiplied(255, 255, 255, 26)),
            );
        }

        let inner = egui::Rect::from_center_size(
            egui::pos2(card.center().x, card.center().y - side * 0.12),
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
            .filter(|e| !e.is_empty() && e.chars().count() <= 5)
            .unwrap_or_else(|| default_tag.to_owned());

        if card.width() >= 22.0 && card.height() >= 26.0 {
            let font_size = (side * 0.165).clamp(8.5, 12.5);
            let font_id = egui::FontId::monospace(font_size);
            let galley = painter.layout_no_wrap(ext_label, font_id, color);
            let max_pill_w = (card.width() - 8.0).max(0.0);
            let pill_w = (galley.size().x + 10.0).min(max_pill_w);
            let pill_h = (galley.size().y + 4.0)
                .clamp(13.0, 19.0)
                .min((card.height() * 0.42).max(11.0));
            if pill_w >= 8.0 {
                let pill = egui::Rect::from_center_size(
                    egui::pos2(card.center().x, card.bottom() - pill_h * 0.5 - side * 0.08),
                    egui::vec2(pill_w, pill_h),
                );
                painter.rect_filled(
                    pill,
                    pill_h * 0.5,
                    egui::Color32::from_rgba_unmultiplied(
                        color.r(),
                        color.g(),
                        color.b(),
                        if pal.is_light { 24 } else { 36 },
                    ),
                );
                let text_pos = egui::pos2(
                    pill.center().x - galley.size().x * 0.5,
                    pill.center().y - galley.size().y * 0.5,
                );
                let text_clip = pill
                    .shrink2(egui::vec2(2.0, 0.0))
                    .intersect(painter.clip_rect());
                if text_clip.is_positive() {
                    painter
                        .with_clip_rect(text_clip)
                        .galley(text_pos, galley, color);
                }
            }
        }
    }

    if is_symlink {
        paint_symlink_overlay(painter, icon_rect, pal);
    }
}

/// Paint a modern Material 3 / Breeze-style layered folder icon with custom `base_color`
/// (front body) and `accent_color` (back tab/flap).
pub fn paint_folder_icon_colored(
    painter: &egui::Painter,
    rect: egui::Rect,
    base_color: egui::Color32,
    accent_color: egui::Color32,
) {
    paint_layered_folder_colored(painter, rect, base_color, accent_color, None);
}

/// Paint a modern Material 3 / Breeze-style layered folder icon with custom colors and
/// optional path-based folder emblem watermark.
pub fn paint_folder_icon_with_color(
    painter: &egui::Painter,
    rect: egui::Rect,
    path: &Path,
    base_color: egui::Color32,
    accent_color: egui::Color32,
) {
    paint_layered_folder_colored(
        painter,
        rect,
        base_color,
        accent_color,
        folder_emblem_for_path(path),
    );
}

/// Paint a modern Material 3 / Breeze-style layered folder icon with optional folder-name watermark.
pub fn paint_folder_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    path: &Path,
    color: egui::Color32,
) {
    let accent = darken(color, 0.72);
    if let Some(emblem) = folder_emblem_for_path(path) {
        paint_layered_folder_colored(painter, rect, color, accent, Some(emblem));
    } else {
        paint_folder_icon_colored(painter, rect, color, accent);
    }
}

pub fn paint_modern_folder(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    paint_folder_icon_colored(painter, rect, color, darken(color, 0.72));
}

fn paint_layered_folder_colored(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: egui::Color32,
    back_color: egui::Color32,
    emblem: Option<FolderEmblem>,
) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let shrink = (rect.height() * 0.04)
        .clamp(0.8, 2.5)
        .min(rect.width().min(rect.height()) * 0.25);
    let r = rect.shrink(shrink);
    let w = r.width();
    let h = r.height();
    let rad = (h * 0.145).clamp(2.5, 8.5);
    let tab_rad = (rad * 0.80).clamp(2.0, 6.5);

    let lower_front = darken(color, 0.90);
    let rim_dark = darken(back_color, 0.85);
    let highlight = lighten(color, 1.24);

    let tab_top = r.min.y + h * 0.07;
    let shoulder_y = r.min.y + h * 0.19;
    let front_top = r.min.y + h * 0.29;
    let bottom_y = r.max.y - h * 0.05;

    // 1. Soft bottom drop shadow for Material 3 elevation
    let shadow_rect = egui::Rect::from_min_max(
        egui::pos2(r.min.x + w * 0.04, bottom_y - h * 0.10),
        egui::pos2(r.max.x - w * 0.04, bottom_y + h * 0.045),
    );
    painter.rect_filled(
        shadow_rect,
        rad,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 46),
    );

    // 2. Curved back tab + smooth diagonal shoulder bevel + back flap
    let tab_right_flat = r.min.x + w * 0.40;
    let tab_slope_end = r.min.x + w * 0.52;
    let tab_rect = egui::Rect::from_min_max(
        egui::pos2(r.min.x, tab_top),
        egui::pos2(tab_right_flat, shoulder_y + h * 0.14),
    );
    painter.rect_filled(tab_rect, tab_rad, back_color);

    // Smooth diagonal ramp connecting tab top to back-flap shoulder
    let slope_pts = vec![
        egui::pos2(tab_right_flat - tab_rad * 0.55, tab_top),
        egui::pos2(tab_right_flat, tab_top + 0.4),
        egui::pos2(tab_slope_end, shoulder_y),
        egui::pos2(tab_slope_end, shoulder_y + h * 0.12),
        egui::pos2(tab_right_flat - tab_rad * 0.55, shoulder_y + h * 0.12),
    ];
    painter.add(egui::Shape::convex_polygon(
        slope_pts,
        back_color,
        egui::Stroke::NONE,
    ));

    let back_body = egui::Rect::from_min_max(
        egui::pos2(r.min.x, shoulder_y),
        egui::pos2(r.max.x, bottom_y),
    );
    painter.rect_filled(back_body, rad, back_color);

    // 3. Subtle inner sheet peek between back flap and front pocket (larger icons)
    if h >= 20.0 {
        let sheet = egui::Rect::from_min_max(
            egui::pos2(r.min.x + w * 0.08, shoulder_y + h * 0.055),
            egui::pos2(r.max.x - w * 0.08, front_top + h * 0.08),
        );
        painter.rect_filled(
            sheet,
            (rad * 0.45).max(1.5),
            egui::Color32::from_rgba_unmultiplied(255, 255, 255, 62),
        );
    }

    // 4. Crisp rounded front body with subtle two-tone vertical depth
    let front_body = egui::Rect::from_min_max(
        egui::pos2(r.min.x, front_top),
        egui::pos2(r.max.x, bottom_y),
    );
    // Subtle dark pocket crease just above front flap
    painter.line_segment(
        [
            egui::pos2(front_body.min.x + rad * 0.4, front_top - 0.5),
            egui::pos2(front_body.max.x - rad * 0.4, front_top - 0.5),
        ],
        egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(rim_dark.r(), rim_dark.g(), rim_dark.b(), 95),
        ),
    );
    painter.rect_filled(front_body, rad, color);

    // Gentle lower-half tonal shading for modern layered depth
    let lower_shade = egui::Rect::from_min_max(
        egui::pos2(front_body.min.x, front_body.min.y + front_body.height() * 0.54),
        front_body.max,
    );
    painter.rect_filled(
        lower_shade,
        egui::CornerRadius {
            nw: 0,
            ne: 0,
            sw: rad.round().clamp(1.0, 255.0) as u8,
            se: rad.round().clamp(1.0, 255.0) as u8,
        },
        egui::Color32::from_rgba_unmultiplied(lower_front.r(), lower_front.g(), lower_front.b(), 155),
    );

    // Crisp top specular highlight sheen along the front lip
    let hl_col = egui::Color32::from_rgba_unmultiplied(highlight.r(), highlight.g(), highlight.b(), 185);
    painter.line_segment(
        [
            egui::pos2(front_body.min.x + rad * 0.65, front_body.min.y + 0.9),
            egui::pos2(front_body.max.x - rad * 0.65, front_body.min.y + 0.9),
        ],
        egui::Stroke::new(1.1, hl_col),
    );

    // Subtle bottom lip anchor line
    painter.line_segment(
        [
            egui::pos2(front_body.min.x + rad * 0.75, front_body.max.y - 0.8),
            egui::pos2(front_body.max.x - rad * 0.75, front_body.max.y - 0.8),
        ],
        egui::Stroke::new(
            1.0,
            egui::Color32::from_rgba_unmultiplied(rim_dark.r(), rim_dark.g(), rim_dark.b(), 110),
        ),
    );

    // 5. Subtle debossed watermark emblem for recognized folders (Grid & larger icons)
    if let Some(kind) = emblem
        && h >= 20.0
    {
        let side = (front_body.height() * 0.58).min(front_body.width() * 0.42);
        let center = egui::pos2(
            front_body.center().x,
            front_body.center().y + front_body.height() * 0.03,
        );
        let emblem_rect = egui::Rect::from_center_size(center, egui::vec2(side, side));
        let deboss_base = darken(color, 0.46);
        let emblem_col = egui::Color32::from_rgba_unmultiplied(
            deboss_base.r(),
            deboss_base.g(),
            deboss_base.b(),
            175,
        );
        if h >= 36.0 {
            let hl_emb = egui::Color32::from_rgba_unmultiplied(
                highlight.r(),
                highlight.g(),
                highlight.b(),
                72,
            );
            paint_folder_emblem(
                painter,
                emblem_rect.translate(egui::vec2(0.0, 0.9)),
                kind,
                hl_emb,
            );
        }
        paint_folder_emblem(painter, emblem_rect, kind, emblem_col);
    }
}

fn paint_folder_emblem(
    painter: &egui::Painter,
    rect: egui::Rect,
    emblem: FolderEmblem,
    color: egui::Color32,
) {
    let icon = match emblem {
        FolderEmblem::Desktop => UiIcon::Desktop,
        FolderEmblem::Documents => UiIcon::Documents,
        FolderEmblem::Downloads => UiIcon::Downloads,
        FolderEmblem::Pictures => UiIcon::Pictures,
        FolderEmblem::Music => UiIcon::Music,
        FolderEmblem::Videos => UiIcon::Videos,
        FolderEmblem::Git => UiIcon::GitBranch,
        FolderEmblem::Code => {
            paint_code_glyph(painter, rect.shrink(1.0), color);
            return;
        }
    };
    paint_ui_icon(painter, rect, icon, color);
}

fn paint_document_sheet(
    painter: &egui::Painter,
    r: egui::Rect,
    color: egui::Color32,
    fill_alpha: u8,
) {
    if r.width() < 4.0 || r.height() < 4.0 {
        return;
    }
    let fold = (r.width() * 0.28)
        .clamp(1.2, 10.0)
        .min(r.width() * 0.45)
        .min(r.height() * 0.45);
    let rad = (r.height() * 0.12).clamp(1.8, 4.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), fill_alpha);
    let fold_fill = egui::Color32::from_rgba_unmultiplied(
        color.r(),
        color.g(),
        color.b(),
        fill_alpha.saturating_add(44),
    );
    let stroke_w = (r.height() * 0.08).clamp(1.35, 1.85);
    let stroke = egui::Stroke::new(stroke_w, color);

    // Subtle soft drop shadow
    painter.rect_filled(
        r.translate(egui::vec2(0.0, 1.0)),
        rad,
        egui::Color32::from_rgba_unmultiplied(0, 0, 0, 26),
    );

    // Main sheet polygon with folded top-right corner
    let sheet_pts = vec![
        r.left_top(),
        egui::pos2(r.max.x - fold, r.min.y),
        egui::pos2(r.max.x, r.min.y + fold),
        r.right_bottom(),
        r.left_bottom(),
    ];
    painter.add(egui::Shape::convex_polygon(sheet_pts.clone(), fill, egui::Stroke::NONE));
    let mut outline = sheet_pts;
    outline.push(r.left_top());
    painter.add(egui::Shape::line(outline, stroke));

    // Folded corner dog-ear flap
    let dog_ear = vec![
        egui::pos2(r.max.x - fold, r.min.y),
        egui::pos2(r.max.x - fold, r.min.y + fold),
        egui::pos2(r.max.x, r.min.y + fold),
    ];
    painter.add(egui::Shape::convex_polygon(
        dog_ear.clone(),
        fold_fill,
        egui::Stroke::NONE,
    ));
    painter.add(egui::Shape::line(
        dog_ear,
        egui::Stroke::new((stroke_w * 0.85).max(1.1), color),
    ));
}

fn paint_doc_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    color: egui::Color32,
    with_lines: bool,
) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink2(egui::vec2(rect.width() * 0.14, rect.height() * 0.07));
    paint_document_sheet(painter, r, color, 34);
    if with_lines {
        let pad_x = r.width() * 0.21;
        let line_w = (r.height() * 0.075).clamp(1.25, 1.7);
        for (i, frac) in [0.46, 0.63, 0.79].iter().enumerate() {
            let y = r.min.y + r.height() * frac;
            let right = if i == 2 {
                r.max.x - pad_x * 1.55
            } else {
                r.max.x - pad_x
            };
            painter.line_segment(
                [egui::pos2(r.min.x + pad_x, y), egui::pos2(right, y)],
                egui::Stroke::new(line_w, color),
            );
        }
    }
}

fn paint_image_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink(1.4_f32.min(rect.width().min(rect.height()) * 0.25));
    let rad = (r.height() * 0.18).clamp(2.5, 5.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 28);
    let hill_back = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 95);
    let hill_front = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 185);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);

    // Sun disc
    painter.circle_filled(
        egui::pos2(r.min.x + r.width() * 0.30, r.min.y + r.height() * 0.33),
        (r.width() * 0.105).max(1.5),
        color,
    );

    // Layered modern mountain peaks
    let base_y = r.max.y - r.height() * 0.12;
    let back_peak = vec![
        egui::pos2(r.min.x + r.width() * 0.42, base_y),
        egui::pos2(r.min.x + r.width() * 0.72, r.min.y + r.height() * 0.44),
        egui::pos2(r.max.x - r.width() * 0.10, base_y),
    ];
    painter.add(egui::Shape::convex_polygon(back_peak, hill_back, egui::Stroke::NONE));

    let front_peak = vec![
        egui::pos2(r.min.x + r.width() * 0.10, base_y),
        egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.48),
        egui::pos2(r.min.x + r.width() * 0.74, base_y),
    ];
    painter.add(egui::Shape::convex_polygon(front_peak, hill_front, egui::Stroke::NONE));
}

fn paint_video_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink(1.4_f32.min(rect.width().min(rect.height()) * 0.25));
    let rad = (r.height() * 0.18).clamp(2.5, 5.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 32);
    painter.rect_filled(r, rad, fill);
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);

    // Subtle film-strip sprocket marks on larger icons
    if r.height() >= 18.0 {
        let dot_col = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 140);
        for frac in [0.25, 0.50, 0.75] {
            let y = r.min.y + r.height() * frac;
            painter.circle_filled(egui::pos2(r.min.x + r.width() * 0.13, y), 1.05, dot_col);
            painter.circle_filled(egui::pos2(r.max.x - r.width() * 0.13, y), 1.05, dot_col);
        }
    }

    let c = r.center();
    let s = r.height() * 0.24;
    let pts = vec![
        egui::pos2(c.x - s * 0.58, c.y - s),
        egui::pos2(c.x - s * 0.58, c.y + s),
        egui::pos2(c.x + s * 1.06, c.y),
    ];
    painter.add(egui::Shape::convex_polygon(pts, color, egui::Stroke::NONE));
}

fn paint_audio_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let outer = rect.shrink(1.4_f32.min(rect.width().min(rect.height()) * 0.25));
    let rad = (outer.height() * 0.22).clamp(3.0, 6.0);
    painter.rect_filled(
        outer,
        rad,
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26),
    );
    painter.rect_stroke(
        outer,
        rad,
        egui::Stroke::new(1.3, egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 150)),
        egui::StrokeKind::Inside,
    );

    let r = outer.shrink(outer.width() * 0.14);
    let stroke = egui::Stroke::new((r.height() * 0.11).clamp(1.4, 2.0), color);
    let x1 = r.min.x + r.width() * 0.34;
    let x2 = r.min.x + r.width() * 0.78;
    let top_y1 = r.min.y + r.height() * 0.20;
    let top_y2 = r.min.y + r.height() * 0.08;
    let bot_y1 = r.max.y - r.height() * 0.18;
    let bot_y2 = r.max.y - r.height() * 0.26;
    painter.line_segment([egui::pos2(x1, bot_y1), egui::pos2(x1, top_y1)], stroke);
    painter.line_segment([egui::pos2(x2, bot_y2), egui::pos2(x2, top_y2)], stroke);
    painter.line_segment(
        [egui::pos2(x1, top_y1), egui::pos2(x2, top_y2)],
        egui::Stroke::new((r.height() * 0.16).clamp(1.9, 2.8), color),
    );
    let head_r = (r.width() * 0.16).max(1.8);
    painter.circle_filled(egui::pos2(x1 - head_r * 0.45, bot_y1), head_r, color);
    painter.circle_filled(egui::pos2(x2 - head_r * 0.45, bot_y2), head_r, color);
}

fn paint_code_glyph(painter: &egui::Painter, r: egui::Rect, color: egui::Color32) {
    let stroke = egui::Stroke::new((r.height() * 0.12).clamp(1.45, 2.1), color);
    let cy = r.center().y;
    let h = r.height() * 0.26;
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.min.x + r.width() * 0.34, cy - h),
            egui::pos2(r.min.x + r.width() * 0.08, cy),
            egui::pos2(r.min.x + r.width() * 0.34, cy + h),
        ],
        stroke,
    ));
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.max.x - r.width() * 0.34, cy - h),
            egui::pos2(r.max.x - r.width() * 0.08, cy),
            egui::pos2(r.max.x - r.width() * 0.34, cy + h),
        ],
        stroke,
    ));
    painter.line_segment(
        [
            egui::pos2(r.center().x + r.width() * 0.08, cy - h * 1.12),
            egui::pos2(r.center().x - r.width() * 0.08, cy + h * 1.12),
        ],
        egui::Stroke::new((r.height() * 0.10).clamp(1.3, 1.85), color),
    );
}

fn paint_code_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink2(egui::vec2(rect.width() * 0.12, rect.height() * 0.07));
    paint_document_sheet(painter, r, color, 28);
    let inner = egui::Rect::from_center_size(
        egui::pos2(r.center().x, r.min.y + r.height() * 0.60),
        egui::vec2(r.width() * 0.72, r.height() * 0.50),
    );
    paint_code_glyph(painter, inner, color);
}

fn paint_pdf_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink2(egui::vec2(rect.width() * 0.13, rect.height() * 0.07));
    paint_document_sheet(painter, r, color, 36);
    let band = egui::Rect::from_min_max(
        egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.48),
        egui::pos2(r.max.x - r.width() * 0.08, r.min.y + r.height() * 0.74),
    );
    painter.rect_filled(band, (band.height() * 0.35).max(1.8), color);
}

fn paint_archive_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink(1.4_f32.min(rect.width().min(rect.height()) * 0.25));
    let rad = (r.height() * 0.18).clamp(2.5, 5.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 34);
    let lid_fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 68);
    painter.rect_filled(r, rad, fill);
    // Top package lid strip
    let lid = egui::Rect::from_min_max(r.min, egui::pos2(r.max.x, r.min.y + r.height() * 0.28));
    painter.rect_filled(
        lid,
        egui::CornerRadius {
            nw: rad.round().clamp(1.0, 255.0) as u8,
            ne: rad.round().clamp(1.0, 255.0) as u8,
            sw: 0,
            se: 0,
        },
        lid_fill,
    );
    painter.rect_stroke(r, rad, egui::Stroke::new(1.5, color), egui::StrokeKind::Inside);
    painter.line_segment(
        [egui::pos2(r.min.x, lid.max.y), egui::pos2(r.max.x, lid.max.y)],
        egui::Stroke::new(1.2, color),
    );
    let cx = r.center().x;
    for step in 0..3 {
        let y = lid.max.y + (r.max.y - lid.max.y) * (0.26 + step as f32 * 0.24);
        let offset = if step % 2 == 0 { -1.3 } else { 1.3 };
        painter.line_segment(
            [egui::pos2(cx + offset - 1.3, y), egui::pos2(cx + offset + 1.3, y)],
            egui::Stroke::new(1.5, color),
        );
    }
}

fn paint_exec_icon(painter: &egui::Painter, rect: egui::Rect, color: egui::Color32) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let r = rect.shrink(1.4_f32.min(rect.width().min(rect.height()) * 0.25));
    let rad = (r.height() * 0.18).clamp(2.5, 5.5);
    let fill = egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26);
    painter.rect_filled(r, rad, fill);
    // Subtle app/terminal header bar
    let bar_h = r.height() * 0.24;
    let bar = egui::Rect::from_min_max(r.min, egui::pos2(r.max.x, r.min.y + bar_h));
    painter.rect_filled(
        bar,
        egui::CornerRadius {
            nw: rad.round().clamp(1.0, 255.0) as u8,
            ne: rad.round().clamp(1.0, 255.0) as u8,
            sw: 0,
            se: 0,
        },
        egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 56),
    );
    painter.rect_stroke(r, rad, egui::Stroke::new(1.55, color), egui::StrokeKind::Inside);

    let body_top = bar.max.y;
    let body_h = r.max.y - body_top;
    let cy = body_top + body_h * 0.52;
    let stroke = egui::Stroke::new((r.height() * 0.10).clamp(1.45, 1.9), color);
    painter.add(egui::Shape::line(
        vec![
            egui::pos2(r.min.x + r.width() * 0.22, cy - body_h * 0.24),
            egui::pos2(r.min.x + r.width() * 0.44, cy),
            egui::pos2(r.min.x + r.width() * 0.22, cy + body_h * 0.24),
        ],
        stroke,
    ));
    painter.line_segment(
        [
            egui::pos2(r.min.x + r.width() * 0.52, cy + body_h * 0.22),
            egui::pos2(r.max.x - r.width() * 0.20, cy + body_h * 0.22),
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

/// Snaps an orthogonal coordinate to the nearest half-pixel (or integer pixel for >=1.8px strokes)
/// so horizontal/vertical stems render crisply without subpixel blur on 1x and HiDPI screens.
fn snap_coord(v: f32, stroke_w: f32) -> f32 {
    if stroke_w >= 1.75 {
        v.round()
    } else {
        v.floor() + 0.5
    }
}

/// Paint a crisp Material-style rounded monochrome UI icon for toolbars & sidebar,
/// with pixel-aligned orthogonal strokes and balanced optical weight across themes.
pub fn paint_ui_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: UiIcon,
    color: egui::Color32,
) {
    if rect.width() < 4.0 || rect.height() < 4.0 {
        return;
    }
    let raw_r = rect.shrink((rect.width().min(rect.height()) * 0.125).clamp(0.5, 2.2));
    let r = if raw_r.width() >= 6.0 && raw_r.height() >= 6.0 {
        let min_x = raw_r.min.x.round();
        let min_y = raw_r.min.y.round();
        let max_x = raw_r.max.x.round().max(min_x + 4.0);
        let max_y = raw_r.max.y.round().max(min_y + 4.0);
        egui::Rect::from_min_max(egui::pos2(min_x, min_y), egui::pos2(max_x, max_y))
    } else {
        raw_r
    };
    let dim = r.width().min(r.height());
    let stroke_w = (dim * 0.145).clamp(1.45, 1.85);
    let thin_w = (stroke_w * 0.80).clamp(1.2, 1.45);
    let stroke = egui::Stroke::new(stroke_w, color);
    let thin_stroke = egui::Stroke::new(thin_w, color);
    let c = r.center();
    let cx = snap_coord(c.x, stroke_w);
    let cy = snap_coord(c.y, stroke_w);
    let rad_box = (r.height() * 0.18).clamp(2.0, 4.0);

    match icon {
        UiIcon::Back => {
            painter.line_segment([egui::pos2(r.max.x, cy), egui::pos2(r.min.x, cy)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.42, r.min.y + r.height() * 0.18),
                    egui::pos2(r.min.x, cy),
                    egui::pos2(r.min.x + r.width() * 0.42, r.max.y - r.height() * 0.18),
                ],
                stroke,
            ));
        }
        UiIcon::Forward => {
            painter.line_segment([egui::pos2(r.min.x, cy), egui::pos2(r.max.x, cy)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - r.width() * 0.42, r.min.y + r.height() * 0.18),
                    egui::pos2(r.max.x, cy),
                    egui::pos2(r.max.x - r.width() * 0.42, r.max.y - r.height() * 0.18),
                ],
                stroke,
            ));
        }
        UiIcon::Up => {
            painter.line_segment([egui::pos2(cx, r.max.y), egui::pos2(cx, r.min.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.18, r.min.y + r.height() * 0.42),
                    egui::pos2(cx, r.min.y),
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
            let arrow = (rad * 0.72).max(1.2);
            painter.line_segment([tip, tip + egui::vec2(-arrow, -arrow * 0.28)], stroke);
            painter.line_segment([tip, tip + egui::vec2(-arrow * 0.14, -arrow * 1.06)], stroke);
        }
        UiIcon::Sidebar => {
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            let split_x = snap_coord(r.min.x + r.width() * 0.36, stroke_w);
            painter.line_segment(
                [egui::pos2(split_x, r.min.y), egui::pos2(split_x, r.max.y)],
                stroke,
            );
        }
        UiIcon::Split => {
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment([egui::pos2(cx, r.min.y), egui::pos2(cx, r.max.y)], stroke);
        }
        UiIcon::List => {
            for frac in [0.22, 0.50, 0.78] {
                let y = snap_coord(r.min.y + r.height() * frac, stroke_w);
                painter.line_segment([egui::pos2(r.min.x, y), egui::pos2(r.max.x, y)], stroke);
            }
        }
        UiIcon::Grid => {
            let half_w = (r.width() * 0.42).round().max(2.0);
            let half_h = (r.height() * 0.42).round().max(2.0);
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
                    let y = snap_coord(r.min.y + r.height() * frac, stroke_w);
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
        UiIcon::Smartphone => {
            // Modern Material 3 rounded smartphone silhouette with screen + speaker + gesture pill
            let body = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.22, r.min.y + r.height() * 0.06),
                egui::pos2(r.max.x - r.width() * 0.22, r.max.y - r.height() * 0.06),
            );
            let screen = egui::Rect::from_min_max(
                egui::pos2(body.min.x + body.width() * 0.14, body.min.y + body.height() * 0.18),
                egui::pos2(body.max.x - body.width() * 0.14, body.max.y - body.height() * 0.18),
            );
            let body_rad = (body.width() * 0.24).clamp(2.0, 4.0);
            painter.rect_filled(
                body,
                body_rad,
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26),
            );
            painter.rect_filled(
                screen,
                1.5,
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 52),
            );
            painter.rect_stroke(body, body_rad, stroke, egui::StrokeKind::Inside);
            // Top speaker line
            let sp_y = body.min.y + body.height() * 0.10;
            painter.line_segment(
                [
                    egui::pos2(body.center().x - body.width() * 0.16, sp_y),
                    egui::pos2(body.center().x + body.width() * 0.16, sp_y),
                ],
                thin_stroke,
            );
            // Bottom home gesture pill
            let home_y = body.max.y - body.height() * 0.09;
            painter.line_segment(
                [
                    egui::pos2(body.center().x - body.width() * 0.20, home_y),
                    egui::pos2(body.center().x + body.width() * 0.20, home_y),
                ],
                thin_stroke,
            );
        }
        UiIcon::Drive => {
            // Modern Material 3 SSD / hard drive chassis with angled top deck + front bezel + LED
            let deck = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.06, r.min.y + r.height() * 0.12),
                egui::pos2(r.max.x - r.width() * 0.06, r.max.y - r.height() * 0.10),
            );
            let bezel_y = deck.min.y + deck.height() * 0.56;
            let bezel = egui::Rect::from_min_max(
                egui::pos2(deck.min.x, bezel_y),
                deck.max,
            );
            painter.rect_filled(
                deck,
                rad_box,
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 24),
            );
            painter.rect_filled(
                bezel,
                egui::CornerRadius {
                    nw: 0,
                    ne: 0,
                    sw: rad_box.round().clamp(1.0, 255.0) as u8,
                    se: rad_box.round().clamp(1.0, 255.0) as u8,
                },
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 44),
            );
            painter.rect_stroke(deck, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(deck.min.x, bezel_y), egui::pos2(deck.max.x, bezel_y)],
                thin_stroke,
            );
            // Drive bay slot line on left + status LED on right
            let led_y = bezel.center().y;
            painter.line_segment(
                [
                    egui::pos2(deck.min.x + deck.width() * 0.18, led_y),
                    egui::pos2(deck.min.x + deck.width() * 0.48, led_y),
                ],
                thin_stroke,
            );
            painter.circle_filled(
                egui::pos2(deck.max.x - deck.width() * 0.20, led_y),
                (deck.height() * 0.11).clamp(1.3, 2.2),
                color,
            );
        }
        UiIcon::Usb => {
            // Modern Material 3 USB flash drive: top connector plug + rounded body
            let plug = egui::Rect::from_min_max(
                egui::pos2(c.x - r.width() * 0.22, r.min.y),
                egui::pos2(c.x + r.width() * 0.22, r.min.y + r.height() * 0.32),
            );
            let body = egui::Rect::from_min_max(
                egui::pos2(c.x - r.width() * 0.32, plug.max.y),
                egui::pos2(c.x + r.width() * 0.32, r.max.y),
            );
            painter.rect_stroke(plug, 1.5, stroke, egui::StrokeKind::Inside);
            painter.rect_filled(
                body,
                rad_box,
                egui::Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 30),
            );
            painter.rect_stroke(body, rad_box, stroke, egui::StrokeKind::Inside);
            // Two subtle connector pin dots
            let py = plug.center().y;
            painter.circle_filled(egui::pos2(c.x - plug.width() * 0.20, py), 0.9, color);
            painter.circle_filled(egui::pos2(c.x + plug.width() * 0.20, py), 0.9, color);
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
            // Crisp optically centered downward Material chevron
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.16, c.y - r.height() * 0.16),
                    egui::pos2(cx, c.y + r.height() * 0.18),
                    egui::pos2(r.max.x - r.width() * 0.16, c.y - r.height() * 0.16),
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
        UiIcon::Properties | UiIcon::Info => {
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
        UiIcon::OpenFile => {
            // Clean Material "open / enter" icon: right-side frame + crisp arrow entering right
            let frame_x = r.min.x + r.width() * 0.42;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(frame_x, r.min.y + r.height() * 0.08),
                    egui::pos2(r.max.x - r.width() * 0.04, r.min.y + r.height() * 0.08),
                    egui::pos2(r.max.x - r.width() * 0.04, r.max.y - r.height() * 0.08),
                    egui::pos2(frame_x, r.max.y - r.height() * 0.08),
                ],
                stroke,
            ));
            let tip_x = r.min.x + r.width() * 0.72;
            painter.line_segment([egui::pos2(r.min.x, c.y), egui::pos2(tip_x, c.y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(tip_x - r.width() * 0.24, c.y - r.height() * 0.24),
                    egui::pos2(tip_x, c.y),
                    egui::pos2(tip_x - r.width() * 0.24, c.y + r.height() * 0.24),
                ],
                stroke,
            ));
        }
        UiIcon::Link => {
            // Crisp diagonal chain link icon for Create Symlink / Paste as Symlink
            let seg = r.width().min(r.height()) * 0.22;
            let top_right = egui::pos2(c.x + seg * 0.85, c.y - seg * 0.85);
            let bot_left = egui::pos2(c.x - seg * 0.85, c.y + seg * 0.85);
            // Upper-right link arc
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - seg * 0.10, c.y - seg * 1.15),
                    egui::pos2(top_right.x, r.min.y + r.height() * 0.08),
                    egui::pos2(r.max.x - r.width() * 0.08, top_right.y),
                    egui::pos2(c.x + seg * 1.15, c.y + seg * 0.10),
                ],
                stroke,
            ));
            // Lower-left link arc
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x + seg * 0.10, c.y + seg * 1.15),
                    egui::pos2(bot_left.x, r.max.y - r.height() * 0.08),
                    egui::pos2(r.min.x + r.width() * 0.08, bot_left.y),
                    egui::pos2(c.x - seg * 1.15, c.y - seg * 0.10),
                ],
                stroke,
            ));
            // Center interlocking bridge bar
            painter.line_segment(
                [
                    egui::pos2(c.x - seg * 0.62, c.y + seg * 0.62),
                    egui::pos2(c.x + seg * 0.62, c.y - seg * 0.62),
                ],
                stroke,
            );
        }
        UiIcon::Shield => {
            // Material security/permissions shield with centered keyhole dot & stem
            let pts = vec![
                egui::pos2(c.x, r.min.y),
                egui::pos2(r.max.x - r.width() * 0.08, r.min.y + r.height() * 0.16),
                egui::pos2(r.max.x - r.width() * 0.12, c.y + r.height() * 0.10),
                egui::pos2(c.x, r.max.y),
                egui::pos2(r.min.x + r.width() * 0.12, c.y + r.height() * 0.10),
                egui::pos2(r.min.x + r.width() * 0.08, r.min.y + r.height() * 0.16),
                egui::pos2(c.x, r.min.y),
            ];
            painter.add(egui::Shape::line(pts, stroke));
            let key_c = egui::pos2(c.x, c.y - r.height() * 0.04);
            painter.circle_filled(key_c, (r.width() * 0.11).max(1.5), color);
            painter.line_segment(
                [key_c, egui::pos2(c.x, c.y + r.height() * 0.22)],
                stroke,
            );
        }
        UiIcon::SelectAll => {
            // Material select_all: 4 crisp corner brackets + filled inner square
            let arm = r.width().min(r.height()) * 0.24;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, r.min.y + arm),
                    r.left_top(),
                    egui::pos2(r.min.x + arm, r.min.y),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - arm, r.min.y),
                    r.right_top(),
                    egui::pos2(r.max.x, r.min.y + arm),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, r.max.y - arm),
                    r.left_bottom(),
                    egui::pos2(r.min.x + arm, r.max.y),
                ],
                stroke,
            ));
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - arm, r.max.y),
                    r.right_bottom(),
                    egui::pos2(r.max.x, r.max.y - arm),
                ],
                stroke,
            ));
            let inner = egui::Rect::from_center_size(c, egui::vec2(r.width() * 0.42, r.height() * 0.42));
            painter.rect_filled(inner, 1.5, color);
        }
        UiIcon::NewTab => {
            // Rounded browser/folder tab silhouette with centered '+'
            let tab_r = egui::Rect::from_min_max(
                egui::pos2(r.min.x, r.min.y + r.height() * 0.14),
                egui::pos2(r.max.x, r.max.y - r.height() * 0.06),
            );
            painter.rect_stroke(tab_r, rad_box, stroke, egui::StrokeKind::Inside);
            // Subtle bottom baseline flush with tab feet
            painter.line_segment(
                [egui::pos2(r.min.x, tab_r.max.y), egui::pos2(r.max.x, tab_r.max.y)],
                stroke,
            );
            let pc = tab_r.center();
            let arm = (tab_r.width().min(tab_r.height()) * 0.24).max(2.0);
            painter.line_segment(
                [egui::pos2(pc.x - arm, pc.y), egui::pos2(pc.x + arm, pc.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(pc.x, pc.y - arm), egui::pos2(pc.x, pc.y + arm)],
                thin_stroke,
            );
        }
        UiIcon::Duplicate => {
            // Two overlapping rounded sheets with a crisp '+' inside the front sheet
            let front = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.26, r.min.y + r.height() * 0.26),
                r.max,
            );
            painter.rect_stroke(front, 2.0, stroke, egui::StrokeKind::Inside);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y + r.height() * 0.20),
                    egui::pos2(r.min.x + r.width() * 0.72, r.min.y),
                    r.left_top(),
                    egui::pos2(r.min.x, r.min.y + r.height() * 0.72),
                    egui::pos2(r.min.x + r.width() * 0.20, r.min.y + r.height() * 0.72),
                ],
                stroke,
            ));
            let fc = front.center();
            let arm = (front.width().min(front.height()) * 0.24).max(1.8);
            painter.line_segment(
                [egui::pos2(fc.x - arm, fc.y), egui::pos2(fc.x + arm, fc.y)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(fc.x, fc.y - arm), egui::pos2(fc.x, fc.y + arm)],
                thin_stroke,
            );
        }
        UiIcon::InvertSelection => {
            // Rounded square with filled upper-left diagonal half (classic contrast/invert glyph)
            let sq = r.shrink(0.5);
            painter.rect_stroke(sq, rad_box, stroke, egui::StrokeKind::Inside);
            let tri = vec![
                egui::pos2(sq.min.x + 1.0, sq.min.y + 1.0),
                egui::pos2(sq.max.x - 1.0, sq.min.y + 1.0),
                egui::pos2(sq.min.x + 1.0, sq.max.y - 1.0),
            ];
            painter.add(egui::Shape::convex_polygon(tri, color, egui::Stroke::NONE));
        }
        UiIcon::Filter => {
            // Crisp Material funnel tapering to a centered spout
            let top_y = r.min.y + r.height() * 0.08;
            let mid_y = r.min.y + r.height() * 0.50;
            let spout_half = (r.width() * 0.13).max(1.4);
            let pts = vec![
                egui::pos2(r.min.x, top_y),
                egui::pos2(r.max.x, top_y),
                egui::pos2(c.x + spout_half, mid_y),
                egui::pos2(c.x + spout_half, r.max.y - r.height() * 0.06),
                egui::pos2(c.x - spout_half, r.max.y - r.height() * 0.16),
                egui::pos2(c.x - spout_half, mid_y),
                egui::pos2(r.min.x, top_y),
            ];
            painter.add(egui::Shape::line(pts, stroke));
        }
        UiIcon::Hidden => {
            // Clean vector eye-with-slash (EyeOff / visibility_off) for Hidden Files toggles
            let w = r.width();
            let h = r.height() * 0.34;
            // Upper-left stub before slash
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, c.y),
                    egui::pos2(r.min.x + w * 0.16, c.y - h * 0.58),
                ],
                stroke,
            ));
            // Upper-right almond arc after slash
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + w * 0.36, c.y - h * 0.94),
                    egui::pos2(c.x, c.y - h),
                    egui::pos2(r.max.x - w * 0.24, c.y - h * 0.85),
                    egui::pos2(r.max.x, c.y),
                ],
                stroke,
            ));
            // Lower-left almond arc before slash
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x, c.y),
                    egui::pos2(r.min.x + w * 0.24, c.y + h * 0.85),
                    egui::pos2(c.x, c.y + h),
                    egui::pos2(r.max.x - w * 0.36, c.y + h * 0.94),
                ],
                stroke,
            ));
            // Lower-right stub after slash
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - w * 0.16, c.y + h * 0.58),
                    egui::pos2(r.max.x, c.y),
                ],
                stroke,
            ));
            // Subtle iris ring in the center
            painter.circle_stroke(c, (r.height() * 0.15).max(1.5), thin_stroke);
            // Crisp top-left to bottom-right diagonal slash
            painter.line_segment(
                [
                    egui::pos2(r.min.x + w * 0.10, r.min.y + r.height() * 0.10),
                    egui::pos2(r.max.x - w * 0.10, r.max.y - r.height() * 0.10),
                ],
                stroke,
            );
        }
        UiIcon::Lock => {
            // Rounded padlock body with semicircular shackle arch and keyhole dot
            let body = egui::Rect::from_min_max(
                egui::pos2(r.min.x + r.width() * 0.12, c.y - r.height() * 0.04),
                egui::pos2(r.max.x - r.width() * 0.12, r.max.y),
            );
            painter.rect_stroke(body, rad_box, stroke, egui::StrokeKind::Inside);
            let shackle_r = (r.width() * 0.24).max(2.2);
            let arch_cy = r.min.y + shackle_r + 0.5;
            let mut shackle = Vec::with_capacity(11);
            shackle.push(egui::pos2(c.x - shackle_r, body.min.y));
            for i in 0..=8 {
                let angle = std::f32::consts::PI + (i as f32 / 8.0) * std::f32::consts::PI;
                shackle.push(egui::pos2(
                    c.x + shackle_r * angle.cos(),
                    arch_cy + shackle_r * angle.sin(),
                ));
            }
            shackle.push(egui::pos2(c.x + shackle_r, body.min.y));
            painter.add(egui::Shape::line(shackle, stroke));
            painter.circle_filled(body.center(), (r.width() * 0.09).max(1.2), color);
        }
        UiIcon::Star | UiIcon::StarFilled => {
            // Symmetric 5-point star (outline for Star, solid triangles for StarFilled)
            let outer_r = r.width().min(r.height()) * 0.49;
            let inner_r = outer_r * 0.42;
            let mut pts = Vec::with_capacity(11);
            for i in 0..10 {
                let angle = -std::f32::consts::FRAC_PI_2
                    + (i as f32) * (std::f32::consts::TAU / 10.0);
                let rad = if i % 2 == 0 { outer_r } else { inner_r };
                pts.push(egui::pos2(c.x + rad * angle.cos(), c.y + rad * angle.sin()));
            }
            if matches!(icon, UiIcon::StarFilled) {
                for i in 0..10 {
                    let a = pts[i];
                    let b = pts[(i + 1) % 10];
                    painter.add(egui::Shape::convex_polygon(
                        vec![c, a, b],
                        color,
                        egui::Stroke::NONE,
                    ));
                }
            } else {
                pts.push(pts[0]);
                painter.add(egui::Shape::line(pts, stroke));
            }
        }
        UiIcon::DeleteForever => {
            // Trash bin with bold '×' inside to distinguish permanent delete from Trash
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
            let bc = bin.center();
            let arm = (bin.width().min(bin.height()) * 0.26).max(1.8);
            painter.line_segment(
                [egui::pos2(bc.x - arm, bc.y - arm), egui::pos2(bc.x + arm, bc.y + arm)],
                thin_stroke,
            );
            painter.line_segment(
                [egui::pos2(bc.x + arm, bc.y - arm), egui::pos2(bc.x - arm, bc.y + arm)],
                thin_stroke,
            );
        }
        UiIcon::Edit => {
            // Clean diagonal edit pencil without underline (replaces raw Unicode '✎')
            let tip = egui::pos2(r.min.x + r.width() * 0.08, r.max.y - r.height() * 0.08);
            let shaft_bl = egui::pos2(r.min.x + r.width() * 0.18, r.max.y - r.height() * 0.34);
            let shaft_br = egui::pos2(r.min.x + r.width() * 0.34, r.max.y - r.height() * 0.18);
            let top_l = egui::pos2(r.max.x - r.width() * 0.24, r.min.y + r.height() * 0.06);
            let top_r = egui::pos2(r.max.x - r.width() * 0.06, r.min.y + r.height() * 0.24);
            painter.add(egui::Shape::line(
                vec![tip, shaft_bl, top_l, top_r, shaft_br, tip],
                stroke,
            ));
            painter.line_segment([shaft_bl, shaft_br], thin_stroke);
        }
        UiIcon::SwapPanes => {
            // Dual opposite horizontal arrows (replaces raw Unicode '⇄')
            let top_y = c.y - r.height() * 0.22;
            let bot_y = c.y + r.height() * 0.22;
            let head = (r.height() * 0.19).max(2.0);
            // Upper right-pointing arrow
            painter.line_segment([egui::pos2(r.min.x, top_y), egui::pos2(r.max.x, top_y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.max.x - head, top_y - head),
                    egui::pos2(r.max.x, top_y),
                    egui::pos2(r.max.x - head, top_y + head),
                ],
                stroke,
            ));
            // Lower left-pointing arrow
            painter.line_segment([egui::pos2(r.max.x, bot_y), egui::pos2(r.min.x, bot_y)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + head, bot_y - head),
                    egui::pos2(r.min.x, bot_y),
                    egui::pos2(r.min.x + head, bot_y + head),
                ],
                stroke,
            ));
        }
        UiIcon::ChevronLeft => {
            // Crisp optically centered leftward Material chevron (replaces raw '◀')
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x + r.width() * 0.16, r.min.y + r.height() * 0.14),
                    egui::pos2(c.x - r.width() * 0.18, cy),
                    egui::pos2(c.x + r.width() * 0.16, r.max.y - r.height() * 0.14),
                ],
                stroke,
            ));
        }
        UiIcon::ChevronRight => {
            // Crisp optically centered rightward Material chevron (replaces raw '▶' and '›')
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - r.width() * 0.16, r.min.y + r.height() * 0.14),
                    egui::pos2(c.x + r.width() * 0.18, cy),
                    egui::pos2(c.x - r.width() * 0.16, r.max.y - r.height() * 0.14),
                ],
                stroke,
            ));
        }
        UiIcon::CheckCircle => {
            // Circle outline with crisp centered checkmark (Selection Mode / active check)
            let rad = r.width().min(r.height()) * 0.46;
            painter.circle_stroke(c, rad, stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - rad * 0.46, c.y + rad * 0.02),
                    egui::pos2(c.x - rad * 0.12, c.y + rad * 0.36),
                    egui::pos2(c.x + rad * 0.48, c.y - rad * 0.32),
                ],
                stroke,
            ));
        }
        UiIcon::Plus => {
            // Crisp pixel-aligned centered vector '+' (replaces raw '+' text glyph)
            let arm = (r.width().min(r.height()) * 0.38).max(2.5);
            painter.line_segment(
                [egui::pos2(cx - arm, cy), egui::pos2(cx + arm, cy)],
                stroke,
            );
            painter.line_segment(
                [egui::pos2(cx, cy - arm), egui::pos2(cx, cy + arm)],
                stroke,
            );
        }
        UiIcon::Minus => {
            // Crisp pixel-aligned centered vector '−' (replaces raw Unicode '−' text glyph)
            let arm = (r.width().min(r.height()) * 0.38).max(2.5);
            painter.line_segment(
                [egui::pos2(cx - arm, cy), egui::pos2(cx + arm, cy)],
                stroke,
            );
        }
        UiIcon::FolderTree => {
            // Hierarchical tree: pixel-aligned trunk + 3 indented branches with folder squares
            let trunk_x = snap_coord(r.min.x + r.width() * 0.20, thin_w);
            let y0 = snap_coord(r.min.y + r.height() * 0.18, thin_w);
            let y1 = snap_coord(r.min.y + r.height() * 0.50, thin_w);
            let y2 = snap_coord(r.min.y + r.height() * 0.82, thin_w);
            painter.line_segment([egui::pos2(trunk_x, y0), egui::pos2(trunk_x, y2)], thin_stroke);
            for (y, x_end) in [
                (y0, r.min.x + r.width() * 0.36),
                (y1, r.min.x + r.width() * 0.44),
                (y2, r.min.x + r.width() * 0.44),
            ] {
                painter.line_segment([egui::pos2(trunk_x, y), egui::pos2(x_end, y)], thin_stroke);
                let box_r = egui::Rect::from_min_max(
                    egui::pos2(x_end + 1.2, y - r.height() * 0.11),
                    egui::pos2(r.max.x - 0.5, y + r.height() * 0.11),
                );
                painter.rect_stroke(box_r, 1.5, stroke, egui::StrokeKind::Inside);
            }
        }
        UiIcon::StarOutline => {
            // 5-point hollow star outline for interactive rating controls
            let outer_r = r.width().min(r.height()) * 0.46;
            let inner_r = outer_r * 0.42;
            let mut pts = Vec::with_capacity(11);
            for idx in 0..=10 {
                let angle = -std::f32::consts::FRAC_PI_2 + (idx as f32) * std::f32::consts::PI / 5.0;
                let rad = if idx % 2 == 0 { outer_r } else { inner_r };
                pts.push(egui::pos2(c.x + rad * angle.cos(), c.y + rad * angle.sin()));
            }
            painter.add(egui::Shape::line(pts, stroke));
        }
        UiIcon::Palette => {
            // Painter's palette outline with 4 balanced color dots
            let rad = r.width().min(r.height()) * 0.45;
            painter.circle_stroke(c, rad, stroke);
            let dot_r = (rad * 0.18).max(1.2);
            for (dx, dy) in [(-0.38, -0.24), (0.0, -0.44), (0.38, -0.22), (0.30, 0.26)] {
                painter.circle_filled(
                    egui::pos2(c.x + rad * dx, c.y + rad * dy),
                    dot_r,
                    color,
                );
            }
        }
        UiIcon::FilterType => {
            // Funnel icon with crisp type badge dot in bottom-right (visually distinct from Filter)
            let top_y = r.min.y + r.height() * 0.12;
            let mid_y = r.min.y + r.height() * 0.50;
            let bot_y = r.max.y - r.height() * 0.10;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.08, top_y),
                    egui::pos2(r.max.x - r.width() * 0.08, top_y),
                    egui::pos2(c.x + r.width() * 0.12, mid_y),
                    egui::pos2(c.x + r.width() * 0.12, bot_y),
                    egui::pos2(c.x - r.width() * 0.12, bot_y - r.height() * 0.10),
                    egui::pos2(c.x - r.width() * 0.12, mid_y),
                    egui::pos2(r.min.x + r.width() * 0.08, top_y),
                ],
                stroke,
            ));
            painter.circle_filled(
                egui::pos2(r.max.x - r.width() * 0.16, r.max.y - r.height() * 0.18),
                (r.width() * 0.12).max(1.5),
                color,
            );
        }
        UiIcon::SplitSync => {
            // Two panes with bidirectional sync arrows across pixel-aligned center divider
            painter.rect_stroke(r, rad_box, stroke, egui::StrokeKind::Inside);
            painter.line_segment(
                [egui::pos2(cx, r.min.y + 1.0), egui::pos2(cx, r.max.y - 1.0)],
                stroke,
            );
            let y_top = snap_coord(c.y - r.height() * 0.14, thin_w);
            let y_bot = snap_coord(c.y + r.height() * 0.14, thin_w);
            let x_l = r.min.x + r.width() * 0.22;
            let x_r = r.max.x - r.width() * 0.22;
            painter.line_segment([egui::pos2(x_l, y_top), egui::pos2(x_r, y_top)], thin_stroke);
            painter.line_segment([egui::pos2(x_r, y_bot), egui::pos2(x_l, y_bot)], thin_stroke);
        }
        UiIcon::Extract => {
            // Archive tray with upward extraction arrow
            let tray_top = r.min.y + r.height() * 0.56;
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(r.min.x + r.width() * 0.12, tray_top),
                    egui::pos2(r.min.x + r.width() * 0.12, r.max.y - r.height() * 0.10),
                    egui::pos2(r.max.x - r.width() * 0.12, r.max.y - r.height() * 0.10),
                    egui::pos2(r.max.x - r.width() * 0.12, tray_top),
                ],
                stroke,
            ));
            let arrow_top = r.min.y + r.height() * 0.12;
            let arrow_bot = r.min.y + r.height() * 0.68;
            painter.line_segment([egui::pos2(c.x, arrow_bot), egui::pos2(c.x, arrow_top)], stroke);
            painter.add(egui::Shape::line(
                vec![
                    egui::pos2(c.x - r.width() * 0.24, arrow_top + r.height() * 0.22),
                    egui::pos2(c.x, arrow_top),
                    egui::pos2(c.x + r.width() * 0.24, arrow_top + r.height() * 0.22),
                ],
                stroke,
            ));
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
    use std::path::PathBuf;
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
            UiIcon::Smartphone,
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
            UiIcon::OpenFile,
            UiIcon::Link,
            UiIcon::Info,
            UiIcon::Shield,
            UiIcon::SelectAll,
            UiIcon::NewTab,
            UiIcon::Duplicate,
            UiIcon::InvertSelection,
            UiIcon::Filter,
            UiIcon::Hidden,
            UiIcon::Lock,
            UiIcon::Star,
            UiIcon::StarFilled,
            UiIcon::DeleteForever,
            UiIcon::Edit,
            UiIcon::SwapPanes,
            UiIcon::ChevronLeft,
            UiIcon::ChevronRight,
            UiIcon::CheckCircle,
            UiIcon::Plus,
            UiIcon::Minus,
            UiIcon::FolderTree,
            UiIcon::StarOutline,
            UiIcon::Palette,
            UiIcon::FilterType,
            UiIcon::SplitSync,
            UiIcon::Extract,
        ];
        assert_eq!(icons.len(), 84);
        for i in 0..icons.len() {
            for j in (i + 1)..icons.len() {
                assert_ne!(icons[i], icons[j]);
            }
        }
        // Paint every UiIcon variant at 14px, 16px, and 18px across all 4 themes to verify
        // crisp rendering with zero panics and valid non-empty paint output.
        let ctx = egui::Context::default();
        for tid in [
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            let pal = theme::palette(tid);
            for side in [14.0_f32, 16.0, 18.0] {
                let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(side, side));
                    for &ic in &icons {
                        paint_ui_icon(ui.painter(), rect, ic, pal.text_primary);
                    }
                });
                assert!(
                    !out.shapes.is_empty(),
                    "painting all UiIcons at {side}px on {tid:?} must emit shapes"
                );
                out.textures_delta.clear();
            }
        }
    }

    #[test]
    fn folder_emblem_recognition_and_painting_smoke() {
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Desktop")), Some(FolderEmblem::Desktop));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Documents")), Some(FolderEmblem::Documents));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Downloads")), Some(FolderEmblem::Downloads));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Pictures")), Some(FolderEmblem::Pictures));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Music")), Some(FolderEmblem::Music));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Videos")), Some(FolderEmblem::Videos));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/Projects")), Some(FolderEmblem::Code));
        assert_eq!(folder_emblem_for_path(Path::new("/repo/.git")), Some(FolderEmblem::Git));
        assert_eq!(folder_emblem_for_path(Path::new("/home/u/RandomFolder")), None);

        // Smoke-render all new icons and folder/file painters without panicking.
        let ctx = egui::Context::default();
        let pal = theme::palette(ThemeId::Obsidian);
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(64.0, 64.0));
            for name in ["Desktop", "Documents", "Downloads", "Pictures", "Music", "Videos", "Projects", ".git", "Plain"] {
                paint_folder_icon(ui.painter(), rect, Path::new(name), pal.folder_color);
                paint_grid_vector_icon(ui.painter(), rect, Path::new(name), true, false, 0o755, &pal);
            }
            for sample in ["a.rs", "b.png", "c.mp4", "d.mp3", "e.pdf", "f.zip", "g.md", "bin_app"] {
                let mode = if sample == "bin_app" { 0o755 } else { 0o644 };
                paint_entry_icon(ui.painter(), rect, Path::new(sample), false, true, mode, &pal);
                paint_grid_vector_icon(ui.painter(), rect, Path::new(sample), false, false, mode, &pal);
                // Tiny card must not panic or produce negative pill widths
                let tiny = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(10.0, 10.0));
                paint_grid_vector_icon(ui.painter(), tiny, Path::new(sample), false, false, mode, &pal);
            }
            paint_folder_icon_colored(
                ui.painter(),
                rect,
                egui::Color32::from_rgb(176, 132, 248),
                egui::Color32::from_rgb(124, 86, 192),
            );
            paint_folder_icon_with_color(
                ui.painter(),
                rect,
                Path::new("/home/u/Projects"),
                egui::Color32::from_rgb(88, 204, 134),
                egui::Color32::from_rgb(54, 148, 92),
            );
            for ic in [
                UiIcon::OpenFile,
                UiIcon::Link,
                UiIcon::Info,
                UiIcon::Shield,
                UiIcon::SelectAll,
                UiIcon::Drive,
                UiIcon::Usb,
                UiIcon::Smartphone,
                UiIcon::Hidden,
            ] {
                paint_ui_icon(ui.painter(), rect, ic, pal.accent);
            }
        });
        out.textures_delta.clear();
    }

    #[test]
    fn hidden_icon_emits_distinct_eye_off_geometry_from_filter_and_quicklook() {
        let ctx = egui::Context::default();
        let pal = theme::palette(ThemeId::Daylight);
        let rect = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(16.0, 16.0));

        let render_shape_count = |icon: UiIcon| -> usize {
            let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
                paint_ui_icon(ui.painter(), rect, icon, pal.text_primary);
            });
            let count = out.shapes.len();
            out.textures_delta.clear();
            count
        };

        let hidden_shapes = render_shape_count(UiIcon::Hidden);
        let filter_shapes = render_shape_count(UiIcon::Filter);
        let ql_shapes = render_shape_count(UiIcon::QuickLook);
        assert!(hidden_shapes > filter_shapes, "UiIcon::Hidden must paint eye-off arcs + slash, not funnel");
        assert!(hidden_shapes > ql_shapes, "UiIcon::Hidden must include distinct slash & split arcs vs QuickLook");
    }

    #[test]
    fn windows_executables_clip_intersect_and_tiny_rect_guards() {
        for ext in ["exe", "msi", "bat", "cmd", "ps1", "com", "EXE", "PS1"] {
            let path = PathBuf::from(format!("tool.{ext}"));
            let (cat, _, tag) = classify_file(&path, false, 0o644, false);
            assert_eq!(cat, FileCategory::Executable, "expected Executable for {ext}");
            assert_eq!(tag, "BIN");
        }

        // Verify paint_grid_vector_icon intersects with parent clip rect rather than replacing it.
        let ctx = egui::Context::default();
        let pal = theme::palette(ThemeId::Obsidian);
        let parent_clip = egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(30.0, 30.0));
        let card_area = egui::Rect::from_min_size(egui::pos2(20.0, 20.0), egui::vec2(64.0, 64.0));
        let mut out = ctx.run_ui(egui::RawInput::default(), |ui| {
            let clipped = ui.painter().with_clip_rect(parent_clip);
            paint_grid_vector_icon(
                &clipped,
                card_area,
                Path::new("notes.txt"),
                false,
                false,
                0o644,
                &pal,
            );
        });
        assert!(
            out.shapes.iter().all(|s| {
                s.clip_rect.max.x <= parent_clip.max.x + 0.01
                    && s.clip_rect.max.y <= parent_clip.max.y + 0.01
            }),
            "grid vector icon must never expand beyond parent clip_rect"
        );
        out.textures_delta.clear();

        // Tiny rects (< 4.0) must return cleanly without negative shrink or NaN/self-intersecting fold.
        for side in [0.0_f32, 1.0, 2.5, 3.9, 4.0, 6.0] {
            let tiny = egui::Rect::from_min_size(egui::pos2(0.0, 0.0), egui::vec2(side, side));
            let mut tiny_out = ctx.run_ui(egui::RawInput::default(), |ui| {
                for name in ["dir", "doc.txt", "code.rs", "app.exe", "img.png", "vid.mp4", "aud.mp3", "arc.zip", "a.pdf"] {
                    let is_dir = name == "dir";
                    paint_entry_icon(ui.painter(), tiny, Path::new(name), is_dir, false, 0o644, &pal);
                    paint_grid_vector_icon(ui.painter(), tiny, Path::new(name), is_dir, false, 0o644, &pal);
                }
                paint_ui_icon(ui.painter(), tiny, UiIcon::Refresh, pal.text_primary);
            });
            for clipped in &tiny_out.shapes {
                assert!(clipped.clip_rect.is_finite());
            }
            tiny_out.textures_delta.clear();
        }
    }
}
