use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Instant, SystemTime};

use eframe::egui;

use crate::archives::{self, ArchiveEntry, ArchiveFormat};
use crate::bulk_rename::{self, BulkRenameConfig, CaseTransform, NumberingMode};
use crate::content_search::ContentMatch;
use crate::custom_actions::{self, CustomAction};
use crate::dir_loader::{
    self, DirLoadRequest, DirLoaderWorker, SearchMode as LoaderSearchMode, SearchOutput,
    SearchWorker,
};
use crate::drives::{DriveEntry, DriveEvent, DriveWorker};
use crate::fs_ops::{
    self, DiskSpace, FileEntry, FmPrefs, FolderSizeWorker, FolderStats, SortColumn, SortOptions,
    SortOrder, format_modified, format_permissions, format_size,
};
use crate::git_status::{GitDirStatus, GitFileState, GitWorker};
use crate::icons::{self, UiIcon};
use crate::open_with::{self, DesktopApp};
use crate::portals::PortalWorker;
use crate::preview::{
    self, PreviewData, PreviewWorker, SyntaxKind, VideoMeta, format_duration,
};
use crate::remote::{self, RemoteEvent, RemoteMount, RemoteWorker};
use crate::theme::{self, ThemeId};
use crate::thumbs::{
    ThumbResult, ThumbnailWorker, is_thumbnailable, is_thumbnailable_video,
};
use crate::transfer::{ActiveTransfer, ConflictAction, TransferEvent, TransferOp};
use crate::trash_ops::{self, TrashItem};
use crate::watcher::FolderWatcher;

const MAX_CACHED_THUMBS: usize = 400;
const MAX_RECENT_FOLDERS: usize = 15;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActivePane {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipboardMode {
    Copy,
    Cut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
    Compact,
}

impl ViewMode {
    fn key(self) -> &'static str {
        match self {
            ViewMode::List => "list",
            ViewMode::Grid => "grid",
            ViewMode::Compact => "compact",
        }
    }

    fn from_key(key: &str) -> Self {
        match key {
            "grid" => ViewMode::Grid,
            "compact" => ViewMode::Compact,
            _ => ViewMode::List,
        }
    }
}

struct Clipboard {
    mode: ClipboardMode,
    paths: Vec<PathBuf>,
}

#[derive(Clone)]
struct DragPayload {
    paths: Vec<PathBuf>,
}

#[derive(Clone, Copy)]
struct TabDragPayload {
    idx: usize,
}

struct RubberBandState {
    pane: ActivePane,
    origin: egui::Pos2,
    current: egui::Pos2,
}

/// A cached thumbnail paired with the source file's modification time so
/// externally edited images are re-requested when they change on disk.
struct CachedThumb {
    modified: Option<SystemTime>,
    state: ThumbState,
}

enum ThumbState {
    Loading,
    Ready(egui::TextureHandle, Option<String>),
    Failed,
}

enum Sha256State {
    Idle,
    Computing(Receiver<Result<String, String>>),
    Ready(String),
    Error(String),
}

#[derive(Clone)]
enum UndoAction {
    Rename { from: PathBuf, to: PathBuf },
    BulkRename { pairs: Vec<(PathBuf, PathBuf)> },
    Moved { pairs: Vec<(PathBuf, PathBuf)> },
}

#[derive(Clone)]
struct InlineRenameState {
    pane: ActivePane,
    target: PathBuf,
    is_dir: bool,
    text: String,
    just_started: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Filename,
    Content,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Appearance,
    Behavior,
    ViewsSorting,
    ThumbnailsPreview,
    Sidebar,
    Advanced,
}

#[derive(Clone)]
enum PaletteAction {
    SetViewMode(ViewMode),
    ToggleSplit,
    TogglePreview,
    ToggleSidebar,
    ToggleHidden,
    ToggleDiskUsage,
    CycleTheme,
    NewFolder,
    NewFile,
    QuickLook,
    BulkRename,
    SelectByPattern,
    InvertSelection,
    OpenTerminal,
    Refresh,
    Undo,
    ToggleBookmark,
    RecursiveSearch,
    OpenSettings,
    ManageCustomActions,
    ConnectToServer,
    ShortcutsHelp,
    GoHome,
    OpenTrash,
    NavigateTo(PathBuf),
}

struct FloatingWindow {
    id: u64,
    kind: FloatingKind,
}

enum FloatingKind {
    BulkRename {
        targets: Vec<PathBuf>,
        config: BulkRenameConfig,
    },
    Properties {
        entry: FileEntry,
        stats: Option<FolderStats>,
        symlink_target: Option<PathBuf>,
        video_meta: Option<VideoMeta>,
        mime_type: Option<String>,
        default_app: Option<String>,
        sha256: Sha256State,
        verify_hash: String,
    },
    RecursiveSearch {
        query: String,
        mode: SearchMode,
        results: Vec<FileEntry>,
        content_results: Vec<ContentMatch>,
        searched: bool,
        loading: bool,
        search_gen: u64,
        focus_next: bool,
    },
    QuickLook {
        just_opened: bool,
        zoom: f32,
        pan: egui::Vec2,
        pdf_page: usize,
    },
    CommandPalette {
        query: String,
        selected_idx: usize,
        focus_next: bool,
    },
    OpenWith {
        targets: Vec<PathBuf>,
        mime: String,
        apps: Vec<DesktopApp>,
        filter: String,
        custom_cmd: String,
        set_as_default: bool,
        default_mode: bool,
    },
    Settings {
        tab: SettingsTab,
    },
    CustomActions {
        editing_idx: Option<usize>,
        name: String,
        command: String,
        pattern: String,
        on_dirs: bool,
        on_files: bool,
    },
    Compress {
        base_dir: PathBuf,
        targets: Vec<PathBuf>,
        archive_name: String,
        format: ArchiveFormat,
    },
    ArchivePeek {
        archive_path: PathBuf,
        entries: Vec<ArchiveEntry>,
        error: Option<String>,
        filter: String,
    },
    ConnectServer {
        uri: String,
        error: Option<String>,
        focus_next: bool,
    },
    ShortcutsHelp,
}

enum Modal {
    NewFolder {
        name: String,
    },
    NewFile {
        name: String,
    },
    Rename {
        target: PathBuf,
        new_name: String,
    },
    CreateSymlink {
        target: PathBuf,
        link_name: String,
    },
    SelectPattern {
        pattern: String,
    },
    ConfirmTrash {
        targets: Vec<PathBuf>,
    },
    ConfirmPermanentDelete {
        targets: Vec<PathBuf>,
    },
    ConfirmEmptyTrash,
}

struct TabState {
    id: u64,
    pinned: bool,
    loading: bool,
    dir_gen: u64,
    current_dir: PathBuf,
    path_input: String,
    editing_path: bool,
    focus_path_next: bool,

    in_trash: bool,
    trash_items: Vec<TrashItem>,
    trash_selected: HashSet<PathBuf>,

    history_back: Vec<PathBuf>,
    history_forward: Vec<PathBuf>,

    entries: Vec<FileEntry>,
    selected: HashSet<PathBuf>,
    last_selected_idx: Option<usize>,
    last_grid_cols: usize,

    filter: String,
}

impl TabState {
    fn new(id: u64, dir: PathBuf) -> Self {
        Self {
            id,
            pinned: false,
            loading: false,
            dir_gen: 0,
            path_input: dir.display().to_string(),
            current_dir: dir,
            editing_path: false,
            focus_path_next: false,
            in_trash: false,
            trash_items: Vec::new(),
            trash_selected: HashSet::new(),
            history_back: Vec::new(),
            history_forward: Vec::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            last_selected_idx: None,
            last_grid_cols: 1,
            filter: String::new(),
        }
    }

    fn title(&self) -> String {
        if self.in_trash {
            return "Trash".to_owned();
        }
        if self.current_dir.as_os_str() == "/" {
            "/".to_owned()
        } else {
            self.current_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| self.current_dir.display().to_string())
        }
    }
}

pub struct RustFmApp {
    egui_ctx: egui::Context,
    tabs: Vec<TabState>,
    active_tab: usize,
    next_tab_id: u64,
    closed_tabs: Vec<PathBuf>,

    split_view: bool,
    right_tab: Option<TabState>,
    active_pane: ActivePane,

    theme: ThemeId,
    view_mode: ViewMode,
    default_view_mode: ViewMode,
    folder_views: HashMap<PathBuf, ViewMode>,
    folder_views_path: Option<PathBuf>,
    size_col_w: f32,
    mod_col_w: f32,
    perms_col_w: f32,
    thumb_size: f32,
    show_hidden: bool,
    show_preview: bool,
    show_sidebar: bool,
    prefs: FmPrefs,
    disk_usage_mode: bool,
    folder_sizes: HashMap<PathBuf, u64>,
    folder_size_gen: u64,
    folder_size_worker: FolderSizeWorker,
    sort_col: SortColumn,
    sort_order: SortOrder,
    focus_filter_next: bool,

    inline_rename: Option<InlineRenameState>,
    clipboard: Option<Clipboard>,
    undo_stack: Vec<UndoAction>,
    modal: Option<Modal>,
    floating_windows: Vec<FloatingWindow>,
    next_window_id: u64,
    status_msg: String,

    active_transfer: Option<ActiveTransfer>,
    conflict_apply_all: bool,

    type_ahead_buf: String,
    type_ahead_time: Option<Instant>,
    rubber_band: Option<RubberBandState>,

    places: Vec<(String, PathBuf)>,
    bookmarks: Vec<PathBuf>,
    recent_folders: Vec<PathBuf>,
    trash_count: usize,
    current_disk_space: Option<DiskSpace>,
    drives: Vec<DriveEntry>,
    busy_drive_objs: HashSet<String>,
    drive_worker: DriveWorker,
    git_worker: GitWorker,
    git_status: Option<GitDirStatus>,
    remote_worker: RemoteWorker,
    remote_mounts: Vec<RemoteMount>,
    custom_actions: Vec<CustomAction>,
    custom_actions_path: Option<PathBuf>,

    watcher: FolderWatcher,
    portal_worker: PortalWorker,
    dir_loader: DirLoaderWorker,
    next_dir_gen: u64,
    search_worker: SearchWorker,
    next_search_gen: u64,
    sans_fonts: Vec<theme::FontOption>,
    mono_fonts: Vec<theme::FontOption>,

    preview_worker: PreviewWorker,
    preview_gen: u64,
    preview_path: Option<PathBuf>,
    preview_modified: Option<SystemTime>,
    preview_data: PreviewData,
    preview_texture: Option<egui::TextureHandle>,

    thumb_worker: ThumbnailWorker,
    thumbs: HashMap<PathBuf, CachedThumb>,
    scroll_to_selection: bool,
    prev_title: Option<String>,
    prefs_path: Option<PathBuf>,
}

impl RustFmApp {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        explicit_start_dir: Option<PathBuf>,
        fallback_dir: PathBuf,
    ) -> Self {
        let prefs_path = FmPrefs::default_path();
        let prefs = prefs_path
            .as_deref()
            .map(FmPrefs::load_from)
            .unwrap_or_default();
        let folder_views_path = FmPrefs::folder_views_path();
        let folder_views: HashMap<PathBuf, ViewMode> = folder_views_path
            .as_deref()
            .map(fs_ops::load_folder_views)
            .unwrap_or_default()
            .into_iter()
            .map(|(p, m)| (p, ViewMode::from_key(&m)))
            .collect();
        let theme_id = ThemeId::from_key(&prefs.theme);
        let (sans_fonts, mono_fonts) = theme::discover_system_fonts();
        if prefs.ui_font == "auto" && prefs.mono_font == "auto" {
            theme::install_fonts(&cc.egui_ctx);
        } else {
            theme::install_fonts_with_choice(&cc.egui_ctx, &prefs.ui_font, &prefs.mono_font);
        }
        theme::apply_theme_scaled(&cc.egui_ctx, theme_id, prefs.font_scale);

        let places = build_places();
        let ctx = cc.egui_ctx.clone();
        let preview_worker = PreviewWorker::spawn(ctx.clone());
        let thumb_worker = ThumbnailWorker::spawn(ctx.clone());
        let drive_worker = DriveWorker::spawn(ctx.clone());
        let portal_worker = PortalWorker::spawn(ctx.clone());
        let dir_loader = DirLoaderWorker::spawn(ctx.clone());
        let search_worker = SearchWorker::spawn(ctx.clone());
        let folder_size_worker = FolderSizeWorker::spawn(ctx.clone());
        let git_worker = GitWorker::new(ctx.clone());
        let remote_worker = RemoteWorker::new(ctx.clone());
        let custom_actions_path = custom_actions::default_actions_path();
        let custom_actions = custom_actions_path
            .as_deref()
            .filter(|p| p.exists())
            .map(custom_actions::load_actions_from)
            .unwrap_or_else(custom_actions::default_starter_actions);
        let watcher = FolderWatcher::new(ctx.clone());

        // Session restore / startup location
        let mut next_tab_id = 1u64;
        let (tabs, active_tab) = if let Some(explicit) = explicit_start_dir {
            let id = next_tab_id;
            next_tab_id += 1;
            (vec![TabState::new(id, explicit)], 0)
        } else if prefs.restore_session_tabs && prefs.startup_mode == "last" {
            let valid_saved: Vec<PathBuf> = prefs
                .session_tabs
                .iter()
                .filter(|p| p.is_dir())
                .cloned()
                .collect();
            if valid_saved.is_empty() {
                let id = next_tab_id;
                next_tab_id += 1;
                (vec![TabState::new(id, fallback_dir.clone())], 0)
            } else {
                let restored: Vec<TabState> = valid_saved
                    .into_iter()
                    .map(|p| {
                        let id = next_tab_id;
                        next_tab_id += 1;
                        TabState::new(id, p)
                    })
                    .collect();
                let act = prefs.session_active_tab.min(restored.len() - 1);
                (restored, act)
            }
        } else if prefs.startup_mode == "custom" {
            let custom = expand_tilde(&prefs.startup_custom_dir);
            let start = if custom.is_dir() { custom } else { fallback_dir.clone() };
            let id = next_tab_id;
            next_tab_id += 1;
            (vec![TabState::new(id, start)], 0)
        } else {
            let id = next_tab_id;
            next_tab_id += 1;
            (vec![TabState::new(id, fallback_dir.clone())], 0)
        };

        let split_view = prefs.split_view;
        let right_tab = if split_view {
            let id = next_tab_id;
            next_tab_id += 1;
            let dir = prefs
                .split_dir
                .clone()
                .filter(|p| p.is_dir())
                .unwrap_or_else(|| tabs[active_tab].current_dir.clone());
            Some(TabState::new(id, dir))
        } else {
            None
        };

        let sort_col = SortColumn::from_key(&prefs.sort_col);
        let sort_order = SortOrder::from_key(&prefs.sort_order);
        let default_view_mode = ViewMode::from_key(&prefs.view_mode);
        let initial_view_mode = if prefs.remember_folder_views {
            folder_views
                .get(&tabs[active_tab].current_dir)
                .copied()
                .unwrap_or(default_view_mode)
        } else {
            default_view_mode
        };

        let bookmarks = prefs.bookmarks.clone();
        let recent_folders = prefs.recent_folders.clone();
        let disk_usage_mode = prefs.disk_usage_mode;
        let size_col_w = prefs.size_col_w.clamp(56.0, 240.0);
        let mod_col_w = prefs.mod_col_w.clamp(90.0, 260.0);
        let perms_col_w = prefs.perms_col_w.clamp(64.0, 180.0);
        let thumb_size = prefs.thumb_size.clamp(72.0, 220.0);
        let show_hidden = prefs.show_hidden;
        let show_preview = prefs.show_preview;
        let show_sidebar = prefs.show_sidebar;

        let mut app = Self {
            egui_ctx: ctx,
            tabs,
            active_tab,
            next_tab_id,
            closed_tabs: Vec::new(),
            split_view,
            right_tab,
            active_pane: ActivePane::Left,
            theme: theme_id,
            view_mode: initial_view_mode,
            default_view_mode,
            folder_views,
            folder_views_path,
            size_col_w,
            mod_col_w,
            perms_col_w,
            thumb_size,
            show_hidden,
            show_preview,
            show_sidebar,
            prefs,
            disk_usage_mode,
            folder_sizes: HashMap::new(),
            folder_size_gen: 0,
            folder_size_worker,
            sort_col,
            sort_order,
            focus_filter_next: false,
            inline_rename: None,
            clipboard: None,
            undo_stack: Vec::new(),
            modal: None,
            floating_windows: Vec::new(),
            next_window_id: 1,
            status_msg: String::new(),
            active_transfer: None,
            conflict_apply_all: false,
            type_ahead_buf: String::new(),
            type_ahead_time: None,
            rubber_band: None,
            places,
            bookmarks,
            recent_folders,
            trash_count: trash_ops::trash_item_count(),
            current_disk_space: None,
            drives: Vec::new(),
            busy_drive_objs: HashSet::new(),
            drive_worker,
            git_worker,
            git_status: None,
            remote_worker,
            remote_mounts: Vec::new(),
            custom_actions,
            custom_actions_path,
            watcher,
            portal_worker,
            dir_loader,
            next_dir_gen: 1,
            search_worker,
            next_search_gen: 1,
            sans_fonts,
            mono_fonts,
            preview_worker,
            preview_gen: 0,
            preview_path: None,
            preview_modified: None,
            preview_data: PreviewData::Empty,
            preview_texture: None,
            thumb_worker,
            thumbs: HashMap::new(),
            scroll_to_selection: false,
            prev_title: None,
            prefs_path,
        };

        app.reload_all_panes();
        app.sync_watcher();
        app
    }

    fn build_current_prefs(&self) -> FmPrefs {
        let mut p = self.prefs.clone();
        p.theme = self.theme.key().to_owned();
        p.show_hidden = self.show_hidden;
        p.show_preview = self.show_preview;
        p.show_sidebar = self.show_sidebar;
        p.view_mode = self.default_view_mode.key().to_owned();
        p.grid_mode = self.default_view_mode == ViewMode::Grid;
        p.thumb_size = self.thumb_size;
        p.bookmarks = self.bookmarks.clone();
        p.session_tabs = self.tabs.iter().map(|t| t.current_dir.clone()).collect();
        p.session_active_tab = self.active_tab;
        p.split_view = self.split_view;
        p.split_dir = self.right_tab.as_ref().map(|t| t.current_dir.clone());
        p.recent_folders = self.recent_folders.clone();
        p.sort_col = self.sort_col.key().to_owned();
        p.sort_order = self.sort_order.key().to_owned();
        p.size_col_w = self.size_col_w;
        p.mod_col_w = self.mod_col_w;
        p.perms_col_w = self.perms_col_w;
        p.disk_usage_mode = self.disk_usage_mode;
        p
    }

    fn save_prefs(&self) {
        if let Some(path) = &self.prefs_path {
            let prefs = self.build_current_prefs();
            let _ = prefs.save_to(path);
        }
    }

    fn sort_options(&self) -> SortOptions {
        SortOptions {
            dirs_first: self.prefs.dirs_first,
            natural_sort: self.prefs.natural_sort,
            case_sensitive: self.prefs.case_sensitive_sort,
        }
    }

    fn fmt_size(&self, bytes: u64) -> String {
        fs_ops::format_size_with_format(bytes, self.prefs.size_format == "decimal")
    }

    fn fmt_modified(&self, time: Option<SystemTime>) -> String {
        fs_ops::format_modified_with_format(time, &self.prefs.date_format)
    }

    fn list_row_height(&self) -> f32 {
        match self.prefs.row_density.as_str() {
            "compact" => 26.0,
            "comfortable" => 36.0,
            _ => 30.0,
        }
    }

    fn reset_settings_to_defaults(&mut self, ctx: &egui::Context) {
        let def = FmPrefs::default();
        self.theme = ThemeId::from_key(&def.theme);
        self.view_mode = ViewMode::from_key(&def.view_mode);
        self.default_view_mode = self.view_mode;
        self.thumb_size = def.thumb_size;
        self.show_hidden = def.show_hidden;
        self.show_preview = def.show_preview;
        self.show_sidebar = def.show_sidebar;
        self.disk_usage_mode = def.disk_usage_mode;
        self.sort_col = SortColumn::from_key(&def.sort_col);
        self.sort_order = SortOrder::from_key(&def.sort_order);
        self.size_col_w = def.size_col_w;
        self.mod_col_w = def.mod_col_w;
        self.perms_col_w = def.perms_col_w;
        self.prefs = def;
        theme::apply_theme_scaled(ctx, self.theme, self.prefs.font_scale);
        self.reload_all_panes();
        self.save_prefs();
        self.status_msg = "Reset all settings to defaults".to_owned();
    }

    fn save_folder_views(&self) {
        if let Some(path) = &self.folder_views_path {
            let raw: HashMap<PathBuf, String> = self
                .folder_views
                .iter()
                .map(|(p, vm)| (p.clone(), vm.key().to_owned()))
                .collect();
            let _ = fs_ops::save_folder_views(path, &raw);
        }
    }

    fn set_view_mode(&mut self, mode: ViewMode) {
        self.view_mode = mode;
        self.default_view_mode = mode;
        if !self.tab().in_trash && self.prefs.remember_folder_views {
            let dir = self.tab().current_dir.clone();
            self.folder_views.insert(dir, mode);
            self.save_folder_views();
        }
        self.save_prefs();
    }

    fn apply_folder_view_for_active_dir(&mut self) {
        if self.tab().in_trash || !self.prefs.remember_folder_views {
            return;
        }
        let dir = self.tab().current_dir.clone();
        self.view_mode = self
            .folder_views
            .get(&dir)
            .copied()
            .unwrap_or(self.default_view_mode);
    }

    fn toggle_disk_usage_mode(&mut self) {
        self.disk_usage_mode = !self.disk_usage_mode;
        if self.disk_usage_mode {
            self.request_folder_sizes_for_active_dir();
            self.status_msg = "Disk Usage mode enabled (calculating folder sizes...)".to_owned();
        } else {
            self.folder_size_gen += 1;
            self.status_msg = "Disk Usage mode disabled".to_owned();
        }
        self.save_prefs();
    }

    fn request_folder_sizes_for_active_dir(&mut self) {
        if !self.disk_usage_mode || self.tab().in_trash {
            return;
        }
        self.folder_size_gen += 1;
        let dirs: Vec<PathBuf> = self
            .tab()
            .entries
            .iter()
            .filter(|e| e.is_dir && !e.is_symlink)
            .map(|e| e.path.clone())
            .collect();
        if !dirs.is_empty() {
            self.folder_size_worker.request(self.folder_size_gen, dirs);
        }
    }

    fn open_floating(&mut self, kind: FloatingKind) -> u64 {
        let id = self.next_window_id;
        self.next_window_id += 1;
        self.floating_windows.push(FloatingWindow { id, kind });
        id
    }

    fn open_floating_singleton(
        &mut self,
        kind: FloatingKind,
        is_match: impl Fn(&FloatingKind) -> bool,
    ) -> u64 {
        if let Some(pos) = self.floating_windows.iter().position(|w| is_match(&w.kind)) {
            let win = self.floating_windows.remove(pos);
            let id = win.id;
            self.floating_windows.push(win);
            id
        } else {
            self.open_floating(kind)
        }
    }

    fn is_quick_look_open(&self) -> bool {
        self.floating_windows
            .iter()
            .any(|w| matches!(w.kind, FloatingKind::QuickLook { .. }))
    }

    fn open_quick_look(&mut self) {
        if self.tab().in_trash {
            return;
        }
        if let Some(entry) = self.primary_selected_entry().cloned() {
            if let Some(pos) = self
                .floating_windows
                .iter()
                .position(|w| matches!(w.kind, FloatingKind::QuickLook { .. }))
            {
                let mut win = self.floating_windows.remove(pos);
                if let FloatingKind::QuickLook {
                    just_opened,
                    zoom,
                    pan,
                    pdf_page,
                } = &mut win.kind
                {
                    *just_opened = true;
                    *zoom = 1.0;
                    *pan = egui::Vec2::ZERO;
                    *pdf_page = 1;
                }
                self.floating_windows.push(win);
            } else {
                self.open_floating(FloatingKind::QuickLook {
                    just_opened: true,
                    zoom: 1.0,
                    pan: egui::Vec2::ZERO,
                    pdf_page: 1,
                });
            }
            self.request_preview_for(entry.path);
        }
    }

    fn open_search_window(&mut self) {
        self.open_floating_singleton(
            FloatingKind::RecursiveSearch {
                query: String::new(),
                mode: SearchMode::Filename,
                results: Vec::new(),
                content_results: Vec::new(),
                searched: false,
                loading: false,
                search_gen: 0,
                focus_next: true,
            },
            |k| matches!(k, FloatingKind::RecursiveSearch { .. }),
        );
    }

    fn open_command_palette(&mut self) {
        self.open_floating_singleton(
            FloatingKind::CommandPalette {
                query: String::new(),
                selected_idx: 0,
                focus_next: true,
            },
            |k| matches!(k, FloatingKind::CommandPalette { .. }),
        );
    }

    fn open_shortcuts_help(&mut self) {
        self.open_floating_singleton(FloatingKind::ShortcutsHelp, |k| {
            matches!(k, FloatingKind::ShortcutsHelp)
        });
    }

    fn step_quick_look(&mut self, delta: isize) {
        let len = self.tab().entries.len();
        if len == 0 {
            return;
        }
        let cur = self.tab().last_selected_idx.unwrap_or(0);
        let next = if delta < 0 {
            cur.saturating_sub((-delta) as usize)
        } else {
            (cur + delta as usize).min(len - 1)
        };
        if next != cur || self.tab().selected.is_empty() {
            self.select_row(next, egui::Modifiers::NONE);
            self.scroll_to_selection = true;
        }
    }

    fn start_inline_rename(&mut self, pane: ActivePane, entry: FileEntry) {
        self.set_active_pane(pane);
        self.inline_rename = Some(InlineRenameState {
            pane,
            target: entry.path,
            is_dir: entry.is_dir,
            text: entry.name,
            just_started: true,
        });
    }

    fn commit_inline_rename(&mut self) {
        let Some(state) = self.inline_rename.take() else {
            return;
        };
        let new_name = state.text.trim().to_owned();
        if new_name.is_empty()
            || new_name == "."
            || new_name == ".."
            || new_name.contains('/')
        {
            self.status_msg = "Invalid filename".to_owned();
            return;
        }
        let Some(parent) = state.target.parent() else {
            return;
        };
        let dst = parent.join(&new_name);
        if dst == state.target {
            return;
        }
        if dst.symlink_metadata().is_ok() {
            self.status_msg = format!("Cannot rename: '{new_name}' already exists");
            return;
        }
        match fs::rename(&state.target, &dst) {
            Ok(()) => {
                self.undo_stack.push(UndoAction::Rename {
                    from: state.target,
                    to: dst.clone(),
                });
                if self.undo_stack.len() > 25 {
                    self.undo_stack.remove(0);
                }
                self.status_msg = format!("Renamed to {new_name}");
                let tab = self.pane_tab_mut(state.pane);
                tab.selected.clear();
                tab.selected.insert(dst.clone());
                self.reload_entries();
                if let Some(idx) = self.pane_tab(state.pane).entries.iter().position(|e| e.path == dst) {
                    self.pane_tab_mut(state.pane).last_selected_idx = Some(idx);
                }
                self.request_preview_for(dst);
            }
            Err(e) => self.status_msg = format!("Rename failed: {e}"),
        }
    }

    fn cancel_inline_rename(&mut self) {
        self.inline_rename = None;
    }

    fn record_recent_folder(&mut self, dir: &Path) {
        let p = dir.to_path_buf();
        self.recent_folders.retain(|x| x != &p);
        self.recent_folders.insert(0, p);
        let cap = self.prefs.max_recent_folders.clamp(4, 30).max(MAX_RECENT_FOLDERS.min(4));
        if self.recent_folders.len() > cap {
            self.recent_folders.truncate(cap);
        }
    }

    fn toggle_split_view(&mut self) {
        self.split_view = !self.split_view;
        if self.split_view {
            if self.right_tab.is_none() {
                let id = self.next_tab_id;
                self.next_tab_id += 1;
                let dir = self.tabs[self.active_tab].current_dir.clone();
                self.right_tab = Some(TabState::new(id, dir));
            }
            self.reload_all_panes();
            self.status_msg = "Split View enabled (F3)".to_owned();
        } else {
            self.active_pane = ActivePane::Left;
            self.sync_watcher();
            self.status_msg = "Split View closed".to_owned();
        }
        self.save_prefs();
    }

    fn other_pane_dir(&self) -> Option<PathBuf> {
        if !self.split_view {
            return None;
        }
        match self.active_pane {
            ActivePane::Left => self
                .right_tab
                .as_ref()
                .filter(|t| !t.in_trash)
                .map(|t| t.current_dir.clone()),
            ActivePane::Right => {
                let left = &self.tabs[self.active_tab];
                if left.in_trash {
                    None
                } else {
                    Some(left.current_dir.clone())
                }
            }
        }
    }

    fn open_trash_view(&mut self) {
        let items = trash_ops::list_trash_items();
        self.trash_count = items.len();
        {
            let tab = self.tab_mut();
            tab.in_trash = true;
            tab.trash_items = items;
            tab.trash_selected.clear();
            tab.selected.clear();
            tab.last_selected_idx = None;
        }
        self.clear_preview();
        self.status_msg = format!("Trash ({} item(s))", self.trash_count);
    }

    fn refresh_trash_view(&mut self) {
        let items = trash_ops::list_trash_items();
        self.trash_count = items.len();
        if self.tab().in_trash {
            let valid: HashSet<PathBuf> = items.iter().map(|i| i.trashed_path.clone()).collect();
            let tab = self.tab_mut();
            tab.trash_items = items;
            tab.trash_selected.retain(|p| valid.contains(p));
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, next: ThemeId) {
        self.theme = next;
        if (self.prefs.font_scale - 1.0).abs() < 0.001 {
            theme::apply_theme(ctx, next);
        } else {
            theme::apply_theme_scaled(ctx, next, self.prefs.font_scale);
        }
        self.save_prefs();
        self.status_msg = format!("Theme: {}", next.label());
    }

    fn toggle_bookmark_current(&mut self) {
        let dir = self.tab().current_dir.clone();
        if let Some(pos) = self.bookmarks.iter().position(|p| p == &dir) {
            self.bookmarks.remove(pos);
            self.status_msg = format!("Removed bookmark {}", dir.display());
        } else {
            self.bookmarks.push(dir.clone());
            self.status_msg = format!("Bookmarked {}", dir.display());
        }
        self.save_prefs();
    }

    fn open_properties_for(&mut self, entry: FileEntry) {
        let stats = if entry.is_dir && !entry.is_symlink {
            Some(fs_ops::folder_stats(&entry.path, 10_000))
        } else {
            None
        };
        let symlink_target = if entry.is_symlink {
            fs::read_link(&entry.path).ok()
        } else {
            None
        };
        let video_meta = if !entry.is_dir && is_thumbnailable_video(&entry.path) {
            crate::preview::probe_video_meta(&entry.path)
        } else {
            None
        };
        let (mime_type, default_app) = if !entry.is_dir {
            let m = open_with::detect_mime_type(&entry.path);
            let d = open_with::current_default_app(&m);
            (Some(m), d)
        } else {
            (None, None)
        };
        self.open_floating(FloatingKind::Properties {
            entry,
            stats,
            symlink_target,
            video_meta,
            mime_type,
            default_app,
            sha256: Sha256State::Idle,
            verify_hash: String::new(),
        });
    }

    fn open_terminal_here(&mut self) {
        let dir = self.tab().current_dir.clone();
        match fs_ops::open_terminal_in_with_override(&dir, &self.prefs.custom_terminal) {
            Ok(term) => self.status_msg = format!("Opened {term} in {}", dir.display()),
            Err(e) => self.status_msg = e,
        }
    }

    fn duplicate_selected(&mut self) {
        let targets = self.selected_paths();
        if targets.is_empty() {
            return;
        }
        let mut count = 0usize;
        let mut last_err = None;
        for src in &targets {
            match fs_ops::duplicate_item(src) {
                Ok(_) => count += 1,
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        self.reload_entries();
        self.status_msg = match last_err {
            Some(err) => format!("Duplicated {count} item(s); error: {err}"),
            None => format!("Duplicated {count} item(s)"),
        };
    }

    fn invert_selection(&mut self) {
        let tab = self.tab_mut();
        let next: HashSet<PathBuf> = tab
            .entries
            .iter()
            .filter(|e| !tab.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        tab.selected = next;
        self.sync_preview_to_selection();
    }

    fn undo_last(&mut self) {
        let Some(action) = self.undo_stack.pop() else {
            self.status_msg = "Nothing to undo".to_owned();
            return;
        };
        match action {
            UndoAction::Rename { from, to } => match fs::rename(&to, &from) {
                Ok(()) => {
                    self.status_msg = format!(
                        "Undid rename -> {}",
                        from.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    );
                    self.reload_entries();
                }
                Err(e) => self.status_msg = format!("Undo rename failed: {e}"),
            },
            UndoAction::BulkRename { pairs } => {
                let reversed: Vec<(PathBuf, PathBuf)> = pairs
                    .into_iter()
                    .map(|(orig, renamed)| (renamed, orig))
                    .collect();
                match bulk_rename::execute_pairs_two_phase(&reversed) {
                    Ok(done) => {
                        self.reload_all_panes();
                        self.status_msg = format!("Undid bulk rename for {} item(s)", done.len());
                    }
                    Err(e) => {
                        self.reload_all_panes();
                        self.status_msg = format!("Undo bulk rename failed: {e}");
                    }
                }
            }
            UndoAction::Moved { pairs } => {
                let mut restored = 0usize;
                let mut last_err = None;
                for (orig, moved_to) in pairs.into_iter().rev() {
                    match fs_ops::move_item(&moved_to, &orig) {
                        Ok(()) => restored += 1,
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                self.reload_all_panes();
                self.status_msg = match last_err {
                    Some(err) => format!("Undid move for {restored} item(s); error: {err}"),
                    None => format!("Undid move for {restored} item(s)"),
                };
            }
        }
    }

    fn reopen_closed_tab(&mut self) {
        if let Some(dir) = self.closed_tabs.pop() {
            if dir.is_dir() {
                self.open_new_tab(dir);
            } else if let Some(home) = dirs::home_dir() {
                self.open_new_tab(home);
            }
        } else {
            self.status_msg = "No closed tabs to reopen".to_owned();
        }
    }

    fn tab(&self) -> &TabState {
        if self.split_view
            && self.active_pane == ActivePane::Right
            && let Some(rt) = &self.right_tab
        {
            return rt;
        }
        &self.tabs[self.active_tab]
    }

    fn tab_mut(&mut self) -> &mut TabState {
        if self.split_view
            && self.active_pane == ActivePane::Right
            && let Some(rt) = &mut self.right_tab
        {
            return rt;
        }
        &mut self.tabs[self.active_tab]
    }

    fn pane_tab(&self, pane: ActivePane) -> &TabState {
        match pane {
            ActivePane::Left => &self.tabs[self.active_tab],
            ActivePane::Right => self.right_tab.as_ref().unwrap_or(&self.tabs[self.active_tab]),
        }
    }

    fn pane_tab_mut(&mut self, pane: ActivePane) -> &mut TabState {
        match pane {
            ActivePane::Left => &mut self.tabs[self.active_tab],
            ActivePane::Right => self
                .right_tab
                .as_mut()
                .unwrap_or(&mut self.tabs[self.active_tab]),
        }
    }

    fn set_active_pane(&mut self, pane: ActivePane) {
        if self.active_pane == pane {
            return;
        }
        self.active_pane = pane;
        self.apply_folder_view_for_active_dir();
        self.sync_watcher();
        self.sync_preview_to_selection();
        self.current_disk_space = fs_ops::disk_space_for_path(&self.tab().current_dir);
    }

    fn sync_watcher(&mut self) {
        if self.tab().in_trash {
            return;
        }
        let dir = self.tab().current_dir.clone();
        self.watcher.watch_dir(&dir);
    }

    /// Navigates ALL open tabs (left tabs + right split-view tab), preview state,
    /// and folder watcher out of `mount_point` before unmounting / powering off
    /// so Linux never fails with `EBUSY` / "Target is busy".
    fn evacuate_mount_point(&mut self, mount_point: &Path) {
        let fallback = dirs::home_dir()
            .filter(|h| !h.starts_with(mount_point))
            .unwrap_or_else(|| PathBuf::from("/"));

        let mut any_changed = false;
        for tab in &mut self.tabs {
            if tab.current_dir.starts_with(mount_point) {
                tab.current_dir = fallback.clone();
                tab.path_input = fallback.display().to_string();
                tab.selected.clear();
                tab.last_selected_idx = None;
                tab.in_trash = false;
                any_changed = true;
            }
        }
        if let Some(rtab) = &mut self.right_tab
            && rtab.current_dir.starts_with(mount_point)
        {
            rtab.current_dir = fallback.clone();
            rtab.path_input = fallback.display().to_string();
            rtab.selected.clear();
            rtab.last_selected_idx = None;
            rtab.in_trash = false;
            any_changed = true;
        }
        if self
            .preview_path
            .as_ref()
            .is_some_and(|p| p.starts_with(mount_point))
        {
            self.clear_preview();
        }
        if any_changed {
            self.reload_all_panes();
        }
        // Always move watcher away from mount_point so no inotify fd pins the mount.
        self.watcher.watch_dir(&fallback);
        if !self.tab().in_trash && !self.tab().current_dir.starts_with(mount_point) {
            self.sync_watcher();
        }
    }

    fn open_new_tab(&mut self, dir: PathBuf) {
        self.active_pane = ActivePane::Left;
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = TabState::new(id, dir);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.clear_preview();
        self.reload_entries();
        self.sync_watcher();
        self.save_prefs();
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() || self.tabs[idx].pinned {
            return;
        }
        let removed = self.tabs.remove(idx);
        self.closed_tabs.push(removed.current_dir);
        if self.closed_tabs.len() > 20 {
            self.closed_tabs.remove(0);
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        } else if idx < self.active_tab {
            self.active_tab -= 1;
        }
        self.sync_watcher();
        self.sync_preview_to_selection();
        self.save_prefs();
    }

    fn toggle_pin_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() {
            return;
        }
        self.tabs[idx].pinned = !self.tabs[idx].pinned;
        let pinned_now = self.tabs[idx].pinned;
        let active_id = self.tabs[self.active_tab].id;
        if pinned_now {
            let tab = self.tabs.remove(idx);
            let insert_at = self.tabs.iter().take_while(|t| t.pinned).count();
            self.tabs.insert(insert_at, tab);
        }
        if let Some(pos) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active_tab = pos;
        }
        self.save_prefs();
    }

    fn duplicate_tab(&mut self, idx: usize) {
        if let Some(dir) = self.tabs.get(idx).map(|t| t.current_dir.clone()) {
            self.open_new_tab(dir);
        }
    }

    fn close_other_tabs(&mut self, keep_idx: usize) {
        if keep_idx >= self.tabs.len() {
            return;
        }
        let keep_id = self.tabs[keep_idx].id;
        let mut i = 0;
        while i < self.tabs.len() {
            if self.tabs[i].id != keep_id && !self.tabs[i].pinned && self.tabs.len() > 1 {
                let removed = self.tabs.remove(i);
                self.closed_tabs.push(removed.current_dir);
            } else {
                i += 1;
            }
        }
        if let Some(pos) = self.tabs.iter().position(|t| t.id == keep_id) {
            self.active_tab = pos;
        } else {
            self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
        }
        self.sync_watcher();
        self.sync_preview_to_selection();
        self.save_prefs();
    }

    fn close_tabs_to_right(&mut self, idx: usize) {
        if idx + 1 >= self.tabs.len() {
            return;
        }
        let active_id = self.tabs[self.active_tab].id;
        let mut i = idx + 1;
        while i < self.tabs.len() {
            if !self.tabs[i].pinned && self.tabs.len() > 1 {
                let removed = self.tabs.remove(i);
                self.closed_tabs.push(removed.current_dir);
            } else {
                i += 1;
            }
        }
        if let Some(pos) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active_tab = pos;
        } else {
            self.active_tab = self.active_tab.min(self.tabs.len().saturating_sub(1));
        }
        self.sync_watcher();
        self.sync_preview_to_selection();
        self.save_prefs();
    }

    fn reorder_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let active_id = self.tabs[self.active_tab].id;
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        if let Some(pos) = self.tabs.iter().position(|t| t.id == active_id) {
            self.active_tab = pos;
        }
        self.save_prefs();
    }

    fn switch_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() || (idx == self.active_tab && self.active_pane == ActivePane::Left) {
            return;
        }
        self.active_pane = ActivePane::Left;
        self.active_tab = idx;
        self.apply_folder_view_for_active_dir();
        self.reload_entries();
        self.sync_watcher();
        self.sync_preview_to_selection();
        self.save_prefs();
    }

    fn cycle_tab(&mut self, backwards: bool) {
        if self.tabs.len() <= 1 {
            return;
        }
        let next = if backwards {
            if self.active_tab == 0 {
                self.tabs.len() - 1
            } else {
                self.active_tab - 1
            }
        } else {
            (self.active_tab + 1) % self.tabs.len()
        };
        self.switch_tab(next);
    }

    fn reload_pane_async(&mut self, pane: ActivePane) {
        if self.pane_tab(pane).in_trash {
            self.reload_pane(pane);
            return;
        }
        self.next_dir_gen += 1;
        let generation = self.next_dir_gen;
        let pane_key = match pane {
            ActivePane::Left => 0,
            ActivePane::Right => 1,
        };
        let (tab_id, dir, filter) = {
            let tab = self.pane_tab_mut(pane);
            tab.loading = true;
            tab.dir_gen = generation;
            (tab.id, tab.current_dir.clone(), tab.filter.clone())
        };
        self.dir_loader.request(DirLoadRequest {
            generation,
            pane_key,
            tab_id,
            dir,
            show_hidden: self.show_hidden,
            filter,
            sort_col: self.sort_col,
            sort_order: self.sort_order,
            sort_opts: self.sort_options(),
        });
    }

    fn navigate_to(&mut self, target: PathBuf, push_history: bool) {
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        if !canonical.is_dir() {
            self.status_msg = format!("Not a directory: {}", canonical.display());
            return;
        }
        {
            let tab = self.tab_mut();
            let was_trash = tab.in_trash;
            tab.in_trash = false;
            if push_history && (was_trash || canonical != tab.current_dir) {
                tab.history_back.push(tab.current_dir.clone());
                tab.history_forward.clear();
            }
            tab.current_dir = canonical.clone();
            tab.path_input = tab.current_dir.display().to_string();
            tab.editing_path = false;
            tab.selected.clear();
            tab.last_selected_idx = None;
        }
        self.record_recent_folder(&canonical);
        self.apply_folder_view_for_active_dir();
        self.inline_rename = None;
        self.type_ahead_buf.clear();
        self.clear_preview();
        let pane = self.active_pane;
        self.reload_pane_async(pane);
        self.current_disk_space = fs_ops::disk_space_for_path(&canonical);
        self.git_worker.request(canonical);
        self.sync_watcher();
        self.save_prefs();
    }

    fn go_back(&mut self) {
        if self.tab().in_trash {
            let cur = self.tab().current_dir.clone();
            self.navigate_to(cur, false);
            return;
        }
        let prev = {
            let tab = self.tab_mut();
            if let Some(prev) = tab.history_back.pop() {
                tab.history_forward.push(tab.current_dir.clone());
                Some(prev)
            } else {
                None
            }
        };
        if let Some(p) = prev {
            self.navigate_to(p, false);
        }
    }

    fn go_forward(&mut self) {
        let next = {
            let tab = self.tab_mut();
            if let Some(next) = tab.history_forward.pop() {
                tab.history_back.push(tab.current_dir.clone());
                Some(next)
            } else {
                None
            }
        };
        if let Some(n) = next {
            self.navigate_to(n, false);
        }
    }

    fn go_up(&mut self) {
        if self.tab().in_trash {
            let cur = self.tab().current_dir.clone();
            self.navigate_to(cur, false);
            return;
        }
        if let Some(parent) = self.tab().current_dir.parent().map(PathBuf::from) {
            self.navigate_to(parent, true);
        }
    }

    fn reload_pane(&mut self, pane: ActivePane) {
        let is_trash = self.pane_tab(pane).in_trash;
        if is_trash {
            let items = trash_ops::list_trash_items();
            self.trash_count = items.len();
            let valid: HashSet<PathBuf> = items.iter().map(|i| i.trashed_path.clone()).collect();
            let tab = self.pane_tab_mut(pane);
            tab.trash_items = items;
            tab.trash_selected.retain(|p| valid.contains(p));
            return;
        }
        let dir = self.pane_tab(pane).current_dir.clone();
        let filter = self.pane_tab(pane).filter.clone();
        let sort_opts = self.sort_options();
        match fs_ops::read_directory_with_options(
            &dir,
            self.show_hidden,
            &filter,
            self.sort_col,
            self.sort_order,
            sort_opts,
        ) {
            Ok(entries) => {
                let valid_paths: HashSet<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
                let tab = self.pane_tab_mut(pane);
                tab.entries = entries;
                tab.selected.retain(|p| valid_paths.contains(p));
                if let Some(idx) = tab.last_selected_idx
                    && idx >= tab.entries.len()
                {
                    tab.last_selected_idx = None;
                }
            }
            Err(err) => {
                self.pane_tab_mut(pane).entries.clear();
                self.status_msg = err;
            }
        }
    }

    fn reload_entries(&mut self) {
        let pane = self.active_pane;
        self.reload_pane(pane);
        let dir = self.tab().current_dir.clone();
        self.current_disk_space = fs_ops::disk_space_for_path(&dir);
        self.request_folder_sizes_for_active_dir();
        if !self.tab().in_trash {
            self.git_worker.request(dir);
        } else {
            self.git_status = None;
        }
    }

    fn reload_all_panes(&mut self) {
        self.reload_pane(ActivePane::Left);
        if self.split_view && self.right_tab.is_some() {
            self.reload_pane(ActivePane::Right);
        }
        let dir = self.tab().current_dir.clone();
        self.current_disk_space = fs_ops::disk_space_for_path(&dir);
        self.request_folder_sizes_for_active_dir();
        if !self.tab().in_trash {
            self.git_worker.request(dir);
        } else {
            self.git_status = None;
        }
    }

    fn clear_preview(&mut self) {
        if self.preview_path.is_none() && matches!(self.preview_data, PreviewData::Empty) {
            return;
        }
        self.preview_gen += 1;
        self.preview_path = None;
        self.preview_modified = None;
        self.preview_data = PreviewData::Empty;
        self.preview_texture = None;
    }

    fn sync_preview_to_selection(&mut self) {
        if let Some(entry) = self.primary_selected_entry().cloned() {
            self.request_preview_for(entry.path);
        } else {
            self.clear_preview();
        }
    }

    fn request_preview_for(&mut self, path: PathBuf) {
        if !self.show_preview && !self.is_quick_look_open() {
            return;
        }
        let disk_modified = std::fs::metadata(&path).ok().and_then(|m| m.modified().ok());
        if self.preview_path.as_ref() == Some(&path)
            && self.preview_modified == disk_modified
            && !matches!(self.preview_data, PreviewData::Empty)
        {
            return;
        }
        self.preview_gen += 1;
        self.preview_path = Some(path.clone());
        self.preview_modified = disk_modified;
        self.preview_data = PreviewData::Loading;
        self.preview_texture = None;
        let limit_bytes = self.prefs.max_text_preview_kb.clamp(8, 1024) * 1024;
        self.preview_worker
            .request_with_limit(self.preview_gen, path, limit_bytes);
    }

    fn request_preview_pdf_page(&mut self, path: PathBuf, page: usize) {
        self.preview_gen += 1;
        self.preview_path = Some(path.clone());
        self.preview_data = PreviewData::Loading;
        self.preview_texture = None;
        let limit_bytes = self.prefs.max_text_preview_kb.clamp(8, 1024) * 1024;
        self.preview_worker
            .request_pdf_page(self.preview_gen, path, page.max(1), limit_bytes);
    }

    fn poll_background_workers(&mut self, ctx: &egui::Context) {
        // 00. Async directory loader worker
        let mut active_dir_reloaded = false;
        for res in self.dir_loader.drain() {
            let target_tab = if res.pane_key == 1 {
                self.right_tab.as_mut().filter(|t| t.id == res.tab_id)
            } else {
                self.tabs.iter_mut().find(|t| t.id == res.tab_id)
            };
            if let Some(tab) = target_tab
                && tab.dir_gen == res.generation
                && !tab.in_trash
                && tab.current_dir == res.dir
            {
                tab.loading = false;
                match res.entries {
                    Ok(entries) => {
                        let valid_paths: HashSet<PathBuf> =
                            entries.iter().map(|e| e.path.clone()).collect();
                        tab.entries = entries;
                        tab.selected.retain(|p| valid_paths.contains(p));
                        if let Some(idx) = tab.last_selected_idx
                            && idx >= tab.entries.len()
                        {
                            tab.last_selected_idx = None;
                        }
                        if (res.pane_key == 0 && self.active_pane == ActivePane::Left)
                            || (res.pane_key == 1 && self.active_pane == ActivePane::Right)
                        {
                            active_dir_reloaded = true;
                        }
                    }
                    Err(err) => {
                        tab.entries.clear();
                        self.status_msg = err;
                    }
                }
            }
        }
        if active_dir_reloaded {
            self.request_folder_sizes_for_active_dir();
        }

        // 00b. Async search worker
        if let Some(sres) = self.search_worker.poll() {
            for win in &mut self.floating_windows {
                if let FloatingKind::RecursiveSearch {
                    results,
                    content_results,
                    searched,
                    loading,
                    search_gen,
                    ..
                } = &mut win.kind
                    && *search_gen == sres.generation
                {
                    *loading = false;
                    *searched = true;
                    match sres.output {
                        SearchOutput::Filenames(items) => {
                            let n = items.len();
                            *results = items;
                            content_results.clear();
                            self.status_msg = format!("Found {n} file match(es) for '{}'", sres.query);
                        }
                        SearchOutput::Contents(matches) => {
                            let n = matches.len();
                            *content_results = matches;
                            results.clear();
                            self.status_msg = format!("Found {n} content match(es) for '{}'", sres.query);
                        }
                    }
                    break;
                }
            }
        }

        // 0. Folder size (Disk Usage) worker
        let mut sizes_updated = false;
        for res in self.folder_size_worker.drain() {
            if res.generation == self.folder_size_gen {
                self.folder_sizes.insert(res.path, res.bytes);
                sizes_updated = true;
            }
        }
        if sizes_updated && self.disk_usage_mode && self.sort_col == SortColumn::Size {
            let order = self.sort_order;
            let sizes = self.folder_sizes.clone();
            self.tab_mut().entries.sort_by(|a, b| {
                match (a.is_dir, b.is_dir) {
                    (true, false) => return std::cmp::Ordering::Less,
                    (false, true) => return std::cmp::Ordering::Greater,
                    _ => {}
                }
                let sa = if a.is_dir {
                    sizes.get(&a.path).copied().unwrap_or(0)
                } else {
                    a.size
                };
                let sb = if b.is_dir {
                    sizes.get(&b.path).copied().unwrap_or(0)
                } else {
                    b.size
                };
                let ord = sa
                    .cmp(&sb)
                    .then_with(|| fs_ops::compare_natural_ci(&a.name, &b.name));
                match order {
                    SortOrder::Asc => ord,
                    SortOrder::Desc => ord.reverse(),
                }
            });
        }

        // 0b. Git status worker
        if let Some((dir, status)) = self.git_worker.poll()
            && !self.tab().in_trash
            && self.tab().current_dir == dir
        {
            self.git_status = status;
        }

        // 0c. Remote / GVFS mounts worker
        while let Some(ev) = self.remote_worker.poll() {
            match ev {
                RemoteEvent::MountsUpdated(mounts) => {
                    self.remote_mounts = mounts;
                }
                RemoteEvent::Connected { uri, mount_path } => {
                    self.remote_worker.refresh();
                    if let Some(mp) = mount_path
                        && mp.is_dir()
                    {
                        self.navigate_to(mp, true);
                        self.status_msg = format!("Connected to {uri}");
                    } else {
                        self.status_msg = format!("Mounted {uri}");
                    }
                }
                RemoteEvent::Disconnected { target } => {
                    self.remote_worker.refresh();
                    self.status_msg = format!("Disconnected {target}");
                }
                RemoteEvent::Error(e) => {
                    self.status_msg = format!("Network error: {e}");
                }
            }
        }

        // 1. Preview worker
        if let Some(res) = self.preview_worker.poll()
            && res.generation == self.preview_gen
            && self.preview_path.as_ref() == Some(&res.path)
        {
            self.preview_modified = std::fs::metadata(&res.path)
                .ok()
                .and_then(|m| m.modified().ok());
            match res.data {
                PreviewData::Image {
                    width,
                    height,
                    rgba,
                    video_meta,
                } => {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("preview-{}", res.generation),
                        color_img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.preview_texture = Some(tex);
                    self.preview_data = PreviewData::Image {
                        width,
                        height,
                        rgba: Vec::new(),
                        video_meta,
                    };
                }
                PreviewData::Pdf {
                    page,
                    total_pages,
                    width,
                    height,
                    rgba,
                } => {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let tex = ctx.load_texture(
                        format!("preview-pdf-{}-{}", res.generation, page),
                        color_img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.preview_texture = Some(tex);
                    self.preview_data = PreviewData::Pdf {
                        page,
                        total_pages,
                        width,
                        height,
                        rgba: Vec::new(),
                    };
                }
                other => {
                    self.preview_texture = None;
                    self.preview_data = other;
                }
            }
        }

        // 2. Thumbnail worker
        let active_dir = self.tab().current_dir.clone();
        for thumb in self.thumb_worker.drain() {
            // Smart eviction: cap the cache without ever wiping in-flight
            // `Loading` entries and without thrashing the active tab's dir.
            while self.thumbs.len() >= MAX_CACHED_THUMBS {
                let victim = self
                    .thumbs
                    .iter()
                    .filter(|(p, c)| {
                        let not_loading = !matches!(c.state, ThumbState::Loading);
                        let not_active_dir = p.parent() != Some(active_dir.as_path());
                        not_loading && not_active_dir
                    })
                    .min_by_key(|(_, c)| match c.state {
                        ThumbState::Failed => 0,
                        ThumbState::Ready(_, _) => 1,
                        ThumbState::Loading => 2,
                    })
                    .map(|(p, _)| p.clone());
                if let Some(victim) = victim {
                    self.thumbs.remove(&victim);
                } else {
                    // Fall back: evict any non-Loading entry once we exceed
                    // 2 * MAX_CACHED_THUMBS, but never an in-flight Loading one.
                    if self.thumbs.len() <= 2 * MAX_CACHED_THUMBS {
                        break;
                    }
                    let victim = self
                        .thumbs
                        .iter()
                        .filter(|(_, c)| !matches!(c.state, ThumbState::Loading))
                        .min_by_key(|(_, c)| match c.state {
                            ThumbState::Failed => 0,
                            ThumbState::Ready(_, _) => 1,
                            ThumbState::Loading => 2,
                        })
                        .map(|(p, _)| p.clone());
                    if let Some(victim) = victim {
                        self.thumbs.remove(&victim);
                    } else {
                        break;
                    }
                }
            }
            match thumb {
                ThumbResult::Ready {
                    path,
                    width,
                    height,
                    rgba,
                    duration,
                } => {
                    let color_img = egui::ColorImage::from_rgba_unmultiplied(
                        [width as usize, height as usize],
                        &rgba,
                    );
                    let known_modified = self
                        .thumbs
                        .get(&path)
                        .and_then(|c| c.modified)
                        .or_else(|| {
                            std::fs::metadata(&path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                        });
                    let tex = ctx.load_texture(
                        format!("thumb-{}", path.display()),
                        color_img,
                        egui::TextureOptions::LINEAR,
                    );
                    self.thumbs.insert(
                        path,
                        CachedThumb {
                            modified: known_modified,
                            state: ThumbState::Ready(tex, duration),
                        },
                    );
                }
                ThumbResult::Failed { path } => {
                    let known_modified = self
                        .thumbs
                        .get(&path)
                        .and_then(|c| c.modified)
                        .or_else(|| {
                            std::fs::metadata(&path)
                                .ok()
                                .and_then(|m| m.modified().ok())
                        });
                    self.thumbs.insert(
                        path,
                        CachedThumb {
                            modified: known_modified,
                            state: ThumbState::Failed,
                        },
                    );
                }
            }
        }

        // 3. Live folder watcher
        if self.watcher.poll_changed() {
            self.reload_entries();
            // Live preview refresh: clear if the previewed file was deleted,
            // or force-refresh when its on-disk mtime changed.
            if let Some(path) = self.preview_path.clone() {
                if !path.exists() {
                    self.clear_preview();
                } else if let Ok(modified) = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    && self.preview_modified != Some(modified)
                {
                    self.preview_modified = Some(modified);
                    self.preview_path = None;
                    self.request_preview_for(path);
                }
            }
        }

        // 4. UDisks2 drive worker
        let mut mounted_target: Option<PathBuf> = None;
        for ev in self.drive_worker.drain() {
            match ev {
                DriveEvent::Updated(list) => {
                    self.drives = list;
                }
                DriveEvent::Mounted { mount_point, label } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Mounted {label} at {}", mount_point.display());
                    mounted_target = Some(mount_point);
                }
                DriveEvent::Unmounted { label } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Unmounted {label}");
                }
                DriveEvent::PoweredOff { label } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Safely removed {label}");
                }
                DriveEvent::Error(err) => {
                    self.busy_drive_objs.clear();
                    self.status_msg = err;
                }
            }
        }
        if let Some(mp) = mounted_target {
            self.navigate_to(mp, true);
        }

        // 5. XDG Portal worker
        if let Some(status) = self.portal_worker.poll() {
            self.status_msg = status.message;
        }

        // 6. Active background async copy/move transfer
        let finished_ev = self.active_transfer.as_mut().and_then(|t| t.poll());
        if let Some(TransferEvent::Finished {
            op,
            ok_count,
            skipped,
            cancelled,
            moved_pairs,
            last_error,
            target_dir,
        }) = finished_ev
        {
            self.active_transfer = None;
            self.conflict_apply_all = false;
            if !moved_pairs.is_empty() {
                self.undo_stack.push(UndoAction::Moved { pairs: moved_pairs });
                if self.undo_stack.len() > 25 {
                    self.undo_stack.remove(0);
                }
            }
            if op == TransferOp::Move
                && last_error.is_none()
                && !cancelled
                && self
                    .clipboard
                    .as_ref()
                    .is_some_and(|c| c.mode == ClipboardMode::Cut)
            {
                self.clipboard = None;
            }
            self.reload_all_panes();
            let verb = if op == TransferOp::Copy { "Copied" } else { "Moved" };
            let target_name = target_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| target_dir.display().to_string());
            let mut summary = format!("{verb} {ok_count} item(s) to {target_name}");
            if skipped > 0 {
                summary.push_str(&format!(" ({skipped} skipped)"));
            }
            if cancelled {
                summary.push_str(" [Cancelled]");
            }
            if let Some(err) = last_error {
                summary.push_str(&format!("; error: {err}"));
            }
            self.status_msg = summary;
        }
    }

    fn handle_os_dropped_files(&mut self, ctx: &egui::Context) {
        let (dropped, shift_held) =
            ctx.input(|i| (i.raw.dropped_files.clone(), i.modifiers.shift));
        if dropped.is_empty() {
            return;
        }
        let paths: Vec<PathBuf> = dropped
            .into_iter()
            .map(|f| f.path().to_path_buf())
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        if paths.is_empty() {
            return;
        }
        let target_dir = self.tab().current_dir.clone();
        self.transfer_paths(&paths, &target_dir, !shift_held);
    }

    fn transfer_paths(&mut self, paths: &[PathBuf], target_dir: &Path, is_copy: bool) {
        if !target_dir.is_dir() {
            self.status_msg = format!("Drop target is not a directory: {}", target_dir.display());
            return;
        }
        if paths.is_empty() {
            return;
        }
        if self.active_transfer.is_some() {
            self.status_msg = "A file transfer is already in progress".to_owned();
            return;
        }
        let op = if is_copy {
            TransferOp::Copy
        } else {
            TransferOp::Move
        };
        self.conflict_apply_all = false;
        self.active_transfer = Some(ActiveTransfer::spawn(
            op,
            paths.to_vec(),
            target_dir.to_path_buf(),
            self.egui_ctx.clone(),
        ));
        let verb = if is_copy { "Copying" } else { "Moving" };
        self.status_msg = format!("{verb} {} item(s)...", paths.len());
    }

    fn transfer_selected_to_other_pane(&mut self, is_copy: bool) {
        let Some(target_dir) = self.other_pane_dir() else {
            return;
        };
        let paths = self.selected_paths();
        if paths.is_empty() {
            self.status_msg = "Select items to transfer to the other pane".to_owned();
            return;
        }
        self.transfer_paths(&paths, &target_dir, is_copy);
    }

    fn primary_selected_entry(&self) -> Option<&FileEntry> {
        let tab = self.tab();
        if let Some(idx) = tab.last_selected_idx
            && let Some(entry) = tab.entries.get(idx)
            && tab.selected.contains(&entry.path)
        {
            return Some(entry);
        }
        tab.entries.iter().find(|e| tab.selected.contains(&e.path))
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let tab = self.tab();
        tab.entries
            .iter()
            .filter(|e| tab.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect()
    }

    fn drag_paths_for(&self, path: &Path) -> Vec<PathBuf> {
        if self.tab().selected.contains(path) {
            self.selected_paths()
        } else {
            vec![path.to_path_buf()]
        }
    }

    fn select_row(&mut self, idx: usize, modifiers: egui::Modifiers) {
        let path = {
            let tab = self.tab_mut();
            let Some(entry) = tab.entries.get(idx) else {
                return;
            };
            let path = entry.path.clone();

            if modifiers.shift
                && let Some(anchor) = tab.last_selected_idx
            {
                let (start, end) = if anchor <= idx {
                    (anchor, idx)
                } else {
                    (idx, anchor)
                };
                if !modifiers.ctrl {
                    tab.selected.clear();
                }
                for i in start..=end {
                    if let Some(e) = tab.entries.get(i) {
                        tab.selected.insert(e.path.clone());
                    }
                }
            } else if modifiers.ctrl {
                if !tab.selected.remove(&path) {
                    tab.selected.insert(path.clone());
                }
                tab.last_selected_idx = Some(idx);
            } else {
                tab.selected.clear();
                tab.selected.insert(path.clone());
                tab.last_selected_idx = Some(idx);
            }
            path
        };

        self.request_preview_for(path);
    }

    fn open_entry(&mut self, entry: &FileEntry) {
        if entry.is_dir {
            self.navigate_to(entry.path.clone(), true);
        } else {
            self.portal_worker.open_file(entry.path.clone(), false);
            self.status_msg = format!("Opening {}...", entry.name);
        }
    }

    fn open_entry_with(&mut self, entry: &FileEntry) {
        self.open_entry_with_mode(entry, false);
    }

    fn open_choose_default_app(&mut self, entry: &FileEntry) {
        self.open_entry_with_mode(entry, true);
    }

    fn open_entry_with_mode(&mut self, entry: &FileEntry, default_mode: bool) {
        if entry.is_dir {
            return;
        }
        let targets = {
            let sel = self.selected_paths();
            if sel.contains(&entry.path) && !sel.is_empty() {
                sel
            } else {
                vec![entry.path.clone()]
            }
        };
        let mime = open_with::detect_mime_type(&entry.path);
        let apps = open_with::discover_apps_for_mime(&mime);
        self.open_floating(FloatingKind::OpenWith {
            targets,
            mime,
            apps,
            filter: String::new(),
            custom_cmd: String::new(),
            set_as_default: default_mode,
            default_mode,
        });
    }

    fn open_settings_modal(&mut self, tab: SettingsTab) {
        if let Some(pos) = self
            .floating_windows
            .iter()
            .position(|w| matches!(w.kind, FloatingKind::Settings { .. }))
        {
            let mut win = self.floating_windows.remove(pos);
            if let FloatingKind::Settings { tab: t } = &mut win.kind {
                *t = tab;
            }
            self.floating_windows.push(win);
        } else {
            self.open_floating(FloatingKind::Settings { tab });
        }
    }

    fn open_custom_actions_modal(&mut self) {
        self.open_floating_singleton(
            FloatingKind::CustomActions {
                editing_idx: None,
                name: String::new(),
                command: String::new(),
                pattern: "*".to_owned(),
                on_dirs: true,
                on_files: true,
            },
            |k| matches!(k, FloatingKind::CustomActions { .. }),
        );
    }

    fn save_custom_actions(&self) {
        if let Some(path) = &self.custom_actions_path {
            let _ = custom_actions::save_actions_to(path, &self.custom_actions);
        }
    }

    fn open_compress_modal(&mut self, targets: Vec<PathBuf>) {
        if targets.is_empty() {
            return;
        }
        let base_dir = self.tab().current_dir.clone();
        let archive_name = if targets.len() == 1 {
            targets[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "archive".to_owned())
        } else {
            "archive".to_owned()
        };
        self.open_floating(FloatingKind::Compress {
            base_dir,
            targets,
            archive_name,
            format: ArchiveFormat::Zip,
        });
    }

    fn open_archive_peek(&mut self, archive_path: PathBuf) {
        match archives::list_archive_contents(&archive_path, 500) {
            Ok(entries) => {
                self.open_floating(FloatingKind::ArchivePeek {
                    archive_path,
                    entries,
                    error: None,
                    filter: String::new(),
                });
            }
            Err(err) => {
                self.open_floating(FloatingKind::ArchivePeek {
                    archive_path,
                    entries: Vec::new(),
                    error: Some(err),
                    filter: String::new(),
                });
            }
        }
    }

    fn open_connect_server_modal(&mut self) {
        self.open_floating_singleton(
            FloatingKind::ConnectServer {
                uri: String::new(),
                error: None,
                focus_next: true,
            },
            |k| matches!(k, FloatingKind::ConnectServer { .. }),
        );
    }

    fn copy_selected(&mut self, mode: ClipboardMode) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let count = paths.len();
        self.clipboard = Some(Clipboard { mode, paths });
        let verb = if mode == ClipboardMode::Copy {
            "Copied"
        } else {
            "Cut"
        };
        self.status_msg = format!("{verb} {count} item(s)");
    }

    fn paste_clipboard(&mut self) {
        if self.tab().in_trash {
            return;
        }
        let Some(clip) = self.clipboard.as_ref() else {
            return;
        };
        let is_copy = clip.mode == ClipboardMode::Copy;
        let paths = clip.paths.clone();
        let target_dir = self.tab().current_dir.clone();
        self.transfer_paths(&paths, &target_dir, is_copy);
    }

    fn paste_as_symlink(&mut self) {
        if self.tab().in_trash {
            return;
        }
        let Some(clip) = self.clipboard.as_ref() else {
            return;
        };
        let paths = clip.paths.clone();
        let target_dir = self.tab().current_dir.clone();
        let mut ok_count = 0usize;
        let mut last_err = None;
        for src in &paths {
            let Some(name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let dst = fs_ops::unique_destination(&target_dir, &format!("{name} (link)"));
            match fs_ops::create_symlink(src, &dst) {
                Ok(()) => ok_count += 1,
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        self.reload_all_panes();
        self.status_msg = match last_err {
            Some(err) => format!("Linked {ok_count} item(s); error: {err}"),
            None => format!("Created {ok_count} symlink(s)"),
        };
    }

    fn trash_selected(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let mut trashed = 0usize;
        let mut last_err = None;
        for p in &paths {
            match fs_ops::trash_item(p) {
                Ok(()) => trashed += 1,
                Err(e) => last_err = Some(e),
            }
        }
        self.tab_mut().selected.clear();
        self.clear_preview();
        self.trash_count = trash_ops::trash_item_count();
        self.reload_all_panes();
        self.status_msg = match last_err {
            Some(err) => format!("Moved {trashed} to Trash; error: {err}"),
            None => format!("Moved {trashed} item(s) to Trash"),
        };
    }

    fn start_rename_selected(&mut self) {
        if self.tab().in_trash {
            return;
        }
        let selected = self.selected_paths();
        if selected.len() >= 2 {
            self.open_floating(FloatingKind::BulkRename {
                targets: selected,
                config: BulkRenameConfig::default(),
            });
        } else if let Some(entry) = self.primary_selected_entry().cloned() {
            if self.prefs.inline_rename_enabled {
                let pane = self.active_pane;
                self.start_inline_rename(pane, entry);
            } else {
                self.modal = Some(Modal::Rename {
                    target: entry.path,
                    new_name: entry.name,
                });
            }
        }
    }

    fn has_blocking_modal(&self) -> bool {
        self.modal.is_some()
            || self.inline_rename.is_some()
            || self
                .active_transfer
                .as_ref()
                .is_some_and(|t| t.pending_conflict.is_some())
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        // Mouse Back / Forward side buttons work anywhere (even if a text box had focus)
        let (mouse_back, mouse_fwd, ctrl_scroll) = ctx.input(|i| {
            let back = i.pointer.button_pressed(egui::PointerButton::Extra1);
            let fwd = i.pointer.button_pressed(egui::PointerButton::Extra2);
            let scroll = if i.modifiers.ctrl && i.smooth_scroll_delta.y.abs() > 0.1 {
                i.smooth_scroll_delta.y
            } else {
                0.0
            };
            (back, fwd, scroll)
        });
        if mouse_back && !self.has_blocking_modal() {
            self.go_back();
        }
        if mouse_fwd && !self.has_blocking_modal() {
            self.go_forward();
        }
        if ctrl_scroll != 0.0 && !self.has_blocking_modal() && self.view_mode == ViewMode::Grid {
            let delta = if ctrl_scroll > 0.0 { 12.0 } else { -12.0 };
            self.thumb_size = (self.thumb_size + delta).clamp(72.0, 220.0);
            self.save_prefs();
        }

        if self.has_blocking_modal() || ctx.egui_wants_keyboard_input() {
            return;
        }

        // Auto-expire type-ahead buffer after 1.2s of inactivity
        if let Some(t) = self.type_ahead_time
            && t.elapsed().as_millis() > 1200
        {
            self.type_ahead_buf.clear();
            self.type_ahead_time = None;
        }

        let mut actions = ShortcutActions::default();
        let mut typed_chars = String::new();
        ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let shift = i.modifiers.shift;
            let alt = i.modifiers.alt;
            actions.shift_held = shift;

            if !ctrl && !alt {
                for ev in &i.events {
                    if let egui::Event::Text(text) = ev {
                        for ch in text.chars() {
                            if !ch.is_control() && ch != '/' {
                                typed_chars.push(ch);
                            }
                        }
                    }
                }
            }

            if i.key_pressed(egui::Key::F3) {
                actions.toggle_split = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::S) {
                actions.select_pattern = true;
            }

            if ctrl && shift && i.key_pressed(egui::Key::T) {
                actions.reopen_tab = true;
            } else if ctrl && !shift && i.key_pressed(egui::Key::T) {
                actions.new_tab = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::W) {
                actions.close_tab = true;
            }
            if ctrl && i.key_pressed(egui::Key::Tab) {
                actions.cycle_tab = Some(shift);
            }
            if ctrl && i.key_pressed(egui::Key::PageDown) {
                actions.cycle_tab = Some(false);
            }
            if ctrl && i.key_pressed(egui::Key::PageUp) {
                actions.cycle_tab = Some(true);
            }
            if alt && !ctrl {
                for (idx, k) in [
                    egui::Key::Num1,
                    egui::Key::Num2,
                    egui::Key::Num3,
                    egui::Key::Num4,
                    egui::Key::Num5,
                    egui::Key::Num6,
                    egui::Key::Num7,
                    egui::Key::Num8,
                    egui::Key::Num9,
                ]
                .iter()
                .enumerate()
                {
                    if i.key_pressed(*k) {
                        actions.jump_tab = Some(idx);
                    }
                }
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Num1) {
                actions.view_mode = Some(ViewMode::List);
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Num2) {
                actions.view_mode = Some(ViewMode::Grid);
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Num3) {
                actions.view_mode = Some(ViewMode::Compact);
            }
            if (ctrl && !shift && i.key_pressed(egui::Key::L))
                || (alt && !ctrl && i.key_pressed(egui::Key::D))
                || i.key_pressed(egui::Key::F6)
            {
                actions.edit_path = true;
            }
            if (ctrl && !shift && i.key_pressed(egui::Key::F))
                || (!ctrl && !alt && !shift && i.key_pressed(egui::Key::Slash))
            {
                actions.focus_filter = true;
            }
            if ctrl && shift && i.key_pressed(egui::Key::F) {
                actions.recursive_search = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::H) {
                actions.toggle_hidden = true;
            }
            if ctrl && alt && i.key_pressed(egui::Key::N) {
                actions.new_file = true;
            } else if ctrl && i.key_pressed(egui::Key::N) {
                actions.new_folder = true;
            }
            if ctrl && shift && i.key_pressed(egui::Key::C) {
                actions.copy_path = true;
            } else if ctrl && !shift && i.key_pressed(egui::Key::C) {
                actions.copy = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::X) {
                actions.cut = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::V) {
                actions.paste = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::A) {
                actions.select_all = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::I) {
                actions.invert_selection = true;
            }
            if ctrl && shift && i.key_pressed(egui::Key::D) {
                actions.duplicate = true;
            } else if ctrl && !shift && i.key_pressed(egui::Key::D) {
                actions.bookmark = true;
            }
            if ctrl && !shift && i.key_pressed(egui::Key::Z) {
                actions.undo = true;
            }
            if (ctrl && !shift && i.key_pressed(egui::Key::B)) || i.key_pressed(egui::Key::F9) {
                actions.toggle_sidebar = true;
            }
            if (ctrl && !shift && i.key_pressed(egui::Key::P)) || i.key_pressed(egui::Key::F11) {
                actions.toggle_preview = true;
            }
            if ctrl && shift && i.key_pressed(egui::Key::P) {
                actions.command_palette = true;
            }
            if !ctrl && !alt && !shift && i.key_pressed(egui::Key::Space) && self.type_ahead_buf.is_empty() {
                actions.quick_look = true;
            }
            if ctrl && shift && i.key_pressed(egui::Key::M) {
                actions.cycle_theme = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Comma) {
                actions.open_settings = true;
            }
            if i.key_pressed(egui::Key::F4) {
                actions.open_terminal = true;
            }
            if i.key_pressed(egui::Key::F1) {
                actions.shortcuts_help = true;
            }
            if i.key_pressed(egui::Key::F5) || (ctrl && !shift && i.key_pressed(egui::Key::R)) {
                actions.refresh = true;
            }
            if i.key_pressed(egui::Key::F2) {
                actions.rename = true;
            }
            if i.key_pressed(egui::Key::Delete) {
                actions.delete = Some(shift);
            }
            if ctrl && (i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals)) {
                actions.zoom_delta = 16.0;
            }
            if ctrl && i.key_pressed(egui::Key::Minus) {
                actions.zoom_delta = -16.0;
            }
            if ctrl && i.key_pressed(egui::Key::Num0) {
                actions.zoom_reset = true;
            }
            if alt && i.key_pressed(egui::Key::ArrowLeft) {
                actions.back = true;
            }
            if alt && i.key_pressed(egui::Key::ArrowRight) {
                actions.forward = true;
            }
            if alt && i.key_pressed(egui::Key::ArrowUp) {
                actions.up = true;
            } else if !ctrl && !alt && i.key_pressed(egui::Key::Backspace) {
                if !self.type_ahead_buf.is_empty() {
                    actions.type_ahead_backspace = true;
                } else {
                    actions.up = true;
                }
            }
            if alt && i.key_pressed(egui::Key::Home) {
                actions.go_home = true;
            }
            if alt && i.key_pressed(egui::Key::Enter) {
                actions.properties = true;
            } else if !alt && i.key_pressed(egui::Key::Enter) {
                actions.open = true;
            }
            if !alt && i.key_pressed(egui::Key::ArrowDown) {
                actions.arrow_down = true;
            }
            if !alt && i.key_pressed(egui::Key::ArrowUp) {
                actions.arrow_up = true;
            }
            if !alt && i.key_pressed(egui::Key::ArrowLeft) {
                actions.arrow_left = true;
            }
            if !alt && i.key_pressed(egui::Key::ArrowRight) {
                actions.arrow_right = true;
            }
            if !alt && i.key_pressed(egui::Key::Home) {
                actions.home = true;
            }
            if !alt && i.key_pressed(egui::Key::End) {
                actions.end = true;
            }
            if !ctrl && i.key_pressed(egui::Key::PageUp) {
                actions.page_up = true;
            }
            if !ctrl && i.key_pressed(egui::Key::PageDown) {
                actions.page_down = true;
            }
            if i.key_pressed(egui::Key::Escape) {
                actions.escape = true;
            }
        });

        if actions.toggle_split {
            self.toggle_split_view();
        }
        if actions.select_pattern && !self.tab().in_trash {
            self.modal = Some(Modal::SelectPattern {
                pattern: "*".to_owned(),
            });
        }
        if actions.type_ahead_backspace {
            self.type_ahead_buf.pop();
            if self.type_ahead_buf.is_empty() {
                self.type_ahead_time = None;
            } else {
                self.type_ahead_time = Some(Instant::now());
            }
        }
        if !typed_chars.is_empty() && !self.tab().in_trash && self.prefs.enable_type_ahead {
            // Avoid leading space triggering jump
            if !(self.type_ahead_buf.is_empty() && typed_chars.trim().is_empty()) {
                self.type_ahead_buf.push_str(&typed_chars);
                self.type_ahead_time = Some(Instant::now());
                let q = self.type_ahead_buf.to_lowercase();
                let found_idx = self
                    .tab()
                    .entries
                    .iter()
                    .position(|e| e.name.to_lowercase().starts_with(&q))
                    .or_else(|| {
                        self.tab()
                            .entries
                            .iter()
                            .position(|e| e.name.to_lowercase().contains(&q))
                    });
                if let Some(idx) = found_idx {
                    self.select_row(idx, egui::Modifiers::NONE);
                    self.scroll_to_selection = true;
                }
            }
        }
        if actions.new_tab {
            let dir = self.tab().current_dir.clone();
            self.open_new_tab(dir);
        }
        if actions.reopen_tab {
            self.reopen_closed_tab();
        }
        if actions.close_tab {
            self.close_tab(self.active_tab);
        }
        if let Some(backwards) = actions.cycle_tab {
            self.cycle_tab(backwards);
        }
        if let Some(idx) = actions.jump_tab {
            let target = if idx == 8 {
                self.tabs.len().saturating_sub(1)
            } else {
                idx
            };
            if target < self.tabs.len() {
                self.switch_tab(target);
            }
        }
        if let Some(vm) = actions.view_mode {
            self.set_view_mode(vm);
        }
        if actions.command_palette {
            self.open_command_palette();
        }
        if actions.quick_look && !self.is_quick_look_open() {
            self.open_quick_look();
        }
        if actions.edit_path {
            let tab = self.tab_mut();
            tab.editing_path = true;
            tab.focus_path_next = true;
        }
        if actions.focus_filter {
            self.focus_filter_next = true;
        }
        if actions.recursive_search {
            self.open_search_window();
        }
        let in_trash = self.tab().in_trash;
        if actions.toggle_hidden {
            self.show_hidden = !self.show_hidden;
            self.reload_all_panes();
            self.save_prefs();
        }
        if actions.new_folder && !in_trash {
            self.modal = Some(Modal::NewFolder {
                name: String::new(),
            });
        }
        if actions.new_file && !in_trash {
            self.modal = Some(Modal::NewFile {
                name: String::new(),
            });
        }
        if actions.copy && !in_trash {
            self.copy_selected(ClipboardMode::Copy);
        }
        if actions.copy_path {
            let paths = self.selected_paths();
            if !paths.is_empty() {
                let text = paths
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                ctx.copy_text(text);
                self.status_msg = format!("Copied {} path(s)", paths.len());
            } else if !in_trash {
                let cur = self.tab().current_dir.display().to_string();
                ctx.copy_text(cur.clone());
                self.status_msg = format!("Copied current path: {cur}");
            }
        }
        if actions.cut && !in_trash {
            self.copy_selected(ClipboardMode::Cut);
        }
        if actions.paste && !in_trash {
            self.paste_clipboard();
        }
        if actions.select_all {
            let tab = self.tab_mut();
            if tab.in_trash {
                tab.trash_selected = tab.trash_items.iter().map(|i| i.trashed_path.clone()).collect();
            } else {
                tab.selected = tab.entries.iter().map(|e| e.path.clone()).collect();
            }
        }
        if actions.invert_selection && !in_trash {
            self.invert_selection();
        }
        if actions.duplicate && !in_trash {
            self.duplicate_selected();
        }
        if actions.bookmark && !in_trash {
            self.toggle_bookmark_current();
        }
        if actions.undo {
            self.undo_last();
        }
        if actions.toggle_sidebar {
            self.show_sidebar = !self.show_sidebar;
            self.save_prefs();
        }
        if actions.toggle_preview {
            self.show_preview = !self.show_preview;
            if self.show_preview {
                self.sync_preview_to_selection();
            }
            self.save_prefs();
        }
        if actions.cycle_theme {
            let next = self.theme.next();
            self.set_theme(ctx, next);
        }
        if actions.open_settings {
            self.open_settings_modal(SettingsTab::Appearance);
        }
        if actions.open_terminal {
            self.open_terminal_here();
        }
        if actions.shortcuts_help {
            self.open_shortcuts_help();
        }
        if actions.zoom_delta != 0.0 {
            self.thumb_size = (self.thumb_size + actions.zoom_delta).clamp(72.0, 220.0);
            self.save_prefs();
            self.status_msg = format!("Grid size: {:.0}px", self.thumb_size);
        }
        if actions.zoom_reset {
            self.thumb_size = 112.0;
            self.save_prefs();
            self.status_msg = "Grid size reset (112px)".to_owned();
        }
        if actions.refresh {
            self.reload_all_panes();
            self.drive_worker.refresh();
            self.status_msg = "Refreshed".to_owned();
        }
        if actions.rename {
            self.start_rename_selected();
        }
        if let Some(permanent) = actions.delete
            && !in_trash
        {
            let targets = self.selected_paths();
            if !targets.is_empty() {
                if permanent {
                    if self.prefs.confirm_permanent_delete {
                        self.modal = Some(Modal::ConfirmPermanentDelete { targets });
                    } else {
                        for t in &targets {
                            let _ = fs_ops::delete_permanently(t);
                        }
                        self.tab_mut().selected.clear();
                        self.clear_preview();
                        self.reload_entries();
                        self.status_msg = format!("Permanently deleted {} item(s)", targets.len());
                    }
                } else if self.prefs.confirm_trash {
                    self.modal = Some(Modal::ConfirmTrash { targets });
                } else {
                    self.trash_selected();
                }
            }
        }
        if actions.back {
            self.go_back();
        }
        if actions.forward {
            self.go_forward();
        }
        if actions.up {
            self.go_up();
        }
        if actions.go_home
            && let Some(home) = dirs::home_dir()
        {
            self.navigate_to(home, true);
        }
        if actions.escape && !self.is_quick_look_open() {
            if !self.type_ahead_buf.is_empty() {
                self.type_ahead_buf.clear();
                self.type_ahead_time = None;
            } else if !self.tab().filter.is_empty() {
                self.tab_mut().filter.clear();
                self.reload_entries();
            } else if self.tab().in_trash && !self.tab().trash_selected.is_empty() {
                self.tab_mut().trash_selected.clear();
            } else if !self.tab().selected.is_empty() {
                self.tab_mut().selected.clear();
                self.clear_preview();
            }
        }
        if actions.properties
            && let Some(entry) = self.primary_selected_entry().cloned()
        {
            self.open_properties_for(entry);
        }

        let sel_mods = if actions.shift_held {
            egui::Modifiers::SHIFT
        } else {
            egui::Modifiers::NONE
        };
        let is_multi_col = matches!(self.view_mode, ViewMode::Grid | ViewMode::Compact);
        let grid_step = if is_multi_col {
            self.tab().last_grid_cols.max(1)
        } else {
            1
        };
        if actions.arrow_down && !self.tab().entries.is_empty() {
            let len = self.tab().entries.len();
            let next = self
                .tab()
                .last_selected_idx
                .map(|idx| (idx + grid_step).min(len - 1))
                .unwrap_or(0);
            self.select_row(next, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.arrow_up && !self.tab().entries.is_empty() {
            let prev = self
                .tab()
                .last_selected_idx
                .map(|idx| idx.saturating_sub(grid_step))
                .unwrap_or(0);
            self.select_row(prev, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.arrow_left && !self.tab().entries.is_empty() && is_multi_col
        {
            let prev = self
                .tab()
                .last_selected_idx
                .map(|idx| idx.saturating_sub(1))
                .unwrap_or(0);
            self.select_row(prev, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.arrow_right && !self.tab().entries.is_empty() && is_multi_col
        {
            let len = self.tab().entries.len();
            let next = self
                .tab()
                .last_selected_idx
                .map(|idx| (idx + 1).min(len - 1))
                .unwrap_or(0);
            self.select_row(next, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.home && !self.tab().entries.is_empty() {
            self.select_row(0, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.end && !self.tab().entries.is_empty() {
            let len = self.tab().entries.len();
            self.select_row(len - 1, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.page_up && !self.tab().entries.is_empty() {
            let step = 15 * grid_step;
            let prev = self
                .tab()
                .last_selected_idx
                .map(|idx| idx.saturating_sub(step))
                .unwrap_or(0);
            self.select_row(prev, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.page_down && !self.tab().entries.is_empty() {
            let step = 15 * grid_step;
            let len = self.tab().entries.len();
            let next = self
                .tab()
                .last_selected_idx
                .map(|idx| (idx + step).min(len - 1))
                .unwrap_or(0);
            self.select_row(next, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.open
            && let Some(entry) = self.primary_selected_entry().cloned()
        {
            self.open_entry(&entry);
        }
    }

    fn render_tab_bar(&mut self, ui: &mut egui::Ui) {
        let mut switch_to: Option<usize> = None;
        let mut close_idx: Option<usize> = None;
        let mut pin_idx: Option<usize> = None;
        let mut dup_idx: Option<usize> = None;
        let mut close_others_idx: Option<usize> = None;
        let mut close_right_idx: Option<usize> = None;
        let mut reopen_closed = false;
        let mut reorder: Option<(usize, usize)> = None;
        let mut add_tab = false;
        let tab_count = self.tabs.len();
        let has_closed = !self.closed_tabs.is_empty();

        let pal = theme::palette(self.theme);
        ui.horizontal(|ui| {
            for (idx, tab) in self.tabs.iter().enumerate() {
                let is_active = idx == self.active_tab;
                let is_pinned = tab.pinned;
                let fill = if is_active {
                    pal.primary_container
                } else {
                    pal.surface_low
                };
                let stroke = if is_active {
                    egui::Stroke::new(1.0, pal.accent)
                } else {
                    egui::Stroke::new(0.75, pal.outline_variant)
                };
                let frame_resp = egui::Frame::new()
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(12, 5))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if is_pinned {
                                let (pr, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                                icons::paint_ui_icon(
                                    ui.painter(),
                                    pr,
                                    UiIcon::Pin,
                                    if is_active { pal.on_primary_container } else { pal.accent },
                                );
                            }
                            let title = tab.title();
                            let title_text = if is_active {
                                egui::RichText::new(title)
                                    .font(theme::semibold_font(13.5))
                                    .color(pal.on_primary_container)
                            } else {
                                egui::RichText::new(title).color(pal.text_muted)
                            };
                            let label_resp = ui
                                .add(
                                    egui::Label::new(title_text)
                                        .sense(egui::Sense::click_and_drag()),
                                )
                                .on_hover_text(tab.current_dir.display().to_string());

                            if label_resp.drag_started() {
                                label_resp.dnd_set_drag_payload(TabDragPayload { idx });
                            }
                            if let Some(payload) = label_resp.dnd_release_payload::<TabDragPayload>()
                                && payload.idx != idx
                            {
                                reorder = Some((payload.idx, idx));
                            }
                            if label_resp.clicked() {
                                switch_to = Some(idx);
                            }
                            if label_resp.middle_clicked() && tab_count > 1 && !is_pinned {
                                close_idx = Some(idx);
                            }
                            label_resp.context_menu(|ui| {
                                if ui.button(if is_pinned { "Unpin Tab" } else { "Pin Tab" }).clicked() {
                                    pin_idx = Some(idx);
                                    ui.close();
                                }
                                if ui.button("Duplicate Tab").clicked() {
                                    dup_idx = Some(idx);
                                    ui.close();
                                }
                                ui.separator();
                                if ui.add_enabled(tab_count > 1, egui::Button::new("Close Other Tabs")).clicked() {
                                    close_others_idx = Some(idx);
                                    ui.close();
                                }
                                if ui.add_enabled(idx + 1 < tab_count, egui::Button::new("Close Tabs to Right")).clicked() {
                                    close_right_idx = Some(idx);
                                    ui.close();
                                }
                                if has_closed && ui.button("Reopen Closed Tab (Ctrl+Shift+T)").clicked() {
                                    reopen_closed = true;
                                    ui.close();
                                }
                            });

                            if tab_count > 1 && !is_pinned {
                                let (cr, cresp) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::click());
                                if cresp.hovered() {
                                    ui.painter().rect_filled(cr, 5.0, pal.surface_highest);
                                }
                                icons::paint_ui_icon(
                                    ui.painter(),
                                    egui::Rect::from_center_size(cr.center(), egui::vec2(12.0, 12.0)),
                                    UiIcon::Close,
                                    if cresp.hovered() { pal.danger } else { pal.text_muted },
                                );
                                if cresp.on_hover_text("Close tab (Ctrl+W)").clicked() {
                                    close_idx = Some(idx);
                                }
                            }
                        });
                    });
                if frame_resp.response.dnd_hover_payload::<TabDragPayload>().is_some() {
                    ui.painter().rect_stroke(
                        frame_resp.response.rect.expand(1.5),
                        10.0,
                        egui::Stroke::new(1.5, pal.accent),
                        egui::StrokeKind::Outside,
                    );
                }
                if let Some(payload) = frame_resp.response.dnd_release_payload::<TabDragPayload>()
                    && payload.idx != idx
                {
                    reorder = Some((payload.idx, idx));
                }
            }

            // Material 3 FAB-styled "+ New Tab" button
            let (fab_rect, fab_resp) =
                ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
            theme::paint_fab(ui.painter(), fab_rect, &pal, fab_resp.hovered());
            ui.painter().text(
                fab_rect.center(),
                egui::Align2::CENTER_CENTER,
                "+",
                egui::FontId::proportional(16.0),
                pal.on_primary_container,
            );
            if fab_resp.on_hover_text("New tab (Ctrl+T)").clicked() {
                add_tab = true;
            }

            let rem = ui.available_size();
            if rem.x > 8.0 {
                let (_, empty_resp) = ui.allocate_exact_size(
                    egui::vec2(rem.x, rem.y.max(22.0)),
                    egui::Sense::click(),
                );
                if empty_resp.double_clicked() {
                    add_tab = true;
                }
            }
        });

        if let Some((from, to)) = reorder {
            self.reorder_tab(from, to);
        } else if let Some(idx) = pin_idx {
            self.toggle_pin_tab(idx);
        } else if let Some(idx) = dup_idx {
            self.duplicate_tab(idx);
        } else if let Some(idx) = close_others_idx {
            self.close_other_tabs(idx);
        } else if let Some(idx) = close_right_idx {
            self.close_tabs_to_right(idx);
        } else if reopen_closed {
            self.reopen_closed_tab();
        } else if let Some(idx) = close_idx {
            self.close_tab(idx);
        } else if let Some(idx) = switch_to {
            self.switch_tab(idx);
        }
        if add_tab {
            let dir = self.tab().current_dir.clone();
            self.open_new_tab(dir);
        }
    }

    fn render_toolbar(&mut self, ui: &mut egui::Ui) {
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let mut open_tab_dir: Option<PathBuf> = None;
        let pal = theme::palette(self.theme);

        // Row 1: Navigation buttons + Breadcrumb / Path bar + Quick Filter
        ui.horizontal(|ui| {
            let can_back = self.tab().in_trash || !self.tab().history_back.is_empty();
            let can_forward = !self.tab().in_trash && !self.tab().history_forward.is_empty();

            if icon_toggle_button(ui, self.show_sidebar, UiIcon::Sidebar, &pal)
                .on_hover_text("Toggle sidebar (Ctrl+B / F9)")
                .clicked()
            {
                self.show_sidebar = !self.show_sidebar;
                self.save_prefs();
            }
            if icon_button(ui, can_back, UiIcon::Back, &pal)
                .on_hover_text("Back (Alt+Left / Mouse Back)")
                .clicked()
            {
                self.go_back();
            }
            if icon_button(ui, can_forward, UiIcon::Forward, &pal)
                .on_hover_text("Forward (Alt+Right / Mouse Forward)")
                .clicked()
            {
                self.go_forward();
            }
            if icon_button(ui, true, UiIcon::Up, &pal)
                .on_hover_text("Parent folder (Backspace / Alt+Up)")
                .clicked()
            {
                self.go_up();
            }
            if icon_button(ui, true, UiIcon::Refresh, &pal)
                .on_hover_text("Refresh (F5 / Ctrl+R)")
                .clicked()
            {
                self.reload_all_panes();
                self.drive_worker.refresh();
            }

            ui.separator();

            let avail_mid = (ui.available_width() - 185.0).max(120.0);
            if self.tab().in_trash {
                egui::Frame::new()
                    .fill(pal.bg_surface)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .corner_radius(7.0)
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.set_min_width(avail_mid.min(260.0));
                        ui.horizontal(|ui| {
                            let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                            icons::paint_ui_icon(ui.painter(), ir, UiIcon::Trash, pal.accent);
                            ui.strong("Trash");
                            ui.weak(format!("({} items)", self.tab().trash_items.len()));
                        });
                    });
            } else if self.tab().editing_path {
                let mut navigate_target: Option<PathBuf> = None;
                {
                    let tab = self.tab_mut();
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.path_input)
                            .desired_width(avail_mid)
                            .hint_text("/path/to/folder"),
                    );
                    if tab.focus_path_next {
                        resp.request_focus();
                        tab.focus_path_next = false;
                    }
                    if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        navigate_target = Some(expand_tilde(&tab.path_input));
                    } else if ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        tab.editing_path = false;
                        tab.path_input = tab.current_dir.display().to_string();
                    }
                }
                if let Some(p) = navigate_target {
                    self.navigate_to(p, true);
                }
            } else {
                let mut target_crumb: Option<PathBuf> = None;
                let mut accum = PathBuf::new();
                let current_dir = self.tab().current_dir.clone();
                let show_hidden = self.show_hidden;
                let is_loading = self.tab().loading;
                let comp_count = current_dir.components().count();
                let bar_h = (ui.text_style_height(&egui::TextStyle::Button) + 12.0).max(30.0);
                let (bar_rect, bar_resp) = ui.allocate_exact_size(
                    egui::vec2(avail_mid, bar_h),
                    egui::Sense::hover(),
                );
                theme::paint_win11_breadcrumb_bar(
                    ui.painter(),
                    bar_rect,
                    &pal,
                    bar_resp.hovered(),
                );
                let inner_rect = bar_rect.shrink2(egui::vec2(8.0, 3.0));
                let item_h = (inner_rect.height() - 2.0).max(18.0);
                let edit_btn_w = 24.0;
                let scroll_rect = egui::Rect::from_min_max(
                    inner_rect.min,
                    egui::pos2((inner_rect.right() - edit_btn_w).max(inner_rect.left() + 40.0), inner_rect.bottom()),
                );
                let edit_rect = egui::Rect::from_min_max(
                    egui::pos2(scroll_rect.right(), inner_rect.top()),
                    inner_rect.max,
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(scroll_rect)
                        .layout(egui::Layout::left_to_right(egui::Align::Center)),
                    |ui| {
                        ui.spacing_mut().button_padding = egui::vec2(5.0, 1.0);
                        ui.spacing_mut().interact_size = egui::vec2(16.0, item_h);
                        ui.visuals_mut().widgets.hovered.expansion = 0.0;
                        ui.visuals_mut().widgets.hovered.corner_radius = egui::CornerRadius::same(6);
                        ui.visuals_mut().widgets.hovered.bg_stroke = egui::Stroke::NONE;
                        egui::ScrollArea::horizontal()
                            .id_salt(("breadcrumbs", self.tab().id))
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .show(ui, |ui| {
                                ui.horizontal_centered(|ui| {
                                    ui.spacing_mut().item_spacing.x = 1.0;
                                    for (i, comp) in current_dir.components().enumerate() {
                                        let parent_for_siblings = accum.clone();
                                        accum.push(comp.as_os_str());
                                        let label = if i == 0 {
                                            "/".to_owned()
                                        } else {
                                            comp.as_os_str().to_string_lossy().into_owned()
                                        };
                                        if i > 0 {
                                            let sib_parent = parent_for_siblings.clone();
                                            let cur_accum = accum.clone();
                                            let (chev_rect, chev_resp) = ui.allocate_exact_size(
                                                egui::vec2(16.0, item_h),
                                                egui::Sense::click(),
                                            );
                                            let popup_id = ui.make_persistent_id(("crumb_sib", self.tab().id, i));
                                            let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                                            if is_open || chev_resp.hovered() {
                                                ui.painter().rect_filled(
                                                    chev_rect,
                                                    5.0,
                                                    if is_open { pal.primary_container } else { pal.surface_highest },
                                                );
                                            }
                                            ui.painter().text(
                                                chev_rect.center(),
                                                egui::Align2::CENTER_CENTER,
                                                "›",
                                                egui::FontId::proportional(13.5),
                                                if is_open {
                                                    pal.on_primary_container
                                                } else if chev_resp.hovered() {
                                                    pal.text_primary
                                                } else {
                                                    pal.text_muted
                                                },
                                            );
                                            egui::Popup::menu(&chev_resp)
                                                .id(popup_id)
                                                .show(|ui| {
                                                    let siblings = dir_loader::list_sibling_subdirs(
                                                        &sib_parent,
                                                        show_hidden,
                                                        80,
                                                    );
                                                    if siblings.is_empty() {
                                                        ui.weak("No subfolders");
                                                    } else {
                                                        egui::ScrollArea::vertical()
                                                            .max_height(280.0)
                                                            .show(ui, |ui| {
                                                                for (sname, spath) in siblings {
                                                                    let is_cur = spath == cur_accum;
                                                                    if ui.selectable_label(is_cur, sname).clicked() {
                                                                        target_crumb = Some(spath);
                                                                        ui.close();
                                                                    }
                                                                }
                                                            });
                                                    }
                                                });
                                        }
                                        let is_last = i + 1 == comp_count;
                                        let crumb_text = if is_last {
                                            egui::RichText::new(label)
                                                .font(theme::semibold_font(13.5))
                                                .color(pal.text_primary)
                                        } else {
                                            egui::RichText::new(label).color(pal.text_muted)
                                        };
                                        let resp = ui.selectable_label(false, crumb_text).on_hover_text(
                                            "Click to open, Middle-click for new tab",
                                        );
                                        if resp.dnd_hover_payload::<DragPayload>().is_some() {
                                            ui.painter().rect_stroke(
                                                resp.rect.expand(2.0),
                                                4.0,
                                                egui::Stroke::new(1.5, pal.accent),
                                                egui::StrokeKind::Outside,
                                            );
                                        }
                                        if let Some(payload) =
                                            resp.dnd_release_payload::<DragPayload>()
                                        {
                                            drop_transfer = Some((
                                                payload.paths.clone(),
                                                accum.clone(),
                                                ctrl_held,
                                            ));
                                        }
                                        if resp.clicked() {
                                            target_crumb = Some(accum.clone());
                                        }
                                        if resp.middle_clicked() {
                                            open_tab_dir = Some(accum.clone());
                                        }
                                    }
                                    if is_loading {
                                        ui.add(egui::Spinner::new().size(13.0));
                                    }
                                });
                            });
                    },
                );
                ui.scope_builder(
                    egui::UiBuilder::new()
                        .max_rect(edit_rect)
                        .layout(egui::Layout::centered_and_justified(egui::Direction::LeftToRight)),
                    |ui| {
                        let edit_btn_rect = egui::Rect::from_center_size(
                            edit_rect.center(),
                            egui::vec2(22.0, item_h),
                        );
                        let edit_resp = ui
                            .interact(
                                edit_btn_rect,
                                ui.make_persistent_id(("crumb_edit", self.tab().id)),
                                egui::Sense::click(),
                            )
                            .on_hover_text("Edit path (Ctrl+L / Alt+D / F6)");
                        if edit_resp.hovered() {
                            ui.painter().rect_filled(edit_btn_rect, 5.0, pal.surface_highest);
                        }
                        ui.painter().text(
                            edit_btn_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            "✎",
                            egui::FontId::proportional(13.0),
                            if edit_resp.hovered() { pal.text_primary } else { pal.text_muted },
                        );
                        if edit_resp.clicked() {
                            let tab = self.tab_mut();
                            tab.editing_path = true;
                            tab.focus_path_next = true;
                        }
                    },
                );
                if let Some(p) = target_crumb {
                    self.navigate_to(p, true);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_bookmarked = !self.tab().in_trash && self.bookmarks.contains(&self.tab().current_dir);
                let (bm_rect, bm_resp) =
                    ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
                let bm_bg = if is_bookmarked {
                    pal.primary_container
                } else if bm_resp.hovered() {
                    pal.surface_highest
                } else {
                    pal.surface_high
                };
                let bm_stroke = if is_bookmarked || bm_resp.hovered() {
                    pal.accent
                } else {
                    pal.outline_variant
                };
                ui.painter().rect_filled(bm_rect, 8.0, bm_bg);
                ui.painter().rect_stroke(
                    bm_rect,
                    8.0,
                    egui::Stroke::new(0.75, bm_stroke),
                    egui::StrokeKind::Inside,
                );
                ui.painter().text(
                    bm_rect.center(),
                    egui::Align2::CENTER_CENTER,
                    if is_bookmarked { "★" } else { "☆" },
                    egui::FontId::proportional(14.0),
                    if is_bookmarked {
                        pal.on_primary_container
                    } else if bm_resp.hovered() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                );
                if bm_resp
                    .on_hover_text("Bookmark current folder (Ctrl+D)")
                    .clicked()
                    && !self.tab().in_trash
                {
                    self.toggle_bookmark_current();
                }

                let filter_changed = {
                    let focus_now = self.focus_filter_next;
                    self.focus_filter_next = false;
                    let tab = self.tab_mut();
                    let prev_filter = tab.filter.clone();
                    if !tab.filter.is_empty()
                        && compact_glyph_button(ui, "×", pal.danger, &pal)
                            .on_hover_text("Clear filter (Esc)")
                            .clicked()
                    {
                        tab.filter.clear();
                    }
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.filter)
                            .desired_width(120.0)
                            .hint_text("Filter (Ctrl+F)"),
                    );
                    if focus_now {
                        resp.request_focus();
                    }
                    if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        tab.filter.clear();
                        resp.surrender_focus();
                    }
                    tab.filter != prev_filter
                };
                if filter_changed {
                    self.reload_entries();
                }
            });
        });

        ui.add_space(4.0);

        // Row 2: Action bar (Power-User vs Compact Toolbar mode)
        let compact = self.prefs.compact_toolbar;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
            if !self.tab().in_trash {
                if ui
                    .button("+ Folder")
                    .on_hover_text("New folder (Ctrl+N)")
                    .clicked()
                {
                    self.modal = Some(Modal::NewFolder {
                        name: String::new(),
                    });
                }
                if !compact
                    && ui
                        .button("+ File")
                        .on_hover_text("New empty file (Ctrl+Alt+N)")
                        .clicked()
                {
                    self.modal = Some(Modal::NewFile {
                        name: String::new(),
                    });
                }
                if self.clipboard.is_some()
                    && ui
                        .button("Paste")
                        .on_hover_text("Paste (Ctrl+V)")
                        .clicked()
                {
                    self.paste_clipboard();
                }
                if self.tab().selected.len() >= 2
                    && ui
                        .button("Bulk Rename")
                        .on_hover_text("Bulk rename selected items (F2)")
                        .clicked()
                {
                    self.start_rename_selected();
                }

                ui.separator();
            }

            let prev_mode = self.view_mode;
            let mut next_mode = prev_mode;
            if icon_toggle_button(ui, self.view_mode == ViewMode::List, UiIcon::List, &pal)
                .on_hover_text("Detailed List View (Ctrl+1)")
                .clicked()
            {
                next_mode = ViewMode::List;
            }
            if icon_toggle_button(ui, self.view_mode == ViewMode::Grid, UiIcon::Grid, &pal)
                .on_hover_text("Thumbnail Grid View (Ctrl+2, Ctrl+Scroll to zoom)")
                .clicked()
            {
                next_mode = ViewMode::Grid;
            }
            if icon_toggle_button(ui, self.view_mode == ViewMode::Compact, UiIcon::Compact, &pal)
                .on_hover_text("Compact Multi-Column View (Ctrl+3)")
                .clicked()
            {
                next_mode = ViewMode::Compact;
            }
            if next_mode != prev_mode {
                self.set_view_mode(next_mode);
            }

            if icon_toggle_button(ui, self.split_view, UiIcon::Split, &pal)
                .on_hover_text("Split View / Dual Pane (F3)")
                .clicked()
            {
                self.toggle_split_view();
            }

            if !compact {
                ui.separator();

                if pill_toggle_button(ui, self.show_hidden, "Hidden", &pal)
                    .on_hover_text("Show hidden dotfiles (Ctrl+H)")
                    .clicked()
                {
                    self.show_hidden = !self.show_hidden;
                    self.reload_all_panes();
                    self.save_prefs();
                }

                if pill_toggle_button(ui, self.show_preview, "Preview", &pal)
                    .on_hover_text("Toggle preview pane (Ctrl+P / F11)")
                    .clicked()
                {
                    self.show_preview = !self.show_preview;
                    self.save_prefs();
                    if self.show_preview {
                        self.sync_preview_to_selection();
                    }
                }

                if icon_toggle_button(ui, self.disk_usage_mode, UiIcon::DiskUsage, &pal)
                    .on_hover_text("Disk Usage: calculate recursive folder sizes with proportional bars")
                    .clicked()
                {
                    self.toggle_disk_usage_mode();
                }

                if icon_button(ui, self.primary_selected_entry().is_some() && !self.tab().in_trash, UiIcon::QuickLook, &pal)
                    .on_hover_text("Quick Look selected file (Space)")
                    .clicked()
                {
                    self.open_quick_look();
                }

                ui.separator();

                if icon_button(ui, true, UiIcon::CommandPalette, &pal)
                    .on_hover_text("Command Palette (Ctrl+Shift+P)")
                    .clicked()
                {
                    self.open_command_palette();
                }
            } else {
                ui.separator();
            }

            if icon_button(ui, true, UiIcon::Search, &pal)
                .on_hover_text("Recursive & Content Search (Ctrl+Shift+F)")
                .clicked()
            {
                self.open_search_window();
            }

            if !compact {
                if icon_button(ui, true, UiIcon::CustomAction, &pal)
                    .on_hover_text("Manage Custom Context Actions")
                    .clicked()
                {
                    self.open_custom_actions_modal();
                }
                if icon_button(ui, true, UiIcon::Terminal, &pal)
                    .on_hover_text("Open Terminal Here (F4)")
                    .clicked()
                {
                    self.open_terminal_here();
                }
                if ui
                    .button(self.theme.label())
                    .on_hover_text("Switch theme (Ctrl+Shift+M)")
                    .clicked()
                {
                    let next = self.theme.next();
                    let ctx = ui.ctx().clone();
                    self.set_theme(&ctx, next);
                }
            }

            if icon_button(ui, true, UiIcon::Settings, &pal)
                .on_hover_text("Preferences / Settings (Ctrl+,)")
                .clicked()
            {
                self.open_settings_modal(SettingsTab::Appearance);
            }

            if !compact
                && icon_button(ui, true, UiIcon::Help, &pal)
                    .on_hover_text("Keyboard & Mouse Shortcuts (F1)")
                    .clicked()
            {
                self.open_shortcuts_help();
            }

            // Overflow / Compact Toolbar menu (`⋮`) matching Material 3 icon_button height
            let more_resp = icon_button(ui, true, UiIcon::MoreVert, &pal)
                .on_hover_text("More tools & Compact Toolbar toggle");
            egui::Popup::menu(&more_resp).show(|ui| {
                ui.horizontal(|ui| {
                    let (cr, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    icons::paint_ui_icon(ui.painter(), cr, UiIcon::ChevronDown, pal.text_muted);
                    ui.weak("Toolbar & Tools");
                });
                if ui.checkbox(&mut self.prefs.compact_toolbar, "Compact Toolbar").changed() {
                    self.save_prefs();
                }
                ui.separator();
                if !self.tab().in_trash && ui.button("+ New File (Ctrl+Alt+N)").clicked() {
                    self.modal = Some(Modal::NewFile { name: String::new() });
                    ui.close();
                }
                if ui.checkbox(&mut self.show_hidden, "Show Hidden Files (Ctrl+H)").changed() {
                    self.reload_all_panes();
                    self.save_prefs();
                }
                if ui.checkbox(&mut self.show_preview, "Show Preview Pane (Ctrl+P)").changed() {
                    if self.show_preview {
                        self.sync_preview_to_selection();
                    }
                    self.save_prefs();
                }
                let mut du = self.disk_usage_mode;
                if ui.checkbox(&mut du, "Disk Usage Mode").changed() {
                    self.toggle_disk_usage_mode();
                }
                ui.separator();
                if ui.button("Quick Look (Space)").clicked() {
                    self.open_quick_look();
                    ui.close();
                }
                if ui.button("Command Palette (Ctrl+Shift+P)").clicked() {
                    self.open_command_palette();
                    ui.close();
                }
                if ui.button("Manage Custom Actions…").clicked() {
                    self.open_custom_actions_modal();
                    ui.close();
                }
                if ui.button("Open Terminal Here (F4)").clicked() {
                    self.open_terminal_here();
                    ui.close();
                }
                if ui.button(format!("Switch Theme ({})", self.theme.label())).clicked() {
                    let next = self.theme.next();
                    let ctx = ui.ctx().clone();
                    self.set_theme(&ctx, next);
                    ui.close();
                }
                if ui.button("Keyboard Shortcuts (F1)").clicked() {
                    self.open_shortcuts_help();
                    ui.close();
                }
            });
        });

        if let Some(dir) = open_tab_dir {
            self.open_new_tab(dir);
        }

        if let Some((paths, dst, is_copy)) = drop_transfer {
            self.transfer_paths(&paths, &dst, is_copy);
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) {
        let mut nav_target: Option<PathBuf> = None;
        let mut open_tab_target: Option<PathBuf> = None;
        let mut open_trash = false;
        let mut remove_bookmark_idx: Option<usize> = None;
        let mut mount_obj: Option<String> = None;
        let mut unmount_obj: Option<(String, Option<PathBuf>)> = None;
        let mut power_off_obj: Option<(String, String, Option<PathBuf>)> = None;
        let mut copy_path: Option<String> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut drop_to_trash: Option<Vec<PathBuf>> = None;
        let mut refresh_drives = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        let in_trash = self.tab().in_trash;
        let current_dir = self.tab().current_dir.clone();
        let pal = theme::palette(self.theme);

        let mut open_connect_server = false;
        let mut disconnect_remote: Option<String> = None;
        let mut refresh_remotes = false;
        let mut sidebar_toggled = false;

        egui::ScrollArea::vertical().show(ui, |ui| {
            // PLACES (collapsible + persisted)
            if sidebar_section_header(ui, self.prefs.show_places_sidebar, "PLACES", &pal).clicked() {
                self.prefs.show_places_sidebar = !self.prefs.show_places_sidebar;
                sidebar_toggled = true;
            }
            if self.prefs.show_places_sidebar {
                ui.add_space(4.0);
                for (label, path) in &self.places {
                    let is_active = !in_trash && current_dir == *path;
                    let resp = sidebar_nav_row(
                        ui,
                        is_active,
                        label,
                        if label == "Home" {
                            Some(UiIcon::Home)
                        } else {
                            None
                        },
                        0.0,
                        &pal,
                    )
                    .on_hover_text(format!("{} (Middle-click for new tab)", path.display()));
                    if resp.dnd_hover_payload::<DragPayload>().is_some() {
                        ui.painter().rect_stroke(
                            resp.rect.expand(1.5),
                            6.0,
                            egui::Stroke::new(1.5, pal.accent),
                            egui::StrokeKind::Outside,
                        );
                    }
                    if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                        drop_transfer = Some((payload.paths.clone(), path.clone(), ctrl_held));
                    }
                    if resp.clicked() {
                        nav_target = Some(path.clone());
                    }
                    if resp.middle_clicked() {
                        open_tab_target = Some(path.clone());
                    }
                }
            }

            // Trash Browser entry in Sidebar (with item count + drag-to-trash!)
            if self.prefs.show_trash_sidebar {
                let trash_label = if self.trash_count > 0 {
                    format!("Trash ({})", self.trash_count)
                } else {
                    "Trash".to_owned()
                };
                let trash_resp = sidebar_nav_row(ui, in_trash, &trash_label, Some(UiIcon::Trash), 0.0, &pal)
                    .on_hover_text("Browse Trash — drag files here to trash them");
                if trash_resp.dnd_hover_payload::<DragPayload>().is_some() {
                    ui.painter().rect_stroke(
                        trash_resp.rect.expand(1.5),
                        6.0,
                        egui::Stroke::new(1.5, pal.danger),
                        egui::StrokeKind::Outside,
                    );
                }
                if let Some(payload) = trash_resp.dnd_release_payload::<DragPayload>() {
                    drop_to_trash = Some(payload.paths.clone());
                }
                if trash_resp.clicked() {
                    open_trash = true;
                }
            }

            if !self.bookmarks.is_empty() {
                ui.add_space(12.0);
                if sidebar_section_header(ui, self.prefs.show_bookmarks_sidebar, "BOOKMARKS", &pal).clicked() {
                    self.prefs.show_bookmarks_sidebar = !self.prefs.show_bookmarks_sidebar;
                    sidebar_toggled = true;
                }
                if self.prefs.show_bookmarks_sidebar {
                    ui.add_space(4.0);
                    for (b_idx, bm_path) in self.bookmarks.iter().enumerate() {
                        let label = bm_path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| bm_path.display().to_string());
                        let is_active = !in_trash && current_dir == *bm_path;
                        ui.horizontal(|ui| {
                            let resp = sidebar_nav_row(ui, is_active, &label, Some(UiIcon::Bookmark), 26.0, &pal)
                                .on_hover_text(format!(
                                    "{} (Middle-click for new tab)",
                                    bm_path.display()
                                ));
                            if resp.dnd_hover_payload::<DragPayload>().is_some() {
                                ui.painter().rect_stroke(
                                    resp.rect.expand(1.5),
                                    6.0,
                                    egui::Stroke::new(1.5, pal.accent),
                                    egui::StrokeKind::Outside,
                                );
                            }
                            if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                                drop_transfer =
                                    Some((payload.paths.clone(), bm_path.clone(), ctrl_held));
                            }
                            if resp.clicked() {
                                nav_target = Some(bm_path.clone());
                            }
                            if resp.middle_clicked() {
                                open_tab_target = Some(bm_path.clone());
                            }
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if compact_glyph_button(ui, "×", pal.danger, &pal)
                                    .on_hover_text("Remove bookmark")
                                    .clicked()
                                {
                                    remove_bookmark_idx = Some(b_idx);
                                }
                            });
                        });
                    }
                }
            }

            if !self.recent_folders.is_empty() {
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if sidebar_section_header(ui, self.prefs.show_recent_sidebar, "RECENT", &pal).clicked() {
                        self.prefs.show_recent_sidebar = !self.prefs.show_recent_sidebar;
                        sidebar_toggled = true;
                    }
                });
                if self.prefs.show_recent_sidebar {
                    ui.add_space(2.0);
                    let max_rec = self.prefs.max_recent_folders.clamp(4, 30);
                    for rec in self.recent_folders.iter().take(max_rec) {
                        if !rec.is_dir() {
                            continue;
                        }
                        let label = rec
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| rec.display().to_string());
                        let is_active = !in_trash && current_dir == *rec;
                        let resp = sidebar_nav_row(ui, is_active, &label, Some(UiIcon::Clock), 0.0, &pal)
                            .on_hover_text(format!("{} (Middle-click for new tab)", rec.display()));
                        if resp.clicked() {
                            nav_target = Some(rec.clone());
                        }
                        if resp.middle_clicked() {
                            open_tab_target = Some(rec.clone());
                        }
                    }
                }
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if sidebar_section_header(ui, self.prefs.show_drives_sidebar, "DRIVES", &pal).clicked() {
                    self.prefs.show_drives_sidebar = !self.prefs.show_drives_sidebar;
                    sidebar_toggled = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if compact_glyph_button(ui, "↻", pal.text_primary, &pal)
                        .on_hover_text("Refresh drives")
                        .clicked()
                    {
                        refresh_drives = true;
                    }
                });
            });
            if self.prefs.show_drives_sidebar {
                ui.add_space(4.0);

                for (d_idx, drive) in self.drives.iter().enumerate() {
                    let is_mounted = drive.mount_point.is_some();
                    let is_active = !in_trash
                        && drive
                            .mount_point
                            .as_ref()
                            .is_some_and(|mp| current_dir == *mp);
                    let is_busy = drive
                        .object_path
                        .as_ref()
                        .is_some_and(|o| self.busy_drive_objs.contains(o));

                    let hover_info = {
                        let mut parts = Vec::new();
                        if !drive.device.is_empty() {
                            parts.push(drive.device.clone());
                        }
                        if !drive.fs_type.is_empty() {
                            parts.push(drive.fs_type.clone());
                        }
                        if drive.read_only {
                            parts.push("Read-only".to_owned());
                        }
                        if let Some(ds) = drive.disk_space {
                            parts.push(format!(
                                "{} free of {}",
                                self.fmt_size(ds.available_bytes),
                                self.fmt_size(ds.total_bytes)
                            ));
                        } else if drive.size > 0 {
                            parts.push(self.fmt_size(drive.size));
                        }
                        if let Some(mp) = &drive.mount_point {
                            parts.push(format!("Mounted: {}", mp.display()));
                        } else {
                            parts.push("Not mounted (click to mount)".to_owned());
                        }
                        parts.join(" | ")
                    };

                    let icon = if drive.removable {
                        UiIcon::Usb
                    } else {
                        UiIcon::Drive
                    };
                    let has_eject = !drive.is_root && is_mounted && drive.object_path.is_some();
                    let has_mount_btn = !is_mounted && drive.object_path.is_some();
                    let action_reserve = if is_busy {
                        22.0
                    } else if has_eject {
                        26.0
                    } else if has_mount_btn {
                        50.0
                    } else {
                        0.0
                    };

                    let bg_idx = ui.painter().add(egui::Shape::Noop);
                    let card_frame = egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width((ui.available_width()).max(110.0));
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;

                                // Top row: icon + truncated label + right action (spinner / Eject / Mount)
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let label_row_w = (ui.available_width() - action_reserve).max(48.0);
                                    let (lrect, lresp) = ui.allocate_exact_size(
                                        egui::vec2(label_row_w, 20.0),
                                        egui::Sense::click(),
                                    );
                                    let cy = lrect.center().y;
                                    let icon_rect = egui::Rect::from_center_size(
                                        egui::pos2(lrect.left() + 8.0, cy),
                                        egui::vec2(15.0, 15.0),
                                    );
                                    let icon_col = if is_active {
                                        pal.on_primary_container
                                    } else if drive.removable {
                                        pal.accent
                                    } else {
                                        pal.text_muted
                                    };
                                    icons::paint_ui_icon(ui.painter(), icon_rect, icon, icon_col);

                                    let text_x = lrect.left() + 21.0;
                                    let max_text_w = (lrect.right() - text_x - 2.0).max(20.0);
                                    let title_font = if is_active {
                                        theme::semibold_font(13.0)
                                    } else {
                                        egui::FontId::proportional(13.0)
                                    };
                                    let title_col = if is_active {
                                        pal.on_primary_container
                                    } else {
                                        pal.text_primary
                                    };
                                    let (fitted_label, _) =
                                        fit_single_line_text(&drive.label, max_text_w, |s| {
                                            ui.painter()
                                                .layout_no_wrap(
                                                    s.to_owned(),
                                                    title_font.clone(),
                                                    title_col,
                                                )
                                                .size()
                                                .x
                                        });
                                    ui.painter().text(
                                        egui::pos2(text_x, cy),
                                        egui::Align2::LEFT_CENTER,
                                        fitted_label,
                                        title_font,
                                        title_col,
                                    );

                                    let lresp = lresp.on_hover_text(&hover_info);
                                    if lresp.clicked() && !is_busy {
                                        if let Some(mp) = &drive.mount_point {
                                            nav_target = Some(mp.clone());
                                        } else if let Some(obj) = &drive.object_path {
                                            mount_obj = Some(obj.clone());
                                        }
                                    }
                                    if lresp.middle_clicked()
                                        && let Some(mp) = &drive.mount_point
                                    {
                                        open_tab_target = Some(mp.clone());
                                    }

                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if is_busy {
                                                ui.add(egui::Spinner::new().size(14.0));
                                            } else if has_eject
                                                && let Some(obj) = &drive.object_path
                                            {
                                                let (erect, eresp) = ui.allocate_exact_size(
                                                    egui::vec2(22.0, 20.0),
                                                    egui::Sense::click(),
                                                );
                                                if eresp.hovered() {
                                                    ui.painter().rect_filled(
                                                        erect,
                                                        5.0,
                                                        pal.surface_highest,
                                                    );
                                                }
                                                icons::paint_ui_icon(
                                                    ui.painter(),
                                                    egui::Rect::from_center_size(
                                                        erect.center(),
                                                        egui::vec2(13.0, 13.0),
                                                    ),
                                                    UiIcon::Eject,
                                                    if eresp.hovered() {
                                                        pal.danger
                                                    } else if is_active {
                                                        pal.on_primary_container
                                                    } else {
                                                        pal.text_muted
                                                    },
                                                );
                                                if eresp.on_hover_text("Unmount drive").clicked() {
                                                    unmount_obj = Some((
                                                        obj.clone(),
                                                        drive.mount_point.clone(),
                                                    ));
                                                }
                                            } else if has_mount_btn
                                                && let Some(obj) = &drive.object_path
                                            {
                                                ui.scope(|ui| {
                                                    ui.spacing_mut().button_padding =
                                                        egui::vec2(6.0, 1.0);
                                                    ui.spacing_mut().interact_size =
                                                        egui::vec2(32.0, 20.0);
                                                    let mbtn = ui
                                                        .add(
                                                            egui::Button::new(
                                                                egui::RichText::new("Mount")
                                                                    .size(10.5)
                                                                    .color(pal.accent),
                                                            )
                                                            .fill(pal.surface_high)
                                                            .stroke(egui::Stroke::new(
                                                                0.75,
                                                                pal.outline_variant,
                                                            ))
                                                            .corner_radius(6.0)
                                                            .min_size(egui::vec2(0.0, 20.0)),
                                                        )
                                                        .on_hover_text("Mount & open drive");
                                                    if mbtn.clicked() {
                                                        mount_obj = Some(obj.clone());
                                                    }
                                                });
                                            }
                                        },
                                    );
                                });

                                // Bottom row: usage bar + free-space caption (mounted) OR unmounted caption
                                let caption_col = if is_active {
                                    pal.on_primary_container
                                } else {
                                    pal.text_muted
                                };
                                let caption_font = egui::FontId::proportional(10.5);

                                if let Some(ds) = drive.disk_space
                                    && ds.total_bytes > 0
                                {
                                    if self.prefs.show_drive_bars {
                                        let ratio = ds.used_ratio();
                                        let bar_color = if ratio >= 0.90 {
                                            pal.danger
                                        } else if ratio >= 0.75 {
                                            pal.warning
                                        } else {
                                            pal.accent
                                        };
                                        let bar_w = ui.available_width().max(40.0);
                                        let (bar_rect, bar_resp) = ui.allocate_exact_size(
                                            egui::vec2(bar_w, 4.0),
                                            egui::Sense::click(),
                                        );
                                        let track_col = if is_active {
                                            pal.surface_low
                                        } else {
                                            pal.surface_highest
                                        };
                                        ui.painter().rect_filled(bar_rect, 2.0, track_col);
                                        let filled = egui::Rect::from_min_size(
                                            bar_rect.min,
                                            egui::vec2(bar_rect.width() * ratio, bar_rect.height()),
                                        );
                                        ui.painter().rect_filled(filled, 2.0, bar_color);
                                        if bar_resp.clicked() && !is_busy
                                            && let Some(mp) = &drive.mount_point
                                        {
                                            nav_target = Some(mp.clone());
                                        }
                                    }

                                    let cap_raw = format!(
                                        "{} free / {}",
                                        self.fmt_size(ds.available_bytes),
                                        self.fmt_size(ds.total_bytes)
                                    );
                                    let cap_w = ui.available_width().max(40.0);
                                    let (cap_rect, cap_resp) = ui.allocate_exact_size(
                                        egui::vec2(cap_w, 13.0),
                                        egui::Sense::click(),
                                    );
                                    let (fitted_cap, _) =
                                        fit_single_line_text(&cap_raw, cap_w, |s| {
                                            ui.painter()
                                                .layout_no_wrap(
                                                    s.to_owned(),
                                                    caption_font.clone(),
                                                    caption_col,
                                                )
                                                .size()
                                                .x
                                        });
                                    ui.painter().text(
                                        egui::pos2(cap_rect.left(), cap_rect.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        fitted_cap,
                                        caption_font,
                                        caption_col,
                                    );
                                    if cap_resp.clicked() && !is_busy
                                        && let Some(mp) = &drive.mount_point
                                    {
                                        nav_target = Some(mp.clone());
                                    }
                                } else if !is_mounted {
                                    let mut parts = vec!["Unmounted".to_owned()];
                                    if drive.size > 0 {
                                        parts.push(self.fmt_size(drive.size));
                                    }
                                    if !drive.fs_type.is_empty() {
                                        parts.push(drive.fs_type.clone());
                                    }
                                    if drive.read_only {
                                        parts.push("RO".to_owned());
                                    }
                                    let cap_raw = parts.join(" • ");
                                    let cap_w = ui.available_width().max(40.0);
                                    let (cap_rect, cap_resp) = ui.allocate_exact_size(
                                        egui::vec2(cap_w, 13.0),
                                        egui::Sense::click(),
                                    );
                                    let (fitted_cap, _) =
                                        fit_single_line_text(&cap_raw, cap_w, |s| {
                                            ui.painter()
                                                .layout_no_wrap(
                                                    s.to_owned(),
                                                    caption_font.clone(),
                                                    caption_col,
                                                )
                                                .size()
                                                .x
                                        });
                                    ui.painter().text(
                                        egui::pos2(cap_rect.left(), cap_rect.center().y),
                                        egui::Align2::LEFT_CENTER,
                                        fitted_cap,
                                        caption_font,
                                        caption_col,
                                    );
                                    if cap_resp.clicked() && !is_busy
                                        && let Some(obj) = &drive.object_path
                                    {
                                        mount_obj = Some(obj.clone());
                                    }
                                }
                            });
                        });

                    let card_rect = card_frame.response.rect;
                    let card_id = ui.make_persistent_id(("drive_card", d_idx, &drive.device));
                    let card_resp = ui.interact(card_rect, card_id, egui::Sense::hover());
                    let card_hovered = ui.rect_contains_pointer(card_rect);

                    let mut dnd_hovered = false;
                    if let Some(mp) = &drive.mount_point {
                        if card_resp.dnd_hover_payload::<DragPayload>().is_some() {
                            dnd_hovered = true;
                        }
                        if let Some(payload) = card_resp.dnd_release_payload::<DragPayload>() {
                            drop_transfer = Some((payload.paths.clone(), mp.clone(), ctrl_held));
                        }
                    }

                    let card_fill = if is_active {
                        pal.primary_container
                    } else if card_hovered {
                        pal.surface_high
                    } else {
                        pal.surface_low
                    };
                    let card_stroke = if dnd_hovered {
                        egui::Stroke::new(1.5, pal.accent)
                    } else if is_active {
                        egui::Stroke::new(1.0, pal.accent)
                    } else {
                        egui::Stroke::new(0.75, pal.outline_variant)
                    };
                    ui.painter().set(
                        bg_idx,
                        egui::Shape::Rect(egui::epaint::RectShape::new(
                            card_rect,
                            egui::CornerRadius::same(8),
                            card_fill,
                            card_stroke,
                            egui::StrokeKind::Inside,
                        )),
                    );

                    // Full right-click context menu on the entire drive card
                    let drive_mp = drive.mount_point.clone();
                    let drive_obj = drive.object_path.clone();
                    let drive_parent_obj = drive.drive_object_path.clone();
                    let drive_is_root = drive.is_root;
                    let drive_can_power_off = drive.removable && drive.can_power_off;
                    card_resp.context_menu(|ui| {
                        if let Some(mp) = &drive_mp {
                            if ui.button("Open").clicked() {
                                nav_target = Some(mp.clone());
                                ui.close();
                            }
                            if ui.button("Open in New Tab").clicked() {
                                open_tab_target = Some(mp.clone());
                                ui.close();
                            }
                            if ui.button("Copy Mount Path").clicked() {
                                copy_path = Some(mp.display().to_string());
                                ui.close();
                            }
                            if !drive_is_root
                                && let Some(obj) = &drive_obj
                                && ui
                                    .add_enabled(!is_busy, egui::Button::new("Unmount"))
                                    .clicked()
                            {
                                unmount_obj = Some((obj.clone(), Some(mp.clone())));
                                ui.close();
                            }
                            if drive_can_power_off
                                && let (Some(fs_obj), Some(drv_obj)) = (&drive_obj, &drive_parent_obj)
                                && ui
                                    .add_enabled(
                                        !is_busy,
                                        egui::Button::new("Safely Remove (Power Off)"),
                                    )
                                    .clicked()
                            {
                                power_off_obj =
                                    Some((fs_obj.clone(), drv_obj.clone(), Some(mp.clone())));
                                ui.close();
                            }
                        } else {
                            if let Some(obj) = &drive_obj
                                && ui
                                    .add_enabled(!is_busy, egui::Button::new("Mount & Open"))
                                    .clicked()
                            {
                                mount_obj = Some(obj.clone());
                                ui.close();
                            }
                            if drive_can_power_off
                                && let (Some(fs_obj), Some(drv_obj)) = (&drive_obj, &drive_parent_obj)
                                && ui
                                    .add_enabled(
                                        !is_busy,
                                        egui::Button::new("Safely Remove (Power Off)"),
                                    )
                                    .clicked()
                            {
                                power_off_obj = Some((fs_obj.clone(), drv_obj.clone(), None));
                                ui.close();
                            }
                        }
                        ui.separator();
                        if ui.button("Refresh Drives").clicked() {
                            refresh_drives = true;
                            ui.close();
                        }
                    });

                    ui.add_space(4.0);
                }
            }

            // NETWORK / REMOTE LOCATIONS section (collapsible + persisted)
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                if sidebar_section_header(ui, self.prefs.show_network_sidebar, "NETWORK", &pal).clicked() {
                    self.prefs.show_network_sidebar = !self.prefs.show_network_sidebar;
                    sidebar_toggled = true;
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if compact_glyph_button(ui, "↻", pal.text_primary, &pal)
                        .on_hover_text("Refresh network mounts")
                        .clicked()
                    {
                        refresh_remotes = true;
                    }
                });
            });
            if self.prefs.show_network_sidebar {
                ui.add_space(4.0);

                for mount in &self.remote_mounts {
                    let is_active = !in_trash && current_dir == mount.mount_path;
                    ui.horizontal(|ui| {
                        let resp = sidebar_nav_row(
                            ui,
                            is_active,
                            &mount.label,
                            Some(UiIcon::Network),
                            28.0,
                            &pal,
                        )
                        .on_hover_text(format!("{} ({})", mount.uri, mount.mount_path.display()));
                        if resp.clicked() {
                            nav_target = Some(mount.mount_path.clone());
                        }
                        if resp.middle_clicked() {
                            open_tab_target = Some(mount.mount_path.clone());
                        }
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if compact_glyph_button(ui, "×", pal.danger, &pal)
                                .on_hover_text("Disconnect")
                                .clicked()
                            {
                                disconnect_remote = Some(mount.uri.clone());
                            }
                        });
                    });
                }

                if sidebar_nav_row(
                    ui,
                    false,
                    "Connect to Server…",
                    Some(UiIcon::Network),
                    0.0,
                    &pal,
                )
                .on_hover_text("Mount sftp://, smb://, dav://, or mtp://")
                .clicked()
                {
                    open_connect_server = true;
                }
            }
        });

        if sidebar_toggled {
            self.save_prefs();
        }
        if refresh_remotes {
            self.remote_worker.refresh();
        }
        if let Some(target) = disconnect_remote {
            self.status_msg = format!("Disconnecting {target}...");
            self.remote_worker.disconnect(target);
        }
        if open_connect_server {
            self.open_connect_server_modal();
        }

        if let Some(p) = copy_path {
            ui.ctx().copy_text(p);
            self.status_msg = "Copied mount path".to_owned();
        }
        if refresh_drives {
            self.drive_worker.refresh();
        }
        if let Some(obj) = mount_obj {
            self.busy_drive_objs.insert(obj.clone());
            self.status_msg = "Mounting drive...".to_owned();
            self.drive_worker.mount(obj);
        }
        if let Some((obj, mp)) = unmount_obj {
            if let Some(mp_path) = mp {
                self.evacuate_mount_point(&mp_path);
            }
            self.busy_drive_objs.insert(obj.clone());
            self.status_msg = "Unmounting drive...".to_owned();
            self.drive_worker.unmount(obj);
        }
        if let Some((fs_obj, drv_obj, mp)) = power_off_obj {
            if let Some(mp_path) = mp {
                self.evacuate_mount_point(&mp_path);
            }
            self.busy_drive_objs.insert(fs_obj.clone());
            self.status_msg = "Safely removing drive...".to_owned();
            self.drive_worker.power_off(fs_obj, drv_obj);
        }
        if let Some((paths, dst, is_copy)) = drop_transfer {
            self.transfer_paths(&paths, &dst, is_copy);
        }
        if let Some(paths) = drop_to_trash {
            let mut count = 0usize;
            for p in &paths {
                if fs_ops::trash_item(p).is_ok() {
                    count += 1;
                }
            }
            self.trash_count = trash_ops::trash_item_count();
            self.reload_all_panes();
            self.status_msg = format!("Moved {count} item(s) to Trash");
        }
        if open_trash {
            self.open_trash_view();
        }
        if let Some(p) = nav_target {
            self.navigate_to(p, true);
        }
        if let Some(p) = open_tab_target {
            self.open_new_tab(p);
        }
        if let Some(idx) = remove_bookmark_idx
            && idx < self.bookmarks.len()
        {
            self.bookmarks.remove(idx);
            self.save_prefs();
        }
    }

    fn render_pane(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        let is_active = !self.split_view || self.active_pane == pane;
        let pal = theme::palette(self.theme);

        // In split view, draw a sleek pane header with active indicator + quick Copy/Move to Other Pane
        if self.split_view {
            let pane_title = self.pane_tab(pane).title();
            let pane_path = if self.pane_tab(pane).in_trash {
                "Trash".to_owned()
            } else {
                self.pane_tab(pane).current_dir.display().to_string()
            };
            let header_fill = if is_active {
                pal.bg_elevated
            } else {
                pal.bg_panel
            };
            let header_stroke = if is_active {
                egui::Stroke::new(1.5, pal.accent)
            } else {
                egui::Stroke::new(1.0, pal.border)
            };
            let hdr_resp = egui::Frame::new()
                .fill(header_fill)
                .stroke(header_stroke)
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(8, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let dot_color = if is_active { pal.accent } else { pal.text_muted };
                        let (dr, _) =
                            ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                        ui.painter().circle_filled(dr.center(), 3.5, dot_color);
                        ui.label(
                            egui::RichText::new(pane_title)
                                .strong()
                                .color(if is_active {
                                    pal.text_primary
                                } else {
                                    pal.text_muted
                                }),
                        )
                        .on_hover_text(pane_path);

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if is_active && !self.pane_tab(pane).selected.is_empty() {
                                if ui
                                    .small_button("Move ⇄")
                                    .on_hover_text("Move selected items to other pane")
                                    .clicked()
                                {
                                    self.transfer_selected_to_other_pane(false);
                                }
                                if ui
                                    .small_button("Copy ⇄")
                                    .on_hover_text("Copy selected items to other pane")
                                    .clicked()
                                {
                                    self.transfer_selected_to_other_pane(true);
                                }
                            }
                        });
                    });
                });
            let hdr_click = hdr_resp.response.interact(egui::Sense::click());
            if hdr_click.clicked() {
                self.set_active_pane(pane);
            }
            if !self.pane_tab(pane).in_trash {
                if hdr_click.dnd_hover_payload::<DragPayload>().is_some() {
                    ui.painter().rect_stroke(
                        hdr_resp.response.rect.expand(1.5),
                        6.0,
                        egui::Stroke::new(2.0, pal.accent),
                        egui::StrokeKind::Outside,
                    );
                }
                if let Some(payload) = hdr_click.dnd_release_payload::<DragPayload>() {
                    let dst = self.pane_tab(pane).current_dir.clone();
                    let is_copy = ui.input(|i| i.modifiers.ctrl);
                    self.transfer_paths(&payload.paths, &dst, is_copy);
                }
            }
            ui.add_space(3.0);
        }

        // Clicking anywhere inside an inactive split pane activates it
        let pane_rect = ui.available_rect_before_wrap();
        if self.split_view
            && !is_active
            && ui.input(|i| {
                i.pointer.primary_pressed()
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| pane_rect.contains(p))
            })
        {
            self.set_active_pane(pane);
        }

        // Allow dropping dragged files onto the entire pane background in split view
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        if self.pane_tab(pane).in_trash {
            self.render_trash_view(ui, pane);
        } else {
            match self.view_mode {
                ViewMode::List => self.render_file_list(ui, pane),
                ViewMode::Grid => self.render_thumbnail_grid(ui, pane),
                ViewMode::Compact => self.render_compact_view(ui, pane),
            }
        }

        // Floating type-ahead jump pill on the active pane
        if is_active && !self.type_ahead_buf.is_empty() {
            let pill_text = format!("Jump: {}", self.type_ahead_buf);
            let font = egui::FontId::monospace(12.5);
            let galley = ui
                .painter()
                .layout_no_wrap(pill_text, font, pal.text_primary);
            let pill_size = galley.size() + egui::vec2(18.0, 10.0);
            let pill_rect = egui::Rect::from_min_size(
                egui::pos2(
                    pane_rect.right() - pill_size.x - 14.0,
                    pane_rect.bottom() - pill_size.y - 12.0,
                ),
                pill_size,
            );
            ui.painter().rect_filled(pill_rect, 8.0, pal.bg_elevated);
            ui.painter().rect_stroke(
                pill_rect,
                8.0,
                egui::Stroke::new(1.2, pal.accent),
                egui::StrokeKind::Inside,
            );
            ui.painter().galley(
                pill_rect.min + egui::vec2(9.0, 5.0),
                galley,
                pal.text_primary,
            );
        }

        // Handle dropping dragged payload onto split pane empty area
        let _ = ctrl_held;
    }

    fn render_trash_view(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        let pal = theme::palette(self.theme);
        let mut restore_items: Vec<TrashItem> = Vec::new();
        let mut delete_items: Vec<TrashItem> = Vec::new();
        let mut ask_empty = false;
        let mut exit_trash = false;

        let selected_count = self.pane_tab(pane).trash_selected.len();
        let total_count = self.pane_tab(pane).trash_items.len();

        ui.horizontal(|ui| {
            if ui
                .add_enabled(selected_count > 0, egui::Button::new("Restore Selected"))
                .clicked()
            {
                let tab = self.pane_tab(pane);
                restore_items = tab
                    .trash_items
                    .iter()
                    .filter(|i| tab.trash_selected.contains(&i.trashed_path))
                    .cloned()
                    .collect();
            }
            if ui
                .add_enabled(selected_count > 0, egui::Button::new("Delete Permanently"))
                .clicked()
            {
                let tab = self.pane_tab(pane);
                delete_items = tab
                    .trash_items
                    .iter()
                    .filter(|i| tab.trash_selected.contains(&i.trashed_path))
                    .cloned()
                    .collect();
            }
            if ui
                .add_enabled(total_count > 0, egui::Button::new("Empty Trash"))
                .clicked()
            {
                ask_empty = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Exit Trash").clicked() {
                    exit_trash = true;
                }
            });
        });
        ui.separator();

        if total_count == 0 {
            ui.centered_and_justified(|ui| {
                ui.weak("Trash is empty.");
            });
        } else {
            let mut clicked: Option<(PathBuf, egui::Modifiers)> = None;
            let row_h = 30.0;
            let items_snapshot = self.pane_tab(pane).trash_items.clone();
            let selected_snapshot = self.pane_tab(pane).trash_selected.clone();

            egui::ScrollArea::vertical()
                .id_salt(("trash_list", self.pane_tab(pane).id))
                .auto_shrink([false, false])
                .show_rows(ui, row_h, items_snapshot.len(), |ui, range| {
                    let avail = ui.available_width();
                    let date_w = 140.0;
                    let size_w = 82.0;
                    let name_w = ((avail - date_w - size_w - 24.0) * 0.42).max(120.0);
                    let orig_w = (avail - name_w - date_w - size_w - 24.0).max(100.0);

                    for idx in range {
                        let item = &items_snapshot[idx];
                        let is_sel = selected_snapshot.contains(&item.trashed_path);
                        let (rect, resp) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width(), row_h),
                            egui::Sense::click(),
                        );
                        if is_sel {
                            ui.painter().rect_filled(rect, 5.0, pal.accent_soft);
                        } else if resp.hovered() {
                            ui.painter().rect_filled(rect, 5.0, pal.bg_elevated);
                        }
                        let y = rect.center().y;
                        let mut x = rect.left() + 8.0;
                        let icon_rect = egui::Rect::from_center_size(
                            egui::pos2(x + 8.0, y),
                            egui::vec2(17.0, 17.0),
                        );
                        icons::paint_entry_icon(
                            ui.painter(),
                            icon_rect,
                            &item.original_path,
                            item.is_dir,
                            false,
                            0,
                            &pal,
                        );
                        x += 24.0;

                        let font = egui::FontId::proportional(13.5);
                        let mono = egui::FontId::monospace(12.0);
                        let (fitted_name, _) = fit_single_line_text(&item.trash_name, name_w - 28.0, |s| {
                            ui.painter()
                                .layout_no_wrap(s.to_owned(), font.clone(), pal.text_primary)
                                .size()
                                .x
                        });
                        ui.painter().text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            fitted_name,
                            font.clone(),
                            pal.text_primary,
                        );
                        x = rect.left() + 8.0 + name_w;

                        let orig_str = item.original_path.display().to_string();
                        let (fitted_orig, _) = fit_single_line_text(&orig_str, orig_w - 8.0, |s| {
                            ui.painter()
                                .layout_no_wrap(s.to_owned(), mono.clone(), pal.text_muted)
                                .size()
                                .x
                        });
                        ui.painter().text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            fitted_orig,
                            mono.clone(),
                            pal.text_muted,
                        );
                        x += orig_w;

                        ui.painter().text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            &item.deletion_date,
                            mono.clone(),
                            pal.text_muted,
                        );
                        x += date_w;

                        let sz = if item.is_dir {
                            "-".to_owned()
                        } else {
                            format_size(item.size)
                        };
                        ui.painter().text(
                            egui::pos2(x + size_w - 6.0, y),
                            egui::Align2::RIGHT_CENTER,
                            sz,
                            mono,
                            pal.text_muted,
                        );

                        if resp.clicked() {
                            clicked = Some((item.trashed_path.clone(), ui.input(|i| i.modifiers)));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Restore to Original Location").clicked() {
                                restore_items.push(item.clone());
                                ui.close();
                            }
                            if ui.button("Delete Permanently").clicked() {
                                delete_items.push(item.clone());
                                ui.close();
                            }
                        });
                    }
                });

            if let Some((path, mods)) = clicked {
                self.set_active_pane(pane);
                let tab = self.pane_tab_mut(pane);
                if mods.ctrl {
                    if !tab.trash_selected.remove(&path) {
                        tab.trash_selected.insert(path);
                    }
                } else {
                    tab.trash_selected.clear();
                    tab.trash_selected.insert(path);
                }
            }
        }

        if !restore_items.is_empty() {
            let mut ok = 0usize;
            let mut last_err = None;
            for item in &restore_items {
                match trash_ops::restore_trash_item(item) {
                    Ok(_) => ok += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            self.refresh_trash_view();
            self.reload_all_panes();
            self.status_msg = match last_err {
                Some(e) => format!("Restored {ok} item(s); error: {e}"),
                None => format!("Restored {ok} item(s) from Trash"),
            };
        }
        if !delete_items.is_empty() {
            let mut ok = 0usize;
            let mut last_err = None;
            for item in &delete_items {
                match trash_ops::delete_trash_item_permanently(item) {
                    Ok(()) => ok += 1,
                    Err(e) => last_err = Some(e),
                }
            }
            self.refresh_trash_view();
            self.status_msg = match last_err {
                Some(e) => format!("Deleted {ok} item(s); error: {e}"),
                None => format!("Permanently deleted {ok} trashed item(s)"),
            };
        }
        if ask_empty {
            self.modal = Some(Modal::ConfirmEmptyTrash);
        }
        if exit_trash {
            self.set_active_pane(pane);
            let dir = self.pane_tab(pane).current_dir.clone();
            self.navigate_to(dir, false);
        }
    }

    fn render_file_list(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        // Column headers with draggable resize handles
        let sort_col = self.sort_col;
        let sort_order = self.sort_order;
        let mut col_resized_stopped = false;
        let pal = theme::palette(self.theme);

        ui.horizontal(|ui| {
            let col_btn = |ui: &mut egui::Ui, label: &str, col: SortColumn, width: f32| -> bool {
                let indicator = if sort_col == col {
                    if sort_order == SortOrder::Asc {
                        " ▲"
                    } else {
                        " ▼"
                    }
                } else {
                    ""
                };
                ui.add_sized(
                    [width, 20.0],
                    egui::Button::new(format!("{label}{indicator}")).frame(false),
                )
                .clicked()
            };

            let avail = ui.available_width();
            let show_perms = self.prefs.show_col_perms && avail >= 630.0;
            let show_type = self.prefs.show_col_type && avail >= 520.0;
            let show_mod = self.prefs.show_col_modified && avail >= 420.0;
            let show_size = self.prefs.show_col_size;
            let perms_w = if show_perms { self.perms_col_w } else { 0.0 };
            let type_w = if show_type { 58.0 } else { 0.0 };
            let mod_w = if show_mod { self.mod_col_w } else { 0.0 };
            let size_w = if show_size { self.size_col_w } else { 0.0 };
            let name_w = (avail - perms_w - type_w - mod_w - size_w - 48.0).max(140.0);

            if col_btn(ui, "Name", SortColumn::Name, name_w) {
                self.toggle_sort(SortColumn::Name);
            }
            if show_type && col_btn(ui, "Type", SortColumn::Type, type_w) {
                self.toggle_sort(SortColumn::Type);
            }
            if show_size {
                if col_btn(ui, "Size", SortColumn::Size, size_w) {
                    self.toggle_sort(SortColumn::Size);
                }
                // Resize handle for Size column
                let (hr, hresp) = ui.allocate_exact_size(egui::vec2(6.0, 20.0), egui::Sense::drag());
                if hresp.hovered() || hresp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    ui.painter().line_segment(
                        [egui::pos2(hr.center().x, hr.top() + 3.0), egui::pos2(hr.center().x, hr.bottom() - 3.0)],
                        egui::Stroke::new(2.0, pal.accent),
                    );
                }
                if hresp.dragged() {
                    self.size_col_w = (self.size_col_w + hresp.drag_delta().x).clamp(56.0, 240.0);
                }
                if hresp.drag_stopped() {
                    col_resized_stopped = true;
                }
            }

            if show_mod {
                if col_btn(ui, "Modified", SortColumn::Modified, mod_w) {
                    self.toggle_sort(SortColumn::Modified);
                }
                let (hr, hresp) = ui.allocate_exact_size(egui::vec2(6.0, 20.0), egui::Sense::drag());
                if hresp.hovered() || hresp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    ui.painter().line_segment(
                        [egui::pos2(hr.center().x, hr.top() + 3.0), egui::pos2(hr.center().x, hr.bottom() - 3.0)],
                        egui::Stroke::new(2.0, pal.accent),
                    );
                }
                if hresp.dragged() {
                    self.mod_col_w = (self.mod_col_w + hresp.drag_delta().x).clamp(90.0, 260.0);
                }
                if hresp.drag_stopped() {
                    col_resized_stopped = true;
                }
            }
            if show_perms {
                ui.add_sized([perms_w, 20.0], egui::Label::new("Perms"));
                let (hr, hresp) = ui.allocate_exact_size(egui::vec2(6.0, 20.0), egui::Sense::drag());
                if hresp.hovered() || hresp.dragged() {
                    ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeHorizontal);
                    ui.painter().line_segment(
                        [egui::pos2(hr.center().x, hr.top() + 3.0), egui::pos2(hr.center().x, hr.bottom() - 3.0)],
                        egui::Stroke::new(2.0, pal.accent),
                    );
                }
                if hresp.dragged() {
                    self.perms_col_w = (self.perms_col_w + hresp.drag_delta().x).clamp(64.0, 180.0);
                }
                if hresp.drag_stopped() {
                    col_resized_stopped = true;
                }
            }
        });
        if col_resized_stopped {
            self.save_prefs();
        }
        ui.separator();

        let row_height = self.list_row_height();
        let total_rows = self.pane_tab(pane).entries.len();
        let tab_id = self.pane_tab(pane).id;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut inline_commit = false;
        let mut inline_cancel = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let avail = ui.available_width();
        let show_perms = self.prefs.show_col_perms && avail >= 630.0;
        let show_type = self.prefs.show_col_type && avail >= 520.0;
        let show_mod = self.prefs.show_col_modified && avail >= 420.0;
        let show_size = self.prefs.show_col_size;
        let perms_w = if show_perms { self.perms_col_w } else { 0.0 };
        let type_w = if show_type { 58.0 } else { 0.0 };
        let mod_w = if show_mod { self.mod_col_w } else { 0.0 };
        let size_w = if show_size { self.size_col_w } else { 0.0 };
        let name_w = (avail - perms_w - type_w - mod_w - size_w - 48.0).max(140.0);

        let max_du_bytes: u64 = if self.disk_usage_mode {
            self.pane_tab(pane)
                .entries
                .iter()
                .map(|e| {
                    if e.is_dir {
                        self.folder_sizes.get(&e.path).copied().unwrap_or(0)
                    } else {
                        e.size
                    }
                })
                .max()
                .unwrap_or(0)
        } else {
            0
        };

        let row_step = row_height + ui.spacing().item_spacing.y;
        let mut visible_rects: Vec<(usize, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("file_list", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                if self.scroll_to_selection && self.active_pane == pane {
                    if let Some(sel_idx) = self.pane_tab(pane).last_selected_idx {
                        let origin_y = ui.max_rect().top() - row_range.start as f32 * row_step;
                        let target_y = origin_y + sel_idx as f32 * row_step;
                        ui.scroll_to_rect(
                            egui::Rect::from_x_y_ranges(
                                ui.max_rect().x_range(),
                                target_y..=(target_y + row_height),
                            ),
                            None,
                        );
                    }
                    self.scroll_to_selection = false;
                }
                for idx in row_range {
                    let entry = self.pane_tab(pane).entries[idx].clone();
                    let is_selected = self.pane_tab(pane).selected.contains(&entry.path);

                    let link_suffix = if entry.is_symlink { " →" } else { "" };
                    let display_name = format!("{}{link_suffix}", entry.name);
                    let type_str = if entry.is_dir {
                        "Folder".to_owned()
                    } else {
                        entry
                            .path
                            .extension()
                            .and_then(|e| e.to_str())
                            .map(|e| e.to_ascii_uppercase())
                            .filter(|e| e.len() <= 6)
                            .unwrap_or_else(|| "File".to_owned())
                    };
                    let item_bytes: Option<u64> = if entry.is_dir {
                        if self.disk_usage_mode {
                            self.folder_sizes.get(&entry.path).copied()
                        } else {
                            None
                        }
                    } else {
                        Some(entry.size)
                    };
                    let size_str = if entry.is_dir {
                        if self.disk_usage_mode {
                            match item_bytes {
                                Some(b) => self.fmt_size(b),
                                None => "...".to_owned(),
                            }
                        } else {
                            "-".to_owned()
                        }
                    } else {
                        self.fmt_size(entry.size)
                    };
                    let mod_str = self.fmt_modified(entry.modified);
                    let perm_str = format_permissions(entry.mode, entry.is_dir, entry.is_symlink);

                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), row_height),
                        egui::Sense::click_and_drag(),
                    );
                    visible_rects.push((idx, rect));
                    if resp.hovered() {
                        any_item_hovered = true;
                    }

                    // Drag source
                    if resp.drag_started() {
                        self.set_active_pane(pane);
                        let paths = self.drag_paths_for(&entry.path);
                        resp.dnd_set_drag_payload(DragPayload { paths });
                    }

                    // Drop target on folder rows
                    let is_drop_hover = entry.is_dir
                        && resp.dnd_hover_payload::<DragPayload>().is_some();
                    if entry.is_dir
                        && let Some(payload) = resp.dnd_release_payload::<DragPayload>()
                    {
                        drop_transfer =
                            Some((payload.paths.clone(), entry.path.clone(), ctrl_held));
                    }

                    if is_selected {
                        ui.painter()
                            .rect_filled(rect, 6.0, pal.accent_soft);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(
                            rect,
                            6.0,
                            pal.bg_elevated,
                        );
                    }
                    if is_drop_hover {
                        ui.painter().rect_stroke(
                            rect,
                            6.0,
                            egui::Stroke::new(1.5, pal.accent),
                            egui::StrokeKind::Inside,
                        );
                    }

                    let text_color = if is_selected {
                        pal.text_primary
                    } else if entry.is_dir {
                        pal.folder_color
                    } else {
                        pal.text_primary
                    };

                    let font = egui::FontId::proportional(14.0);
                    let mono = egui::FontId::monospace(12.2);
                    let y = rect.center().y;
                    let mut x = rect.left() + 8.0;

                    let icon_rect = egui::Rect::from_center_size(
                        egui::pos2(x + 9.0, y),
                        egui::vec2(18.0, 18.0),
                    );
                    icons::paint_entry_icon(
                        ui.painter(),
                        icon_rect,
                        &entry.path,
                        entry.is_dir,
                        entry.is_symlink,
                        entry.mode,
                        &pal,
                    );
                    x += 25.0;

                    let git_state = if self.prefs.show_git_badges {
                        self.git_status
                            .as_ref()
                            .and_then(|gs| gs.states.get(&entry.path).copied())
                    } else {
                        None
                    };
                    let badge_reserve = if git_state.is_some() { 26.0 } else { 0.0 };
                    let max_name_px = (name_w - 30.0 - badge_reserve).max(56.0);
                    let is_renaming_here = self
                        .inline_rename
                        .as_ref()
                        .is_some_and(|r| r.pane == pane && r.target == entry.path);
                    let name_truncated = if is_renaming_here {
                        let edit_rect = egui::Rect::from_min_max(
                            egui::pos2(x, rect.top() + 3.0),
                            egui::pos2(x + max_name_px, rect.bottom() - 3.0),
                        );
                        if let Some(ref mut rstate) = self.inline_rename {
                            let (c, k) = render_inline_rename_box(ui, edit_rect, rstate, ("list", idx));
                            if c {
                                inline_commit = true;
                            }
                            if k {
                                inline_cancel = true;
                            }
                        }
                        false
                    } else {
                        let (fitted_name, trunc) =
                            fit_single_line_text(&display_name, max_name_px, |s| {
                                ui.painter()
                                    .layout_no_wrap(s.to_owned(), font.clone(), text_color)
                                    .size()
                                    .x
                            });

                        ui.painter()
                            .with_clip_rect(egui::Rect::from_min_max(
                                egui::pos2(x, rect.top()),
                                egui::pos2(x + max_name_px, rect.bottom()),
                            ))
                            .text(
                                egui::pos2(x, y),
                                egui::Align2::LEFT_CENTER,
                                fitted_name,
                                font,
                                text_color,
                            );
                        if let Some(st) = git_state {
                            let (bg, fg) = git_badge_colors(st, &pal);
                            let chip_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.left() + name_w - 10.0, y),
                                egui::vec2(20.0, 16.0),
                            );
                            theme::paint_chip(ui.painter(), chip_rect, st.badge(), bg, fg, None);
                        }
                        trunc
                    };
                    x = rect.left() + 6.0 + name_w;

                    if show_type {
                        ui.painter().text(
                            egui::pos2(x + 4.0, y),
                            egui::Align2::LEFT_CENTER,
                            type_str,
                            mono.clone(),
                            pal.text_muted,
                        );
                        x += type_w + 4.0;
                    }

                    if show_size {
                        if self.disk_usage_mode
                            && max_du_bytes > 0
                            && let Some(bytes) = item_bytes
                        {
                            let frac = (bytes as f64 / max_du_bytes as f64).clamp(0.0, 1.0) as f32;
                            let bar_w = (size_w - 8.0).max(8.0);
                            let bar_rect = egui::Rect::from_min_size(
                                egui::pos2(x + 2.0, rect.bottom() - 5.0),
                                egui::vec2(bar_w, 3.0),
                            );
                            ui.painter().rect_filled(bar_rect, 1.5, pal.bg_elevated);
                            let fill_rect = egui::Rect::from_min_size(
                                bar_rect.min,
                                egui::vec2((bar_w * frac).max(if bytes > 0 { 2.0 } else { 0.0 }), 3.0),
                            );
                            ui.painter().rect_filled(fill_rect, 1.5, pal.accent);
                        }
                        ui.painter().text(
                            egui::pos2(x + size_w - 6.0, y),
                            egui::Align2::RIGHT_CENTER,
                            size_str,
                            mono.clone(),
                            pal.text_muted,
                        );
                        x += size_w + 14.0;
                    }

                    if show_mod {
                        ui.painter().text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            mod_str,
                            mono.clone(),
                            pal.text_muted,
                        );
                        x += mod_w + 12.0;
                    }

                    if show_perms {
                        ui.painter().text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            perm_str,
                            mono,
                            pal.text_muted,
                        );
                    }

                    if !is_renaming_here {
                        if resp.clicked() {
                            let mods = ui.input(|i| i.modifiers);
                            clicked_row = Some((idx, mods));
                            if self.prefs.single_click_open && !mods.ctrl && !mods.shift {
                                open_row = Some(entry.clone());
                            }
                        }
                        if resp.double_clicked() {
                            open_row = Some(entry.clone());
                        }
                        if resp.middle_clicked() && entry.is_dir {
                            middle_open_dir = Some(entry.path.clone());
                        }
                    }

                    let has_clip = self.clipboard.is_some();
                    let multi_sel = self.pane_tab(pane).selected.len() >= 2;
                    let has_other_pane = self.split_view;
                    let resp = if name_truncated {
                        resp.on_hover_text(&display_name)
                    } else {
                        resp
                    };
                    let custom_actions = &self.custom_actions;
                    resp.context_menu(|ui| {
                        render_entry_context_menu(
                            ui,
                            &entry,
                            idx,
                            has_clip,
                            multi_sel,
                            has_other_pane,
                            custom_actions,
                            &mut ctx_action,
                        );
                    });
                }
            });

        self.update_rubber_band(ui, pane, scroll_viewport, &visible_rects, any_item_hovered, &pal);

        if inline_commit {
            self.commit_inline_rename();
        } else if inline_cancel {
            self.cancel_inline_rename();
        }
        if clicked_row.is_some() || open_row.is_some() || ctx_action.is_some() {
            self.set_active_pane(pane);
        }
        if let Some(dir) = middle_open_dir {
            self.open_new_tab(dir);
        }
        self.apply_entry_interactions(ui, clicked_row, open_row, ctx_action, drop_transfer);
    }

    fn update_rubber_band(
        &mut self,
        ui: &egui::Ui,
        pane: ActivePane,
        viewport: egui::Rect,
        visible_rects: &[(usize, egui::Rect)],
        any_item_hovered: bool,
        pal: &theme::Palette,
    ) {
        if egui::DragAndDrop::has_any_payload(ui.ctx()) || self.has_blocking_modal() {
            self.rubber_band = None;
            return;
        }

        let (primary_down, primary_pressed, primary_released, pos, ctrl) = ui.input(|i| {
            (
                i.pointer.primary_down(),
                i.pointer.primary_pressed(),
                i.pointer.primary_released(),
                i.pointer.interact_pos(),
                i.modifiers.ctrl,
            )
        });

        // Exclude the vertical scrollbar track on the right edge so scrollbar drags
        // never start a rubber-band selection box.
        let inner_viewport = egui::Rect::from_min_max(
            viewport.min,
            egui::pos2((viewport.max.x - 14.0).max(viewport.min.x), viewport.max.y),
        );

        // Start rubber-band when dragging from empty background space inside viewport
        if primary_pressed
            && !any_item_hovered
            && !ui.ctx().egui_is_using_pointer()
            && let Some(p) = pos
            && inner_viewport.contains(p)
        {
            self.rubber_band = Some(RubberBandState {
                pane,
                origin: p,
                current: p,
            });
        }

        if let Some(rb) = &mut self.rubber_band
            && rb.pane == pane
        {
            if let Some(p) = pos {
                rb.current = p;
            }
            let drag_dist = rb.origin.distance(rb.current);
            if primary_down && drag_dist > 5.0 {
                let band = egui::Rect::from_two_pos(rb.origin, rb.current).intersect(viewport);
                let fill = egui::Color32::from_rgba_unmultiplied(
                    pal.accent.r(),
                    pal.accent.g(),
                    pal.accent.b(),
                    44,
                );
                ui.painter().rect_filled(band, 3.0, fill);
                ui.painter().rect_stroke(
                    band,
                    3.0,
                    egui::Stroke::new(1.2, pal.accent),
                    egui::StrokeKind::Inside,
                );

                // Select all visible items intersecting the rubber-band rectangle
                let tab = self.pane_tab_mut(pane);
                if !ctrl {
                    tab.selected.clear();
                }
                let mut last_idx = None;
                for &(idx, item_rect) in visible_rects {
                    if band.intersects(item_rect)
                        && let Some(e) = tab.entries.get(idx)
                    {
                        tab.selected.insert(e.path.clone());
                        last_idx = Some(idx);
                    }
                }
                if last_idx.is_some() {
                    tab.last_selected_idx = last_idx;
                }
            }
            if primary_released || !primary_down {
                self.rubber_band = None;
                self.sync_preview_to_selection();
            }
        }
    }

    fn render_thumbnail_grid(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        let pal = theme::palette(self.theme);
        let tile_w = self.thumb_size.clamp(72.0, 220.0);
        let (thumb_h, max_label_lines, line_h, tile_h) = grid_tile_metrics(tile_w);
        let spacing = 10.0;
        let avail_w = ui.available_width().max(tile_w);
        let cols = ((avail_w + spacing) / (tile_w + spacing)).floor().max(1.0) as usize;

        let total_entries = self.pane_tab(pane).entries.len();
        let tab_id = self.pane_tab(pane).id;
        let total_rows = total_entries.div_ceil(cols);
        self.pane_tab_mut(pane).last_grid_cols = cols;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut thumb_requests: Vec<(PathBuf, Option<std::time::SystemTime>)> = Vec::new();
        let mut prefetch_requests: Vec<(PathBuf, Option<std::time::SystemTime>)> = Vec::new();
        let mut last_visible_row: usize = 0;
        let mut inline_commit = false;
        let mut inline_cancel = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let prev_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = spacing;
        let grid_row_step = tile_h + spacing;
        let mut visible_rects: Vec<(usize, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("thumb_grid", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, tile_h, total_rows, |ui, row_range| {
                if self.scroll_to_selection && self.active_pane == pane {
                    if let Some(sel_idx) = self.pane_tab(pane).last_selected_idx {
                        let target_grid_row = sel_idx / cols;
                        let origin_y = ui.max_rect().top() - row_range.start as f32 * grid_row_step;
                        let target_y = origin_y + target_grid_row as f32 * grid_row_step;
                        ui.scroll_to_rect(
                            egui::Rect::from_x_y_ranges(
                                ui.max_rect().x_range(),
                                target_y..=(target_y + tile_h),
                            ),
                            None,
                        );
                    }
                    self.scroll_to_selection = false;
                }
                last_visible_row = row_range.end;
                for grid_row in row_range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        let start = grid_row * cols;
                        let end = (start + cols).min(total_entries);
                        for idx in start..end {
                            let entry = self.pane_tab(pane).entries[idx].clone();
                            let is_selected =
                                self.pane_tab(pane).selected.contains(&entry.path);

                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(tile_w, tile_h),
                                egui::Sense::click_and_drag(),
                            );
                            visible_rects.push((idx, rect));
                            if resp.hovered() {
                                any_item_hovered = true;
                            }

                            if resp.drag_started() {
                                self.set_active_pane(pane);
                                let paths = self.drag_paths_for(&entry.path);
                                resp.dnd_set_drag_payload(DragPayload { paths });
                            }

                            let is_drop_hover = entry.is_dir
                                && resp.dnd_hover_payload::<DragPayload>().is_some();
                            if entry.is_dir
                                && let Some(payload) = resp.dnd_release_payload::<DragPayload>()
                            {
                                drop_transfer = Some((
                                    payload.paths.clone(),
                                    entry.path.clone(),
                                    ctrl_held,
                                ));
                            }

                            // Material 3 tonal tile background
                            if is_selected {
                                ui.painter().rect_filled(rect, 10.0, pal.primary_container);
                            } else if resp.hovered() {
                                theme::paint_tonal_card(ui.painter(), rect, &pal, 3, 10.0);
                            } else {
                                theme::paint_tonal_card(ui.painter(), rect, &pal, 1, 10.0);
                            }
                            if is_drop_hover {
                                ui.painter().rect_stroke(
                                    rect,
                                    9.0,
                                    egui::Stroke::new(2.0, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            } else if is_selected {
                                ui.painter().rect_stroke(
                                    rect,
                                    9.0,
                                    egui::Stroke::new(1.5, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            } else if resp.hovered() {
                                ui.painter().rect_stroke(
                                    rect,
                                    9.0,
                                    egui::Stroke::new(1.0, pal.border),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Thumbnail area (scales proportionally with tile_w)
                            let thumb_box = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 8.0, rect.top() + 8.0),
                                egui::pos2(rect.right() - 8.0, rect.top() + 8.0 + thumb_h),
                            );

                            let is_video = !entry.is_dir && is_thumbnailable_video(&entry.path);
                            let thumb_allowed = self.prefs.thumbs_enabled
                                && !entry.is_dir
                                && is_thumbnailable(&entry.path)
                                && if is_video {
                                    self.prefs.thumbs_videos
                                } else if crate::thumbs::is_thumbnailable_pdf(&entry.path) {
                                    self.prefs.thumbs_pdfs
                                } else if crate::thumbs::is_thumbnailable_svg(&entry.path) {
                                    self.prefs.thumbs_svgs
                                } else {
                                    self.prefs.thumbs_images
                                        && entry.size <= self.prefs.max_thumb_image_mb.saturating_mul(1024 * 1024)
                                };
                            if thumb_allowed {
                                let current_modified = entry.modified;
                                let should_reload = match self.thumbs.get(&entry.path) {
                                    Some(CachedThumb { modified, state }) => {
                                        *modified != current_modified
                                            && !matches!(state, ThumbState::Loading)
                                    }
                                    None => false,
                                };
                                if should_reload {
                                    self.thumbs.remove(&entry.path);
                                }
                                match self.thumbs.get(&entry.path) {
                                    Some(CachedThumb {
                                        state: ThumbState::Ready(tex, duration),
                                        ..
                                    }) => {
                                        let tex_size = tex.resolution_vec2();
                                        let scale = (thumb_box.width() / tex_size.x)
                                            .min(thumb_box.height() / tex_size.y)
                                            .min(1.5);
                                        let draw_size = tex_size * scale;
                                        let img_rect = egui::Rect::from_center_size(
                                            thumb_box.center(),
                                            draw_size,
                                        );
                                        ui.painter().image(
                                            tex.id(),
                                            img_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            egui::Color32::WHITE,
                                        );
                                        if is_video && self.prefs.show_video_badges {
                                            theme::paint_video_play_badge(ui.painter(), img_rect);
                                            if let Some(dur) = duration {
                                                theme::paint_duration_badge(ui.painter(), img_rect, dur);
                                            }
                                        }
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Loading,
                                        ..
                                    }) => {
                                        icons::paint_grid_vector_icon(
                                            ui.painter(),
                                            thumb_box,
                                            &entry.path,
                                            entry.is_dir,
                                            entry.is_symlink,
                                            entry.mode,
                                            &pal,
                                        );
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Failed,
                                        ..
                                    }) => {
                                        icons::paint_grid_vector_icon(
                                            ui.painter(),
                                            thumb_box,
                                            &entry.path,
                                            entry.is_dir,
                                            entry.is_symlink,
                                            entry.mode,
                                            &pal,
                                        );
                                    }
                                    None => {
                                        thumb_requests.push((entry.path.clone(), entry.modified));
                                        icons::paint_grid_vector_icon(
                                            ui.painter(),
                                            thumb_box,
                                            &entry.path,
                                            entry.is_dir,
                                            entry.is_symlink,
                                            entry.mode,
                                            &pal,
                                        );
                                    }
                                }
                            } else {
                                icons::paint_grid_vector_icon(
                                    ui.painter(),
                                    thumb_box,
                                    &entry.path,
                                    entry.is_dir,
                                    entry.is_symlink,
                                    entry.mode,
                                    &pal,
                                );
                            }

                            // Multi-line wrapped filename label (up to 3 crisp lines) or inline rename
                            let label_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 6.0, rect.top() + 8.0 + thumb_h + 6.0),
                                egui::pos2(rect.right() - 6.0, rect.bottom() - 4.0),
                            );
                            let is_renaming_here = self
                                .inline_rename
                                .as_ref()
                                .is_some_and(|r| r.pane == pane && r.target == entry.path);
                            let was_truncated = if is_renaming_here {
                                let edit_rect = egui::Rect::from_min_max(
                                    egui::pos2(label_rect.left(), label_rect.top()),
                                    egui::pos2(label_rect.right(), (label_rect.top() + 24.0).min(label_rect.bottom())),
                                );
                                if let Some(ref mut rstate) = self.inline_rename {
                                    let (c, k) = render_inline_rename_box(ui, edit_rect, rstate, ("grid", idx));
                                    if c {
                                        inline_commit = true;
                                    }
                                    if k {
                                        inline_cancel = true;
                                    }
                                }
                                false
                            } else {
                                let label_font = egui::FontId::proportional(13.0);
                                let text_color = if is_selected {
                                    pal.text_primary
                                } else if entry.is_dir {
                                    pal.folder_color
                                } else {
                                    pal.text_primary
                                };
                                let effective_lines = max_label_lines.min(self.prefs.grid_label_lines.clamp(2, 3));
                                let (lines, trunc) = wrap_filename_lines(
                                    &entry.name,
                                    label_rect.width(),
                                    effective_lines,
                                    |s| {
                                        ui.painter()
                                            .layout_no_wrap(
                                                s.to_owned(),
                                                label_font.clone(),
                                                text_color,
                                            )
                                            .size()
                                            .x
                                    },
                                );
                                let label_painter = ui.painter().with_clip_rect(label_rect);
                                let total_text_h = lines.len() as f32 * line_h;
                                let start_y = if lines.len() == 1 {
                                    label_rect.top() + ((label_rect.height() - total_text_h) * 0.25).max(0.0)
                                } else {
                                    label_rect.top()
                                };
                                for (line_idx, line) in lines.iter().enumerate() {
                                    label_painter.text(
                                        egui::pos2(
                                            label_rect.center().x,
                                            start_y + line_idx as f32 * line_h,
                                        ),
                                        egui::Align2::CENTER_TOP,
                                        line,
                                        label_font.clone(),
                                        text_color,
                                    );
                                }
                                trunc
                            };

                            if !is_renaming_here {
                                if resp.clicked() {
                                    let mods = ui.input(|i| i.modifiers);
                                    clicked_row = Some((idx, mods));
                                    if self.prefs.single_click_open && !mods.ctrl && !mods.shift {
                                        open_row = Some(entry.clone());
                                    }
                                }
                                if resp.double_clicked() {
                                    open_row = Some(entry.clone());
                                }
                                if resp.middle_clicked() && entry.is_dir {
                                    middle_open_dir = Some(entry.path.clone());
                                }
                            }

                            let has_clip = self.clipboard.is_some();
                            let multi_sel = self.pane_tab(pane).selected.len() >= 2;
                            let has_other_pane = self.split_view;
                            let resp = if was_truncated {
                                resp.on_hover_text(&entry.name)
                            } else {
                                resp
                            };
                            let custom_actions = &self.custom_actions;
                            resp.context_menu(|ui| {
                                render_entry_context_menu(
                                    ui,
                                    &entry,
                                    idx,
                                    has_clip,
                                    multi_sel,
                                    has_other_pane,
                                    custom_actions,
                                    &mut ctx_action,
                                );
                            });
                        }
                    });
                }
            });
        ui.spacing_mut().item_spacing.y = prev_spacing_y;

        self.update_rubber_band(ui, pane, scroll_viewport, &visible_rects, any_item_hovered, &pal);

        // Smart prefetch: queue next 2 upcoming rows at lower priority
        if self.prefs.thumbs_enabled && last_visible_row < total_rows {
            let pf_start = last_visible_row * cols;
            let pf_end = ((last_visible_row + 2) * cols).min(total_entries);
            for idx in pf_start..pf_end {
                let e = &self.pane_tab(pane).entries[idx];
                if !e.is_dir && is_thumbnailable(&e.path) && !self.thumbs.contains_key(&e.path) {
                    prefetch_requests.push((e.path.clone(), e.modified));
                }
            }
        }

        for (path, modified) in thumb_requests {
            self.thumbs.insert(
                path.clone(),
                CachedThumb {
                    modified,
                    state: ThumbState::Loading,
                },
            );
            self.thumb_worker.request(path, modified);
        }
        for (path, modified) in prefetch_requests {
            self.thumbs.insert(
                path.clone(),
                CachedThumb {
                    modified,
                    state: ThumbState::Loading,
                },
            );
            self.thumb_worker.request_prefetch(path, modified);
        }

        if inline_commit {
            self.commit_inline_rename();
        } else if inline_cancel {
            self.cancel_inline_rename();
        }
        if clicked_row.is_some() || open_row.is_some() || ctx_action.is_some() {
            self.set_active_pane(pane);
        }
        if let Some(dir) = middle_open_dir {
            self.open_new_tab(dir);
        }
        self.apply_entry_interactions(ui, clicked_row, open_row, ctx_action, drop_transfer);
    }

    fn render_compact_view(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        let pal = theme::palette(self.theme);
        let spacing_x = COMPACT_SPACING_X;
        let spacing_y = 3.0_f32;
        let row_h = 26.0_f32;
        let (cols, _) = compact_grid_metrics(ui.available_width());

        let total_entries = self.pane_tab(pane).entries.len();
        let tab_id = self.pane_tab(pane).id;
        let total_rows = total_entries.div_ceil(cols);
        self.pane_tab_mut(pane).last_grid_cols = cols;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut inline_commit = false;
        let mut inline_cancel = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let prev_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = spacing_y;
        let row_step = row_h + spacing_y;
        let mut visible_rects: Vec<(usize, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("compact_view", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, row_h, total_rows, |ui, row_range| {
                if self.scroll_to_selection && self.active_pane == pane {
                    if let Some(sel_idx) = self.pane_tab(pane).last_selected_idx {
                        let target_row = sel_idx / cols;
                        let origin_y = ui.max_rect().top() - row_range.start as f32 * row_step;
                        let target_y = origin_y + target_row as f32 * row_step;
                        ui.scroll_to_rect(
                            egui::Rect::from_x_y_ranges(
                                ui.max_rect().x_range(),
                                target_y..=(target_y + row_h),
                            ),
                            None,
                        );
                    }
                    self.scroll_to_selection = false;
                }
                let inner_w = ui.available_width().max(1.0);
                let col_w = ((inner_w - spacing_x * (cols.saturating_sub(1) as f32))
                    / cols as f32)
                    .max(1.0);
                for compact_row in row_range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing_x;
                        let start = compact_row * cols;
                        let end = (start + cols).min(total_entries);
                        for idx in start..end {
                            let entry = self.pane_tab(pane).entries[idx].clone();
                            let is_selected =
                                self.pane_tab(pane).selected.contains(&entry.path);

                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(col_w, row_h),
                                egui::Sense::click_and_drag(),
                            );
                            visible_rects.push((idx, rect));
                            if resp.hovered() {
                                any_item_hovered = true;
                            }

                            if resp.drag_started() {
                                self.set_active_pane(pane);
                                let paths = self.drag_paths_for(&entry.path);
                                resp.dnd_set_drag_payload(DragPayload { paths });
                            }

                            let is_drop_hover = entry.is_dir
                                && resp.dnd_hover_payload::<DragPayload>().is_some();
                            if entry.is_dir
                                && let Some(payload) = resp.dnd_release_payload::<DragPayload>()
                            {
                                drop_transfer = Some((
                                    payload.paths.clone(),
                                    entry.path.clone(),
                                    ctrl_held,
                                ));
                            }

                            if is_selected {
                                ui.painter().rect_filled(rect, 6.0, pal.accent_soft);
                            } else if resp.hovered() {
                                ui.painter().rect_filled(rect, 6.0, pal.bg_elevated);
                            }
                            if is_drop_hover {
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    egui::Stroke::new(1.5, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            let icon_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.left() + 14.0, rect.center().y),
                                egui::vec2(17.0, 17.0),
                            );
                            icons::paint_entry_icon(
                                ui.painter(),
                                icon_rect,
                                &entry.path,
                                entry.is_dir,
                                entry.is_symlink,
                                entry.mode,
                                &pal,
                            );

                            let link_suffix = if entry.is_symlink { " →" } else { "" };
                            let display_name = format!("{}{link_suffix}", entry.name);
                            let text_x = rect.left() + 28.0;
                            let max_text_w = (rect.right() - text_x - 6.0).max(0.0);
                            let is_renaming_here = self
                                .inline_rename
                                .as_ref()
                                .is_some_and(|r| r.pane == pane && r.target == entry.path);
                            let was_truncated = if is_renaming_here {
                                let edit_rect = egui::Rect::from_min_max(
                                    egui::pos2(text_x, rect.top() + 2.0),
                                    egui::pos2((rect.right() - 4.0).max(text_x + 40.0), rect.bottom() - 2.0),
                                );
                                if let Some(ref mut rstate) = self.inline_rename {
                                    let (c, k) = render_inline_rename_box(ui, edit_rect, rstate, ("compact", idx));
                                    if c {
                                        inline_commit = true;
                                    }
                                    if k {
                                        inline_cancel = true;
                                    }
                                }
                                false
                            } else {
                                let font = egui::FontId::proportional(13.0);
                                let text_color = if is_selected {
                                    pal.text_primary
                                } else if entry.is_dir {
                                    pal.folder_color
                                } else {
                                    pal.text_primary
                                };
                                let (fitted, trunc) =
                                    fit_single_line_text(&display_name, max_text_w, |s| {
                                        ui.painter()
                                            .layout_no_wrap(s.to_owned(), font.clone(), text_color)
                                            .size()
                                            .x
                                    });
                                let text_clip = egui::Rect::from_min_max(
                                    egui::pos2(text_x, rect.top()),
                                    egui::pos2((rect.right() - 4.0).max(text_x), rect.bottom()),
                                )
                                .intersect(ui.clip_rect());
                                ui.painter().with_clip_rect(text_clip).text(
                                    egui::pos2(text_x, rect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    fitted,
                                    font,
                                    text_color,
                                );
                                trunc
                            };

                            if !is_renaming_here {
                                if resp.clicked() {
                                    let mods = ui.input(|i| i.modifiers);
                                    clicked_row = Some((idx, mods));
                                    if self.prefs.single_click_open && !mods.ctrl && !mods.shift {
                                        open_row = Some(entry.clone());
                                    }
                                }
                                if resp.double_clicked() {
                                    open_row = Some(entry.clone());
                                }
                                if resp.middle_clicked() && entry.is_dir {
                                    middle_open_dir = Some(entry.path.clone());
                                }
                            }

                            let has_clip = self.clipboard.is_some();
                            let multi_sel = self.pane_tab(pane).selected.len() >= 2;
                            let has_other_pane = self.split_view;
                            let resp = if was_truncated {
                                let tip = if entry.is_dir {
                                    entry.name.clone()
                                } else {
                                    format!("{} ({})", entry.name, format_size(entry.size))
                                };
                                resp.on_hover_text(tip)
                            } else {
                                resp
                            };
                            let custom_actions = &self.custom_actions;
                            resp.context_menu(|ui| {
                                render_entry_context_menu(
                                    ui,
                                    &entry,
                                    idx,
                                    has_clip,
                                    multi_sel,
                                    has_other_pane,
                                    custom_actions,
                                    &mut ctx_action,
                                );
                            });
                        }
                    });
                }
            });
        ui.spacing_mut().item_spacing.y = prev_spacing_y;

        self.update_rubber_band(
            ui,
            pane,
            scroll_viewport,
            &visible_rects,
            any_item_hovered,
            &pal,
        );

        if inline_commit {
            self.commit_inline_rename();
        } else if inline_cancel {
            self.cancel_inline_rename();
        }
        if clicked_row.is_some() || open_row.is_some() || ctx_action.is_some() {
            self.set_active_pane(pane);
        }
        if let Some(dir) = middle_open_dir {
            self.open_new_tab(dir);
        }
        self.apply_entry_interactions(ui, clicked_row, open_row, ctx_action, drop_transfer);
    }

    fn apply_entry_interactions(
        &mut self,
        ui: &egui::Ui,
        clicked_row: Option<(usize, egui::Modifiers)>,
        open_row: Option<FileEntry>,
        ctx_action: Option<ContextAction>,
        drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)>,
    ) {
        if let Some((idx, mods)) = clicked_row {
            self.select_row(idx, mods);
        }
        if let Some(entry) = open_row {
            self.open_entry(&entry);
        }
        if let Some((paths, dst, is_copy)) = drop_transfer {
            self.transfer_paths(&paths, &dst, is_copy);
        }
        if let Some(action) = ctx_action {
            match action {
                ContextAction::Open(e) => self.open_entry(&e),
                ContextAction::OpenInNewTab(p) => self.open_new_tab(p),
                ContextAction::OpenWith(e) => self.open_entry_with(&e),
                ContextAction::ChooseDefaultApp(e) => self.open_choose_default_app(&e),
                ContextAction::Copy(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.copy_selected(ClipboardMode::Copy);
                }
                ContextAction::Cut(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.copy_selected(ClipboardMode::Cut);
                }
                ContextAction::Paste => self.paste_clipboard(),
                ContextAction::PasteAsSymlink => self.paste_as_symlink(),
                ContextAction::Duplicate(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.duplicate_selected();
                }
                ContextAction::QuickLook(e) => {
                    let tab = self.tab_mut();
                    tab.selected.clear();
                    tab.selected.insert(e.path.clone());
                    if let Some(idx) = tab.entries.iter().position(|x| x.path == e.path) {
                        tab.last_selected_idx = Some(idx);
                    }
                    self.open_quick_look();
                }
                ContextAction::Rename(e) => {
                    if self.prefs.inline_rename_enabled {
                        let pane = self.active_pane;
                        self.start_inline_rename(pane, e);
                    } else {
                        self.modal = Some(Modal::Rename {
                            target: e.path,
                            new_name: e.name,
                        });
                    }
                }
                ContextAction::BulkRename => {
                    self.start_rename_selected();
                }
                ContextAction::CreateSymlink(e) => {
                    self.modal = Some(Modal::CreateSymlink {
                        target: e.path,
                        link_name: format!("{} (link)", e.name),
                    });
                }
                ContextAction::CopyToOtherPane(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.transfer_selected_to_other_pane(true);
                }
                ContextAction::MoveToOtherPane(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.transfer_selected_to_other_pane(false);
                }
                ContextAction::CopyPath(p) => {
                    ui.ctx().copy_text(p.display().to_string());
                    self.status_msg = "Copied path to clipboard".to_owned();
                }
                ContextAction::CopyName(name) => {
                    ui.ctx().copy_text(name);
                    self.status_msg = "Copied filename to clipboard".to_owned();
                }
                ContextAction::Compress(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    let targets = self.selected_paths();
                    self.open_compress_modal(targets);
                }
                ContextAction::PeekArchive(p) => {
                    self.open_archive_peek(p);
                }
                ContextAction::RunCustomAction(act_idx) => {
                    if let Some(act) = self.custom_actions.get(act_idx).cloned() {
                        let dir = self.tab().current_dir.clone();
                        let selected = self.selected_paths();
                        match custom_actions::expand_and_run_action(&act, &dir, &selected) {
                            Ok(cmd) => {
                                self.status_msg = format!("Ran '{}': {cmd}", act.name);
                            }
                            Err(e) => {
                                self.status_msg = format!("Action '{}' failed: {e}", act.name);
                            }
                        }
                    }
                }
                ContextAction::ManageCustomActions => {
                    self.open_custom_actions_modal();
                }
                ContextAction::Extract(p) => match fs_ops::extract_archive(&p) {
                    Ok(dir) => {
                        self.reload_entries();
                        self.status_msg = format!(
                            "Extracted to {}",
                            dir.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        );
                    }
                    Err(e) => self.status_msg = format!("Extract failed: {e}"),
                },
                ContextAction::Properties(e) => self.open_properties_for(e),
                ContextAction::Trash(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    if self.prefs.confirm_trash {
                        let targets = self.selected_paths();
                        if !targets.is_empty() {
                            self.modal = Some(Modal::ConfirmTrash { targets });
                        }
                    } else {
                        self.trash_selected();
                    }
                }
                ContextAction::PermanentDelete(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    let targets = self.selected_paths();
                    if !targets.is_empty() {
                        if self.prefs.confirm_permanent_delete {
                            self.modal = Some(Modal::ConfirmPermanentDelete { targets });
                        } else {
                            for t in &targets {
                                let _ = fs_ops::delete_permanently(t);
                            }
                            self.tab_mut().selected.clear();
                            self.clear_preview();
                            self.reload_entries();
                            self.status_msg = format!("Permanently deleted {} item(s)", targets.len());
                        }
                    }
                }
            }
        }
    }

    fn toggle_sort(&mut self, col: SortColumn) {
        if self.sort_col == col {
            self.sort_order = self.sort_order.toggle();
        } else {
            self.sort_col = col;
            self.sort_order = SortOrder::Asc;
        }
        let sort_col = self.sort_col;
        let sort_order = self.sort_order;
        let sort_opts = self.sort_options();
        fs_ops::sort_entries_with_options(
            &mut self.tabs[self.active_tab].entries,
            sort_col,
            sort_order,
            sort_opts,
        );
        if let Some(rt) = &mut self.right_tab {
            fs_ops::sort_entries_with_options(&mut rt.entries, sort_col, sort_order, sort_opts);
        }
        self.save_prefs();
    }

    fn render_preview(&self, ui: &mut egui::Ui) {
        ui.strong("Preview");
        ui.separator();

        let Some(entry) = self.primary_selected_entry() else {
            ui.weak("Select a file or folder to preview.");
            return;
        };

        ui.strong(&entry.name);
        ui.add_space(4.0);
        egui::Grid::new("meta_grid")
            .num_columns(2)
            .spacing([8.0, 2.0])
            .show(ui, |ui| {
                ui.weak("Type:");
                ui.label(if entry.is_symlink {
                    "Symlink"
                } else if entry.is_dir {
                    "Directory"
                } else {
                    "File"
                });
                ui.end_row();

                if !entry.is_dir {
                    ui.weak("Size:");
                    ui.label(self.fmt_size(entry.size));
                    ui.end_row();
                }

                ui.weak("Perms:");
                ui.monospace(format_permissions(
                    entry.mode,
                    entry.is_dir,
                    entry.is_symlink,
                ));
                ui.end_row();

                ui.weak("Modified:");
                ui.label(self.fmt_modified(entry.modified));
                ui.end_row();
            });

        ui.separator();

        match &self.preview_data {
            PreviewData::Empty => {}
            PreviewData::Loading => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Loading preview...");
                });
            }
            PreviewData::Directory { item_count } => {
                ui.label(format!("Contains {item_count} item(s)."));
            }
            PreviewData::Text { content, truncated } => {
                if *truncated {
                    ui.weak(format!("Showing first {} KiB:", self.prefs.max_text_preview_kb));
                }
                let pal = theme::palette(self.theme);
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        render_code_or_text(ui, content, &entry.path, 12.0, &pal);
                    });
            }
            PreviewData::Pdf {
                page, total_pages, ..
            } => {
                ui.weak(format!("PDF  •  Page {page} / {total_pages}"));
                ui.add_space(4.0);
                if let Some(tex) = &self.preview_texture {
                    let avail = ui.available_size();
                    let tex_size = tex.resolution_vec2();
                    let scale = (avail.x / tex_size.x)
                        .min(avail.y / tex_size.y)
                        .clamp(0.05, 1.0);
                    ui.image((tex.id(), tex_size * scale));
                }
            }
            PreviewData::Image {
                width,
                height,
                video_meta,
                ..
            } => {
                if let Some(vm) = video_meta {
                    let mut chips = Vec::new();
                    if let Some(dur) = vm.duration_secs {
                        chips.push(format_duration(dur));
                    }
                    if let Some(res) = vm.formatted_resolution() {
                        chips.push(res);
                    }
                    if let Some(vc) = &vm.video_codec {
                        chips.push(vc.to_uppercase());
                    }
                    if let Some(ac) = &vm.audio_codec {
                        chips.push(ac.to_uppercase());
                    }
                    if let Some(fps) = vm.fps {
                        chips.push(format!("{fps:.1} fps"));
                    }
                    if let Some(br) = vm.formatted_bitrate() {
                        chips.push(br);
                    }
                    if !chips.is_empty() {
                        ui.weak(chips.join("  •  "));
                    }
                } else {
                    ui.weak(format!("{width} × {height} px"));
                }
                ui.add_space(4.0);
                if let Some(tex) = &self.preview_texture {
                    let avail = ui.available_size();
                    let tex_size = tex.resolution_vec2();
                    let scale = (avail.x / tex_size.x)
                        .min(avail.y / tex_size.y)
                        .clamp(0.05, 1.0);
                    ui.image((tex.id(), tex_size * scale));
                }
            }
            PreviewData::Binary { reason } => {
                ui.weak(reason);
            }
            PreviewData::Error(err) => {
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }
        }
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette(self.theme);
        let in_trash = self.tab().in_trash;
        let item_count = if in_trash {
            self.tab().trash_items.len()
        } else {
            self.tab().entries.len()
        };
        let sel_count = if in_trash {
            self.tab().trash_selected.len()
        } else {
            self.tab().selected.len()
        };
        let selected_size: u64 = if in_trash {
            let tab = self.tab();
            tab.trash_items
                .iter()
                .filter(|i| !i.is_dir && tab.trash_selected.contains(&i.trashed_path))
                .map(|i| i.size)
                .sum()
        } else {
            let tab = self.tab();
            tab.entries
                .iter()
                .filter(|e| !e.is_dir && tab.selected.contains(&e.path))
                .map(|e| e.size)
                .sum()
        };

        let mut zoom_changed = false;
        ui.horizontal(|ui| {
            ui.label(format!("{item_count} items"));
            if sel_count > 0 {
                ui.separator();
                ui.label(format!(
                    "{sel_count} selected ({})",
                    self.fmt_size(selected_size)
                ));
            }
            if let Some(clip) = &self.clipboard {
                ui.separator();
                let verb = if clip.mode == ClipboardMode::Copy {
                    "Copy"
                } else {
                    "Cut"
                };
                ui.label(format!("Clipboard: {verb} {}", clip.paths.len()));
            }
            if !in_trash && let Some(ds) = self.current_disk_space {
                ui.separator();
                let ratio = ds.used_ratio();
                let color = if ratio >= 0.90 {
                    pal.danger
                } else if ratio >= 0.75 {
                    pal.warning
                } else {
                    pal.text_muted
                };
                ui.colored_label(
                    color,
                    format!("{} free", format_size(ds.available_bytes)),
                )
                .on_hover_text(format!(
                    "{} used / {} total ({:.0}%)",
                    format_size(ds.used_bytes()),
                    format_size(ds.total_bytes),
                    ratio * 100.0
                ));
            }
            if !in_trash
                && self.prefs.show_git_badges
                && let Some(gs) = self.git_status.clone()
            {
                ui.separator();
                let label = if gs.dirty_count > 0 {
                    format!("{} ({})", gs.branch, gs.dirty_count)
                } else {
                    gs.branch.clone()
                };
                let (chip_rect, chip_resp) =
                    ui.allocate_exact_size(egui::vec2((label.len() as f32 * 7.2 + 28.0).clamp(64.0, 210.0), 20.0), egui::Sense::click());
                let bg = if gs.dirty_count > 0 {
                    pal.primary_container
                } else {
                    pal.surface_high
                };
                let fg = if gs.dirty_count > 0 {
                    pal.on_primary_container
                } else {
                    pal.text_primary
                };
                ui.painter().rect_filled(chip_rect, 10.0, bg);
                let icon_rect = egui::Rect::from_center_size(
                    egui::pos2(chip_rect.left() + 12.0, chip_rect.center().y),
                    egui::vec2(12.0, 12.0),
                );
                icons::paint_ui_icon(ui.painter(), icon_rect, UiIcon::GitBranch, fg);
                ui.painter().text(
                    egui::pos2(chip_rect.left() + 22.0, chip_rect.center().y),
                    egui::Align2::LEFT_CENTER,
                    label,
                    egui::FontId::proportional(11.5),
                    fg,
                );
                if chip_resp
                    .on_hover_text(format!("Git repo root: {} (click to jump)", gs.repo_root.display()))
                    .clicked()
                {
                    self.navigate_to(gs.repo_root, true);
                }
            }
            if self.watcher.is_active() && !in_trash {
                ui.separator();
                ui.colored_label(pal.success, "● Live");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                // Dolphin-style Grid Zoom Slider in the status bar
                if self.view_mode == ViewMode::Grid {
                    let resp = ui.add(
                        egui::Slider::new(&mut self.thumb_size, 72.0..=220.0)
                            .show_value(false)
                            .trailing_fill(true),
                    );
                    if resp.changed() {
                        zoom_changed = true;
                    }
                    ui.weak("Zoom");
                    ui.separator();
                }
                ui.weak(&self.status_msg);
            });
        });
        if zoom_changed {
            self.save_prefs();
        }
    }

    fn render_transfer_bar(&mut self, ui: &mut egui::Ui) {
        let Some(xfer) = &self.active_transfer else {
            return;
        };
        let pal = theme::palette(self.theme);
        let p = &xfer.progress;
        let verb = if p.op == TransferOp::Copy {
            "Copying"
        } else {
            "Moving"
        };
        let frac = if p.bytes_total > 0 {
            (p.bytes_done as f32 / p.bytes_total as f32).clamp(0.0, 1.0)
        } else if p.items_total > 0 {
            (p.items_done as f32 / p.items_total as f32).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let mut cancel_now = false;
        ui.horizontal(|ui| {
            ui.strong(format!("{verb}:"));
            ui.label(&p.current_name);
            ui.weak(format!(
                "({}/{} — {} / {})",
                p.items_done,
                p.items_total,
                format_size(p.bytes_done),
                format_size(p.bytes_total)
            ));
            let bar_w = (ui.available_width() - 90.0).clamp(80.0, 260.0);
            ui.add_sized(
                [bar_w, 16.0],
                egui::ProgressBar::new(frac)
                    .fill(pal.accent)
                    .show_percentage(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.button("Cancel").clicked() {
                    cancel_now = true;
                }
            });
        });
        if cancel_now && let Some(xfer) = &self.active_transfer {
            xfer.cancel();
        }
    }

    fn render_conflict_dialog(&mut self, ctx: &egui::Context) {
        let Some(prompt) = self
            .active_transfer
            .as_ref()
            .and_then(|t| t.pending_conflict.clone())
        else {
            return;
        };

        let mut chosen: Option<ConflictAction> = None;
        let apply_all = &mut self.conflict_apply_all;
        let pal = theme::palette(self.theme);

        egui::Window::new("File Conflict")
            .collapsible(false)
            .resizable(false)
            .default_width(440.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let name = prompt
                    .dst
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| prompt.dst.display().to_string());
                ui.colored_label(
                    pal.warning,
                    format!("\"{name}\" already exists in the destination."),
                );
                ui.weak(format!("From: {}", prompt.src.display()));
                ui.add_space(6.0);
                egui::Grid::new("conflict_compare")
                    .num_columns(3)
                    .spacing([14.0, 4.0])
                    .show(ui, |ui| {
                        ui.weak("");
                        ui.strong("Source");
                        ui.strong("Existing");
                        ui.end_row();

                        ui.weak("Size:");
                        ui.label(if prompt.src_is_dir {
                            "Folder".to_owned()
                        } else {
                            format_size(prompt.src_size)
                        });
                        ui.label(if prompt.dst_is_dir {
                            "Folder".to_owned()
                        } else {
                            format_size(prompt.dst_size)
                        });
                        ui.end_row();

                        ui.weak("Modified:");
                        ui.label(format_modified(prompt.src_modified));
                        ui.label(format_modified(prompt.dst_modified));
                        ui.end_row();
                    });

                ui.add_space(8.0);
                ui.checkbox(apply_all, "Apply to all remaining conflicts");
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    if ui.button("Overwrite").clicked() {
                        chosen = Some(ConflictAction::Overwrite);
                    }
                    if ui.button("Skip").clicked() {
                        chosen = Some(ConflictAction::Skip);
                    }
                    if ui.button("Auto-Rename").clicked() {
                        chosen = Some(ConflictAction::AutoRename);
                    }
                    if ui.button("Cancel Transfer").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        chosen = Some(ConflictAction::Cancel);
                    }
                });
            });

        if let Some(action) = chosen {
            let all = self.conflict_apply_all;
            if let Some(xfer) = &mut self.active_transfer {
                xfer.resolve_conflict(action, all);
            }
        }
    }

    fn render_drag_overlays(&self, ctx: &egui::Context) {
        // 1. Floating tooltip when dragging internal files
        if let Some(payload) = egui::DragAndDrop::payload::<DragPayload>(ctx) {
            let ctrl = ctx.input(|i| i.modifiers.ctrl);
            let verb = if ctrl { "Copy" } else { "Move" };
            let count = payload.paths.len();
            if let Some(pos) = ctx.pointer_latest_pos() {
                egui::Area::new(egui::Id::unique("internal_drag_tooltip"))
                    .fixed_pos(pos + egui::vec2(14.0, 14.0))
                    .interactable(false)
                    .order(egui::Order::Tooltip)
                    .show(ctx, |ui| {
                        egui::Frame::popup(ui.style()).show(ui, |ui| {
                            ui.label(format!(
                                "{verb} {count} item(s) — hold Ctrl to copy"
                            ));
                        });
                    });
            }
        }

        // 2. Full-window drop overlay when dragging OS files over rust-fm
        let (hovered_count, shift) =
            ctx.input(|i| (i.raw.hovered_files.len(), i.modifiers.shift));
        if hovered_count > 0 {
            let verb = if shift { "Move" } else { "Copy" };
            let dir_name = self.tab().title();
            let screen = ctx.content_rect();
            let painter = ctx.layer_painter(egui::LayerId::new(
                egui::Order::Foreground,
                egui::Id::unique("os_drop_overlay"),
            ));
            painter.rect_filled(screen, 0.0, egui::Color32::from_black_alpha(150));
            painter.text(
                screen.center(),
                egui::Align2::CENTER_CENTER,
                format!("Drop {hovered_count} file(s) to {verb} into \"{dir_name}\""),
                egui::FontId::proportional(22.0),
                egui::Color32::WHITE,
            );
        }
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
        let mut close_modal = false;
        let mut action: Option<ModalAction> = None;

        if let Some(modal) = &mut self.modal {
            match modal {
                Modal::NewFolder { name } => {
                    egui::Window::new("New Folder")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.label("Folder name:");
                            let resp = ui.text_edit_singleline(name);
                            resp.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Create").clicked() || enter)
                                    && !name.trim().is_empty()
                                {
                                    action =
                                        Some(ModalAction::CreateFolder(name.trim().to_owned()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::Rename { target, new_name } => {
                    egui::Window::new("Rename")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.label("New name:");
                            let resp = ui.text_edit_singleline(new_name);
                            resp.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Rename").clicked() || enter)
                                    && !new_name.trim().is_empty()
                                {
                                    action = Some(ModalAction::RenameModal {
                                        target: target.clone(),
                                        new_name: new_name.trim().to_owned(),
                                    });
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmTrash { targets } => {
                    egui::Window::new("Move to Trash")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.label(format!("Move {} item(s) to Trash?", targets.len()));
                            ui.horizontal(|ui| {
                                if ui.button("Move to Trash").clicked() {
                                    action = Some(ModalAction::ConfirmTrash(targets.clone()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::NewFile { name } => {
                    egui::Window::new("New File")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.label("File name:");
                            let resp = ui.text_edit_singleline(name);
                            resp.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Create").clicked() || enter)
                                    && !name.trim().is_empty()
                                {
                                    action =
                                        Some(ModalAction::CreateFile(name.trim().to_owned()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::CreateSymlink { target, link_name } => {
                    egui::Window::new("Create Symbolic Link")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.weak(format!("Target: {}", target.display()));
                            ui.label("Link name:");
                            let resp = ui.text_edit_singleline(link_name);
                            resp.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Create Link").clicked() || enter)
                                    && !link_name.trim().is_empty()
                                {
                                    action = Some(ModalAction::CreateSymlink {
                                        target: target.clone(),
                                        link_name: link_name.trim().to_owned(),
                                    });
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::SelectPattern { pattern } => {
                    egui::Window::new("Select by Pattern")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.label("Glob pattern (e.g. *.rs, IMG_*.jpg):");
                            let resp = ui.text_edit_singleline(pattern);
                            resp.request_focus();
                            let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Select Matching").clicked() || enter)
                                    && !pattern.trim().is_empty()
                                {
                                    action = Some(ModalAction::SelectByPattern(
                                        pattern.trim().to_owned(),
                                    ));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmEmptyTrash => {
                    let pal = theme::palette(self.theme);
                    egui::Window::new("Empty Trash")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.colored_label(
                                pal.danger,
                                "Permanently delete all items in Trash? This cannot be undone.",
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui.button("Empty Trash").clicked() {
                                    action = Some(ModalAction::EmptyTrash);
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmPermanentDelete { targets } => {
                    egui::Window::new("Delete Permanently")
                        .collapsible(false)
                        .resizable(false)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.colored_label(
                                egui::Color32::LIGHT_RED,
                                format!(
                                    "Permanently delete {} item(s)? This bypasses Trash and cannot be undone.",
                                    targets.len()
                                ),
                            );
                            ui.horizontal(|ui| {
                                if ui.button("Delete Forever").clicked() {
                                    action = Some(ModalAction::PermanentDelete(targets.clone()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
            }
        }

        if close_modal {
            self.modal = None;
        }
        if let Some(act) = action {
            self.handle_modal_action(ctx, act);
        }
    }

    fn render_floating_windows(&mut self, ctx: &egui::Context) {
        if self.floating_windows.is_empty() {
            return;
        }
        let active_dir = self.tab().current_dir.clone();
        let pal = theme::palette(self.theme);
        let mut windows = std::mem::take(&mut self.floating_windows);
        let mut actions: Vec<ModalAction> = Vec::new();
        let mut kept: Vec<FloatingWindow> = Vec::with_capacity(windows.len());

        for mut win in windows.drain(..) {
            let win_id = egui::Id::NULL.with(("mdi_win", win.id));
            let cascade = ((win.id.saturating_sub(1)) % 7) as f32 * 26.0;
            let default_pos = egui::pos2(120.0 + cascade, 76.0 + cascade);
            let mut is_open = true;
            let mut close_this = false;

            match &mut win.kind {
                FloatingKind::Properties {
                    entry,
                    stats,
                    symlink_target,
                    video_meta,
                    mime_type,
                    default_app,
                    sha256,
                    verify_hash,
                } => {
                    if let Sha256State::Computing(rx) = sha256
                        && let Ok(res) = rx.try_recv()
                    {
                        *sha256 = match res {
                            Ok(hex) => Sha256State::Ready(hex),
                            Err(e) => Sha256State::Error(e),
                        };
                    }
                    let size_fmt = if let Some(st) = stats {
                        format!(
                            "{} ({} files, {} folders)",
                            self.fmt_size(st.total_bytes),
                            st.files,
                            st.dirs
                        )
                    } else {
                        format!("{} ({} bytes)", self.fmt_size(entry.size), entry.size)
                    };
                    let mod_fmt = self.fmt_modified(entry.modified);

                    egui::Window::new(format!("Properties — {}", entry.name))
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([480.0, 420.0])
                        .show(ctx, |ui| {
                            ui.label(
                                egui::RichText::new(&entry.name)
                                    .font(theme::semibold_font(15.0))
                                    .color(pal.text_primary),
                            );
                            ui.separator();
                            egui::ScrollArea::vertical().show(ui, |ui| {
                                egui::Grid::new(("props_grid", win.id))
                                    .num_columns(2)
                                    .spacing([12.0, 6.0])
                                    .show(ui, |ui| {
                                        ui.weak("Location:");
                                        ui.label(entry.path.display().to_string());
                                        ui.end_row();

                                        ui.weak("Type:");
                                        ui.label(if entry.is_symlink {
                                            "Symbolic Link"
                                        } else if entry.is_dir {
                                            "Directory"
                                        } else {
                                            "Regular File"
                                        });
                                        ui.end_row();

                                        if let Some(target) = symlink_target {
                                            ui.weak("Target:");
                                            ui.monospace(target.display().to_string());
                                            ui.end_row();
                                        }

                                        if let Some(mime) = mime_type {
                                            ui.weak("MIME Type:");
                                            ui.monospace(mime.as_str());
                                            ui.end_row();

                                            ui.weak("Default App:");
                                            ui.horizontal(|ui| {
                                                ui.label(default_app.as_deref().unwrap_or("System default"));
                                                if ui.small_button("Change…").clicked() {
                                                    actions.push(ModalAction::ChooseDefaultAppFor(entry.clone()));
                                                }
                                            });
                                            ui.end_row();
                                        }

                                        ui.weak("Size:");
                                        ui.label(&size_fmt);
                                        ui.end_row();

                                        if let Some(vm) = video_meta {
                                            if let Some(dur) = vm.duration_secs {
                                                ui.weak("Duration:");
                                                ui.label(format_duration(dur));
                                                ui.end_row();
                                            }
                                            if let Some(res) = vm.formatted_resolution() {
                                                ui.weak("Resolution:");
                                                let fps_s = vm
                                                    .fps
                                                    .map(|f| format!(" @ {f:.2} fps"))
                                                    .unwrap_or_default();
                                                ui.label(format!("{res}{fps_s}"));
                                                ui.end_row();
                                            }
                                            if vm.video_codec.is_some() || vm.audio_codec.is_some() {
                                                ui.weak("Codecs:");
                                                let mut parts = Vec::new();
                                                if let Some(v) = &vm.video_codec {
                                                    parts.push(format!("Video: {v}"));
                                                }
                                                if let Some(a) = &vm.audio_codec {
                                                    parts.push(format!("Audio: {a}"));
                                                }
                                                if let Some(br) = vm.formatted_bitrate() {
                                                    parts.push(br);
                                                }
                                                ui.label(parts.join("  |  "));
                                                ui.end_row();
                                            }
                                        }

                                        ui.weak("Modified:");
                                        ui.label(&mod_fmt);
                                        ui.end_row();

                                        ui.weak("Permissions:");
                                        ui.monospace(format!(
                                            "{} (0o{:o})",
                                            format_permissions(entry.mode, entry.is_dir, entry.is_symlink),
                                            entry.mode & 0o7777
                                        ));
                                        ui.end_row();
                                    });

                                if !entry.is_dir && !entry.is_symlink {
                                    ui.add_space(6.0);
                                    let mut exec = (entry.mode & 0o111) != 0;
                                    if ui.checkbox(&mut exec, "Allow executing file as program (+x)").changed()
                                        && let Ok(new_mode) = fs_ops::set_executable(&entry.path, exec)
                                    {
                                        entry.mode = new_mode;
                                        actions.push(ModalAction::RefreshAfterProps);
                                    }

                                    ui.add_space(6.0);
                                    ui.separator();
                                    ui.strong("SHA-256 Checksum");
                                    match sha256 {
                                        Sha256State::Idle => {
                                            if ui.button("Calculate SHA-256").clicked() {
                                                let p = entry.path.clone();
                                                let ctx_clone = ctx.clone();
                                                let (tx, rx) = std::sync::mpsc::channel();
                                                std::thread::spawn(move || {
                                                    let res = fs_ops::sha256_file(&p)
                                                        .map_err(|e| e.to_string());
                                                    let _ = tx.send(res);
                                                    ctx_clone.request_repaint();
                                                });
                                                *sha256 = Sha256State::Computing(rx);
                                            }
                                        }
                                        Sha256State::Computing(_) => {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label("Computing SHA-256...");
                                            });
                                        }
                                        Sha256State::Ready(hex) => {
                                            ui.horizontal(|ui| {
                                                ui.add(
                                                    egui::Label::new(
                                                        egui::RichText::new(hex.as_str())
                                                            .monospace()
                                                            .size(11.0),
                                                    )
                                                    .selectable(true),
                                                );
                                                if ui.small_button("Copy").clicked() {
                                                    ctx.copy_text(hex.clone());
                                                }
                                            });
                                            ui.horizontal(|ui| {
                                                ui.weak("Verify:");
                                                ui.add(
                                                    egui::TextEdit::singleline(verify_hash)
                                                        .desired_width(240.0)
                                                        .hint_text("Paste expected SHA-256..."),
                                                );
                                                let trimmed = verify_hash.trim();
                                                if !trimmed.is_empty() {
                                                    if trimmed.eq_ignore_ascii_case(hex) {
                                                        ui.colored_label(pal.success, "✓ Match");
                                                    } else {
                                                        ui.colored_label(pal.danger, "✗ Mismatch");
                                                    }
                                                }
                                            });
                                        }
                                        Sha256State::Error(err) => {
                                            ui.colored_label(pal.danger, err.as_str());
                                        }
                                    }
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if ui.button("Copy Path").clicked() {
                                    ctx.copy_text(entry.path.display().to_string());
                                }
                                if ui.button("Close").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::BulkRename { targets, config } => {
                    let plan = bulk_rename::compute_plan(targets, config);
                    egui::Window::new(format!("Bulk Rename ({} items)", targets.len()))
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([680.0, 500.0])
                        .show(ctx, |ui| {
                            egui::Grid::new(("bulk_rename_controls", win.id))
                                .num_columns(4)
                                .spacing([10.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Find:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.find)
                                            .desired_width(170.0)
                                            .hint_text("text or regex"),
                                    );
                                    ui.label("Replace:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.replace)
                                            .desired_width(170.0)
                                            .hint_text("replacement"),
                                    );
                                    ui.end_row();

                                    ui.label("Prefix:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.prefix)
                                            .desired_width(170.0),
                                    );
                                    ui.label("Suffix:");
                                    ui.add(
                                        egui::TextEdit::singleline(&mut config.suffix)
                                            .desired_width(170.0),
                                    );
                                    ui.end_row();

                                    ui.label("Case:");
                                    egui::ComboBox::from_id_salt(("bulk_case", win.id))
                                        .selected_text(config.case_transform.label())
                                        .show_ui(ui, |ui| {
                                            for c in CaseTransform::ALL {
                                                ui.selectable_value(&mut config.case_transform, c, c.label());
                                            }
                                        });
                                    ui.label("Numbering:");
                                    egui::ComboBox::from_id_salt(("bulk_num", win.id))
                                        .selected_text(config.numbering.label())
                                        .show_ui(ui, |ui| {
                                            for n in NumberingMode::ALL {
                                                ui.selectable_value(&mut config.numbering, n, n.label());
                                            }
                                        });
                                    ui.end_row();
                                });

                            ui.horizontal(|ui| {
                                ui.checkbox(&mut config.use_regex, "Regex");
                                ui.checkbox(&mut config.case_sensitive, "Case-sensitive");
                                ui.checkbox(&mut config.include_extension, "Include extension");
                                if config.numbering != NumberingMode::Off {
                                    ui.separator();
                                    ui.label("Start:");
                                    ui.add(egui::DragValue::new(&mut config.num_start).range(0..=99999));
                                    ui.label("Pad:");
                                    ui.add(egui::DragValue::new(&mut config.num_pad).range(1..=6));
                                }
                            });

                            if let Some(err) = &plan.regex_error {
                                ui.colored_label(pal.danger, format!("Regex error: {err}"));
                            } else if plan.has_conflicts {
                                ui.colored_label(
                                    pal.danger,
                                    "Collision(s) detected — adjust rules before applying.",
                                );
                            }

                            ui.separator();
                            egui::ScrollArea::vertical().max_height(260.0).show(ui, |ui| {
                                egui::Grid::new(("bulk_preview_grid", win.id))
                                    .num_columns(3)
                                    .striped(true)
                                    .spacing([14.0, 4.0])
                                    .show(ui, |ui| {
                                        ui.strong("Original");
                                        ui.strong("→");
                                        ui.strong("New Name");
                                        ui.end_row();
                                        for item in &plan.rows {
                                            ui.label(&item.old_name);
                                            ui.weak("→");
                                            if let Some(err) = &item.conflict {
                                                ui.colored_label(pal.danger, format!("{} ({err})", item.new_name));
                                            } else if item.changed {
                                                ui.colored_label(pal.accent, &item.new_name);
                                            } else {
                                                ui.weak(&item.new_name);
                                            }
                                            ui.end_row();
                                        }
                                    });
                            });

                            ui.separator();
                            let can_apply = plan.regex_error.is_none()
                                && !plan.has_conflicts
                                && plan.changed_count > 0;
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(
                                        can_apply,
                                        egui::Button::new(format!("Apply Rename ({})", plan.changed_count)),
                                    )
                                    .clicked()
                                {
                                    actions.push(ModalAction::ApplyBulkRename(plan));
                                    close_this = true;
                                }
                                if ui.button("Cancel").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::RecursiveSearch {
                    query,
                    mode,
                    results,
                    content_results,
                    searched,
                    loading,
                    search_gen,
                    focus_next,
                } => {
                    let root = active_dir.clone();
                    let show_hidden = self.show_hidden;
                    let mut trigger_search = false;
                    egui::Window::new(format!("Search — {}", root.display()))
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([620.0, 440.0])
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                ui.selectable_value(mode, SearchMode::Filename, "Filename");
                                ui.selectable_value(mode, SearchMode::Content, "Inside Files");
                                if *loading {
                                    ui.add(egui::Spinner::new().size(14.0));
                                    ui.weak("Searching...");
                                }
                            });
                            ui.add_space(4.0);
                            ui.horizontal(|ui| {
                                let hint = match mode {
                                    SearchMode::Filename => "Search filenames in subfolders...",
                                    SearchMode::Content => "Search text inside files...",
                                };
                                let resp = ui.add(
                                    egui::TextEdit::singleline(query)
                                        .desired_width(420.0)
                                        .hint_text(hint),
                                );
                                if *focus_next {
                                    resp.request_focus();
                                    *focus_next = false;
                                }
                                let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if (ui.button("Search").clicked() || enter) && !query.trim().is_empty() {
                                    trigger_search = true;
                                }
                            });
                            ui.separator();
                            if *searched {
                                let count = match mode {
                                    SearchMode::Filename => results.len(),
                                    SearchMode::Content => content_results.len(),
                                };
                                ui.weak(format!("{count} match(es)"));
                            }
                            egui::ScrollArea::vertical()
                                .max_height(300.0)
                                .show(ui, |ui| match mode {
                                    SearchMode::Filename => {
                                        for item in results.iter() {
                                            let rel = item
                                                .path
                                                .strip_prefix(&root)
                                                .unwrap_or(&item.path)
                                                .display()
                                                .to_string();
                                            let label = if item.is_dir {
                                                format!("[DIR] {rel}")
                                            } else {
                                                rel
                                            };
                                            if ui.selectable_label(false, label).clicked() {
                                                actions.push(ModalAction::JumpToSearchHit(item.path.clone()));
                                            }
                                        }
                                    }
                                    SearchMode::Content => {
                                        for m in content_results.iter() {
                                            let rel = m
                                                .path
                                                .strip_prefix(&root)
                                                .unwrap_or(&m.path)
                                                .display()
                                                .to_string();
                                            let label = format!("{rel}:{}  {}", m.line_number, m.snippet);
                                            if ui.selectable_label(false, label).clicked() {
                                                actions.push(ModalAction::JumpToSearchHit(m.path.clone()));
                                            }
                                        }
                                    }
                                });
                            ui.horizontal(|ui| {
                                if ui.button("Close").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                    if trigger_search {
                        self.next_search_gen += 1;
                        *search_gen = self.next_search_gen;
                        *loading = true;
                        let loader_mode = match *mode {
                            SearchMode::Filename => LoaderSearchMode::Filename,
                            SearchMode::Content => LoaderSearchMode::Content,
                        };
                        self.search_worker.search(
                            *search_gen,
                            root,
                            query.clone(),
                            loader_mode,
                            show_hidden,
                            300,
                        );
                    }
                }
                FloatingKind::QuickLook {
                    just_opened,
                    zoom,
                    pan,
                    pdf_page,
                } => {
                    let was_just_opened = *just_opened;
                    *just_opened = false;

                    let entry = self.primary_selected_entry().cloned();
                    let cur_idx = self.tab().last_selected_idx.unwrap_or(0);
                    let total = self.tab().entries.len();
                    let mut ql_step: isize = 0;

                    if !was_just_opened && !ctx.egui_wants_keyboard_input() {
                        let (key_esc, key_space, key_left, key_right) = ctx.input(|i| {
                            (
                                i.key_pressed(egui::Key::Escape),
                                i.key_pressed(egui::Key::Space),
                                i.key_pressed(egui::Key::ArrowLeft),
                                i.key_pressed(egui::Key::ArrowRight),
                            )
                        });
                        if key_esc || key_space {
                            close_this = true;
                        } else if key_left {
                            ql_step = -1;
                        } else if key_right {
                            ql_step = 1;
                        }
                    }

                    let title = entry
                        .as_ref()
                        .map(|e| format!("Quick Look — {} ({}/{})", e.name, cur_idx + 1, total.max(1)))
                        .unwrap_or_else(|| "Quick Look".to_owned());

                    egui::Window::new(title)
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([760.0, 560.0])
                        .frame(
                            egui::Frame::new()
                                .fill(pal.surface)
                                .stroke(egui::Stroke::new(1.0, pal.outline_variant))
                                .corner_radius(14.0)
                                .inner_margin(12.0),
                        )
                        .show(ctx, |ui| {
                            ui.horizontal_wrapped(|ui| {
                                if ui.add_enabled(cur_idx > 0, egui::Button::new("◀ Prev")).clicked() {
                                    ql_step = -1;
                                }
                                if ui.add_enabled(cur_idx + 1 < total, egui::Button::new("Next ▶")).clicked() {
                                    ql_step = 1;
                                }
                                if let Some(ref e) = entry {
                                    ui.separator();
                                    ui.weak(if e.is_dir {
                                        "Folder".to_owned()
                                    } else {
                                        self.fmt_size(e.size)
                                    });
                                    ui.weak("•");
                                    ui.weak(self.fmt_modified(e.modified));
                                    if !e.is_dir && archives::is_peekable_archive(&e.path)
                                        && ui.button("Peek Contents").clicked()
                                    {
                                        actions.push(ModalAction::OpenArchivePeek(e.path.clone()));
                                    }
                                }
                                // Image Zoom controls
                                if matches!(self.preview_data, PreviewData::Image { .. } | PreviewData::Pdf { .. }) {
                                    ui.separator();
                                    if icon_button(ui, true, UiIcon::ZoomOut, &pal)
                                        .on_hover_text("Zoom Out")
                                        .clicked()
                                    {
                                        *zoom = (*zoom / 1.25).clamp(0.25, 5.0);
                                    }
                                    ui.weak(format!("{:.0}%", *zoom * 100.0));
                                    if icon_button(ui, true, UiIcon::ZoomIn, &pal)
                                        .on_hover_text("Zoom In")
                                        .clicked()
                                    {
                                        *zoom = (*zoom * 1.25).clamp(0.25, 5.0);
                                    }
                                    if icon_button(ui, true, UiIcon::ResetZoom, &pal)
                                        .on_hover_text("Fit / Reset Zoom")
                                        .clicked()
                                    {
                                        *zoom = 1.0;
                                        *pan = egui::Vec2::ZERO;
                                    }
                                }
                                // Multi-page PDF paging controls
                                if let PreviewData::Pdf { page, total_pages, .. } = self.preview_data
                                    && let Some(ref e) = entry
                                {
                                    *pdf_page = page;
                                    ui.separator();
                                    if ui.add_enabled(page > 1, egui::Button::new("Page ◀")).clicked() {
                                        let next_p = page.saturating_sub(1).max(1);
                                        *pdf_page = next_p;
                                        actions.push(ModalAction::QuickLookPdfPage(e.path.clone(), next_p));
                                    }
                                    ui.weak(format!("Page {page} / {total_pages}"));
                                    if ui.add_enabled(page < total_pages, egui::Button::new("Page ▶")).clicked() {
                                        let next_p = (page + 1).min(total_pages);
                                        *pdf_page = next_p;
                                        actions.push(ModalAction::QuickLookPdfPage(e.path.clone(), next_p));
                                    }
                                }

                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("Close (Space / Esc)").clicked() {
                                        close_this = true;
                                    }
                                    if let Some(ref e) = entry
                                        && ui.button("Open").clicked()
                                    {
                                        actions.push(ModalAction::QuickLookOpen(e.clone()));
                                        close_this = true;
                                    }
                                });
                            });
                            ui.separator();
                            match &self.preview_data {
                                PreviewData::Empty => {
                                    ui.centered_and_justified(|ui| {
                                        ui.weak("No file selected.");
                                    });
                                }
                                PreviewData::Loading => {
                                    ui.centered_and_justified(|ui| {
                                        ui.horizontal(|ui| {
                                            ui.spinner();
                                            ui.label("Loading preview...");
                                        });
                                    });
                                }
                                PreviewData::Directory { item_count } => {
                                    ui.centered_and_justified(|ui| {
                                        ui.label(format!("Directory containing {item_count} item(s)."));
                                    });
                                }
                                PreviewData::Text { content, truncated } => {
                                    if *truncated {
                                        ui.weak(format!("Showing first {} KiB:", self.prefs.max_text_preview_kb));
                                    }
                                    let path_ref = entry
                                        .as_ref()
                                        .map(|e| e.path.as_path())
                                        .unwrap_or_else(|| Path::new(""));
                                    egui::ScrollArea::both()
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            render_code_or_text(ui, content, path_ref, 13.0, &pal);
                                        });
                                }
                                PreviewData::Pdf { .. } | PreviewData::Image { .. } => {
                                    if let PreviewData::Image { width, height, video_meta, .. } = &self.preview_data {
                                        if let Some(vm) = video_meta {
                                            let mut chips = Vec::new();
                                            if let Some(dur) = vm.duration_secs {
                                                chips.push(format_duration(dur));
                                            }
                                            if let Some(res) = vm.formatted_resolution() {
                                                chips.push(res);
                                            }
                                            if let Some(vc) = &vm.video_codec {
                                                chips.push(vc.to_uppercase());
                                            }
                                            if let Some(ac) = &vm.audio_codec {
                                                chips.push(ac.to_uppercase());
                                            }
                                            if let Some(br) = vm.formatted_bitrate() {
                                                chips.push(br);
                                            }
                                            if !chips.is_empty() {
                                                ui.weak(chips.join("  •  "));
                                            }
                                        } else {
                                            ui.weak(format!("{width} × {height} px"));
                                        }
                                    }
                                    if let Some(tex) = &self.preview_texture {
                                        let avail = ui.available_size();
                                        let (canvas_rect, canvas_resp) =
                                            ui.allocate_exact_size(avail.max(egui::vec2(120.0, 120.0)), egui::Sense::drag());
                                        if canvas_resp.dragged() && *zoom > 1.0 {
                                            *pan += canvas_resp.drag_delta();
                                        }
                                        let tex_size = tex.resolution_vec2();
                                        let base_scale = (canvas_rect.width() / tex_size.x)
                                            .min(canvas_rect.height() / tex_size.y)
                                            .clamp(0.05, 2.0);
                                        let draw_size = tex_size * base_scale * *zoom;
                                        let img_rect = egui::Rect::from_center_size(
                                            canvas_rect.center() + *pan,
                                            draw_size,
                                        );
                                        ui.painter().with_clip_rect(canvas_rect).image(
                                            tex.id(),
                                            img_rect,
                                            egui::Rect::from_min_max(
                                                egui::pos2(0.0, 0.0),
                                                egui::pos2(1.0, 1.0),
                                            ),
                                            egui::Color32::WHITE,
                                        );
                                    }
                                }
                                PreviewData::Binary { reason } => {
                                    ui.centered_and_justified(|ui| {
                                        ui.weak(reason);
                                    });
                                }
                                PreviewData::Error(err) => {
                                    ui.centered_and_justified(|ui| {
                                        ui.colored_label(pal.danger, err);
                                    });
                                }
                            }
                        });

                    if ql_step != 0 {
                        *zoom = 1.0;
                        *pan = egui::Vec2::ZERO;
                        *pdf_page = 1;
                        actions.push(ModalAction::QuickLookStep(ql_step));
                    }
                }
                FloatingKind::CommandPalette {
                    query,
                    selected_idx,
                    focus_next,
                } => {
                    let items = build_palette_entries(query, &self.bookmarks, &self.recent_folders);
                    if !items.is_empty() && *selected_idx >= items.len() {
                        *selected_idx = items.len() - 1;
                    }
                    let (key_esc, key_up, key_down, key_enter) = ctx.input(|i| {
                        (
                            i.key_pressed(egui::Key::Escape),
                            i.key_pressed(egui::Key::ArrowUp),
                            i.key_pressed(egui::Key::ArrowDown),
                            i.key_pressed(egui::Key::Enter),
                        )
                    });
                    if key_esc {
                        close_this = true;
                    } else if key_down && !items.is_empty() {
                        *selected_idx = (*selected_idx + 1).min(items.len() - 1);
                    } else if key_up && !items.is_empty() {
                        *selected_idx = selected_idx.saturating_sub(1);
                    } else if key_enter && let Some(item) = items.get(*selected_idx) {
                        actions.push(ModalAction::RunPaletteAction(item.action.clone()));
                        close_this = true;
                    }

                    egui::Window::new("Command Palette")
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([560.0, 400.0])
                        .frame(
                            egui::Frame::new()
                                .fill(pal.surface)
                                .stroke(egui::Stroke::new(1.0, pal.outline_variant))
                                .corner_radius(14.0)
                                .inner_margin(12.0),
                        )
                        .show(ctx, |ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(query)
                                    .desired_width(f32::INFINITY)
                                    .hint_text("Type a command, view, bookmark, or folder..."),
                            );
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            if resp.changed() {
                                *selected_idx = 0;
                            }
                            ui.add_space(6.0);
                            egui::ScrollArea::vertical()
                                .max_height(330.0)
                                .show(ui, |ui| {
                                    for (idx, item) in items.iter().enumerate() {
                                        let is_sel = idx == *selected_idx;
                                        let (rect, row_resp) = ui.allocate_exact_size(
                                            egui::vec2(ui.available_width(), 28.0),
                                            egui::Sense::click(),
                                        );
                                        if is_sel {
                                            ui.painter().rect_filled(rect, 8.0, pal.primary_container);
                                        } else if row_resp.hovered() {
                                            ui.painter().rect_filled(rect, 8.0, pal.surface_high);
                                        }
                                        let fg = if is_sel {
                                            pal.on_primary_container
                                        } else {
                                            pal.text_primary
                                        };
                                        ui.painter().text(
                                            egui::pos2(rect.left() + 10.0, rect.center().y),
                                            egui::Align2::LEFT_CENTER,
                                            format!("[{}] {}", item.category, item.title),
                                            egui::FontId::proportional(13.0),
                                            fg,
                                        );
                                        if !item.shortcut.is_empty() {
                                            ui.painter().text(
                                                egui::pos2(rect.right() - 10.0, rect.center().y),
                                                egui::Align2::RIGHT_CENTER,
                                                item.shortcut,
                                                egui::FontId::monospace(11.5),
                                                pal.text_muted,
                                            );
                                        }
                                        if row_resp.clicked() {
                                            actions.push(ModalAction::RunPaletteAction(item.action.clone()));
                                            close_this = true;
                                        }
                                    }
                                    if items.is_empty() {
                                        ui.weak("No matching commands.");
                                    }
                                });
                        });
                }
                FloatingKind::OpenWith {
                    targets,
                    mime,
                    apps,
                    filter,
                    custom_cmd,
                    set_as_default,
                    default_mode,
                } => {
                    let win_title = if *default_mode {
                        format!("Choose Default App — {mime}")
                    } else {
                        format!("Open With — {mime}")
                    };
                    let header_icon = if *default_mode {
                        UiIcon::DefaultApps
                    } else {
                        UiIcon::OpenWith
                    };
                    egui::Window::new(win_title)
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([520.0, 460.0])
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, header_icon, pal.accent);
                                ui.add(
                                    egui::TextEdit::singleline(filter)
                                        .desired_width(f32::INFINITY)
                                        .hint_text("Filter applications..."),
                                );
                            });
                            ui.checkbox(set_as_default, format!("Set as default for {mime}"));
                            ui.separator();

                            let f_low = filter.trim().to_lowercase();
                            egui::ScrollArea::vertical()
                                .max_height(240.0)
                                .show(ui, |ui| {
                                    let mut shown_rec_header = false;
                                    let mut shown_all_header = false;
                                    for app in apps.iter() {
                                        if !f_low.is_empty()
                                            && !app.name.to_lowercase().contains(&f_low)
                                            && !app.generic_name.to_lowercase().contains(&f_low)
                                            && !app.desktop_id.to_lowercase().contains(&f_low)
                                        {
                                            continue;
                                        }
                                        if app.is_recommended && !shown_rec_header {
                                            ui.strong("Recommended");
                                            shown_rec_header = true;
                                        } else if !app.is_recommended && !shown_all_header {
                                            if shown_rec_header {
                                                ui.separator();
                                            }
                                            ui.strong("All Applications");
                                            shown_all_header = true;
                                        }
                                        let badge = if app.is_default { " (Default)" } else { "" };
                                        let label = if app.generic_name.is_empty() {
                                            format!("{}{badge}", app.name)
                                        } else {
                                            format!("{}{badge} — {}", app.name, app.generic_name)
                                        };
                                        if *default_mode {
                                            ui.horizontal(|ui| {
                                                ui.label(&label);
                                                ui.with_layout(
                                                    egui::Layout::right_to_left(egui::Align::Center),
                                                    |ui| {
                                                        if ui.small_button("Set as Default & Open").clicked() {
                                                            actions.push(ModalAction::LaunchWithApp {
                                                                app: app.clone(),
                                                                targets: targets.clone(),
                                                                mime: mime.clone(),
                                                                set_default: true,
                                                            });
                                                            close_this = true;
                                                        }
                                                        if ui.small_button("Set as Default").clicked() {
                                                            actions.push(ModalAction::SetDefaultApp {
                                                                mime: mime.clone(),
                                                                desktop_id: app.desktop_id.clone(),
                                                            });
                                                            close_this = true;
                                                        }
                                                    },
                                                );
                                            });
                                        } else if ui.selectable_label(app.is_default, label).clicked() {
                                            actions.push(ModalAction::LaunchWithApp {
                                                app: app.clone(),
                                                targets: targets.clone(),
                                                mime: mime.clone(),
                                                set_default: *set_as_default,
                                            });
                                            close_this = true;
                                        }
                                    }
                                });

                            ui.separator();
                            ui.label("Or run custom command (%f / %F for file path):");
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(custom_cmd)
                                        .desired_width(340.0)
                                        .hint_text("e.g. code %f  or  mpv %f"),
                                );
                                if ui.button("Run").clicked() && !custom_cmd.trim().is_empty() {
                                    actions.push(ModalAction::LaunchWithCustomCmd {
                                        cmd: custom_cmd.trim().to_owned(),
                                        targets: targets.clone(),
                                    });
                                    close_this = true;
                                }
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if let Some(first) = targets.first()
                                    && ui.button("System Portal Chooser…").clicked()
                                {
                                    actions.push(ModalAction::PortalOpenWith(first.clone()));
                                    close_this = true;
                                }
                                if ui.button("Cancel").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::Settings { tab } => {
                    let mut prefs_dirty = false;
                    let mut reload_needed = false;
                    let mut theme_change: Option<ThemeId> = None;
                    let mut font_scale_changed = false;
                    let mut fonts_changed = false;
                    let mut view_mode_change: Option<ViewMode> = None;
                    let mut toggle_du = false;
                    let mut preview_toggled_on = false;
                    let sans_opts = self.sans_fonts.clone();
                    let mono_opts = self.mono_fonts.clone();

                    egui::Window::new("Preferences — rust-fm")
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([730.0, 520.0])
                        .frame(
                            egui::Frame::new()
                                .fill(pal.surface)
                                .stroke(egui::Stroke::new(1.0, pal.outline_variant))
                                .corner_radius(14.0)
                                .inner_margin(12.0),
                        )
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(175.0, 430.0),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        for (st, lbl) in [
                                            (SettingsTab::Appearance, "Appearance"),
                                            (SettingsTab::Behavior, "Behavior"),
                                            (SettingsTab::ViewsSorting, "Views & Sorting"),
                                            (SettingsTab::ThumbnailsPreview, "Thumbnails & Preview"),
                                            (SettingsTab::Sidebar, "Sidebar"),
                                            (SettingsTab::Advanced, "Advanced"),
                                        ] {
                                            if ui.selectable_label(*tab == st, lbl).clicked() {
                                                *tab = st;
                                            }
                                        }
                                    },
                                );
                                ui.separator();
                                ui.allocate_ui_with_layout(
                                    egui::vec2(510.0, 430.0),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt(("settings_scroll", *tab as u8))
                                            .max_height(425.0)
                                            .show(ui, |ui| match *tab {
                                                SettingsTab::Appearance => {
                                                    ui.label(egui::RichText::new("Theme").font(theme::semibold_font(14.0)));
                                                    ui.horizontal_wrapped(|ui| {
                                                        for tid in [
                                                            ThemeId::Obsidian,
                                                            ThemeId::Midnight,
                                                            ThemeId::Forest,
                                                            ThemeId::Daylight,
                                                        ] {
                                                            let p = theme::palette(tid);
                                                            let selected = self.theme == tid;
                                                            let resp = ui.selectable_label(selected, tid.label());
                                                            let dot = egui::pos2(resp.rect.left() - 2.0, resp.rect.center().y);
                                                            ui.painter().circle_filled(dot, 3.5, p.accent);
                                                            if resp.clicked() && !selected {
                                                                theme_change = Some(tid);
                                                            }
                                                        }
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.label(egui::RichText::new("Typography").font(theme::semibold_font(14.0)));
                                                    ui.horizontal(|ui| {
                                                        ui.label("UI Font:");
                                                        let cur_sans = if self.prefs.ui_font == "auto" {
                                                            "Auto (Best Installed)".to_owned()
                                                        } else {
                                                            sans_opts
                                                                .iter()
                                                                .find(|f| f.id == self.prefs.ui_font || f.label == self.prefs.ui_font)
                                                                .map(|f| f.label.clone())
                                                                .unwrap_or_else(|| self.prefs.ui_font.clone())
                                                        };
                                                        egui::ComboBox::from_id_salt("settings_ui_font")
                                                            .selected_text(cur_sans)
                                                            .show_ui(ui, |ui| {
                                                                if ui.selectable_label(self.prefs.ui_font == "auto", "Auto (Best Installed)").clicked() {
                                                                    self.prefs.ui_font = "auto".to_owned();
                                                                    fonts_changed = true;
                                                                    prefs_dirty = true;
                                                                }
                                                                for opt in &sans_opts {
                                                                    if ui.selectable_label(self.prefs.ui_font == opt.id, &opt.label).clicked() {
                                                                        self.prefs.ui_font = opt.id.clone();
                                                                        fonts_changed = true;
                                                                        prefs_dirty = true;
                                                                    }
                                                                }
                                                            });
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.label("Monospace Font:");
                                                        let cur_mono = if self.prefs.mono_font == "auto" {
                                                            "Auto (Best Installed)".to_owned()
                                                        } else {
                                                            mono_opts
                                                                .iter()
                                                                .find(|f| f.id == self.prefs.mono_font || f.label == self.prefs.mono_font)
                                                                .map(|f| f.label.clone())
                                                                .unwrap_or_else(|| self.prefs.mono_font.clone())
                                                        };
                                                        egui::ComboBox::from_id_salt("settings_mono_font")
                                                            .selected_text(cur_mono)
                                                            .show_ui(ui, |ui| {
                                                                if ui.selectable_label(self.prefs.mono_font == "auto", "Auto (Best Installed)").clicked() {
                                                                    self.prefs.mono_font = "auto".to_owned();
                                                                    fonts_changed = true;
                                                                    prefs_dirty = true;
                                                                }
                                                                for opt in &mono_opts {
                                                                    if ui.selectable_label(self.prefs.mono_font == opt.id, &opt.label).clicked() {
                                                                        self.prefs.mono_font = opt.id.clone();
                                                                        fonts_changed = true;
                                                                        prefs_dirty = true;
                                                                    }
                                                                }
                                                            });
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.label("UI Font Scale:");
                                                        if ui
                                                            .add(
                                                                egui::Slider::new(&mut self.prefs.font_scale, 0.85..=1.35)
                                                                    .step_by(0.05)
                                                                    .suffix("x"),
                                                            )
                                                            .changed()
                                                        {
                                                            font_scale_changed = true;
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.add_space(6.0);
                                                    if ui.checkbox(&mut self.prefs.compact_toolbar, "Compact Toolbar (fold secondary tools into ⋮ menu)").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    ui.horizontal(|ui| {
                                                        ui.label("List row density:");
                                                        for (key, lbl) in [
                                                            ("compact", "Compact (26px)"),
                                                            ("normal", "Normal (30px)"),
                                                            ("comfortable", "Comfortable (36px)"),
                                                        ] {
                                                            if ui.selectable_label(self.prefs.row_density == key, lbl).clicked() {
                                                                self.prefs.row_density = key.to_owned();
                                                                prefs_dirty = true;
                                                            }
                                                        }
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.label("Grid filename lines:");
                                                        for lines in [2usize, 3] {
                                                            if ui.selectable_label(self.prefs.grid_label_lines == lines, format!("{lines} lines")).clicked() {
                                                                self.prefs.grid_label_lines = lines;
                                                                prefs_dirty = true;
                                                            }
                                                        }
                                                    });
                                                    ui.add_space(4.0);
                                                    if ui.checkbox(&mut self.prefs.show_git_badges, "Show Git status badges & branch pill").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_drive_bars, "Show drive capacity usage bars in sidebar").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_video_badges, "Show video play & duration badges on thumbnails").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                }
                                                SettingsTab::Behavior => {
                                                    ui.strong("Opening Items");
                                                    ui.horizontal(|ui| {
                                                        if ui.radio_value(&mut self.prefs.single_click_open, false, "Double-click to open").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                        if ui.radio_value(&mut self.prefs.single_click_open, true, "Single-click to open").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.strong("Safety & Editing");
                                                    if ui.checkbox(&mut self.prefs.confirm_trash, "Confirm before moving items to Trash").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.confirm_permanent_delete, "Confirm before Permanent Delete (Shift+Del)").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.inline_rename_enabled, "Inline rename on F2 (uncheck for modal dialog)").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.enable_type_ahead, "Enable Type-Ahead Jump when typing letters").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    ui.add_space(8.0);
                                                    ui.strong("Startup & Session");
                                                    if ui.checkbox(&mut self.prefs.restore_session_tabs, "Restore previous tabs on startup").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.remember_folder_views, "Remember view mode per folder").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    ui.horizontal(|ui| {
                                                        ui.label("Startup location:");
                                                        for (k, lbl) in [
                                                            ("last", "Last Folder"),
                                                            ("home", "Home"),
                                                            ("custom", "Custom"),
                                                        ] {
                                                            if ui.selectable_label(self.prefs.startup_mode == k, lbl).clicked() {
                                                                self.prefs.startup_mode = k.to_owned();
                                                                prefs_dirty = true;
                                                            }
                                                        }
                                                    });
                                                    if self.prefs.startup_mode == "custom" {
                                                        ui.horizontal(|ui| {
                                                            ui.label("Custom path:");
                                                            if ui
                                                                .add(
                                                                    egui::TextEdit::singleline(&mut self.prefs.startup_custom_dir)
                                                                        .desired_width(300.0)
                                                                        .hint_text("~/Projects"),
                                                                )
                                                                .changed()
                                                            {
                                                                prefs_dirty = true;
                                                            }
                                                        });
                                                    }
                                                }
                                                SettingsTab::ViewsSorting => {
                                                    ui.strong("Default View");
                                                    ui.horizontal(|ui| {
                                                        for (vm, lbl) in [
                                                            (ViewMode::List, "List"),
                                                            (ViewMode::Grid, "Grid"),
                                                            (ViewMode::Compact, "Compact"),
                                                        ] {
                                                            if ui.selectable_label(self.default_view_mode == vm, lbl).clicked() {
                                                                view_mode_change = Some(vm);
                                                            }
                                                        }
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.label("Default Grid thumbnail size:");
                                                        if ui
                                                            .add(egui::Slider::new(&mut self.thumb_size, 72.0..=220.0).suffix("px"))
                                                            .changed()
                                                        {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.strong("Sorting");
                                                    if ui.checkbox(&mut self.prefs.dirs_first, "Sort folders before files").changed() {
                                                        reload_needed = true;
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.natural_sort, "Natural numeric sorting (file2 before file10)").changed() {
                                                        reload_needed = true;
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.case_sensitive_sort, "Case-sensitive sorting").changed() {
                                                        reload_needed = true;
                                                        prefs_dirty = true;
                                                    }
                                                    ui.add_space(8.0);
                                                    ui.strong("Formatting");
                                                    ui.horizontal(|ui| {
                                                        ui.label("Size format:");
                                                        if ui.selectable_label(self.prefs.size_format == "binary", "Binary (KiB / MiB)").clicked() {
                                                            self.prefs.size_format = "binary".to_owned();
                                                            prefs_dirty = true;
                                                        }
                                                        if ui.selectable_label(self.prefs.size_format == "decimal", "Decimal (KB / MB)").clicked() {
                                                            self.prefs.size_format = "decimal".to_owned();
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.horizontal(|ui| {
                                                        ui.label("Date format:");
                                                        for (k, lbl) in [
                                                            ("iso", "ISO (2026-12-26 07:45)"),
                                                            ("relative", "Relative (2h ago)"),
                                                            ("short", "Short (Dec 26, 07:45)"),
                                                        ] {
                                                            if ui.selectable_label(self.prefs.date_format == k, lbl).clicked() {
                                                                self.prefs.date_format = k.to_owned();
                                                                prefs_dirty = true;
                                                            }
                                                        }
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.strong("Visible List Columns");
                                                    ui.horizontal_wrapped(|ui| {
                                                        if ui.checkbox(&mut self.prefs.show_col_type, "Type").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                        if ui.checkbox(&mut self.prefs.show_col_size, "Size").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                        if ui.checkbox(&mut self.prefs.show_col_modified, "Modified").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                        if ui.checkbox(&mut self.prefs.show_col_perms, "Permissions").changed() {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                }
                                                SettingsTab::ThumbnailsPreview => {
                                                    ui.strong("Thumbnails");
                                                    if ui.checkbox(&mut self.prefs.thumbs_enabled, "Enable thumbnails in Grid View").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    ui.add_enabled_ui(self.prefs.thumbs_enabled, |ui| {
                                                        ui.horizontal_wrapped(|ui| {
                                                            if ui.checkbox(&mut self.prefs.thumbs_images, "Images").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                            if ui.checkbox(&mut self.prefs.thumbs_videos, "Videos").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                            if ui.checkbox(&mut self.prefs.thumbs_pdfs, "PDFs").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                            if ui.checkbox(&mut self.prefs.thumbs_svgs, "SVGs").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                        });
                                                        ui.horizontal(|ui| {
                                                            ui.label("Max image thumbnail size:");
                                                            if ui
                                                                .add(egui::Slider::new(&mut self.prefs.max_thumb_image_mb, 1..=200).suffix(" MiB"))
                                                                .changed()
                                                            {
                                                                prefs_dirty = true;
                                                            }
                                                        });
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.strong("Preview & Disk Usage");
                                                    if ui.checkbox(&mut self.show_preview, "Show Preview Pane").changed() {
                                                        if self.show_preview {
                                                            preview_toggled_on = true;
                                                        }
                                                        prefs_dirty = true;
                                                    }
                                                    ui.horizontal(|ui| {
                                                        ui.label("Max text preview size:");
                                                        if ui
                                                            .add(egui::Slider::new(&mut self.prefs.max_text_preview_kb, 8..=1024).suffix(" KiB"))
                                                            .changed()
                                                        {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    let mut du = self.disk_usage_mode;
                                                    if ui.checkbox(&mut du, "Auto Disk Usage Mode (calculate folder sizes)").changed() {
                                                        toggle_du = true;
                                                    }
                                                }
                                                SettingsTab::Sidebar => {
                                                    ui.strong("Sidebar Sections");
                                                    if ui.checkbox(&mut self.prefs.show_places_sidebar, "Show Places").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_trash_sidebar, "Show Trash").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_bookmarks_sidebar, "Show Bookmarks").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_recent_sidebar, "Show Recent Folders").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_drives_sidebar, "Show Drives").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_network_sidebar, "Show Network / Remote").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    ui.add_space(8.0);
                                                    ui.horizontal(|ui| {
                                                        ui.label("Max Recent Folders:");
                                                        if ui
                                                            .add(egui::Slider::new(&mut self.prefs.max_recent_folders, 4..=30))
                                                            .changed()
                                                        {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                }
                                                SettingsTab::Advanced => {
                                                    ui.strong("Terminal");
                                                    ui.horizontal(|ui| {
                                                        ui.label("Custom Terminal command:");
                                                        if ui
                                                            .add(
                                                                egui::TextEdit::singleline(&mut self.prefs.custom_terminal)
                                                                    .desired_width(240.0)
                                                                    .hint_text("auto / kitty / alacritty / foot"),
                                                            )
                                                            .changed()
                                                        {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.add_space(10.0);
                                                    ui.strong("Actions & Maintenance");
                                                    ui.horizontal_wrapped(|ui| {
                                                        if ui.button("Manage Custom Actions…").clicked() {
                                                            actions.push(ModalAction::OpenCustomActionsFromSettings);
                                                        }
                                                        if ui.button("Clear Thumbnail Cache").clicked() {
                                                            actions.push(ModalAction::ClearThumbCache);
                                                        }
                                                        if ui.button("Clear Recent Folders").clicked() {
                                                            actions.push(ModalAction::ClearRecentFolders);
                                                        }
                                                    });
                                                    ui.add_space(10.0);
                                                    ui.weak(format!(
                                                        "Tip: Right-click any file → Choose Default App… (or Properties → Change…) to configure default apps across {}+ MIME categories.",
                                                        open_with::default_app_categories().len()
                                                    ));
                                                    ui.add_space(10.0);
                                                    if ui.button("Reset All Settings to Defaults").clicked() {
                                                        actions.push(ModalAction::ResetSettings);
                                                    }
                                                }
                                            });
                                    },
                                );
                            });
                            ui.separator();
                            ui.horizontal(|ui| {
                                if ui.button("Reset to Defaults").clicked() {
                                    actions.push(ModalAction::ResetSettings);
                                }
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("Close").clicked() {
                                        close_this = true;
                                    }
                                });
                            });
                        });

                    if let Some(tid) = theme_change {
                        self.set_theme(ctx, tid);
                    }
                    if fonts_changed {
                        theme::install_fonts_with_choice(ctx, &self.prefs.ui_font, &self.prefs.mono_font);
                    }
                    if font_scale_changed {
                        theme::apply_theme_scaled(ctx, self.theme, self.prefs.font_scale);
                    }
                    if let Some(vm) = view_mode_change {
                        self.set_view_mode(vm);
                    }
                    if toggle_du {
                        self.toggle_disk_usage_mode();
                    }
                    if preview_toggled_on {
                        self.sync_preview_to_selection();
                    }
                    if reload_needed {
                        self.reload_all_panes();
                    }
                    if prefs_dirty {
                        self.save_prefs();
                    }
                }
                FloatingKind::CustomActions {
                    editing_idx,
                    name,
                    command,
                    pattern,
                    on_dirs,
                    on_files,
                } => {
                    let existing = self.custom_actions.clone();
                    egui::Window::new("Manage Custom Actions")
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([600.0, 430.0])
                        .show(ctx, |ui| {
                            ui.weak("Placeholders: %f (first path), %F (all paths), %n (filename), %d (current folder)");
                            ui.separator();
                            egui::ScrollArea::vertical().max_height(150.0).show(ui, |ui| {
                                for (idx, act) in existing.iter().enumerate() {
                                    ui.horizontal(|ui| {
                                        if ui
                                            .selectable_label(*editing_idx == Some(idx), &act.name)
                                            .clicked()
                                        {
                                            *editing_idx = Some(idx);
                                            *name = act.name.clone();
                                            *command = act.command.clone();
                                            *pattern = act.pattern.clone();
                                            *on_dirs = act.on_dirs;
                                            *on_files = act.on_files;
                                        }
                                        ui.weak(format!("({})", act.pattern));
                                        ui.with_layout(
                                            egui::Layout::right_to_left(egui::Align::Center),
                                            |ui| {
                                                if ui.small_button("Delete").clicked() {
                                                    actions.push(ModalAction::DeleteCustomAction(idx));
                                                    if *editing_idx == Some(idx) {
                                                        *editing_idx = None;
                                                    }
                                                }
                                            },
                                        );
                                    });
                                }
                            });
                            ui.separator();
                            egui::Grid::new(("custom_action_form", win.id))
                                .num_columns(2)
                                .spacing([8.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Name:");
                                    ui.add(egui::TextEdit::singleline(name).desired_width(380.0));
                                    ui.end_row();
                                    ui.label("Command:");
                                    ui.add(egui::TextEdit::singleline(command).desired_width(380.0));
                                    ui.end_row();
                                    ui.label("Pattern:");
                                    ui.add(egui::TextEdit::singleline(pattern).desired_width(180.0));
                                    ui.end_row();
                                });
                            ui.horizontal(|ui| {
                                ui.checkbox(on_files, "Show on Files");
                                ui.checkbox(on_dirs, "Show on Folders");
                            });
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                let save_lbl = if editing_idx.is_some() { "Update Action" } else { "Add Action" };
                                if ui.button(save_lbl).clicked()
                                    && !name.trim().is_empty()
                                    && !command.trim().is_empty()
                                {
                                    let id = name
                                        .trim()
                                        .to_lowercase()
                                        .chars()
                                        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                                        .collect::<String>();
                                    actions.push(ModalAction::SaveCustomAction {
                                        idx: *editing_idx,
                                        action: CustomAction {
                                            id,
                                            name: name.trim().to_owned(),
                                            command: command.trim().to_owned(),
                                            pattern: if pattern.trim().is_empty() {
                                                "*".to_owned()
                                            } else {
                                                pattern.trim().to_owned()
                                            },
                                            on_dirs: *on_dirs,
                                            on_files: *on_files,
                                        },
                                    });
                                    *editing_idx = None;
                                    name.clear();
                                    command.clear();
                                    *pattern = "*".to_owned();
                                }
                                if ui.button("Clear Form").clicked() {
                                    *editing_idx = None;
                                    name.clear();
                                    command.clear();
                                    *pattern = "*".to_owned();
                                    *on_dirs = true;
                                    *on_files = true;
                                }
                                if ui.button("Close").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::Compress {
                    base_dir,
                    targets,
                    archive_name,
                    format,
                } => {
                    egui::Window::new(format!("Compress {} item(s)", targets.len()))
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([440.0, 210.0])
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(18.0, 18.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, UiIcon::Archive, pal.accent);
                                ui.label("Archive name:");
                            });
                            let resp = ui.add(
                                egui::TextEdit::singleline(archive_name).desired_width(360.0),
                            );
                            ui.add_space(6.0);
                            ui.label("Format:");
                            ui.horizontal(|ui| {
                                for fmt in ArchiveFormat::ALL {
                                    let avail = fmt.is_available();
                                    ui.add_enabled_ui(avail, |ui| {
                                        ui.selectable_value(format, fmt, fmt.label());
                                    });
                                }
                            });
                            ui.add_space(6.0);
                            let trimmed_name = archive_name.trim();
                            let dot_ext = format!(".{}", format.extension());
                            let preview_name = if trimmed_name.to_ascii_lowercase().ends_with(&dot_ext) {
                                trimmed_name.to_owned()
                            } else {
                                format!("{trimmed_name}{dot_ext}")
                            };
                            ui.weak(format!("Output: {preview_name}"));
                            ui.add_space(6.0);
                            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Compress").clicked() || enter)
                                    && !archive_name.trim().is_empty()
                                {
                                    actions.push(ModalAction::CreateArchive {
                                        base_dir: base_dir.clone(),
                                        targets: targets.clone(),
                                        name: archive_name.trim().to_owned(),
                                        format: *format,
                                    });
                                    close_this = true;
                                }
                                if ui.button("Cancel").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::ArchivePeek {
                    archive_path,
                    entries,
                    error,
                    filter,
                } => {
                    let fname = archive_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| archive_path.display().to_string());
                    egui::Window::new(format!("Archive Contents — {fname}"))
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([560.0, 420.0])
                        .show(ctx, |ui| {
                            if let Some(err) = error {
                                ui.colored_label(egui::Color32::LIGHT_RED, err);
                            } else {
                                ui.horizontal(|ui| {
                                    ui.add(
                                        egui::TextEdit::singleline(filter)
                                            .desired_width(340.0)
                                            .hint_text("Filter archive entries..."),
                                    );
                                    ui.weak(format!("{} entry(s)", entries.len()));
                                });
                                ui.separator();
                                let f_low = filter.trim().to_lowercase();
                                egui::ScrollArea::vertical()
                                    .max_height(300.0)
                                    .show(ui, |ui| {
                                        for item in entries.iter() {
                                            if !f_low.is_empty()
                                                && !item.name.to_lowercase().contains(&f_low)
                                            {
                                                continue;
                                            }
                                            ui.horizontal(|ui| {
                                                let prefix = if item.is_dir { "[DIR] " } else { "" };
                                                ui.monospace(format!("{prefix}{}", item.name));
                                                if let Some(sz) = item.size {
                                                    ui.with_layout(
                                                        egui::Layout::right_to_left(egui::Align::Center),
                                                        |ui| {
                                                            ui.weak(self.fmt_size(sz));
                                                        },
                                                    );
                                                }
                                            });
                                        }
                                    });
                            }
                            ui.separator();
                            ui.horizontal(|ui| {
                                if fs_ops::is_extractable_archive(archive_path)
                                    && ui.button("Extract Here").clicked()
                                {
                                    actions.push(ModalAction::ExtractArchive(archive_path.clone()));
                                    close_this = true;
                                }
                                if ui.button("Close").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::ConnectServer {
                    uri,
                    error,
                    focus_next,
                } => {
                    egui::Window::new("Connect to Server")
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([460.0, 175.0])
                        .show(ctx, |ui| {
                            ui.label("Server URI (sftp://, smb://, dav://, davs://, ftp://, mtp://):");
                            let resp = ui.add(
                                egui::TextEdit::singleline(uri)
                                    .desired_width(420.0)
                                    .hint_text("sftp://user@host/path"),
                            );
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            if let Some(err) = error {
                                ui.colored_label(egui::Color32::LIGHT_RED, err);
                            }
                            ui.add_space(6.0);
                            let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if ui.button("Connect").clicked() || enter {
                                    match remote::validate_remote_uri(uri) {
                                        Ok(clean_uri) => {
                                            actions.push(ModalAction::ConnectRemote(clean_uri));
                                            close_this = true;
                                        }
                                        Err(e) => {
                                            *error = Some(e);
                                        }
                                    }
                                }
                                if ui.button("Cancel").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                }
                FloatingKind::ShortcutsHelp => {
                    egui::Window::new("Keyboard & Mouse Shortcuts")
                        .id(win_id)
                        .open(&mut is_open)
                        .collapsible(false)
                        .movable(true)
                        .resizable(true)
                        .default_pos(default_pos)
                        .default_size([560.0, 440.0])
                        .show(ctx, |ui| {
                            egui::ScrollArea::vertical().max_height(370.0).show(ui, |ui| {
                                egui::Grid::new(("shortcuts_grid", win.id))
                                    .num_columns(2)
                                    .striped(true)
                                    .spacing([18.0, 4.0])
                                    .show(ui, |ui| {
                                        for (keys, desc) in [
                                            ("Ctrl+,", "Preferences / Settings"),
                                            ("Space", "Quick Look overlay (Left/Right to step)"),
                                            ("Ctrl+Shift+P", "Command Palette (fuzzy search all commands)"),
                                            ("Ctrl+T / Ctrl+W / Ctrl+Shift+T", "New / Close / Reopen Closed Tab"),
                                            ("Ctrl+Tab / Alt+1..9", "Cycle / Jump to Tab"),
                                            ("Alt+Left / Alt+Right / Mouse 4,5", "Back / Forward"),
                                            ("Backspace / Alt+Up / Alt+Home", "Parent folder / Home"),
                                            ("Ctrl+L / Alt+D / F6", "Edit address bar"),
                                            ("Ctrl+F or /  |  Ctrl+Shift+F", "Quick filter | Async Search"),
                                            ("Ctrl+1 / Ctrl+2 / Ctrl+3", "List / Grid / Compact view (Ctrl+Scroll zooms Grid)"),
                                            ("F3", "Toggle Split View (Dual Pane)"),
                                            ("Type letters", "Type-Ahead Jump to matching item"),
                                            ("Drag empty space", "Rubber-Band (Box) Multi-Selection"),
                                            ("Ctrl+H / Ctrl+B (F9) / Ctrl+P (F11)", "Hidden files / Sidebar / Preview"),
                                            ("Ctrl+N / Ctrl+Alt+N", "New Folder / New Empty File"),
                                            ("Ctrl+C / X / V / Ctrl+Shift+C", "Copy / Cut / Paste / Copy Path"),
                                            ("Ctrl+Shift+D / F2 / Ctrl+Z", "Duplicate / Inline Rename / Undo"),
                                            ("Del / Shift+Del", "Move to Trash / Delete Forever"),
                                            ("Ctrl+A / Ctrl+I / Ctrl+S", "Select All / Invert / Select by Pattern"),
                                            ("Alt+Enter / Ctrl+D / F4", "Properties / Bookmark / Terminal Here"),
                                            ("Middle-click folder / tab", "Open folder in New Tab / Close Tab"),
                                            ("Ctrl+Shift+M / F5 / F1", "Switch Theme / Refresh / This Help"),
                                        ] {
                                            ui.monospace(keys);
                                            ui.label(desc);
                                            ui.end_row();
                                        }
                                    });
                            });
                            ui.add_space(6.0);
                            if ui.button("Close").clicked() {
                                close_this = true;
                            }
                        });
                }
            }

            if is_open && !close_this {
                kept.push(win);
            }
        }

        self.floating_windows.splice(0..0, kept);
        for act in actions {
            self.handle_modal_action(ctx, act);
        }
    }

    fn handle_modal_action(&mut self, ctx: &egui::Context, act: ModalAction) {
        match act {
                ModalAction::CreateFolder(name) => {
                    let path = self.tab().current_dir.join(&name);
                    match fs::create_dir(&path) {
                        Ok(()) => {
                            self.status_msg = format!("Created folder {name}");
                            self.reload_entries();
                        }
                        Err(e) => self.status_msg = format!("Create folder failed: {e}"),
                    }
                }
                ModalAction::CreateFile(name) => {
                    let path = self.tab().current_dir.join(&name);
                    match fs_ops::create_empty_file(&path) {
                        Ok(()) => {
                            self.status_msg = format!("Created file {name}");
                            self.reload_entries();
                        }
                        Err(e) => self.status_msg = format!("Create file failed: {e}"),
                    }
                }
                ModalAction::RefreshAfterProps => {
                    self.reload_entries();
                }
                ModalAction::JumpToSearchHit(path) => {
                    if path.is_dir() {
                        self.navigate_to(path, true);
                    } else if let Some(parent) = path.parent() {
                        self.navigate_to(parent.to_path_buf(), true);
                        let tab = self.tab_mut();
                        tab.selected.clear();
                        tab.selected.insert(path.clone());
                        if let Some(idx) = tab.entries.iter().position(|e| e.path == path) {
                            tab.last_selected_idx = Some(idx);
                            self.scroll_to_selection = true;
                        }
                        self.request_preview_for(path);
                    }
                }
                ModalAction::QuickLookStep(delta) => {
                    self.step_quick_look(delta);
                }
                ModalAction::QuickLookPdfPage(path, page) => {
                    self.request_preview_pdf_page(path, page);
                }
                ModalAction::QuickLookOpen(e) => {
                    self.open_entry(&e);
                }
                ModalAction::OpenArchivePeek(p) => {
                    self.open_archive_peek(p);
                }
                ModalAction::RunPaletteAction(act) => {
                    self.execute_palette_action(ctx, act);
                }
                ModalAction::LaunchWithApp {
                    app,
                    targets,
                    mime,
                    set_default,
                } => {
                    if set_default
                        && let Err(e) = open_with::set_default_app(&mime, &app.desktop_id)
                    {
                        self.status_msg = format!("Set default failed: {e}");
                    }
                    match open_with::launch_with_desktop_app(&app, &targets) {
                        Ok(()) => {
                            self.status_msg = format!("Opened with {}", app.name);
                        }
                        Err(e) => {
                            self.status_msg = format!("Open With failed: {e}");
                        }
                    }
                }
                ModalAction::LaunchWithCustomCmd { cmd, targets } => {
                    match open_with::launch_with_custom_command(&cmd, &targets) {
                        Ok(()) => {
                            self.status_msg = format!("Launched custom command: {cmd}");
                        }
                        Err(e) => {
                            self.status_msg = format!("Custom command failed: {e}");
                        }
                    }
                }
                ModalAction::PortalOpenWith(p) => {
                    self.portal_worker.open_file(p, true);
                    self.status_msg = "Opening system app chooser...".to_owned();
                }
                ModalAction::RenameModal { target, new_name } => {
                    if new_name.is_empty()
                        || new_name == "."
                        || new_name == ".."
                        || new_name.contains('/')
                    {
                        self.status_msg = "Invalid filename".to_owned();
                    } else if let Some(parent) = target.parent() {
                        let dst = parent.join(&new_name);
                        if dst != target && dst.symlink_metadata().is_ok() {
                            self.status_msg = format!("Cannot rename: '{new_name}' already exists");
                        } else if dst != target {
                            match fs::rename(&target, &dst) {
                                Ok(()) => {
                                    self.undo_stack.push(UndoAction::Rename {
                                        from: target,
                                        to: dst.clone(),
                                    });
                                    if self.undo_stack.len() > 25 {
                                        self.undo_stack.remove(0);
                                    }
                                    self.status_msg = format!("Renamed to {new_name}");
                                    let tab = self.tab_mut();
                                    tab.selected.clear();
                                    tab.selected.insert(dst.clone());
                                    self.reload_entries();
                                    self.request_preview_for(dst);
                                }
                                Err(e) => self.status_msg = format!("Rename failed: {e}"),
                            }
                        }
                    }
                }
                ModalAction::ConfirmTrash(targets) => {
                    let mut count = 0usize;
                    let mut last_err = None;
                    for t in &targets {
                        match fs_ops::trash_item(t) {
                            Ok(()) => count += 1,
                            Err(e) => last_err = Some(e),
                        }
                    }
                    self.trash_count = trash_ops::trash_item_count();
                    self.tab_mut().selected.clear();
                    self.clear_preview();
                    self.reload_all_panes();
                    self.status_msg = match last_err {
                        Some(err) => format!("Moved {count} item(s) to Trash; error: {err}"),
                        None => format!("Moved {count} item(s) to Trash"),
                    };
                }
                ModalAction::ChooseDefaultAppFor(e) => {
                    self.open_choose_default_app(&e);
                }
                ModalAction::SetDefaultApp { mime, desktop_id } => {
                    match open_with::set_default_app(&mime, &desktop_id) {
                        Ok(()) => {
                            self.status_msg = format!("Set default for {mime} to {desktop_id}");
                        }
                        Err(e) => {
                            self.status_msg = format!("Set default failed: {e}");
                        }
                    }
                }
                ModalAction::ResetSettings => {
                    self.reset_settings_to_defaults(ctx);
                }
                ModalAction::ClearThumbCache => match fs_ops::clear_thumbnail_cache() {
                    Ok(n) => {
                        self.thumbs.clear();
                        self.status_msg = format!("Cleared {n} cached thumbnail(s)");
                    }
                    Err(e) => self.status_msg = format!("Clear cache failed: {e}"),
                },
                ModalAction::ClearRecentFolders => {
                    self.recent_folders.clear();
                    self.save_prefs();
                    self.status_msg = "Cleared recent folders".to_owned();
                }
                ModalAction::OpenCustomActionsFromSettings => {
                    self.open_custom_actions_modal();
                }
                ModalAction::SaveCustomAction { idx, action: ca } => {
                    let nm = ca.name.clone();
                    if let Some(i) = idx
                        && i < self.custom_actions.len()
                    {
                        self.custom_actions[i] = ca;
                    } else {
                        self.custom_actions.push(ca);
                    }
                    self.save_custom_actions();
                    self.status_msg = format!("Saved custom action '{nm}'");
                }
                ModalAction::DeleteCustomAction(idx) => {
                    if idx < self.custom_actions.len() {
                        let removed = self.custom_actions.remove(idx);
                        self.save_custom_actions();
                        self.status_msg = format!("Deleted custom action '{}'", removed.name);
                    }
                }
                ModalAction::CreateArchive {
                    base_dir,
                    targets,
                    name,
                    format,
                } => match archives::create_archive(&base_dir, &targets, &name, format) {
                    Ok(arc) => {
                        self.reload_entries();
                        self.status_msg = format!(
                            "Created {}",
                            arc.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        );
                    }
                    Err(e) => {
                        self.status_msg = format!("Compress failed: {e}");
                    }
                },
                ModalAction::ExtractArchive(p) => match fs_ops::extract_archive(&p) {
                    Ok(dir) => {
                        self.reload_entries();
                        self.status_msg = format!(
                            "Extracted to {}",
                            dir.file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        );
                    }
                    Err(e) => {
                        self.status_msg = format!("Extract failed: {e}");
                    }
                },
                ModalAction::ConnectRemote(uri) => {
                    self.status_msg = format!("Connecting to {uri}...");
                    self.remote_worker.connect(uri);
                }
                ModalAction::ApplyBulkRename(plan) => match bulk_rename::execute_plan(&plan) {
                    Ok(pairs) => {
                        let count = pairs.len();
                        if !pairs.is_empty() {
                            self.undo_stack.push(UndoAction::BulkRename { pairs });
                            if self.undo_stack.len() > 25 {
                                self.undo_stack.remove(0);
                            }
                        }
                        self.reload_all_panes();
                        self.status_msg = format!("Bulk renamed {count} item(s)");
                    }
                    Err(e) => self.status_msg = format!("Bulk rename failed: {e}"),
                },
                ModalAction::CreateSymlink { target, link_name } => {
                    let link_path = self.tab().current_dir.join(&link_name);
                    match fs_ops::create_symlink(&target, &link_path) {
                        Ok(()) => {
                            self.reload_all_panes();
                            self.status_msg = format!("Created symlink {link_name}");
                        }
                        Err(e) => self.status_msg = format!("Create symlink failed: {e}"),
                    }
                }
                ModalAction::SelectByPattern(pattern) => {
                    let tab = self.tab_mut();
                    tab.selected.clear();
                    let mut count = 0usize;
                    for (idx, e) in tab.entries.iter().enumerate() {
                        if fs_ops::matches_glob(&e.name, &pattern) {
                            tab.selected.insert(e.path.clone());
                            tab.last_selected_idx = Some(idx);
                            count += 1;
                        }
                    }
                    self.sync_preview_to_selection();
                    self.status_msg = format!("Selected {count} item(s) matching \"{pattern}\"");
                }
                ModalAction::EmptyTrash => match trash_ops::empty_trash() {
                    Ok(n) => {
                        self.refresh_trash_view();
                        self.status_msg = format!("Emptied Trash ({n} item(s) deleted)");
                    }
                    Err(e) => self.status_msg = format!("Empty Trash failed: {e}"),
                },
                ModalAction::PermanentDelete(targets) => {
                    let mut count = 0usize;
                    let mut last_err = None;
                    for t in &targets {
                        match fs_ops::delete_permanently(t) {
                            Ok(()) => count += 1,
                            Err(e) => last_err = Some(e.to_string()),
                        }
                    }
                    self.tab_mut().selected.clear();
                    self.clear_preview();
                    self.reload_entries();
                    self.status_msg = match last_err {
                        Some(err) => format!("Deleted {count} item(s); error: {err}"),
                        None => format!("Permanently deleted {count} item(s)"),
                    };
                }
            }
    }
    fn execute_palette_action(&mut self, ctx: &egui::Context, act: PaletteAction) {
        match act {
            PaletteAction::SetViewMode(vm) => self.set_view_mode(vm),
            PaletteAction::ToggleSplit => self.toggle_split_view(),
            PaletteAction::TogglePreview => {
                self.show_preview = !self.show_preview;
                if self.show_preview {
                    self.sync_preview_to_selection();
                }
                self.save_prefs();
            }
            PaletteAction::ToggleSidebar => {
                self.show_sidebar = !self.show_sidebar;
                self.save_prefs();
            }
            PaletteAction::ToggleHidden => {
                self.show_hidden = !self.show_hidden;
                self.reload_all_panes();
                self.save_prefs();
            }
            PaletteAction::ToggleDiskUsage => self.toggle_disk_usage_mode(),
            PaletteAction::CycleTheme => {
                let next = self.theme.next();
                self.set_theme(ctx, next);
            }
            PaletteAction::NewFolder => {
                if !self.tab().in_trash {
                    self.modal = Some(Modal::NewFolder {
                        name: String::new(),
                    });
                }
            }
            PaletteAction::NewFile => {
                if !self.tab().in_trash {
                    self.modal = Some(Modal::NewFile {
                        name: String::new(),
                    });
                }
            }
            PaletteAction::QuickLook => self.open_quick_look(),
            PaletteAction::BulkRename => self.start_rename_selected(),
            PaletteAction::SelectByPattern => {
                if !self.tab().in_trash {
                    self.modal = Some(Modal::SelectPattern {
                        pattern: "*".to_owned(),
                    });
                }
            }
            PaletteAction::InvertSelection => self.invert_selection(),
            PaletteAction::OpenTerminal => self.open_terminal_here(),
            PaletteAction::Refresh => {
                self.reload_all_panes();
                self.drive_worker.refresh();
                self.remote_worker.refresh();
            }
            PaletteAction::Undo => self.undo_last(),
            PaletteAction::ToggleBookmark => self.toggle_bookmark_current(),
            PaletteAction::RecursiveSearch => self.open_search_window(),
            PaletteAction::OpenSettings => self.open_settings_modal(SettingsTab::Appearance),
            PaletteAction::ManageCustomActions => self.open_custom_actions_modal(),
            PaletteAction::ConnectToServer => self.open_connect_server_modal(),
            PaletteAction::ShortcutsHelp => self.open_shortcuts_help(),
            PaletteAction::GoHome => {
                if let Some(h) = dirs::home_dir() {
                    self.navigate_to(h, true);
                }
            }
            PaletteAction::OpenTrash => self.open_trash_view(),
            PaletteAction::NavigateTo(dir) => self.navigate_to(dir, true),
        }
    }
}

#[derive(Default)]
struct ShortcutActions {
    shift_held: bool,
    type_ahead_backspace: bool,
    quick_look: bool,
    command_palette: bool,
    toggle_split: bool,
    select_pattern: bool,
    new_tab: bool,
    reopen_tab: bool,
    close_tab: bool,
    cycle_tab: Option<bool>,
    jump_tab: Option<usize>,
    view_mode: Option<ViewMode>,
    edit_path: bool,
    focus_filter: bool,
    recursive_search: bool,
    toggle_hidden: bool,
    new_folder: bool,
    new_file: bool,
    copy: bool,
    copy_path: bool,
    cut: bool,
    paste: bool,
    select_all: bool,
    invert_selection: bool,
    duplicate: bool,
    bookmark: bool,
    undo: bool,
    toggle_sidebar: bool,
    toggle_preview: bool,
    cycle_theme: bool,
    open_settings: bool,
    open_terminal: bool,
    shortcuts_help: bool,
    zoom_delta: f32,
    zoom_reset: bool,
    refresh: bool,
    rename: bool,
    delete: Option<bool>,
    back: bool,
    forward: bool,
    up: bool,
    go_home: bool,
    escape: bool,
    properties: bool,
    arrow_left: bool,
    arrow_right: bool,
    arrow_down: bool,
    arrow_up: bool,
    home: bool,
    end: bool,
    page_up: bool,
    page_down: bool,
    open: bool,
}

enum ContextAction {
    Open(FileEntry),
    QuickLook(FileEntry),
    OpenInNewTab(PathBuf),
    OpenWith(FileEntry),
    ChooseDefaultApp(FileEntry),
    Copy(usize),
    Cut(usize),
    Paste,
    PasteAsSymlink,
    Duplicate(usize),
    Rename(FileEntry),
    BulkRename,
    CreateSymlink(FileEntry),
    CopyToOtherPane(usize),
    MoveToOtherPane(usize),
    CopyPath(PathBuf),
    CopyName(String),
    Compress(usize),
    PeekArchive(PathBuf),
    Extract(PathBuf),
    RunCustomAction(usize),
    ManageCustomActions,
    Properties(FileEntry),
    Trash(usize),
    PermanentDelete(usize),
}

enum ModalAction {
    CreateFolder(String),
    CreateFile(String),
    RenameModal { target: PathBuf, new_name: String },
    ConfirmTrash(Vec<PathBuf>),
    ChooseDefaultAppFor(FileEntry),
    ResetSettings,
    ClearThumbCache,
    ClearRecentFolders,
    OpenCustomActionsFromSettings,
    ApplyBulkRename(bulk_rename::BulkRenamePlan),
    CreateSymlink { target: PathBuf, link_name: String },
    SelectByPattern(String),
    EmptyTrash,
    PermanentDelete(Vec<PathBuf>),
    RefreshAfterProps,
    JumpToSearchHit(PathBuf),
    QuickLookStep(isize),
    QuickLookPdfPage(PathBuf, usize),
    QuickLookOpen(FileEntry),
    OpenArchivePeek(PathBuf),
    RunPaletteAction(PaletteAction),
    LaunchWithApp {
        app: DesktopApp,
        targets: Vec<PathBuf>,
        mime: String,
        set_default: bool,
    },
    LaunchWithCustomCmd {
        cmd: String,
        targets: Vec<PathBuf>,
    },
    PortalOpenWith(PathBuf),
    SetDefaultApp {
        mime: String,
        desktop_id: String,
    },
    SaveCustomAction {
        idx: Option<usize>,
        action: CustomAction,
    },
    DeleteCustomAction(usize),
    CreateArchive {
        base_dir: PathBuf,
        targets: Vec<PathBuf>,
        name: String,
        format: ArchiveFormat,
    },
    ExtractArchive(PathBuf),
    ConnectRemote(String),
}

#[allow(clippy::too_many_arguments)]
fn render_entry_context_menu(
    ui: &mut egui::Ui,
    entry: &FileEntry,
    idx: usize,
    has_clipboard: bool,
    multi_selected: bool,
    has_other_pane: bool,
    custom_actions: &[CustomAction],
    ctx_action: &mut Option<ContextAction>,
) {
    if ui.button("Open").clicked() {
        *ctx_action = Some(ContextAction::Open(entry.clone()));
        ui.close();
    }
    if ui.button("Quick Look (Space)").clicked() {
        *ctx_action = Some(ContextAction::QuickLook(entry.clone()));
        ui.close();
    }
    if entry.is_dir {
        if ui.button("Open in New Tab").clicked() {
            *ctx_action = Some(ContextAction::OpenInNewTab(entry.path.clone()));
            ui.close();
        }
    } else {
        if ui.button("Open With…").clicked() {
            *ctx_action = Some(ContextAction::OpenWith(entry.clone()));
            ui.close();
        }
        if ui.button("Choose Default App…").clicked() {
            *ctx_action = Some(ContextAction::ChooseDefaultApp(entry.clone()));
            ui.close();
        }
    }
    ui.separator();
    if ui.button("Copy (Ctrl+C)").clicked() {
        *ctx_action = Some(ContextAction::Copy(idx));
        ui.close();
    }
    if ui.button("Cut (Ctrl+X)").clicked() {
        *ctx_action = Some(ContextAction::Cut(idx));
        ui.close();
    }
    if has_clipboard {
        if ui.button("Paste (Ctrl+V)").clicked() {
            *ctx_action = Some(ContextAction::Paste);
            ui.close();
        }
        if ui.button("Paste as Symlink").clicked() {
            *ctx_action = Some(ContextAction::PasteAsSymlink);
            ui.close();
        }
    }
    if has_other_pane {
        if ui.button("Copy to Other Pane").clicked() {
            *ctx_action = Some(ContextAction::CopyToOtherPane(idx));
            ui.close();
        }
        if ui.button("Move to Other Pane").clicked() {
            *ctx_action = Some(ContextAction::MoveToOtherPane(idx));
            ui.close();
        }
    }
    if ui.button("Duplicate (Ctrl+Shift+D)").clicked() {
        *ctx_action = Some(ContextAction::Duplicate(idx));
        ui.close();
    }
    if ui.button("Create Symlink...").clicked() {
        *ctx_action = Some(ContextAction::CreateSymlink(entry.clone()));
        ui.close();
    }
    ui.separator();
    if multi_selected {
        if ui.button("Bulk Rename... (F2)").clicked() {
            *ctx_action = Some(ContextAction::BulkRename);
            ui.close();
        }
    } else if ui.button("Rename (F2)").clicked() {
        *ctx_action = Some(ContextAction::Rename(entry.clone()));
        ui.close();
    }
    if ui.button("Copy Full Path (Ctrl+Shift+C)").clicked() {
        *ctx_action = Some(ContextAction::CopyPath(entry.path.clone()));
        ui.close();
    }
    if ui.button("Copy Name").clicked() {
        *ctx_action = Some(ContextAction::CopyName(entry.name.clone()));
        ui.close();
    }
    if ui.button("Compress…").clicked() {
        *ctx_action = Some(ContextAction::Compress(idx));
        ui.close();
    }
    if !entry.is_dir && archives::is_peekable_archive(&entry.path)
        && ui.button("Peek Archive Contents").clicked()
    {
        *ctx_action = Some(ContextAction::PeekArchive(entry.path.clone()));
        ui.close();
    }
    if !entry.is_dir && fs_ops::is_extractable_archive(&entry.path) && ui.button("Extract Here").clicked() {
        *ctx_action = Some(ContextAction::Extract(entry.path.clone()));
        ui.close();
    }

    // Matching custom context actions
    let sel_pair = [(entry.path.clone(), entry.is_dir)];
    let matching: Vec<(usize, &CustomAction)> = custom_actions
        .iter()
        .enumerate()
        .filter(|(_, a)| custom_actions::matches_selection(a, &sel_pair))
        .collect();
    if !matching.is_empty() {
        ui.separator();
        for (act_idx, act) in matching {
            if ui.button(&act.name).clicked() {
                *ctx_action = Some(ContextAction::RunCustomAction(act_idx));
                ui.close();
            }
        }
    }
    if ui.button("Manage Custom Actions…").clicked() {
        *ctx_action = Some(ContextAction::ManageCustomActions);
        ui.close();
    }

    if ui.button("Properties (Alt+Enter)").clicked() {
        *ctx_action = Some(ContextAction::Properties(entry.clone()));
        ui.close();
    }
    ui.separator();
    if ui.button("Move to Trash (Del)").clicked() {
        *ctx_action = Some(ContextAction::Trash(idx));
        ui.close();
    }
    if ui.button("Delete Permanently (Shift+Del)").clicked() {
        *ctx_action = Some(ContextAction::PermanentDelete(idx));
        ui.close();
    }
}

/// Renders syntax-highlighted code for recognized code extensions, or plain monospace text.
fn render_code_or_text(
    ui: &mut egui::Ui,
    content: &str,
    path: &Path,
    font_size: f32,
    pal: &theme::Palette,
) {
    if !preview::is_code_extension(path) {
        ui.add(
            egui::Label::new(egui::RichText::new(content).monospace().size(font_size))
                .selectable(true),
        );
        return;
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    let font = egui::FontId::monospace(font_size);
    let mut job = egui::text::LayoutJob::default();
    let (kw_col, str_col, cmt_col, num_col, ty_col, fn_col, mac_col) = if pal.is_light {
        (
            egui::Color32::from_rgb(136, 42, 168),
            egui::Color32::from_rgb(30, 118, 60),
            egui::Color32::from_rgb(112, 122, 136),
            egui::Color32::from_rgb(184, 92, 16),
            egui::Color32::from_rgb(18, 108, 136),
            egui::Color32::from_rgb(30, 88, 188),
            egui::Color32::from_rgb(168, 72, 24),
        )
    } else {
        (
            egui::Color32::from_rgb(198, 134, 248),
            egui::Color32::from_rgb(138, 214, 152),
            egui::Color32::from_rgb(122, 134, 150),
            egui::Color32::from_rgb(242, 178, 110),
            egui::Color32::from_rgb(112, 206, 224),
            egui::Color32::from_rgb(128, 182, 252),
            egui::Color32::from_rgb(236, 152, 122),
        )
    };
    for (idx, line) in content.lines().take(1200).enumerate() {
        if idx > 0 {
            job.append("\n", 0.0, egui::TextFormat::simple(font.clone(), pal.text_primary));
        }
        for (kind, tok) in preview::highlight_line(ext, line) {
            let color = match kind {
                SyntaxKind::Plain => pal.text_primary,
                SyntaxKind::Keyword => kw_col,
                SyntaxKind::StringLit => str_col,
                SyntaxKind::Comment => cmt_col,
                SyntaxKind::Number => num_col,
                SyntaxKind::TypeName => ty_col,
                SyntaxKind::Function => fn_col,
                SyntaxKind::MacroOrAttr => mac_col,
            };
            job.append(&tok, 0.0, egui::TextFormat::simple(font.clone(), color));
        }
    }
    ui.add(egui::Label::new(job).selectable(true));
}

fn stem_char_len(name: &str, is_dir: bool) -> usize {
    if is_dir {
        return name.chars().count();
    }
    let (stem, ext) = fs_ops::split_stem_and_ext(name);
    if ext.is_some() && !stem.is_empty() {
        stem.chars().count()
    } else {
        name.chars().count()
    }
}

/// Renders an inline rename `TextEdit` inside `rect`, auto-selecting only the stem on startup.
/// Returns `(commit, cancel)`.
fn render_inline_rename_box(
    ui: &mut egui::Ui,
    rect: egui::Rect,
    state: &mut InlineRenameState,
    id_salt: (&str, usize),
) -> (bool, bool) {
    let mut commit = false;
    let mut cancel = false;
    let id = ui.make_persistent_id(("inline_rename", id_salt.0, id_salt.1));
    let output = ui.put(
        rect,
        egui::TextEdit::singleline(&mut state.text)
            .id(id)
            .desired_width(rect.width()),
    );
    if state.just_started {
        output.request_focus();
        let stem_len = stem_char_len(&state.text, state.is_dir);
        if let Some(mut te_state) = egui::TextEdit::load_state(ui.ctx(), id) {
            te_state.cursor.set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(stem_len),
            )));
            te_state.store(ui.ctx(), id);
        }
        state.just_started = false;
    } else {
        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
        let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
        if enter {
            commit = true;
        } else if esc || output.lost_focus() {
            cancel = true;
        }
    }
    (commit, cancel)
}

fn git_badge_colors(state: GitFileState, pal: &theme::Palette) -> (egui::Color32, egui::Color32) {
    match state {
        GitFileState::Modified | GitFileState::Renamed => (pal.warning, pal.surface_lowest),
        GitFileState::Added => (pal.success, pal.surface_lowest),
        GitFileState::Deleted | GitFileState::Conflict => (pal.danger, pal.surface_lowest),
        GitFileState::Untracked => (pal.secondary_container, pal.text_primary),
    }
}

struct PaletteItem {
    category: &'static str,
    title: String,
    shortcut: &'static str,
    action: PaletteAction,
}

fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    let n = needle.trim().to_lowercase();
    if n.is_empty() {
        return Some(0);
    }
    let h = haystack.to_lowercase();
    if let Some(pos) = h.find(&n) {
        return Some(1000 - pos as i32);
    }
    let mut score = 0i32;
    let mut h_chars = h.chars();
    for nc in n.chars() {
        let mut matched = false;
        for hc in h_chars.by_ref() {
            if hc == nc {
                score += 10;
                matched = true;
                break;
            }
            score -= 1;
        }
        if !matched {
            return None;
        }
    }
    Some(score)
}

fn build_palette_entries(
    query: &str,
    bookmarks: &[PathBuf],
    recent_folders: &[PathBuf],
) -> Vec<PaletteItem> {
    let mut all = vec![
        PaletteItem { category: "View", title: "List View".to_owned(), shortcut: "Ctrl+1", action: PaletteAction::SetViewMode(ViewMode::List) },
        PaletteItem { category: "View", title: "Thumbnail Grid View".to_owned(), shortcut: "Ctrl+2", action: PaletteAction::SetViewMode(ViewMode::Grid) },
        PaletteItem { category: "View", title: "Compact Multi-Column View".to_owned(), shortcut: "Ctrl+3", action: PaletteAction::SetViewMode(ViewMode::Compact) },
        PaletteItem { category: "View", title: "Toggle Split View (Dual Pane)".to_owned(), shortcut: "F3", action: PaletteAction::ToggleSplit },
        PaletteItem { category: "View", title: "Toggle Preview Pane".to_owned(), shortcut: "Ctrl+P", action: PaletteAction::TogglePreview },
        PaletteItem { category: "View", title: "Toggle Sidebar".to_owned(), shortcut: "Ctrl+B", action: PaletteAction::ToggleSidebar },
        PaletteItem { category: "View", title: "Toggle Hidden Files".to_owned(), shortcut: "Ctrl+H", action: PaletteAction::ToggleHidden },
        PaletteItem { category: "View", title: "Toggle Disk Usage / Folder Sizes".to_owned(), shortcut: "", action: PaletteAction::ToggleDiskUsage },
        PaletteItem { category: "Appearance", title: "Cycle Theme".to_owned(), shortcut: "Ctrl+Shift+M", action: PaletteAction::CycleTheme },
        PaletteItem { category: "File", title: "New Folder".to_owned(), shortcut: "Ctrl+N", action: PaletteAction::NewFolder },
        PaletteItem { category: "File", title: "New Empty File".to_owned(), shortcut: "Ctrl+Alt+N", action: PaletteAction::NewFile },
        PaletteItem { category: "File", title: "Quick Look Selected File".to_owned(), shortcut: "Space", action: PaletteAction::QuickLook },
        PaletteItem { category: "File", title: "Rename / Bulk Rename".to_owned(), shortcut: "F2", action: PaletteAction::BulkRename },
        PaletteItem { category: "Select", title: "Select by Pattern".to_owned(), shortcut: "Ctrl+S", action: PaletteAction::SelectByPattern },
        PaletteItem { category: "Select", title: "Invert Selection".to_owned(), shortcut: "Ctrl+I", action: PaletteAction::InvertSelection },
        PaletteItem { category: "Tools", title: "Recursive & Content Search".to_owned(), shortcut: "Ctrl+Shift+F", action: PaletteAction::RecursiveSearch },
        PaletteItem { category: "Tools", title: "Preferences / Settings".to_owned(), shortcut: "Ctrl+,", action: PaletteAction::OpenSettings },
        PaletteItem { category: "Tools", title: "Manage Custom Actions".to_owned(), shortcut: "", action: PaletteAction::ManageCustomActions },
        PaletteItem { category: "Tools", title: "Connect to Server…".to_owned(), shortcut: "", action: PaletteAction::ConnectToServer },
        PaletteItem { category: "Tools", title: "Open Terminal Here".to_owned(), shortcut: "F4", action: PaletteAction::OpenTerminal },
        PaletteItem { category: "Edit", title: "Undo Last Action".to_owned(), shortcut: "Ctrl+Z", action: PaletteAction::Undo },
        PaletteItem { category: "Navigation", title: "Bookmark Current Folder".to_owned(), shortcut: "Ctrl+D", action: PaletteAction::ToggleBookmark },
        PaletteItem { category: "Navigation", title: "Go to Home".to_owned(), shortcut: "Alt+Home", action: PaletteAction::GoHome },
        PaletteItem { category: "Navigation", title: "Open Trash".to_owned(), shortcut: "", action: PaletteAction::OpenTrash },
        PaletteItem { category: "Navigation", title: "Refresh".to_owned(), shortcut: "F5", action: PaletteAction::Refresh },
        PaletteItem { category: "Help", title: "Keyboard & Mouse Shortcuts".to_owned(), shortcut: "F1", action: PaletteAction::ShortcutsHelp },
    ];

    for bm in bookmarks {
        let name = bm
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| bm.display().to_string());
        all.push(PaletteItem {
            category: "Bookmark",
            title: format!("{name} ({})", bm.display()),
            shortcut: "",
            action: PaletteAction::NavigateTo(bm.clone()),
        });
    }
    for rec in recent_folders.iter().take(8) {
        let name = rec
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| rec.display().to_string());
        all.push(PaletteItem {
            category: "Recent",
            title: format!("{name} ({})", rec.display()),
            shortcut: "",
            action: PaletteAction::NavigateTo(rec.clone()),
        });
    }

    let mut scored: Vec<(i32, PaletteItem)> = all
        .into_iter()
        .filter_map(|item| {
            let text = format!("{} {}", item.category, item.title);
            fuzzy_score(&text, query).map(|s| (s, item))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, item)| item).collect()
}

fn icon_button(
    ui: &mut egui::Ui,
    enabled: bool,
    icon: UiIcon,
    pal: &theme::Palette,
) -> egui::Response {
    let size = egui::vec2(28.0, 26.0);
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(size, sense);
    let bg = if !enabled {
        pal.surface_low
    } else if resp.is_pointer_button_down_on() {
        pal.primary_container
    } else if resp.hovered() {
        pal.surface_highest
    } else {
        pal.surface_high
    };
    let stroke_color = if enabled && resp.hovered() {
        pal.outline
    } else {
        pal.outline_variant
    };
    ui.painter().rect_filled(rect, 8.0, bg);
    ui.painter().rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(0.75, stroke_color),
        egui::StrokeKind::Inside,
    );
    let icon_color = if enabled {
        pal.text_primary
    } else {
        egui::Color32::from_rgba_unmultiplied(
            pal.text_muted.r(),
            pal.text_muted.g(),
            pal.text_muted.b(),
            100,
        )
    };
    icons::paint_ui_icon(
        ui.painter(),
        egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)),
        icon,
        icon_color,
    );
    resp
}

fn icon_toggle_button(
    ui: &mut egui::Ui,
    active: bool,
    icon: UiIcon,
    pal: &theme::Palette,
) -> egui::Response {
    let size = egui::vec2(28.0, 26.0);
    let (rect, resp) = ui.allocate_exact_size(size, egui::Sense::click());
    let bg = if active {
        pal.primary_container
    } else if resp.hovered() {
        pal.surface_highest
    } else {
        pal.surface_high
    };
    let stroke_color = if active || resp.hovered() {
        pal.accent
    } else {
        pal.outline_variant
    };
    ui.painter().rect_filled(rect, 8.0, bg);
    ui.painter().rect_stroke(
        rect,
        8.0,
        egui::Stroke::new(0.75, stroke_color),
        egui::StrokeKind::Inside,
    );
    let icon_color = if active {
        pal.on_primary_container
    } else {
        pal.text_primary
    };
    icons::paint_ui_icon(
        ui.painter(),
        egui::Rect::from_center_size(rect.center(), egui::vec2(16.0, 16.0)),
        icon,
        icon_color,
    );
    resp
}

fn pill_toggle_button(
    ui: &mut egui::Ui,
    active: bool,
    label: &str,
    pal: &theme::Palette,
) -> egui::Response {
    let text = if active {
        egui::RichText::new(label)
            .font(theme::semibold_font(13.5))
            .color(pal.on_primary_container)
    } else {
        egui::RichText::new(label).color(pal.text_primary)
    };
    let fill = if active {
        pal.primary_container
    } else {
        pal.surface_high
    };
    let stroke = if active {
        egui::Stroke::new(0.75, pal.accent)
    } else {
        egui::Stroke::new(0.75, pal.outline_variant)
    };
    ui.add(
        egui::Button::new(text)
            .fill(fill)
            .stroke(stroke)
            .corner_radius(8.0)
            .min_size(egui::vec2(0.0, 26.0)),
    )
}

fn compact_glyph_button(
    ui: &mut egui::Ui,
    glyph: &str,
    hover_color: egui::Color32,
    pal: &theme::Palette,
) -> egui::Response {
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(22.0, 22.0), egui::Sense::click());
    if resp.hovered() {
        ui.painter().rect_filled(rect, 5.0, pal.surface_highest);
    }
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(13.0),
        if resp.hovered() { hover_color } else { pal.text_muted },
    );
    resp
}

fn sidebar_section_header(
    ui: &mut egui::Ui,
    expanded: bool,
    title: &str,
    pal: &theme::Palette,
) -> egui::Response {
    let arrow = if expanded { "▾" } else { "▸" };
    ui.scope(|ui| {
        ui.spacing_mut().button_padding = egui::vec2(4.0, 2.0);
        ui.spacing_mut().interact_size.y = 20.0;
        ui.add(
            egui::Button::new(
                egui::RichText::new(format!("{arrow} {title}"))
                    .size(10.5)
                    .strong()
                    .color(pal.text_muted),
            )
            .frame(false),
        )
    })
    .inner
}

fn sidebar_nav_row(
    ui: &mut egui::Ui,
    is_active: bool,
    label: &str,
    icon: Option<UiIcon>,
    reserve_right: f32,
    pal: &theme::Palette,
) -> egui::Response {
    let w = (ui.available_width() - reserve_right).max(60.0);
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(w, 28.0), egui::Sense::click());
    if is_active {
        theme::paint_pill_indicator(ui.painter(), rect, pal, true);
    } else if resp.hovered() {
        theme::paint_pill_indicator(ui.painter(), rect, pal, false);
    }
    let y = rect.center().y;
    let mut x = rect.left() + 12.0;
    let icon_rect = egui::Rect::from_center_size(egui::pos2(x + 7.0, y), egui::vec2(15.0, 15.0));
    let fg = if is_active {
        pal.on_primary_container
    } else {
        pal.text_muted
    };
    if let Some(ui_icon) = icon {
        icons::paint_ui_icon(ui.painter(), icon_rect, ui_icon, fg);
    } else {
        icons::paint_modern_folder(ui.painter(), icon_rect, pal.folder_color);
    }
    x += 22.0;
    let max_text_w = (rect.right() - x - 8.0).max(24.0);
    let font = egui::FontId::proportional(13.5);
    let text_col = if is_active {
        pal.on_primary_container
    } else {
        pal.text_primary
    };
    let (fitted, _) = fit_single_line_text(label, max_text_w, |s| {
        ui.painter()
            .layout_no_wrap(s.to_owned(), font.clone(), text_col)
            .size()
            .x
    });
    ui.painter().text(
        egui::pos2(x, y),
        egui::Align2::LEFT_CENTER,
        fitted,
        font,
        text_col,
    );
    resp
}

/// Computes proportional grid tile layout: `(thumb_h, max_label_lines, line_h, tile_h)`.
fn grid_tile_metrics(tile_w: f32) -> (f32, usize, f32, f32) {
    let thumb_h = (tile_w * 0.68).clamp(48.0, 152.0).round();
    let max_label_lines = if tile_w >= 96.0 { 3 } else { 2 };
    let line_h = 16.0;
    let label_h = (max_label_lines as f32 * line_h + 6.0).round();
    let tile_h = (8.0 + thumb_h + 6.0 + label_h + 6.0).round();
    (thumb_h, max_label_lines, line_h, tile_h)
}

const COMPACT_MIN_COL_W: f32 = 195.0;
const COMPACT_SPACING_X: f32 = 8.0;

/// Computes multi-column Compact View layout `(cols, col_w)` so columns never
/// overflow `avail_w`, even in narrow split panes (< 195px).
fn compact_grid_metrics(avail_w: f32) -> (usize, f32) {
    let w = avail_w.max(1.0);
    let cols = ((w + COMPACT_SPACING_X) / (COMPACT_MIN_COL_W + COMPACT_SPACING_X))
        .floor()
        .max(1.0) as usize;
    let total_spacing = COMPACT_SPACING_X * (cols.saturating_sub(1) as f32);
    let col_w = ((w - total_spacing) / cols as f32).max(1.0);
    (cols, col_w)
}

/// Fits a single line of text within `max_width`, appending `…` if truncated.
/// Returns `(rendered_text, was_truncated)`.
fn fit_single_line_text(
    text: &str,
    max_width: f32,
    mut measure: impl FnMut(&str) -> f32,
) -> (String, bool) {
    if text.is_empty() || max_width <= 0.0 {
        return (String::new(), !text.is_empty());
    }
    if measure(text) <= max_width {
        return (text.to_owned(), false);
    }
    let chars: Vec<char> = text.chars().collect();
    let mut lo = 0usize;
    let mut hi = chars.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let mut cand: String = chars[..mid].iter().collect();
        cand.push('…');
        if measure(&cand) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let mut out: String = chars[..lo].iter().collect();
    out.push('…');
    (out, true)
}

/// Wraps a filename into up to `max_lines` lines that fit within `max_width`.
/// Breaks cleanly on spaces, `-`, `_`, `.`, `/`, and splits long unbroken tokens
/// across lines so filenames show as much text as possible. If the name still
/// exceeds `max_lines`, the final line is ellipsized (preserving a short file
/// extension when possible). Returns `(lines, was_truncated)`.
fn wrap_filename_lines(
    name: &str,
    max_width: f32,
    max_lines: usize,
    mut measure: impl FnMut(&str) -> f32,
) -> (Vec<String>, bool) {
    if name.is_empty() || max_lines == 0 {
        return (Vec::new(), false);
    }
    if measure(name) <= max_width {
        return (vec![name.to_owned()], false);
    }

    let chars: Vec<char> = name.chars().collect();
    let mut lines: Vec<String> = Vec::with_capacity(max_lines);
    let mut idx = 0usize;

    while idx < chars.len() && lines.len() + 1 < max_lines {
        // Skip leading spaces on wrapped continuation lines.
        if !lines.is_empty() {
            while idx < chars.len() && chars[idx] == ' ' {
                idx += 1;
            }
            if idx >= chars.len() {
                break;
            }
        }

        // Binary-search the longest prefix from `idx` that fits in `max_width`.
        let rem_len = chars.len() - idx;
        let mut lo = 1usize;
        let mut hi = rem_len;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let cand: String = chars[idx..idx + mid].iter().collect();
            if measure(&cand) <= max_width {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }

        if idx + lo >= chars.len() {
            let line: String = chars[idx..].iter().collect();
            lines.push(line.trim_end().to_owned());
            return (lines, false);
        }

        // Prefer breaking after a natural separator within the second half of the line.
        let min_break = (lo / 2).max(1);
        let mut break_at = lo;
        for pos in (min_break..lo).rev() {
            let c = chars[idx + pos];
            if matches!(c, ' ' | '-' | '_' | '.' | '/') {
                break_at = pos + 1;
                break;
            }
        }

        let line: String = chars[idx..idx + break_at].iter().collect();
        lines.push(line.trim_end().to_owned());
        idx += break_at;
    }

    // Skip leading spaces on the final line.
    if !lines.is_empty() {
        while idx < chars.len() && chars[idx] == ' ' {
            idx += 1;
        }
    }

    if idx >= chars.len() {
        return (lines, false);
    }

    let rest: String = chars[idx..].iter().collect();
    if measure(&rest) <= max_width {
        lines.push(rest);
        return (lines, false);
    }

    // Final line needs ellipsis: try preserving a short extension (e.g. ".mp4") if present.
    let ext_suffix: Option<String> = rest.rfind('.').and_then(|dot| {
        let ext = &rest[dot..];
        let ext_chars = ext.chars().count();
        if dot > 0 && (2..=6).contains(&ext_chars) && !ext.contains(' ') {
            Some(ext.to_owned())
        } else {
            None
        }
    });

    if let Some(ext) = ext_suffix {
        let rest_chars: Vec<char> = rest.chars().collect();
        let ext_len = ext.chars().count();
        let prefix_limit = rest_chars.len().saturating_sub(ext_len);
        let mut lo = 0usize;
        let mut hi = prefix_limit;
        while lo < hi {
            let mid = (lo + hi).div_ceil(2);
            let mut cand: String = rest_chars[..mid].iter().collect();
            cand.push('…');
            cand.push_str(&ext);
            if measure(&cand) <= max_width {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        if lo >= 2 {
            let mut out: String = rest_chars[..lo].iter().collect();
            out.push('…');
            out.push_str(&ext);
            lines.push(out);
            return (lines, true);
        }
    }

    let (fitted, _) = fit_single_line_text(&rest, max_width, measure);
    lines.push(fitted);
    (lines, true)
}

impl eframe::App for RustFmApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.render_app_ui(ui);
    }
}

impl RustFmApp {
    fn render_app_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();

        // Update the Wayland window title only when it actually changes.
        let title = format!("{} — rust-fm", self.tab().title());
        if self.prev_title.as_ref() != Some(&title) {
            self.prev_title = Some(title.clone());
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }

        self.poll_background_workers(&ctx);
        self.handle_os_dropped_files(&ctx);
        self.handle_shortcuts(&ctx);

        let pal = theme::palette(self.theme);

        egui::Panel::top("tab_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.surface_low)
                    .inner_margin(egui::Margin::symmetric(6, 4)),
            )
            .show(ui, |ui| {
                self.render_tab_bar(ui);
            });

        egui::Panel::top("toolbar")
            .frame(
                egui::Frame::new()
                    .fill(pal.bg_panel)
                    .stroke(egui::Stroke::new(0.75, pal.border))
                    .inner_margin(6),
            )
            .show(ui, |ui| {
                self.render_toolbar(ui);
            });

        egui::Panel::bottom("status_bar")
            .frame(
                egui::Frame::new()
                    .fill(pal.bg_panel)
                    .stroke(egui::Stroke::new(0.75, pal.border))
                    .inner_margin(5),
            )
            .show(ui, |ui| {
                self.render_status_bar(ui);
            });

        if self.active_transfer.is_some() {
            egui::Panel::bottom("transfer_bar")
                .frame(
                    egui::Frame::new()
                        .fill(pal.bg_panel)
                        .stroke(egui::Stroke::new(1.0, pal.border))
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ui, |ui| {
                    self.render_transfer_bar(ui);
                });
        }

        let pointer_up = !ctx.input(|i| i.pointer.any_down());
        let viewport_w = ctx.content_rect().width();
        let mut sidebar_w = 0.0_f32;
        if self.show_sidebar {
            let max_side_w = (viewport_w - 260.0).clamp(150.0, 360.0);
            let side_resp = egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(self.prefs.sidebar_width.clamp(150.0, max_side_w))
                .size_range(150.0..=max_side_w)
                .show(ui, |ui| {
                    self.render_sidebar(ui);
                });
            sidebar_w = side_resp.response.rect.width();
            let cur_w = sidebar_w.clamp(150.0, 360.0);
            let clamped_side = cur_w >= max_side_w - 1.0 && self.prefs.sidebar_width > max_side_w;
            if pointer_up && !clamped_side && (cur_w - self.prefs.sidebar_width).abs() > 1.5 {
                self.prefs.sidebar_width = cur_w;
                self.save_prefs();
            }
        }

        if self.show_preview {
            let max_preview_w = (viewport_w - sidebar_w - 220.0).clamp(180.0, 560.0);
            let prev_resp = egui::Panel::right("preview_pane")
                .resizable(true)
                .default_size(self.prefs.preview_width.clamp(180.0, max_preview_w))
                .size_range(180.0..=max_preview_w)
                .show(ui, |ui| {
                    self.render_preview(ui);
                });
            let cur_w = prev_resp.response.rect.width().clamp(180.0, 560.0);
            let clamped_preview =
                cur_w >= max_preview_w - 1.0 && self.prefs.preview_width > max_preview_w;
            if pointer_up && !clamped_preview && (cur_w - self.prefs.preview_width).abs() > 1.5 {
                self.prefs.preview_width = cur_w;
                self.save_prefs();
            }
        }

        let central_resp = egui::CentralPanel::default().show(ui, |ui| {
            if self.split_view {
                ui.columns(2, |cols| {
                    self.render_pane(&mut cols[0], ActivePane::Left);
                    self.render_pane(&mut cols[1], ActivePane::Right);
                });
            } else {
                self.render_pane(ui, ActivePane::Left);
            }
        });
        let has_clip = self.clipboard.is_some();
        let in_trash = self.tab().in_trash;
        central_resp.response.context_menu(|ui| {
            if !in_trash {
                if ui.button("New Folder (Ctrl+N)").clicked() {
                    self.modal = Some(Modal::NewFolder {
                        name: String::new(),
                    });
                    ui.close();
                }
                if ui.button("New File (Ctrl+Alt+N)").clicked() {
                    self.modal = Some(Modal::NewFile {
                        name: String::new(),
                    });
                    ui.close();
                }
                if has_clip {
                    if ui.button("Paste (Ctrl+V)").clicked() {
                        self.paste_clipboard();
                        ui.close();
                    }
                    if ui.button("Paste as Symlink").clicked() {
                        self.paste_as_symlink();
                        ui.close();
                    }
                }
                ui.separator();
                if ui.button("Open Terminal Here (F4)").clicked() {
                    self.open_terminal_here();
                    ui.close();
                }
                if ui.button("Recursive Search (Ctrl+Shift+F)").clicked() {
                    self.open_search_window();
                    ui.close();
                }
                ui.separator();
                if ui.button("Select All (Ctrl+A)").clicked() {
                    let tab = self.tab_mut();
                    tab.selected = tab.entries.iter().map(|e| e.path.clone()).collect();
                    ui.close();
                }
                if ui.button("Select by Pattern... (Ctrl+S)").clicked() {
                    self.modal = Some(Modal::SelectPattern {
                        pattern: "*".to_owned(),
                    });
                    ui.close();
                }
                if ui.button("Invert Selection (Ctrl+I)").clicked() {
                    self.invert_selection();
                    ui.close();
                }
                if ui.button("Bookmark Folder (Ctrl+D)").clicked() {
                    self.toggle_bookmark_current();
                    ui.close();
                }
            }
            if ui.button("Refresh (F5)").clicked() {
                self.reload_all_panes();
                self.drive_worker.refresh();
                ui.close();
            }
        });

        self.render_drag_overlays(&ctx);
        self.render_conflict_dialog(&ctx);
        self.render_floating_windows(&ctx);
        self.render_modals(&ctx);
    }
}

fn build_places() -> Vec<(String, PathBuf)> {
    let mut places = Vec::new();
    let candidates: [(&str, Option<PathBuf>); 7] = [
        ("Home", dirs::home_dir()),
        ("Desktop", dirs::desktop_dir()),
        ("Documents", dirs::document_dir()),
        ("Downloads", dirs::download_dir()),
        ("Pictures", dirs::picture_dir()),
        ("Music", dirs::audio_dir()),
        ("Videos", dirs::video_dir()),
    ];
    for (label, opt) in candidates {
        if let Some(path) = opt
            && path.is_dir()
        {
            places.push((label.to_owned(), path));
        }
    }
    places
}

fn expand_tilde(input: &str) -> PathBuf {
    let trimmed = input.trim();
    if let Some(rest) = trimmed.strip_prefix("~/")
        && let Some(home) = dirs::home_dir()
    {
        return home.join(rest);
    }
    if trimmed == "~"
        && let Some(home) = dirs::home_dir()
    {
        return home;
    }
    PathBuf::from(trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, UNIX_EPOCH};

    static APP_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn make_app_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = APP_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from("/var/tmp/pip-scratch/opencode")
            .join(format!("rust-fm-app-test-{label}-{nanos}-{seq}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn new_headless_app(ctx: &egui::Context, start_dir: PathBuf) -> RustFmApp {
        let theme_id = ThemeId::Obsidian;
        theme::apply_theme(ctx, theme_id);

        let preview_worker = PreviewWorker::spawn(ctx.clone());
        let thumb_worker = ThumbnailWorker::spawn(ctx.clone());
        let drive_worker = DriveWorker::spawn(ctx.clone());
        let portal_worker = PortalWorker::spawn(ctx.clone());
        let dir_loader = DirLoaderWorker::spawn(ctx.clone());
        let search_worker = SearchWorker::spawn(ctx.clone());
        let (sans_fonts, mono_fonts) = theme::discover_system_fonts();
        let folder_size_worker = FolderSizeWorker::spawn(ctx.clone());
        let git_worker = GitWorker::new(ctx.clone());
        let remote_worker = RemoteWorker::new(ctx.clone());
        let custom_actions = custom_actions::default_starter_actions();
        let custom_actions_path = None;
        let watcher = FolderWatcher::new(ctx.clone());

        let mut app = RustFmApp {
            egui_ctx: ctx.clone(),
            tabs: vec![TabState::new(1, start_dir)],
            active_tab: 0,
            next_tab_id: 2,
            closed_tabs: Vec::new(),
            split_view: false,
            right_tab: None,
            active_pane: ActivePane::Left,
            theme: theme_id,
            view_mode: ViewMode::Grid,
            default_view_mode: ViewMode::Grid,
            folder_views: HashMap::new(),
            folder_views_path: None,
            size_col_w: 82.0,
            mod_col_w: 126.0,
            perms_col_w: 86.0,
            thumb_size: 112.0,
            show_hidden: false,
            show_preview: true,
            show_sidebar: true,
            prefs: FmPrefs::default(),
            disk_usage_mode: false,
            folder_sizes: HashMap::new(),
            folder_size_gen: 0,
            folder_size_worker,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            focus_filter_next: false,
            inline_rename: None,
            clipboard: None,
            undo_stack: Vec::new(),
            modal: None,
            floating_windows: Vec::new(),
            next_window_id: 1,
            status_msg: String::new(),
            active_transfer: None,
            conflict_apply_all: false,
            type_ahead_buf: String::new(),
            type_ahead_time: None,
            rubber_band: None,
            places: build_places(),
            bookmarks: Vec::new(),
            recent_folders: Vec::new(),
            trash_count: 0,
            current_disk_space: None,
            drives: Vec::new(),
            busy_drive_objs: HashSet::new(),
            drive_worker,
            git_worker,
            git_status: None,
            remote_worker,
            remote_mounts: Vec::new(),
            custom_actions,
            custom_actions_path,
            watcher,
            portal_worker,
            dir_loader,
            next_dir_gen: 1,
            search_worker,
            next_search_gen: 1,
            sans_fonts,
            mono_fonts,
            preview_worker,
            preview_gen: 0,
            preview_path: None,
            preview_modified: None,
            preview_data: PreviewData::Empty,
            preview_texture: None,
            thumb_worker,
            thumbs: HashMap::new(),
            scroll_to_selection: false,
            prev_title: None,
            prefs_path: None,
        };
        app.reload_entries();
        app
    }

    fn run_frame(ctx: &egui::Context, app: &mut RustFmApp, width: f32, height: f32) {
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(width, height),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw_input, |ui| {
            app.render_app_ui(ui);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn grid_tile_metrics_never_clips_labels_across_full_zoom_range() {
        let mut prev_thumb_h = 0.0f32;
        for w in 72..=220 {
            let tile_w = w as f32;
            let (thumb_h, max_lines, line_h, tile_h) = grid_tile_metrics(tile_w);
            assert!(thumb_h >= prev_thumb_h, "thumb_h must be monotonic at w={w}");
            prev_thumb_h = thumb_h;
            assert!(max_lines == 2 || max_lines == 3);
            let label_space = tile_h - (8.0 + thumb_h + 6.0) - 4.0;
            assert!(
                label_space >= max_lines as f32 * line_h,
                "label clipped at tile_w={w}: label_space={label_space}, needed={}",
                max_lines as f32 * line_h
            );
        }
    }

    #[test]
    fn wrap_filename_lines_shows_full_text_and_handles_all_edge_cases() {
        // Fixed-width mock measurement: 7px per char
        let measure = |s: &str| s.chars().count() as f32 * 7.0;

        // Short name fits on 1 line untouched
        let (lines, trunc) = wrap_filename_lines("photo.png", 100.0, 3, measure);
        assert_eq!(lines, vec!["photo.png"]);
        assert!(!trunc);

        // Medium multi-word name wraps cleanly across 2-3 lines with NO truncation
        let name = "My Summer Vacation 2026 Highlights.mp4";
        let (lines, trunc) = wrap_filename_lines(name, 105.0, 3, measure);
        assert!(!trunc, "expected full text across 3 lines, got {:?}", lines);
        assert!(lines.len() >= 2 && lines.len() <= 3);
        for l in &lines {
            assert!(measure(l) <= 105.0, "line too wide: {l}");
        }

        // Very long unbroken filename preserves .mp4 extension on final line
        let huge = "IMG_20261226_031500_ULTRA_LONG_UNBROKEN_CAMERA_SEQUENCE_IDENTIFIER_ABCDEF123456.mp4";
        let (lines, trunc) = wrap_filename_lines(huge, 105.0, 3, measure);
        assert!(trunc);
        assert_eq!(lines.len(), 3);
        assert!(
            lines[2].ends_with(".mp4"),
            "expected .mp4 extension preserved, got {:?}",
            lines
        );
        for l in &lines {
            assert!(measure(l) <= 105.0, "line too wide: {l}");
        }

        // Unicode / CJK / Emoji boundaries never panic
        let uni = "東京_旅行_ビデオ_2026_🎬_ハイライト_最終版_ロングタイトル.mkv";
        let (lines, _) = wrap_filename_lines(uni, 98.0, 3, measure);
        assert!(!lines.is_empty() && lines.len() <= 3);
        for l in &lines {
            assert!(measure(l) <= 98.0);
        }

        // Wider tile shows significantly more text than narrow tile
        let (narrow_lines, narrow_trunc) = wrap_filename_lines(huge, 63.0, 2, measure);
        let (wide_lines, _) = wrap_filename_lines(huge, 210.0, 3, measure);
        assert!(narrow_trunc);
        let narrow_chars: usize = narrow_lines.iter().map(|s| s.chars().count()).sum();
        let wide_chars: usize = wide_lines.iter().map(|s| s.chars().count()).sum();
        assert!(wide_chars > narrow_chars * 2);
    }

    #[test]
    fn fit_single_line_text_list_view_edge_cases() {
        let measure = |s: &str| s.chars().count() as f32 * 8.0;

        let (s, t) = fit_single_line_text("short.txt", 100.0, measure);
        assert_eq!(s, "short.txt");
        assert!(!t);

        let (s, t) = fit_single_line_text("very_long_filename_that_overflows.mp4", 80.0, measure);
        assert!(t);
        assert!(s.ends_with('…'));
        assert!(measure(&s) <= 80.0);

        let (s, t) = fit_single_line_text("", 80.0, measure);
        assert_eq!(s, "");
        assert!(!t);

        let (s, t) = fit_single_line_text("日本語ファイル名テスト.png", 48.0, measure);
        assert!(t);
        assert!(measure(&s) <= 48.0);
    }

    #[test]
    fn massive_headless_ui_and_navigation_stress_suite() {
        let dir = make_app_test_dir("headless-stress");
        let sub = dir.join("Projects & Media Folder With A Long Name");
        fs::create_dir(&sub).unwrap();

        // Generate 1 real PNG + 1 real MP4 to exercise live thumbnail & preview workers
        let png_path = dir.join("01_sample_photo_with_long_descriptive_filename.png");
        let img = image::RgbaImage::from_pixel(64, 48, image::Rgba([40, 140, 220, 255]));
        img.save(&png_path).unwrap();

        let mp4_path = dir.join("02_sample_video_4k_demo_recording_2026.mp4");
        let ffmpeg_ok = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=1:size=320x180:rate=15",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&mp4_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        assert!(ffmpeg_ok, "ffmpeg must generate test video");

        // Populate 500 diverse files (long names, unicode, hidden, text, etc.)
        for i in 0..480 {
            let name = match i % 4 {
                0 => format!("document_{i:03}_quarterly_engineering_review_final.txt"),
                1 => format!("camera_raw_capture_{i:03}_20261226_hdr.dat"),
                2 => format!("データ_ファイル_{i:03}_日本語テスト.md"),
                _ => format!("unbrokenhashidentifier{i:03}abcdef0123456789fedcba.log"),
            };
            fs::write(dir.join(name), format!("content {i}")).unwrap();
        }
        for i in 0..17 {
            fs::write(dir.join(format!(".hidden_{i:02}")), "h").unwrap();
        }

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        assert_eq!(app.tab().entries.len(), 483); // 1 dir + 1 png + 1 mp4 + 480 files

        // 1. Grid View across all 4 zoom sizes + all 4 themes + wide & narrow viewports
        for &theme_id in &[
            ThemeId::Obsidian,
            ThemeId::Midnight,
            ThemeId::Forest,
            ThemeId::Daylight,
        ] {
            app.theme = theme_id;
            theme::apply_theme(&ctx, theme_id);
            for &zoom in &[72.0, 112.0, 160.0, 220.0] {
                app.view_mode = ViewMode::Grid;
                app.thumb_size = zoom;
                run_frame(&ctx, &mut app, 1280.0, 800.0);
                run_frame(&ctx, &mut app, 665.0, 702.0);
            }
        }

        // Wait briefly for real PNG + MP4 thumbnails to complete and drain into UI textures
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1280.0, 800.0);
            let png_ready = matches!(
                app.thumbs.get(&png_path),
                Some(CachedThumb {
                    state: ThumbState::Ready(..),
                    ..
                })
            );
            let mp4_ready = matches!(
                app.thumbs.get(&mp4_path),
                Some(CachedThumb {
                    state: ThumbState::Ready(..),
                    ..
                })
            );
            if png_ready && mp4_ready {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            matches!(
                app.thumbs.get(&png_path),
                Some(CachedThumb {
                    state: ThumbState::Ready(..),
                    ..
                })
            ),
            "PNG thumbnail must load into egui texture"
        );
        assert!(
            matches!(
                app.thumbs.get(&mp4_path),
                Some(CachedThumb {
                    state: ThumbState::Ready(..),
                    ..
                })
            ),
            "MP4 video thumbnail must load into egui texture"
        );

        // 2. List View across wide, medium, and ultra-narrow viewports (exercises responsive columns)
        app.view_mode = ViewMode::List;
        for &(w, h) in &[(1280.0, 800.0), (665.0, 702.0), (500.0, 600.0), (380.0, 600.0)] {
            run_frame(&ctx, &mut app, w, h);
        }

        // 3. Select the MP4 video & verify Preview Pane renders a real video frame!
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(mp4_path.clone());
        app.tab_mut().last_selected_idx = app
            .tab()
            .entries
            .iter()
            .position(|e| e.path == mp4_path);
        app.sync_preview_to_selection();
        let preview_deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < preview_deadline {
            run_frame(&ctx, &mut app, 1280.0, 800.0);
            if matches!(app.preview_data, PreviewData::Image { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            matches!(app.preview_data, PreviewData::Image { .. }),
            "Preview pane must decode and display video frame"
        );

        // 4. Sorting, hidden files, filtering, multi-tab, bookmarks, selection, modals
        for col in [SortColumn::Name, SortColumn::Size, SortColumn::Modified] {
            app.toggle_sort(col);
            run_frame(&ctx, &mut app, 1280.0, 800.0);
            app.toggle_sort(col);
            run_frame(&ctx, &mut app, 1280.0, 800.0);
        }

        app.show_hidden = true;
        app.reload_entries();
        assert_eq!(app.tab().entries.len(), 500);
        run_frame(&ctx, &mut app, 1280.0, 800.0);

        app.tab_mut().filter = ".mp4".to_owned();
        app.reload_entries();
        assert_eq!(app.tab().entries.len(), 1);
        run_frame(&ctx, &mut app, 1280.0, 800.0);

        app.tab_mut().filter.clear();
        app.reload_entries();
        app.open_new_tab(sub.clone());
        assert_eq!(app.tabs.len(), 2);
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.toggle_bookmark_current();
        assert_eq!(app.bookmarks.len(), 1);
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.close_tab(1);
        assert_eq!(app.tabs.len(), 1);

        // Exercise Shortcuts Help & Recursive Search modals headlessly
        app.open_shortcuts_help();
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.floating_windows.clear();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_new_features_headless_integration() {
        let dir = make_app_test_dir("all-features");
        let sub_a = dir.join("alpha");
        let sub_b = dir.join("beta");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_a.join("photo_01.jpg"), "img1").unwrap();
        fs::write(sub_a.join("photo_02.jpg"), "img2").unwrap();
        fs::write(sub_a.join("script.rs"), "fn main() {}").unwrap();
        fs::write(sub_b.join("photo_01.jpg"), "existing").unwrap();

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut app = new_headless_app(&ctx, sub_a.clone());
        assert!(app.current_disk_space.is_some());

        // 1. Split View (F3) & switching panes + recent folders
        app.toggle_split_view();
        assert!(app.split_view);
        assert!(app.right_tab.is_some());
        app.set_active_pane(ActivePane::Right);
        app.navigate_to(sub_b.clone(), true);
        assert_eq!(app.tab().current_dir, sub_b);
        assert!(app.recent_folders.contains(&sub_b));
        run_frame(&ctx, &mut app, 1360.0, 820.0);

        // Switch back to Left pane and test Sort by Type + List/Grid/Compact rendering in Split View
        app.set_active_pane(ActivePane::Left);
        app.view_mode = ViewMode::List;
        app.toggle_sort(SortColumn::Type);
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.view_mode = ViewMode::Grid;
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.view_mode = ViewMode::Compact;
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        assert_eq!(ViewMode::from_key(ViewMode::Compact.key()), ViewMode::Compact);
        assert!(app.tab().last_grid_cols >= 1);

        // 2. Bulk Rename floating window with 2 selected items
        app.tab_mut().selected.insert(sub_a.join("photo_01.jpg"));
        app.tab_mut().selected.insert(sub_a.join("photo_02.jpg"));
        app.start_rename_selected();
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::BulkRename { .. })));
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.floating_windows.clear();

        // 3. Create Symlink modal + Select by Pattern modal + Properties floating window
        let entry = app.tab().entries[0].clone();
        app.open_properties_for(entry.clone());
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::Properties { .. })));
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.floating_windows.clear();

        app.modal = Some(Modal::CreateSymlink {
            target: entry.path.clone(),
            link_name: "my_link".to_owned(),
        });
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.modal = None;

        app.modal = Some(Modal::SelectPattern {
            pattern: "*.rs".to_owned(),
        });
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.modal = None;

        // 4. Trash Browser view rendering headlessly
        app.open_trash_view();
        assert!(app.tab().in_trash);
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.navigate_to(sub_a.clone(), false);
        assert!(!app.tab().in_trash);

        // 4b. Cyclic Bulk Rename + Undo (Ctrl+Z) preserves file contents without data loss
        let c1 = sub_a.join("001.txt");
        let c2 = sub_a.join("002.txt");
        fs::write(&c1, "payload-one").unwrap();
        fs::write(&c2, "payload-two").unwrap();
        app.reload_entries();
        let shift_cfg = BulkRenameConfig {
            numbering: NumberingMode::ReplaceStem,
            num_start: 2,
            num_step: 1,
            num_pad: 3,
            ..Default::default()
        };
        let plan = bulk_rename::compute_plan(&[c1.clone(), c2.clone()], &shift_cfg);
        let pairs = bulk_rename::execute_plan(&plan).unwrap();
        app.undo_stack.push(UndoAction::BulkRename { pairs });
        assert_eq!(fs::read_to_string(sub_a.join("002.txt")).unwrap(), "payload-one");
        assert_eq!(fs::read_to_string(sub_a.join("003.txt")).unwrap(), "payload-two");
        app.undo_last();
        assert_eq!(fs::read_to_string(&c1).unwrap(), "payload-one");
        assert_eq!(fs::read_to_string(&c2).unwrap(), "payload-two");
        assert!(!sub_a.join("003.txt").exists());

        // 5. Async Transfer + Conflict Dialog rendering headlessly
        app.transfer_paths(&[sub_a.join("photo_01.jpg")], &sub_b, true);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_conflict = false;
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1360.0, 820.0);
            if let Some(xfer) = &mut app.active_transfer
                && xfer.pending_conflict.is_some()
            {
                saw_conflict = true;
                xfer.resolve_conflict(ConflictAction::AutoRename, false);
            }
            if app.active_transfer.is_none() {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(saw_conflict, "expected conflict dialog during split-pane transfer");
        assert!(sub_b.join("photo_01 (copy).jpg").exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compact_grid_metrics_never_overflows_across_narrow_and_wide_panes() {
        for width in [30.0_f32, 80.0, 120.0, 140.0, 194.0, 195.0, 397.0, 398.0, 640.0, 1200.0, 2400.0] {
            let (cols, col_w) = compact_grid_metrics(width);
            assert!(cols >= 1, "width={width}");
            assert!(col_w >= 1.0, "width={width}");
            let total = cols as f32 * col_w + cols.saturating_sub(1) as f32 * COMPACT_SPACING_X;
            assert!(
                total <= width + 0.01,
                "compact layout overflowed: width={width}, cols={cols}, col_w={col_w}, total={total}"
            );
            if width < COMPACT_MIN_COL_W {
                assert_eq!(cols, 1, "narrow pane should use 1 column at width={width}");
                assert!((col_w - width).abs() < 0.01, "single column should match width={width}");
            }
        }
    }

    #[test]
    fn headless_compact_view_shortcut_navigation_and_prefs_roundtrip() {
        let dir = make_app_test_dir("compact_view");
        for i in 0..12 {
            fs::write(dir.join(format!("item_{i:02}.txt")), "x").unwrap();
        }
        fs::write(
            dir.join("日本語のとても長いファイル名テスト_2026.txt"),
            "cjk",
        )
        .unwrap();
        fs::write(
            dir.join("🚀_extremely_long_launch_notes_filename_for_truncation_test.md"),
            "emoji",
        )
        .unwrap();
        let prefs_file = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        theme::install_fonts(&ctx);
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.show_preview = false;
        app.show_sidebar = false;

        // Ctrl+Alt+3 must NOT switch view mode
        let ctrl_alt_mod = egui::Modifiers {
            ctrl: true,
            command: true,
            alt: true,
            ..Default::default()
        };
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 720.0),
                )),
                events: vec![
                    egui::Event::ModifiersChanged(ctrl_alt_mod),
                    egui::Event::Key {
                        key: egui::Key::Num3,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: ctrl_alt_mod,
                    },
                ],
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out.textures_delta.clear();
        assert_ne!(app.view_mode, ViewMode::Compact);

        // Trigger Ctrl+3 shortcut to switch into Compact View and persist prefs
        let ctrl_mod = egui::Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ctrl3_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 720.0),
            )),
            events: vec![
                egui::Event::ModifiersChanged(ctrl_mod),
                egui::Event::Key {
                    key: egui::Key::Num3,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: ctrl_mod,
                },
            ],
            ..Default::default()
        };
        let mut output = ctx.run_ui(ctrl3_input, |ui| {
            app.render_app_ui(ui);
        });
        output.textures_delta.clear();
        assert_eq!(app.view_mode, ViewMode::Compact);
        assert!(
            app.tab().last_grid_cols >= 2,
            "expected multi-column compact layout at 1200px"
        );

        // Verify persisted prefs roundtrip
        let loaded = FmPrefs::load_from(&prefs_file);
        assert_eq!(loaded.view_mode, "compact");
        assert!(!loaded.grid_mode);

        // Verify arrow navigation & Shift+Arrow range selection in Compact View
        app.select_row(0, egui::Modifiers::NONE);
        let cols = app.tab().last_grid_cols;
        let send_key =
            |ctx: &egui::Context, app: &mut RustFmApp, key: egui::Key, mods: egui::Modifiers| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1200.0, 720.0),
                    )),
                    events: vec![
                        egui::Event::ModifiersChanged(mods),
                        egui::Event::Key {
                            key,
                            physical_key: None,
                            pressed: true,
                            repeat: false,
                            modifiers: mods,
                        },
                    ],
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    app.render_app_ui(ui);
                });
                out.textures_delta.clear();
            };
        send_key(&ctx, &mut app, egui::Key::ArrowRight, egui::Modifiers::NONE);
        assert_eq!(app.tab().last_selected_idx, Some(1));
        send_key(&ctx, &mut app, egui::Key::ArrowDown, egui::Modifiers::NONE);
        assert_eq!(
            app.tab().last_selected_idx,
            Some((1 + cols).min(app.tab().entries.len() - 1))
        );
        send_key(
            &ctx,
            &mut app,
            egui::Key::ArrowRight,
            egui::Modifiers::SHIFT,
        );
        assert!(
            app.tab().selected.len() >= 2,
            "Shift+ArrowRight should extend selection in Compact View"
        );

        // Narrow viewport (< 195px) with CJK/emoji/long filenames must render cleanly with 1 column
        run_frame(&ctx, &mut app, 150.0, 500.0);
        assert_eq!(app.tab().last_grid_cols, 1);

        // Split view in Compact View tracks per-pane column counts independently
        app.toggle_split_view();
        run_frame(&ctx, &mut app, 900.0, 600.0);
        assert!(app.pane_tab(ActivePane::Left).last_grid_cols >= 1);
        assert!(app.pane_tab(ActivePane::Right).last_grid_cols >= 1);
        app.toggle_split_view();

        // Empty directory in Compact View must not panic
        let empty_dir = dir.join("empty_sub");
        fs::create_dir_all(&empty_dir).unwrap();
        app.navigate_to(empty_dir, false);
        run_frame(&ctx, &mut app, 1200.0, 720.0);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Walks rendered `epaint::Shape` trees to locate the bounding center of any
    /// painted text matching `target_text` so headless tests can send real pointer
    /// clicks to actual rendered buttons.
    fn find_text_center_in_shapes(
        shapes: &[egui::epaint::ClippedShape],
        target_text: &str,
    ) -> Option<egui::Pos2> {
        fn walk(shape: &egui::epaint::Shape, target: &str) -> Option<egui::Pos2> {
            match shape {
                egui::epaint::Shape::Text(ts) => {
                    if ts.galley.text() == target {
                        Some(ts.visual_bounding_rect().center())
                    } else {
                        None
                    }
                }
                egui::epaint::Shape::Vec(children) => {
                    children.iter().find_map(|c| walk(c, target))
                }
                _ => None,
            }
        }
        shapes
            .iter()
            .find_map(|cs| walk(&cs.shape, target_text))
    }

    fn click_pos(ctx: &egui::Context, app: &mut RustFmApp, pos: egui::Pos2, w: f32, h: f32) {
        for pressed in [true, false] {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(w, h),
                )),
                events: vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: egui::Modifiers::NONE,
                    },
                ],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            out.textures_delta.clear();
        }
        run_frame(ctx, app, w, h);
    }

    fn click_button_by_label(
        ctx: &egui::Context,
        app: &mut RustFmApp,
        label: &str,
        w: f32,
        h: f32,
    ) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
        let pos = find_text_center_in_shapes(&out.shapes, label)
            .unwrap_or_else(|| panic!("Button/label `{label}` not found in rendered UI"));
        out.textures_delta.clear();
        click_pos(ctx, app, pos, w, h);
    }

    #[test]
    fn verify_all_buttons_and_interfaces_interactive() {
        let dir = make_app_test_dir("verify-buttons");
        let sub = dir.join("sub_folder");
        fs::create_dir_all(&sub).unwrap();
        let sample_file = dir.join("sample.txt");
        fs::write(&sample_file, "hello verification\n").unwrap();
        fs::write(dir.join(".secret_dotfile"), "hidden").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);
        run_frame(&ctx, &mut app, w, h);

        // 1. Tab bar `+` button opens a new tab; `Ctrl+W` closes it
        assert_eq!(app.tabs.len(), 1);
        click_button_by_label(&ctx, &mut app, "+", w, h);
        assert_eq!(app.tabs.len(), 2, "`+` tab button must open a new tab");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::W,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.tabs.len(), 1, "`Ctrl+W` must close the tab");

        // 2. `+ Folder` toolbar button opens NewFolder modal; `Cancel` closes it
        click_button_by_label(&ctx, &mut app, "+ Folder", w, h);
        assert!(matches!(app.modal, Some(Modal::NewFolder { .. })));
        click_button_by_label(&ctx, &mut app, "Cancel", w, h);
        assert!(app.modal.is_none());

        // 3. `+ File` toolbar button opens NewFile modal; `Cancel` closes it
        click_button_by_label(&ctx, &mut app, "+ File", w, h);
        assert!(matches!(app.modal, Some(Modal::NewFile { .. })));
        click_button_by_label(&ctx, &mut app, "Cancel", w, h);
        assert!(app.modal.is_none());

        // 4. `Hidden` toggle button shows/hides dotfiles
        assert!(!app.show_hidden);
        let visible_count = app.tab().entries.len();
        click_button_by_label(&ctx, &mut app, "Hidden", w, h);
        assert!(app.show_hidden);
        assert_eq!(app.tab().entries.len(), visible_count + 1);
        click_button_by_label(&ctx, &mut app, "Hidden", w, h);
        assert!(!app.show_hidden);

        // 5. `Preview` toggle button hides/shows preview pane
        assert!(app.show_preview);
        click_button_by_label(&ctx, &mut app, "Preview", w, h);
        assert!(!app.show_preview);
        click_button_by_label(&ctx, &mut app, "Preview", w, h);
        assert!(app.show_preview);

        // 6. Theme button cycles through all 4 themes
        assert_eq!(app.theme, ThemeId::Obsidian);
        click_button_by_label(&ctx, &mut app, "Obsidian", w, h);
        assert_eq!(app.theme, ThemeId::Midnight);
        click_button_by_label(&ctx, &mut app, "Midnight", w, h);
        assert_eq!(app.theme, ThemeId::Forest);
        click_button_by_label(&ctx, &mut app, "Emerald", w, h);
        assert_eq!(app.theme, ThemeId::Daylight);
        click_button_by_label(&ctx, &mut app, "Daylight", w, h);
        assert_eq!(app.theme, ThemeId::Obsidian);

        // 7. Bookmark `☆` -> `★` toggle button
        assert!(app.bookmarks.is_empty());
        click_button_by_label(&ctx, &mut app, "☆", w, h);
        assert_eq!(app.bookmarks.len(), 1);
        click_button_by_label(&ctx, &mut app, "★", w, h);
        assert!(app.bookmarks.is_empty());

        // 8. Breadcrumb `✎` edit path button
        assert!(!app.tab().editing_path);
        click_button_by_label(&ctx, &mut app, "✎", w, h);
        assert!(app.tab().editing_path);
        app.tab_mut().editing_path = false;
        run_frame(&ctx, &mut app, w, h);

        // 9. Trash view navigation + `go_back()` + `Exit Trash` button
        app.open_trash_view();
        assert!(app.tab().in_trash);
        run_frame(&ctx, &mut app, w, h);
        app.go_back();
        assert!(!app.tab().in_trash, "Back button in Trash must exit Trash cleanly");
        assert_eq!(app.tab().current_dir, dir);

        app.open_trash_view();
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Exit Trash", w, h);
        assert!(!app.tab().in_trash, "`Exit Trash` button must exit Trash");

        // 10. Properties floating window (`Alt+Enter`) + `Calculate SHA-256` + `Close` button
        let entry = app
            .tab()
            .entries
            .iter()
            .find(|e| e.path == sample_file)
            .cloned()
            .unwrap();
        app.open_properties_for(entry);
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Calculate SHA-256", w, h);
        let sha_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < sha_deadline {
            run_frame(&ctx, &mut app, w, h);
            if app.floating_windows.iter().any(|w| {
                matches!(
                    w.kind,
                    FloatingKind::Properties {
                        sha256: Sha256State::Ready(_),
                        ..
                    }
                )
            }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(
            app.floating_windows.iter().any(|w| {
                matches!(
                    w.kind,
                    FloatingKind::Properties {
                        sha256: Sha256State::Ready(_),
                        ..
                    }
                )
            }),
            "`Calculate SHA-256` button must compute hash asynchronously"
        );
        click_button_by_label(&ctx, &mut app, "Close", w, h);
        assert!(app.floating_windows.is_empty());

        // 11. Shortcuts Help floating window + `Close` button
        app.open_shortcuts_help();
        run_frame(&ctx, &mut app, w, h);
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Close", w, h);
        assert!(app.floating_windows.is_empty());

        // 12. Split View header `Copy ⇄` & `Move ⇄` buttons render and click cleanly
        app.toggle_split_view();
        app.tab_mut().selected.insert(sample_file.clone());
        run_frame(&ctx, &mut app, w, h);
        assert!(app.split_view);
        app.toggle_split_view();

        let _ = fs::remove_dir_all(&dir);
    }

    fn send_key_frame(
        ctx: &egui::Context,
        app: &mut RustFmApp,
        key: egui::Key,
        modifiers: egui::Modifiers,
        w: f32,
        h: f32,
    ) {
        let raw_input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(w, h),
            )),
            events: vec![
                egui::Event::ModifiersChanged(modifiers),
                egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                },
            ],
            ..Default::default()
        };
        let mut output = ctx.run_ui(raw_input, |ui| {
            app.render_app_ui(ui);
        });
        output.textures_delta.clear();
    }

    #[test]
    fn quick_look_space_step_and_dismiss_headless() {
        let dir = make_app_test_dir("quick-look");
        let txt = dir.join("01_readme.txt");
        let img = dir.join("02_photo.png");
        fs::write(&txt, "Quick Look content line 1\nLine 2").unwrap();
        let rgba = image::RgbaImage::from_pixel(16, 12, image::Rgba([64, 128, 255, 255]));
        rgba.save_with_format(&img, image::ImageFormat::Png).unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.set_view_mode(ViewMode::List);
        app.show_preview = false; // Quick Look must still load previews when side pane is hidden
        run_frame(&ctx, &mut app, 1100.0, 720.0);

        app.select_row(0, egui::Modifiers::NONE);
        send_key_frame(&ctx, &mut app, egui::Key::Space, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(app.is_quick_look_open(), "Space must open Quick Look");

        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1100.0, 720.0);
            if matches!(app.preview_data, PreviewData::Text { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(matches!(app.preview_data, PreviewData::Text { .. }));

        // Step right to PNG image
        send_key_frame(&ctx, &mut app, egui::Key::ArrowRight, egui::Modifiers::NONE, 1100.0, 720.0);
        assert_eq!(app.tab().last_selected_idx, Some(1));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1100.0, 720.0);
            if matches!(app.preview_data, PreviewData::Image { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(matches!(app.preview_data, PreviewData::Image { .. }));

        // Step left back to text
        send_key_frame(&ctx, &mut app, egui::Key::ArrowLeft, egui::Modifiers::NONE, 1100.0, 720.0);
        assert_eq!(app.tab().last_selected_idx, Some(0));

        // Dismiss with Escape
        send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(!app.is_quick_look_open(), "Esc must dismiss Quick Look");

        // Reopen and dismiss with Space
        send_key_frame(&ctx, &mut app, egui::Key::Space, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(app.is_quick_look_open());
        send_key_frame(&ctx, &mut app, egui::Key::Space, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(!app.is_quick_look_open(), "Space must dismiss Quick Look");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_rename_stem_selection_commit_cancel_and_undo_across_all_views() {
        assert_eq!(stem_char_len("report.pdf", false), 6);
        assert_eq!(stem_char_len("backup.tar.gz", false), 6);
        assert_eq!(stem_char_len(".bashrc", false), 7);
        assert_eq!(stem_char_len("project.v2", true), 10);

        let dir = make_app_test_dir("inline-rename");
        let file = dir.join("notes.txt");
        fs::write(&file, "hello").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());

        // Exercise inline rename rendering across all 3 view modes + Esc cancel
        for vm in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            app.set_view_mode(vm);
            app.select_row(0, egui::Modifiers::NONE);
            app.start_rename_selected();
            assert!(app.inline_rename.is_some());
            run_frame(&ctx, &mut app, 1100.0, 720.0);
            send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1100.0, 720.0);
            assert!(app.inline_rename.is_none());
            assert!(file.exists(), "Esc cancel must leave original file untouched");
        }

        // Commit inline rename with Enter + Undo with Ctrl+Z
        app.set_view_mode(ViewMode::List);
        app.select_row(0, egui::Modifiers::NONE);
        app.start_rename_selected();
        run_frame(&ctx, &mut app, 1100.0, 720.0);
        if let Some(ref mut r) = app.inline_rename {
            r.text = "renamed_notes.txt".to_owned();
        }
        send_key_frame(&ctx, &mut app, egui::Key::Enter, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(app.inline_rename.is_none());
        let renamed = dir.join("renamed_notes.txt");
        assert!(renamed.exists() && !file.exists(), "Enter must commit inline rename");

        // Undo restores original filename
        app.undo_last();
        assert!(file.exists() && !renamed.exists(), "Undo must revert inline rename");

        // Refuses to overwrite an existing file or rename to "." / ".."
        let existing = dir.join("existing.txt");
        fs::write(&existing, "precious data").unwrap();
        app.reload_entries();
        let file_idx = app.tab().entries.iter().position(|e| e.path == file).unwrap();
        app.select_row(file_idx, egui::Modifiers::NONE);
        app.start_rename_selected();
        if let Some(ref mut r) = app.inline_rename {
            r.text = "existing.txt".to_owned();
        }
        app.commit_inline_rename();
        assert!(file.exists(), "Original file must remain when target exists");
        assert_eq!(
            fs::read_to_string(&existing).unwrap(),
            "precious data",
            "Existing target file must never be overwritten by inline rename"
        );
        assert!(app.status_msg.contains("already exists"));

        for bad in [".", "..", "a/b"] {
            app.select_row(file_idx, egui::Modifiers::NONE);
            app.start_rename_selected();
            if let Some(ref mut r) = app.inline_rename {
                r.text = bad.to_owned();
            }
            app.commit_inline_rename();
            assert!(file.exists(), "Bad rename '{bad}' must be rejected");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn per_folder_view_memory_and_resizable_columns_roundtrip() {
        let dir = make_app_test_dir("folder-views");
        let pics = dir.join("Pictures");
        let docs = dir.join("Documents");
        fs::create_dir_all(&pics).unwrap();
        fs::create_dir_all(&docs).unwrap();
        let fv_path = dir.join("folder_views.ini");
        let prefs_path = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.folder_views_path = Some(fv_path.clone());
        app.prefs_path = Some(prefs_path.clone());

        app.navigate_to(pics.clone(), true);
        app.set_view_mode(ViewMode::Grid);
        app.navigate_to(docs.clone(), true);
        app.set_view_mode(ViewMode::List);

        // Navigating back to Pictures must automatically recall Grid View
        app.navigate_to(pics.clone(), true);
        assert_eq!(app.view_mode, ViewMode::Grid);
        // Navigating back to Documents must automatically recall List View
        app.navigate_to(docs.clone(), true);
        assert_eq!(app.view_mode, ViewMode::List);

        // Column widths persist in prefs.ini
        app.size_col_w = 115.0;
        app.mod_col_w = 160.0;
        app.perms_col_w = 104.0;
        app.save_prefs();
        run_frame(&ctx, &mut app, 1100.0, 720.0);

        let loaded_prefs = FmPrefs::load_from(&prefs_path);
        assert_eq!(loaded_prefs.size_col_w, 115.0);
        assert_eq!(loaded_prefs.mod_col_w, 160.0);
        assert_eq!(loaded_prefs.perms_col_w, 104.0);

        let loaded_fv = fs_ops::load_folder_views(&fv_path);
        assert_eq!(loaded_fv.get(&fs::canonicalize(&pics).unwrap()).map(String::as_str), Some("grid"));
        assert_eq!(loaded_fv.get(&fs::canonicalize(&docs).unwrap()).map(String::as_str), Some("list"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn command_palette_and_disk_usage_mode_headless() {
        assert!(fuzzy_score("Toggle Disk Usage", "du").is_some());
        assert!(fuzzy_score("Toggle Disk Usage", "disk").unwrap() > fuzzy_score("Toggle Disk Usage", "tdu").unwrap());
        assert!(fuzzy_score("List View", "zzzz").is_none());

        let dir = make_app_test_dir("palette-du");
        let sub = dir.join("heavy_folder");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("payload.bin"), vec![42u8; 4096]).unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.set_view_mode(ViewMode::List);
        run_frame(&ctx, &mut app, 1100.0, 720.0);

        // Open Command Palette via Ctrl+Shift+P
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::P,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            1100.0,
            720.0,
        );
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::CommandPalette { .. })));

        for w in &mut app.floating_windows {
            if let FloatingKind::CommandPalette { ref mut query, .. } = w.kind {
                *query = "Disk Usage".to_owned();
            }
        }
        run_frame(&ctx, &mut app, 1100.0, 720.0);
        send_key_frame(&ctx, &mut app, egui::Key::Enter, egui::Modifiers::NONE, 1100.0, 720.0);
        assert!(app.floating_windows.is_empty());
        assert!(app.disk_usage_mode, "Command Palette must toggle Disk Usage mode");

        let canon_sub = fs::canonicalize(&sub).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1100.0, 720.0);
            if app.folder_sizes.get(&canon_sub).copied() == Some(4096) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(app.folder_sizes.get(&canon_sub).copied(), Some(4096));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_phase_b_modals_and_backends_headless_interactive() {
        let dir = make_app_test_dir("phase-b");
        let txt = dir.join("hello.txt");
        fs::write(&txt, "line one\nunique_content_needle_42\nline three\n").unwrap();
        let sub = dir.join("nested");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("deep.rs"), "fn demo() { /* unique_content_needle_42 */ }\n").unwrap();

        // Initialize a real Git repo so GitWorker returns branch + file states
        let git_ok = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .stdin(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.set_view_mode(ViewMode::List);
        let actions_file = dir.join("actions.ini");
        app.custom_actions_path = Some(actions_file.clone());

        // Wait briefly for Git status if git is available
        if git_ok {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                run_frame(&ctx, &mut app, 1200.0, 780.0);
                if app.git_status.is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let gs = app.git_status.as_ref().expect("GitWorker must detect git repo");
            assert!(!gs.branch.is_empty());
            assert!(!gs.states.is_empty());
        } else {
            run_frame(&ctx, &mut app, 1200.0, 780.0);
        }

        // 1. Open With floating window
        let txt_entry = app.tab().entries.iter().find(|e| e.name == "hello.txt").cloned().unwrap();
        app.open_entry_with(&txt_entry);
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::OpenWith { .. })));
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Cancel", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 2. Choose Default App floating window
        app.open_choose_default_app(&txt_entry);
        assert!(app.floating_windows.iter().any(|w| matches!(
            w.kind,
            FloatingKind::OpenWith {
                set_as_default: true,
                default_mode: true,
                ..
            }
        )));
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Cancel", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 3. Custom Actions floating window + persistence
        app.open_custom_actions_modal();
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::CustomActions { .. })));
        for w in &mut app.floating_windows {
            if let FloatingKind::CustomActions { ref mut name, ref mut command, ref mut pattern, .. } = w.kind {
                *name = "Echo File".to_owned();
                *command = "echo %f".to_owned();
                *pattern = "*.txt".to_owned();
            }
        }
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Add Action", 1200.0, 780.0);
        assert!(app.custom_actions.iter().any(|a| a.name == "Echo File"));
        let loaded_actions = custom_actions::load_actions_from(&actions_file);
        assert!(loaded_actions.iter().any(|a| a.name == "Echo File"));
        click_button_by_label(&ctx, &mut app, "Close", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 4. Multi-Format Compress + Archive Peek floating windows
        app.open_compress_modal(vec![txt.clone()]);
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::Compress { .. })));
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Compress", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());
        let zip_path = dir.join("hello.txt.zip");
        assert!(zip_path.exists(), "Compress window must create .zip archive");

        app.open_archive_peek(zip_path);
        assert!(app.floating_windows.iter().any(|w| matches!(
            w.kind,
            FloatingKind::ArchivePeek { ref entries, error: None, .. } if !entries.is_empty()
        )));
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Close", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 5. Async Content Search mode inside RecursiveSearch floating window
        app.open_floating(FloatingKind::RecursiveSearch {
            query: "unique_content_needle_42".to_owned(),
            mode: SearchMode::Content,
            results: Vec::new(),
            content_results: Vec::new(),
            searched: false,
            loading: false,
            search_gen: 0,
            focus_next: false,
        });
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Search", 1200.0, 780.0);
        let search_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < search_deadline {
            run_frame(&ctx, &mut app, 1200.0, 780.0);
            if app.floating_windows.iter().any(|w| matches!(
                w.kind,
                FloatingKind::RecursiveSearch { ref content_results, searched: true, loading: false, .. } if content_results.len() >= 2
            )) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(app.floating_windows.iter().any(|w| matches!(
            w.kind,
            FloatingKind::RecursiveSearch { ref content_results, searched: true, loading: false, .. } if content_results.len() >= 2
        )));
        click_button_by_label(&ctx, &mut app, "Close", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 6. Connect to Server floating window
        app.open_connect_server_modal();
        assert!(app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::ConnectServer { .. })));
        for w in &mut app.floating_windows {
            if let FloatingKind::ConnectServer { ref mut uri, .. } = w.kind {
                *uri = "http://invalid-scheme".to_owned();
            }
        }
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Connect", 1200.0, 780.0);
        assert!(
            app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::ConnectServer { error: Some(_), .. })),
            "Invalid URI must stay open with validation error"
        );
        click_button_by_label(&ctx, &mut app, "Cancel", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sidebar_collapse_persistence_and_no_standalone_default_apps() {
        let dir = make_app_test_dir("sidebar-persist");
        let sub = dir.join("sub_folder");
        fs::create_dir(&sub).unwrap();
        let prefs_file = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.record_recent_folder(&sub);
        app.save_prefs();

        // Render and verify standalone "Default Apps" is NOT in toolbar/sidebar
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 780.0),
            )),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
        assert!(
            find_text_center_in_shapes(&out.shapes, "Default Apps").is_none(),
            "Standalone 'Default Apps' button must not appear in toolbar or sidebar"
        );
        out.textures_delta.clear();

        // Click "▾ RECENT" to collapse RECENT section
        assert!(app.prefs.show_recent_sidebar);
        click_button_by_label(&ctx, &mut app, "▾ RECENT", 1200.0, 780.0);
        assert!(!app.prefs.show_recent_sidebar, "Clicking RECENT header must collapse it");

        // Click "▾ NETWORK" to collapse NETWORK section
        assert!(app.prefs.show_network_sidebar);
        click_button_by_label(&ctx, &mut app, "▾ NETWORK", 1200.0, 780.0);
        assert!(!app.prefs.show_network_sidebar, "Clicking NETWORK header must collapse it");

        // Reload prefs.ini from disk and verify collapsed states persisted!
        let reloaded = FmPrefs::load_from(&prefs_file);
        assert!(!reloaded.show_recent_sidebar, "RECENT collapse must persist to prefs.ini");
        assert!(!reloaded.show_network_sidebar, "NETWORK collapse must persist to prefs.ini");
        assert!(reloaded.show_places_sidebar);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn settings_dialog_all_six_tabs_live_behavior_and_full_prefs_roundtrip() {
        let dir = make_app_test_dir("settings-dialog");
        let file_a = dir.join("a_file.txt");
        let file_b = dir.join("B_file.txt");
        let sub_z = dir.join("z_folder");
        fs::write(&file_a, "x".repeat(1500)).unwrap();
        fs::write(&file_b, "hello").unwrap();
        fs::create_dir(&sub_z).unwrap();
        let prefs_file = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.set_view_mode(ViewMode::List);
        run_frame(&ctx, &mut app, 1200.0, 780.0);

        // 1. Open Settings via Ctrl+,
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Comma,
            egui::Modifiers { ctrl: true, ..Default::default() },
            1200.0,
            780.0,
        );
        assert!(app.floating_windows.iter().any(|w| matches!(
            w.kind,
            FloatingKind::Settings { tab: SettingsTab::Appearance }
        )));
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);

        // 2. Click through all 6 tabs cleanly
        for (lbl, expected) in [
            ("Behavior", SettingsTab::Behavior),
            ("Views & Sorting", SettingsTab::ViewsSorting),
            ("Thumbnails & Preview", SettingsTab::ThumbnailsPreview),
            ("Sidebar", SettingsTab::Sidebar),
            ("Advanced", SettingsTab::Advanced),
            ("Appearance", SettingsTab::Appearance),
        ] {
            click_button_by_label(&ctx, &mut app, lbl, 1200.0, 780.0);
            assert!(
                app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::Settings { tab } if tab == expected)),
                "Clicking Settings tab '{lbl}' must activate it"
            );
        }

        // 3. Verify live behavior of settings:
        // Size format (Binary vs Decimal)
        app.prefs.size_format = "binary".to_owned();
        assert_eq!(app.fmt_size(1000), "1000 B");
        app.prefs.size_format = "decimal".to_owned();
        assert_eq!(app.fmt_size(1000), "1.0 KB");

        // Date format (ISO vs Relative vs Short)
        let now = Some(SystemTime::now());
        app.prefs.date_format = "relative".to_owned();
        assert_eq!(app.fmt_modified(now), "just now");
        app.prefs.date_format = "short".to_owned();
        assert!(!app.fmt_modified(now).is_empty());
        app.prefs.date_format = "iso".to_owned();
        assert!(app.fmt_modified(now).contains('-'));

        // Row density
        app.prefs.row_density = "compact".to_owned();
        assert_eq!(app.list_row_height(), 26.0);
        app.prefs.row_density = "comfortable".to_owned();
        assert_eq!(app.list_row_height(), 36.0);

        // Sorting options: dirs_first=false puts a_file.txt before z_folder
        app.prefs.dirs_first = false;
        app.prefs.case_sensitive_sort = true;
        app.reload_entries();
        assert_eq!(app.tab().entries[0].name, "B_file.txt");

        // Font scale + full prefs roundtrip
        app.prefs.font_scale = 1.25;
        app.prefs.single_click_open = true;
        app.prefs.confirm_trash = true;
        app.prefs.custom_terminal = "kitty".to_owned();
        app.prefs.max_recent_folders = 22;
        app.prefs.show_col_perms = false;
        app.prefs.thumbs_videos = false;
        theme::apply_theme_scaled(&ctx, app.theme, app.prefs.font_scale);
        app.save_prefs();

        let loaded = FmPrefs::load_from(&prefs_file);
        assert_eq!(loaded.size_format, "decimal");
        assert_eq!(loaded.row_density, "comfortable");
        assert!(!loaded.dirs_first);
        assert!(loaded.case_sensitive_sort);
        assert!((loaded.font_scale - 1.25).abs() < 0.01);
        assert!(loaded.single_click_open);
        assert!(loaded.confirm_trash);
        assert_eq!(loaded.custom_terminal, "kitty");
        assert_eq!(loaded.max_recent_folders, 22);
        assert!(!loaded.show_col_perms);
        assert!(!loaded.thumbs_videos);

        // 4. Reset to Defaults button restores defaults and saves
        click_button_by_label(&ctx, &mut app, "Reset to Defaults", 1200.0, 780.0);
        assert!(app.prefs.dirs_first);
        assert!(!app.prefs.single_click_open);
        assert_eq!(app.prefs.size_format, "binary");
        assert!((app.prefs.font_scale - 1.0).abs() < 0.01);

        // 5. Close Settings floating window
        click_button_by_label(&ctx, &mut app, "Close", 1200.0, 780.0);
        assert!(app.floating_windows.is_empty());

        // 6. Properties floating window shows MIME Type & Default App + "Change…" opens Choose Default App
        let entry = app.tab().entries.iter().find(|e| e.name == "a_file.txt").cloned().unwrap();
        app.open_properties_for(entry);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        run_frame(&ctx, &mut app, 1200.0, 780.0);
        click_button_by_label(&ctx, &mut app, "Change…", 1200.0, 780.0);
        assert!(app.floating_windows.iter().any(|w| matches!(
            w.kind,
            FloatingKind::OpenWith { default_mode: true, set_as_default: true, .. }
        )));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flagship_mdi_tabs_compact_toolbar_fonts_async_and_quick_look_headless() {
        let dir = make_app_test_dir("flagship-mdi");
        let sub_a = dir.join("alpha_dir");
        let sub_b = dir.join("beta_dir");
        fs::create_dir(&sub_a).unwrap();
        fs::create_dir(&sub_b).unwrap();
        let rs_file = dir.join("main.rs");
        fs::write(&rs_file, "fn main() {\n    let x = 42;\n    println!(\"hello\");\n}\n").unwrap();
        let txt_file = dir.join("notes.txt");
        fs::write(&txt_file, "second file for dual properties").unwrap();
        let prefs_file = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        run_frame(&ctx, &mut app, 1300.0, 820.0);

        // 1. Multi-Window MDI: open Settings + 2 Properties + Quick Look simultaneously (4 windows!)
        let e1 = app.tab().entries.iter().find(|e| e.name == "main.rs").cloned().unwrap();
        let e2 = app.tab().entries.iter().find(|e| e.name == "notes.txt").cloned().unwrap();
        app.open_settings_modal(SettingsTab::Appearance);
        app.open_properties_for(e1);
        app.open_properties_for(e2);
        let rs_idx = app.tab().entries.iter().position(|e| e.name == "main.rs").unwrap();
        app.select_row(rs_idx, egui::Modifiers::NONE);
        app.open_quick_look();
        assert_eq!(app.floating_windows.len(), 4, "Must support 4 simultaneous MDI windows");
        assert!(!app.has_blocking_modal(), "MDI floating windows must be non-blocking");

        // Render all 4 floating windows simultaneously & verify syntax-highlighted Rust preview loads
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1300.0, 820.0);
            if matches!(app.preview_data, PreviewData::Text { .. }) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        assert!(matches!(app.preview_data, PreviewData::Text { .. }));
        // Verify non-blocking selection change underneath while MDI windows stay open
        let txt_idx = app.tab().entries.iter().position(|e| e.name == "notes.txt").unwrap();
        app.select_row(txt_idx, egui::Modifiers::NONE);
        assert_eq!(app.floating_windows.len(), 4);
        // Close one window individually
        app.floating_windows.pop();
        assert_eq!(app.floating_windows.len(), 3);
        app.floating_windows.clear();

        // 2. Compact Toolbar toggle + Font Picker persistence
        app.prefs.compact_toolbar = true;
        if let Some(first_sans) = app.sans_fonts.first().cloned() {
            app.prefs.ui_font = first_sans.id;
        }
        if let Some(first_mono) = app.mono_fonts.first().cloned() {
            app.prefs.mono_font = first_mono.id;
        }
        theme::install_fonts_with_choice(&ctx, &app.prefs.ui_font, &app.prefs.mono_font);
        app.save_prefs();
        run_frame(&ctx, &mut app, 1300.0, 820.0);
        let loaded = FmPrefs::load_from(&prefs_file);
        assert!(loaded.compact_toolbar);
        assert_eq!(loaded.ui_font, app.prefs.ui_font);
        assert_eq!(loaded.mono_font, app.prefs.mono_font);

        // 3. Tab Pin / Reorder / Duplicate / Close Others / Close to Right
        app.open_new_tab(sub_a.clone());
        app.open_new_tab(sub_b.clone());
        assert_eq!(app.tabs.len(), 3);
        app.toggle_pin_tab(1);
        assert!(app.tabs[0].pinned, "Pinned tab moves to front");
        let pinned_dir = app.tabs[0].current_dir.clone();
        app.close_tab(0);
        assert_eq!(app.tabs.len(), 3, "Pinned tab must ignore close_tab");
        assert_eq!(app.tabs[0].current_dir, pinned_dir);
        app.reorder_tab(1, 2);
        app.duplicate_tab(1);
        assert_eq!(app.tabs.len(), 4);
        app.close_tabs_to_right(1);
        assert_eq!(app.tabs.len(), 2);
        app.close_other_tabs(1);
        assert_eq!(app.tabs.len(), 2, "close_other_tabs must preserve pinned tab 0");

        // 4. Async DirLoaderWorker navigation + Breadcrumb sibling subdirs
        let siblings = dir_loader::list_sibling_subdirs(&dir, false, 80);
        assert_eq!(siblings.len(), 2);
        assert_eq!(siblings[0].0, "alpha_dir");
        assert_eq!(siblings[1].0, "beta_dir");

        app.navigate_to(sub_a.clone(), true);
        let dir_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while std::time::Instant::now() < dir_deadline {
            run_frame(&ctx, &mut app, 1300.0, 820.0);
            if !app.tab().loading {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.tab().loading);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn drive_cards_render_all_states_in_dark_and_light_themes() {
        let dir = make_app_test_dir("drive-cards-render");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.show_sidebar = true;
        app.prefs.show_drives_sidebar = true;
        app.prefs.show_drive_bars = true;

        app.drives = vec![
            DriveEntry {
                object_path: None,
                drive_object_path: None,
                label: "Root (/)".to_owned(),
                device: "/dev/nvme0n1p2".to_owned(),
                fs_type: "ext4".to_owned(),
                size: 512 * 1024 * 1024 * 1024,
                mount_point: Some(PathBuf::from("/")),
                disk_space: Some(DiskSpace {
                    total_bytes: 512 * 1024 * 1024 * 1024,
                    available_bytes: 200 * 1024 * 1024 * 1024,
                }),
                removable: false,
                can_power_off: false,
                read_only: false,
                is_root: true,
            },
            DriveEntry {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sda1".to_owned()),
                drive_object_path: Some("/org/freedesktop/UDisks2/drives/USB_Stick".to_owned()),
                label: "Ventoy".to_owned(),
                device: "/dev/sda1".to_owned(),
                fs_type: "exfat".to_owned(),
                size: 64 * 1024 * 1024 * 1024,
                mount_point: Some(dir.clone()),
                disk_space: Some(DiskSpace {
                    total_bytes: 64 * 1024 * 1024 * 1024,
                    available_bytes: 10 * 1024 * 1024 * 1024,
                }),
                removable: true,
                can_power_off: true,
                read_only: false,
                is_root: false,
            },
            DriveEntry {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdb1".to_owned()),
                drive_object_path: Some("/org/freedesktop/UDisks2/drives/Backup_HDD".to_owned()),
                label: "Backup".to_owned(),
                device: "/dev/sdb1".to_owned(),
                fs_type: "exfat".to_owned(),
                size: 128 * 1024 * 1024 * 1024,
                mount_point: None,
                disk_space: None,
                removable: true,
                can_power_off: true,
                read_only: false,
                is_root: false,
            },
            DriveEntry {
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sdc1".to_owned()),
                drive_object_path: Some("/org/freedesktop/UDisks2/drives/Busy_USB".to_owned()),
                label: "MountingUSB".to_owned(),
                device: "/dev/sdc1".to_owned(),
                fs_type: "vfat".to_owned(),
                size: 16 * 1024 * 1024 * 1024,
                mount_point: None,
                disk_space: None,
                removable: true,
                can_power_off: true,
                read_only: true,
                is_root: false,
            },
        ];
        app.busy_drive_objs
            .insert("/org/freedesktop/UDisks2/block_devices/sdc1".to_owned());

        for theme_id in [ThemeId::Midnight, ThemeId::Daylight] {
            app.set_theme(&ctx, theme_id);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "Mount").is_some(),
                "Unmounted drive card must render Mount pill in {:?}",
                theme_id
            );
            out.textures_delta.clear();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn evacuate_mount_point_navigates_all_tabs_and_split_pane_out() {
        let mount_root = make_app_test_dir("evacuate-mp");
        let sub_a = mount_root.join("folder_a");
        let sub_b = mount_root.join("folder_b");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        let sample = sub_a.join("file.txt");
        fs::write(&sample, "mounted file").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, mount_root.clone());
        app.open_new_tab(sub_a.clone());
        app.toggle_split_view();
        if let Some(rtab) = &mut app.right_tab {
            rtab.current_dir = sub_b.clone();
            rtab.path_input = sub_b.display().to_string();
        }
        app.preview_path = Some(sample.clone());

        assert!(app.tabs.iter().all(|t| t.current_dir.starts_with(&mount_root)));
        assert!(
            app.right_tab
                .as_ref()
                .is_some_and(|t| t.current_dir.starts_with(&mount_root))
        );

        app.evacuate_mount_point(&mount_root);

        for tab in &app.tabs {
            assert!(
                !tab.current_dir.starts_with(&mount_root),
                "Left tab must leave mount point before unmount: {:?}",
                tab.current_dir
            );
        }
        if let Some(rtab) = &app.right_tab {
            assert!(
                !rtab.current_dir.starts_with(&mount_root),
                "Right split-pane tab must leave mount point before unmount: {:?}",
                rtab.current_dir
            );
        }
        assert!(
            app.preview_path
                .as_ref()
                .is_none_or(|p| !p.starts_with(&mount_root)),
            "Preview path must be cleared when inside unmounted drive"
        );

        let _ = fs::remove_dir_all(&mount_root);
    }
}
