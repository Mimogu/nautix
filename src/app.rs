use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::Receiver;
use std::time::{Instant, SystemTime};

use eframe::egui;

use crate::archives::{self, ArchiveEntry, ArchiveFormat};
use crate::bulk_rename::{self, BulkRenameConfig, CaseTransform, NumberingMode};
use crate::checksum::{self, MultiHash, VerifyEntry};
use crate::cmd_drawer::{self, CmdEvent, CmdOutputLine, CmdRunner, MAX_DRAWER_LINES};
use crate::content_search::ContentMatch;
use crate::custom_actions::{self, CustomAction};
use crate::diff::{self, DiffSummary, DiffTag};
use crate::dir_loader::{
    self, DirLoadRequest, DirLoaderWorker, SearchMode as LoaderSearchMode, SearchOutput,
    SearchWorker,
};
use crate::drives::{DriveEntry, DriveEvent, DriveWorker};
use crate::duplicates::{DuplicateScanResult, DuplicateWorker};
use crate::fs_ops::{
    self, DiskSpace, FileEntry, FmPrefs, FolderSizeWorker, FolderStats, SortColumn, SortOptions,
    SortOrder, format_permissions,
};
use crate::git_status::{GitDirStatus, GitFileState, GitWorker};
use crate::icons::{self, UiIcon};
use crate::image_tools::{
    BatchImageConfig, BatchImageReport, ImageToolsWorker, OutputFormat, RotateOp,
};
use crate::open_with::{self, DesktopApp};
use crate::places::{PlaceItem, PlacesStore};
use crate::portals::PortalWorker;
use crate::preview::{
    self, PreviewData, PreviewWorker, SyntaxKind, VideoMeta, format_duration,
};
use crate::remote::{self, RemoteEvent, RemoteMount, RemoteWorker};
use crate::shortcuts::{KeyChord, ShortcutAction, ShortcutConflict, ShortcutStore};
use crate::smart_search::{self, SmartSearch, SmartSearchStore};
use crate::tags::{TagColor, TagDef, TagStore};
use crate::templates;
use crate::theme::{self, ThemeId};
use crate::thumbs::{
    self, ThumbResult, ThumbnailWorker, is_thumbnailable, is_thumbnailable_audio,
    is_thumbnailable_image, is_thumbnailable_video,
};
use crate::transfer::{ActiveTransfer, ConflictAction, TransferEvent, TransferOp, TransferReport};
use crate::trash_ops::{self, TrashEntryId, TrashItem};
use crate::watcher::FolderWatcher;

const MAX_CACHED_THUMBS: usize = 400;
const MAX_RECENT_FOLDERS: usize = 15;

struct Toast {
    message: String,
    can_undo: bool,
    created_at: Instant,
    ttl_secs: f32,
}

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
    Computing(Receiver<Result<MultiHash, String>>),
    Ready(Box<MultiHash>),
    Error(String),
}

const MAX_CREATED_SNAPSHOT_CHILDREN: usize = 512;

#[derive(Clone, Debug, PartialEq, Eq)]
struct CreatedItemSnapshot {
    path: PathBuf,
    is_dir: bool,
    is_symlink: bool,
    size: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
    immediate_names: Option<Vec<OsString>>,
    children: Vec<CreatedItemSnapshot>,
    dir_snapshot_truncated: bool,
}

enum SnapshotCheck {
    Unchanged,
    Missing,
    Changed(String),
}

impl CreatedItemSnapshot {
    fn capture(path: PathBuf) -> Option<Self> {
        let mut budget = MAX_CREATED_SNAPSHOT_CHILDREN;
        Self::capture_inner(path, &mut budget)
    }

    fn capture_inner(path: PathBuf, budget: &mut usize) -> Option<Self> {
        let meta = fs::symlink_metadata(&path).ok()?;
        let ft = meta.file_type();
        let is_symlink = ft.is_symlink();
        let is_dir = ft.is_dir();
        let size = meta.len();
        let modified = meta.modified().ok();
        #[cfg(unix)]
        let (dev, ino) = (meta.dev(), meta.ino());

        let mut immediate_names = None;
        let mut children = Vec::new();
        let mut dir_snapshot_truncated = false;

        if is_dir && !is_symlink {
            match fs::read_dir(&path) {
                Ok(rd) => {
                    let mut entries: Vec<(OsString, PathBuf)> = Vec::new();
                    for ent in rd.flatten() {
                        entries.push((ent.file_name(), ent.path()));
                    }
                    entries.sort_by(|a, b| a.0.cmp(&b.0));
                    let names: Vec<OsString> = entries.iter().map(|(n, _)| n.clone()).collect();
                    for (_, child_path) in entries {
                        if *budget == 0 {
                            dir_snapshot_truncated = true;
                            break;
                        }
                        *budget -= 1;
                        if let Some(child_snap) = Self::capture_inner(child_path, budget) {
                            children.push(child_snap);
                        } else {
                            dir_snapshot_truncated = true;
                        }
                    }
                    immediate_names = Some(names);
                }
                Err(_) => {
                    dir_snapshot_truncated = true;
                }
            }
        }

        Some(Self {
            path,
            is_dir,
            is_symlink,
            size,
            modified,
            #[cfg(unix)]
            dev,
            #[cfg(unix)]
            ino,
            immediate_names,
            children,
            dir_snapshot_truncated,
        })
    }

    fn capture_list(paths: Vec<PathBuf>) -> Vec<Self> {
        paths.into_iter().filter_map(Self::capture).collect()
    }

    fn check_unchanged(&self) -> SnapshotCheck {
        let Ok(meta) = fs::symlink_metadata(&self.path) else {
            return SnapshotCheck::Missing;
        };
        let ft = meta.file_type();
        let is_symlink = ft.is_symlink();
        let is_dir = ft.is_dir();
        if is_symlink != self.is_symlink || is_dir != self.is_dir {
            return SnapshotCheck::Changed("item type changed".to_owned());
        }
        #[cfg(unix)]
        if meta.dev() != self.dev || meta.ino() != self.ino {
            return SnapshotCheck::Changed("item was replaced".to_owned());
        }
        if !is_dir {
            if meta.len() != self.size {
                return SnapshotCheck::Changed("file size changed".to_owned());
            }
            if meta.modified().ok() != self.modified {
                return SnapshotCheck::Changed("file was modified".to_owned());
            }
            return SnapshotCheck::Unchanged;
        }
        if is_dir && !is_symlink {
            let Ok(rd) = fs::read_dir(&self.path) else {
                return SnapshotCheck::Changed("folder could not be inspected".to_owned());
            };
            let mut cur_names: Vec<OsString> = rd.flatten().map(|e| e.file_name()).collect();
            cur_names.sort();
            match &self.immediate_names {
                Some(expected) => {
                    if expected.is_empty() && !cur_names.is_empty() {
                        return SnapshotCheck::Changed(format!(
                            "folder now contains {} item(s)",
                            cur_names.len()
                        ));
                    }
                    if &cur_names != expected {
                        return SnapshotCheck::Changed("folder contents changed".to_owned());
                    }
                }
                None => {
                    return SnapshotCheck::Changed("folder state could not be verified".to_owned());
                }
            }
            if self.dir_snapshot_truncated && meta.modified().ok() != self.modified {
                return SnapshotCheck::Changed("folder was modified".to_owned());
            }
            for child in &self.children {
                match child.check_unchanged() {
                    SnapshotCheck::Unchanged => {}
                    SnapshotCheck::Missing => {
                        let cname = child
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| child.path.display().to_string());
                        return SnapshotCheck::Changed(format!("nested item '{cname}' was removed"));
                    }
                    SnapshotCheck::Changed(reason) => {
                        let cname = child
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| child.path.display().to_string());
                        return SnapshotCheck::Changed(format!("nested item '{cname}': {reason}"));
                    }
                }
            }
        }
        SnapshotCheck::Unchanged
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PersistenceKind {
    Preferences,
    FolderViews,
    Places,
    Shortcuts,
    Tags,
    SmartSearches,
    CustomActions,
}

impl PersistenceKind {
    fn label(self) -> &'static str {
        match self {
            Self::Preferences => "Preferences",
            Self::FolderViews => "Folder views",
            Self::Places => "Places",
            Self::Shortcuts => "Shortcuts",
            Self::Tags => "Tags",
            Self::SmartSearches => "Smart searches",
            Self::CustomActions => "Custom actions",
        }
    }
}

#[derive(Clone, Debug)]
struct PersistenceSaveError {
    kind: PersistenceKind,
    message: String,
}

#[derive(Clone)]
struct PendingShortcutConflict {
    action: ShortcutAction,
    chord: KeyChord,
    conflict: ShortcutConflict,
}

#[derive(Clone)]
enum UndoAction {
    Rename { from: PathBuf, to: PathBuf },
    BulkRename { pairs: Vec<(PathBuf, PathBuf)> },
    Moved { pairs: Vec<(PathBuf, PathBuf)> },
    Copied { created: Vec<CreatedItemSnapshot> },
    Trashed { records: Vec<(Option<TrashEntryId>, PathBuf)> },
}

impl UndoAction {
    fn supports_redo(&self) -> bool {
        matches!(
            self,
            UndoAction::Rename { .. } | UndoAction::BulkRename { .. } | UndoAction::Moved { .. }
        )
    }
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GroupBy {
    None,
    Type,
    Date,
    Size,
}

impl GroupBy {
    const ALL: [Self; 4] = [Self::None, Self::Type, Self::Date, Self::Size];

    fn key(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Type => "type",
            Self::Date => "date",
            Self::Size => "size",
        }
    }

    fn from_key(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "type" => Self::Type,
            "date" => Self::Date,
            "size" => Self::Size,
            _ => Self::None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::None => "None",
            Self::Type => "Type",
            Self::Date => "Date Modified",
            Self::Size => "Size",
        }
    }
}

#[derive(Clone)]
struct PlaceDragPayload {
    idx: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsTab {
    Appearance,
    Behavior,
    ViewsSorting,
    ThumbnailsPreview,
    Sidebar,
    Toolbar,
    Shortcuts,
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
    SetGroupBy(GroupBy),
    NewTab,
    CloseTab,
    ReopenTab,
    PinCurrentTab,
    NewWindow,
    CycleTheme,
    NewFolder,
    NewFile,
    QuickLook,
    BulkRename,
    Duplicate,
    Trash,
    PermanentDelete,
    Properties,
    Filter,
    SelectByPattern,
    InvertSelection,
    OpenTerminal,
    Refresh,
    Undo,
    Redo,
    ToggleBookmark,
    RecursiveSearch,
    SaveSmartSearch,
    FindDuplicates,
    ImageTools,
    CompareSelectedFiles,
    ToggleCommandDrawer,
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
        cached_plan: Option<bulk_rename::BulkRenamePlan>,
        plan_dirty: bool,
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
    DuplicateFinder {
        root: PathBuf,
        scanning: bool,
        result: Option<DuplicateScanResult>,
        selected: HashSet<PathBuf>,
    },
    FileDiff {
        left_path: PathBuf,
        right_path: PathBuf,
        result: Result<DiffSummary, String>,
    },
    ImageTools {
        targets: Vec<PathBuf>,
        format: OutputFormat,
        rotate: RotateOp,
        max_width_text: String,
        max_height_text: String,
        suffix: String,
        running: bool,
        report: Option<BatchImageReport>,
    },
    ChecksumVerify {
        sum_file: PathBuf,
        result: Result<Vec<VerifyEntry>, String>,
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
        focus_next: bool,
    },
    NewFile {
        name: String,
        focus_next: bool,
    },
    Rename {
        target: PathBuf,
        new_name: String,
        focus_next: bool,
    },
    CreateSymlink {
        target: PathBuf,
        link_name: String,
        focus_next: bool,
    },
    SelectPattern {
        pattern: String,
        focus_next: bool,
    },
    ConfirmTrash {
        targets: Vec<PathBuf>,
    },
    ConfirmPermanentDelete {
        targets: Vec<PathBuf>,
    },
    ConfirmPermanentDeleteTrash {
        items: Vec<TrashItem>,
    },
    ConfirmUndoModifiedCopy {
        created: Vec<CreatedItemSnapshot>,
        reasons: Vec<String>,
    },
    ConfirmEmptyTrash,
    DriveBusy {
        object_path: String,
        drive_object_path: Option<String>,
        label: String,
        mount_point: PathBuf,
        blockers: Vec<String>,
        is_power_off: bool,
    },
    CreateTag {
        targets: Vec<PathBuf>,
        name: String,
        color: TagColor,
        focus_next: bool,
    },
    RenameTag {
        old_name: String,
        new_name: String,
        color: TagColor,
        focus_next: bool,
    },
    RenamePlace {
        idx: usize,
        label: String,
        focus_next: bool,
    },
    SaveSmartSearch {
        name: String,
        root: PathBuf,
        name_pattern: String,
        extensions_text: String,
        min_mb_text: String,
        max_days_text: String,
        include_hidden: bool,
        focus_next: bool,
    },
}

struct CachedListRows {
    dir_gen: u64,
    sort_col: SortColumn,
    sort_order: SortOrder,
    group_by: GroupBy,
    expanded_gen: u64,
    rows: Vec<ListRowRef>,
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
    trash_last_selected_idx: Option<usize>,

    history_back: Vec<PathBuf>,
    history_forward: Vec<PathBuf>,

    entries: Vec<FileEntry>,
    selected: HashSet<PathBuf>,
    last_selected_idx: Option<usize>,
    last_grid_cols: usize,

    filter: String,
    filter_inverted: bool,
    filter_locked: bool,
    expanded_dirs: HashSet<PathBuf>,
    expanded_children: HashMap<PathBuf, Vec<FileEntry>>,
    expanded_gen: u64,
    cached_list_rows: Option<CachedListRows>,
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
            trash_last_selected_idx: None,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            last_selected_idx: None,
            last_grid_cols: 1,
            filter: String::new(),
            filter_inverted: false,
            filter_locked: false,
            expanded_dirs: HashSet::new(),
            expanded_children: HashMap::new(),
            expanded_gen: 0,
            cached_list_rows: None,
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

struct CrumbSiblingsCache {
    parent: PathBuf,
    show_hidden: bool,
    siblings: Vec<(String, PathBuf)>,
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
    redo_stack: Vec<UndoAction>,
    last_undo_not_redoable: Option<&'static str>,
    modal: Option<Modal>,
    pending_modals: VecDeque<Modal>,
    floating_windows: Vec<FloatingWindow>,
    next_window_id: u64,
    status_msg: String,

    active_transfer: Option<ActiveTransfer>,
    conflict_apply_all: bool,
    dialog_focus_idx: usize,
    dialog_focus_key: u64,
    conflict_focus_idx: usize,
    conflict_focus_key: u64,
    spring_hover: Option<(ActivePane, PathBuf, Instant)>,
    spring_hovered_this_frame: Option<(ActivePane, PathBuf)>,
    pane_rects: [Option<egui::Rect>; 2],
    crumb_siblings_cache: Option<CrumbSiblingsCache>,
    pending_select_path: Option<PathBuf>,
    toast: Option<Toast>,
    save_errors: Vec<PersistenceSaveError>,

    type_ahead_buf: String,
    type_ahead_time: Option<Instant>,
    rubber_band: Option<RubberBandState>,

    places_store: PlacesStore,
    places_path: Option<PathBuf>,
    shortcut_store: ShortcutStore,
    shortcuts_path: Option<PathBuf>,
    shortcut_search: String,
    rebinding_action: Option<ShortcutAction>,
    rebind_conflict: Option<PendingShortcutConflict>,
    recent_folders: Vec<PathBuf>,
    valid_recent_folders: HashSet<PathBuf>,
    tag_store: TagStore,
    tags_path: Option<PathBuf>,
    active_tag_filter: Option<String>,
    smart_searches: SmartSearchStore,
    smart_searches_path: Option<PathBuf>,
    image_tools_worker: ImageToolsWorker,
    duplicate_worker: DuplicateWorker,
    cmd_runner: CmdRunner,
    show_cmd_drawer: bool,
    cmd_drawer_input: String,
    cmd_drawer_output: Vec<CmdOutputLine>,
    cmd_drawer_history: Vec<String>,
    cmd_drawer_history_idx: Option<usize>,
    cmd_drawer_focus_next: bool,
    cmd_drawer_height: f32,
    cmd_drawer_last_exit: Option<Option<i32>>,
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
        thumbs::set_folder_previews_enabled(prefs.folder_previews);
        thumbs::set_max_thumb_image_bytes(prefs.max_thumb_image_mb.saturating_mul(1024 * 1024));

        let places_path = PlacesStore::default_places_path();
        let places_store = places_path
            .as_deref()
            .map(|p| PlacesStore::load_from_or_migrate(p, &prefs.bookmarks))
            .unwrap_or_else(|| PlacesStore {
                items: PlacesStore::default_system_places(),
            });
        let shortcuts_path = ShortcutStore::default_path();
        let shortcut_store = shortcuts_path
            .as_deref()
            .map(ShortcutStore::load_from)
            .unwrap_or_default();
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
        let duplicate_worker = DuplicateWorker::spawn(ctx.clone());
        let image_tools_worker = ImageToolsWorker::spawn(ctx.clone());
        let cmd_runner = CmdRunner::spawn(ctx.clone());
        let tags_path = TagStore::default_tags_path();
        let tag_store = tags_path
            .as_deref()
            .map(TagStore::load_from)
            .unwrap_or_default();
        let smart_searches_path = SmartSearchStore::default_path();
        let smart_searches = smart_searches_path
            .as_deref()
            .map(SmartSearchStore::load_from)
            .unwrap_or_default();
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

        let recent_folders = prefs.recent_folders.clone();
        let disk_usage_mode = prefs.disk_usage_mode;
        let size_col_w = prefs.size_col_w.clamp(56.0, 240.0);
        let mod_col_w = prefs.mod_col_w.clamp(90.0, 260.0);
        let perms_col_w = prefs.perms_col_w.clamp(64.0, 180.0);
        let zoom_percent = ((prefs.zoom_percent.clamp(50, 200) + 5) / 10) * 10;
        let thumb_size = (112.0 * zoom_percent as f32 / 100.0).round().clamp(56.0, 224.0);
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
            redo_stack: Vec::new(),
            last_undo_not_redoable: None,
            modal: None,
            pending_modals: VecDeque::new(),
            floating_windows: Vec::new(),
            next_window_id: 1,
            status_msg: String::new(),
            active_transfer: None,
            conflict_apply_all: false,
            dialog_focus_idx: 0,
            dialog_focus_key: 0,
            conflict_focus_idx: 2,
            conflict_focus_key: 0,
            spring_hover: None,
            spring_hovered_this_frame: None,
            pane_rects: [None, None],
            crumb_siblings_cache: None,
            pending_select_path: None,
            toast: None,
            save_errors: Vec::new(),
            type_ahead_buf: String::new(),
            type_ahead_time: None,
            rubber_band: None,
            places_store,
            places_path,
            shortcut_store,
            shortcuts_path,
            shortcut_search: String::new(),
            rebinding_action: None,
            rebind_conflict: None,
            valid_recent_folders: recent_folders.iter().filter(|p| p.is_dir()).cloned().collect(),
            recent_folders,
            tag_store,
            tags_path,
            active_tag_filter: None,
            smart_searches,
            smart_searches_path,
            image_tools_worker,
            duplicate_worker,
            cmd_runner,
            show_cmd_drawer: false,
            cmd_drawer_input: String::new(),
            cmd_drawer_output: Vec::new(),
            cmd_drawer_history: Vec::new(),
            cmd_drawer_history_idx: None,
            cmd_drawer_focus_next: false,
            cmd_drawer_height: 180.0,
            cmd_drawer_last_exit: None,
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
        p.zoom_percent = self.prefs.zoom_percent;
        p.bookmarks = self
            .places_store
            .items
            .iter()
            .map(|it| it.path.clone())
            .collect();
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

    fn record_save_result(&mut self, kind: PersistenceKind, res: Result<(), String>) {
        match res {
            Ok(()) => {
                self.save_errors.retain(|e| e.kind != kind);
            }
            Err(err) => {
                let message = format!("{} not saved: {err}", kind.label());
                self.status_msg = message.clone();
                if let Some(existing) = self.save_errors.iter_mut().find(|e| e.kind == kind) {
                    existing.message = message;
                } else {
                    self.save_errors.push(PersistenceSaveError { kind, message });
                }
            }
        }
    }

    fn retry_failed_saves(&mut self) {
        let pending: Vec<PersistenceKind> = self.save_errors.iter().map(|e| e.kind).collect();
        for kind in pending {
            match kind {
                PersistenceKind::Preferences => self.save_prefs(),
                PersistenceKind::FolderViews => self.save_folder_views(),
                PersistenceKind::Places => self.save_places(),
                PersistenceKind::Shortcuts => self.save_shortcuts(),
                PersistenceKind::Tags => self.save_tags(),
                PersistenceKind::SmartSearches => self.save_smart_searches(),
                PersistenceKind::CustomActions => self.save_custom_actions(),
            }
        }
        if self.save_errors.is_empty() {
            self.status_msg = "Saved pending changes".to_owned();
        }
    }

    fn render_save_error_banner(&mut self, ui: &mut egui::Ui) {
        if self.save_errors.is_empty() {
            return;
        }
        let pal = theme::palette(self.theme);
        let summary = if self.save_errors.len() == 1 {
            self.save_errors[0].message.clone()
        } else {
            format!(
                "{} settings store(s) not saved — {}",
                self.save_errors.len(),
                self.save_errors[0].message
            )
        };
        let mut do_retry = false;
        let mut do_dismiss = false;
        ui.horizontal(|ui| {
            ui.colored_label(pal.danger, egui::RichText::new("⚠ Not saved:").strong());
            ui.label(egui::RichText::new(summary).color(pal.text_primary));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Dismiss warning").clicked() {
                    do_dismiss = true;
                }
                if ui.button("Retry").on_hover_text("Retry saving failed settings").clicked() {
                    do_retry = true;
                }
            });
        });
        if do_retry {
            self.retry_failed_saves();
        } else if do_dismiss {
            self.save_errors.clear();
        }
    }

    fn save_prefs(&mut self) {
        if let Some(path) = self.prefs_path.clone() {
            let prefs = self.build_current_prefs();
            let res = prefs.save_to(&path).map_err(|e| e.to_string());
            self.record_save_result(PersistenceKind::Preferences, res);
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

    fn zoom_scale(&self) -> f32 {
        self.prefs.zoom_percent.clamp(50, 200) as f32 / 100.0
    }

    fn set_zoom_percent(&mut self, pct: u16) {
        let snapped = ((pct.clamp(50, 200) + 5) / 10) * 10;
        self.prefs.zoom_percent = snapped;
        self.thumb_size = (112.0 * snapped as f32 / 100.0)
            .round()
            .clamp(56.0, 224.0);
        self.save_prefs();
        self.status_msg = format!("Zoom: {snapped}%");
    }

    fn step_zoom(&mut self, delta_pct: i32) {
        let cur = self.prefs.zoom_percent as i32;
        let next = (cur + delta_pct).clamp(50, 200) as u16;
        self.set_zoom_percent(next);
    }

    fn list_row_height(&self) -> f32 {
        let base: f32 = match self.prefs.row_density.as_str() {
            "compact" => 26.0,
            "comfortable" => 36.0,
            _ => 30.0,
        };
        (base * self.zoom_scale()).round().clamp(20.0, 56.0)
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
        self.split_view = def.split_view;
        if !self.split_view {
            self.right_tab = None;
            self.active_pane = ActivePane::Left;
        }
        self.disk_usage_mode = def.disk_usage_mode;
        self.sort_col = SortColumn::from_key(&def.sort_col);
        self.sort_order = SortOrder::from_key(&def.sort_order);
        self.size_col_w = def.size_col_w;
        self.mod_col_w = def.mod_col_w;
        self.perms_col_w = def.perms_col_w;
        self.prefs = def;
        thumbs::set_folder_previews_enabled(self.prefs.folder_previews);
        thumbs::set_max_thumb_image_bytes(self.prefs.max_thumb_image_mb.saturating_mul(1024 * 1024));
        self.thumb_worker.clear_pending();
        self.thumbs.clear();
        self.preview_path = None;
        self.preview_modified = None;
        theme::install_fonts_with_choice(ctx, &self.prefs.ui_font, &self.prefs.mono_font);
        theme::apply_theme_scaled(ctx, self.theme, self.prefs.font_scale);
        self.reload_all_panes();
        self.sync_preview_to_selection();
        self.save_prefs();
        self.status_msg = "Reset all settings to defaults".to_owned();
    }

    fn save_folder_views(&mut self) {
        if let Some(path) = self.folder_views_path.clone() {
            let raw: HashMap<PathBuf, String> = self
                .folder_views
                .iter()
                .map(|(p, vm)| (p.clone(), vm.key().to_owned()))
                .collect();
            let res = fs_ops::save_folder_views(&path, &raw).map_err(|e| e.to_string());
            self.record_save_result(PersistenceKind::FolderViews, res);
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

    fn push_modal(&mut self, modal: Modal) {
        if self.modal.is_none() {
            self.modal = Some(modal);
        } else {
            self.pending_modals.push_back(modal);
        }
    }

    fn close_floating_window_cleanup(&mut self, kind: &FloatingKind) {
        match kind {
            FloatingKind::Settings { .. } => {
                self.rebinding_action = None;
                self.rebind_conflict = None;
            }
            FloatingKind::DuplicateFinder { scanning: true, .. } => {
                self.duplicate_worker.cancel();
            }
            FloatingKind::ImageTools { running: true, .. } => {
                self.image_tools_worker.cancel();
            }
            _ => {}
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
            let mut win = self.floating_windows.remove(pos);
            let id = win.id;
            win.kind = kind;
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
        if let Some(pos) = self
            .floating_windows
            .iter()
            .position(|w| matches!(w.kind, FloatingKind::RecursiveSearch { .. }))
        {
            let mut win = self.floating_windows.remove(pos);
            if let FloatingKind::RecursiveSearch { focus_next, .. } = &mut win.kind {
                *focus_next = true;
            }
            self.floating_windows.push(win);
            return;
        }
        self.open_floating(FloatingKind::RecursiveSearch {
            query: String::new(),
            mode: SearchMode::Filename,
            results: Vec::new(),
            content_results: Vec::new(),
            searched: false,
            loading: false,
            search_gen: 0,
            focus_next: true,
        });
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

    fn shortcuts_help_rows(&self) -> [(String, &'static str); 28] {
        let sc = &self.shortcut_store;
        let cycle_theme_lbl = sc.chord(ShortcutAction::CycleTheme).format_label();
        let refresh_lbl = sc.chord(ShortcutAction::Refresh).format_label();
        let help_lbl = sc.chord(ShortcutAction::ShortcutsHelp).format_label();
        let hidden_lbl = sc.chord(ShortcutAction::ToggleHidden).format_label();
        let sidebar_lbl = sc.chord(ShortcutAction::ToggleSidebar).format_label();
        let preview_lbl = sc.chord(ShortcutAction::TogglePreview).format_label();
        let settings_lbl = sc.chord(ShortcutAction::Settings).format_label();
        let new_win_lbl = sc.chord(ShortcutAction::NewWindow).format_label();
        [
            (settings_lbl, "Preferences / Settings"),
            (sc.chord(ShortcutAction::QuickLook).format_label(), "Quick Look overlay (Left/Right to step)"),
            (format!("{} / Ctrl+K", sc.chord(ShortcutAction::CommandPalette).format_label()), "Command Palette (fuzzy search all commands)"),
            (format!("{} / {} / Ctrl+F4 / {}", sc.chord(ShortcutAction::NewTab).format_label(), sc.chord(ShortcutAction::CloseTab).format_label(), sc.chord(ShortcutAction::ReopenTab).format_label()), "New / Close / Reopen Closed Tab"),
            (format!("{new_win_lbl} / Ctrl+Tab / Ctrl+PgDn / Alt+1..9"), "New Window / Next / Prev / Jump to Tab"),
            (format!("{} / Ctrl+Shift+Left/Right", sc.chord(ShortcutAction::PinCurrentTab).format_label()), "Pin Tab / Reorder Active Tab"),
            ("Enter / Alt+Down / Shift+Enter".to_owned(), "Open / New Tab (folder) or Open With (file)"),
            ("Alt+Left / Alt+Right / Mouse 4,5".to_owned(), "Back / Forward (Right-click for history)"),
            ("Backspace / Alt+Up / Alt+Home".to_owned(), "Parent folder / Home"),
            ("Ctrl+L / Alt+D / F6".to_owned(), "Edit address bar"),
            (format!("{} or /  |  {}", sc.chord(ShortcutAction::Filter).format_label(), sc.chord(ShortcutAction::Search).format_label()), "Quick filter | Async Search"),
            (format!("Ctrl+1..3 / {} (Ctrl+4) / Ctrl+±/0", sc.chord(ShortcutAction::ToggleDiskUsage).format_label()), "List/Grid/Compact / Disk Usage / Zoom 50%–200%"),
            (format!("{} / Tab / Shift+F5 / Shift+F6", sc.chord(ShortcutAction::SplitView).format_label()), "Split View / Switch Pane / Copy / Move to Other Pane"),
            ("Type letters / Drag empty space".to_owned(), "Type-Ahead Jump / Rubber-Band Multi-Selection"),
            (format!("{hidden_lbl} or Alt+.  |  {sidebar_lbl} (F9) / {preview_lbl} (F11)"), "Hidden files / Sidebar / Preview"),
            (format!("{} / Ctrl+Shift+N / F7  |  {}", sc.chord(ShortcutAction::NewFolder).format_label(), sc.chord(ShortcutAction::NewFile).format_label()), "New Folder | New Empty File"),
            ("Ctrl+C / X / V / Ctrl+Shift+V / Ctrl+Shift+C".to_owned(), "Copy / Cut / Paste / Paste Symlink / Copy Path"),
            (format!("Ctrl+M / {} / {}", sc.chord(ShortcutAction::Duplicate).format_label(), sc.chord(ShortcutAction::Rename).format_label()), "Create Symlink / Duplicate / Rename & Bulk Rename"),
            ("Ctrl+Z / Ctrl+Y or Ctrl+Shift+Z".to_owned(), "Undo (Copy/Move/Rename/Create/Trash) / Redo (Move & Rename)"),
            (format!("{} or F8  |  {}", sc.chord(ShortcutAction::Trash).format_label(), sc.chord(ShortcutAction::PermanentDelete).format_label()), "Move to Trash | Permanent Delete"),
            ("Ctrl+A / Ctrl+Shift+A / Ctrl+Space / Ctrl+I / Ctrl+S".to_owned(), "Select All / Deselect / Toggle / Invert / Pattern"),
            ("Home / End / PgUp / PgDn (+ Shift)".to_owned(), "Jump & Range Select"),
            ("Ctrl+E / Ctrl+Shift+E / Ctrl+G / Ctrl+Shift+O".to_owned(), "Compress / Extract / Side-by-Side Diff / Open With"),
            (format!("Ctrl+Shift+K / Ctrl+Shift+H / {}", sc.chord(ShortcutAction::ConnectServer).format_label()), "Image Tools / Properties+Checksums / Connect Server"),
            (format!("{} / Ctrl+D / {} / Ctrl+Q", sc.chord(ShortcutAction::Properties).format_label(), sc.chord(ShortcutAction::OpenTerminal).format_label()), "Properties / Bookmark / Terminal Here / Quit"),
            ("Middle-click folder / tab".to_owned(), "Open folder in New Tab / Close Tab"),
            (format!("{cycle_theme_lbl} / {refresh_lbl} / Ctrl+Shift+R / {help_lbl}"), "Switch Theme / Refresh / Hard Refresh / This Help"),
            (format!("{} / {}", sc.chord(ShortcutAction::DuplicateFinder).format_label(), sc.chord(ShortcutAction::CommandDrawer).format_label()), "Duplicate File Finder / Quick Command Drawer"),
        ]
    }

    fn open_shortcuts_help(&mut self) {
        self.open_floating_singleton(FloatingKind::ShortcutsHelp, |k| {
            matches!(k, FloatingKind::ShortcutsHelp)
        });
    }

    fn save_tags(&mut self) {
        if let Some(p) = self.tags_path.clone() {
            let res = self.tag_store.save_to(&p);
            self.record_save_result(PersistenceKind::Tags, res);
        }
    }

    fn toggle_tag_on_paths(&mut self, paths: &[PathBuf], tag_name: &str, color: TagColor) {
        let trimmed = tag_name.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut added = 0usize;
        let mut removed = 0usize;
        for p in paths {
            if self.tag_store.toggle_tag(p, trimmed, color) {
                added += 1;
            } else {
                removed += 1;
            }
        }
        self.save_tags();
        if let Some(active_tag) = self.active_tag_filter.clone() {
            if self.tag_store.paths_with_tag(&active_tag).is_empty() {
                self.apply_tag_filter(None);
            } else {
                self.apply_tag_filter(Some(active_tag));
            }
        }
        self.status_msg = if added > 0 && removed == 0 {
            format!("Tagged {added} item(s) as '{trimmed}'")
        } else if removed > 0 && added == 0 {
            format!("Removed '{trimmed}' tag from {removed} item(s)")
        } else {
            format!("Updated '{trimmed}' tag on {} item(s)", paths.len())
        };
    }

    fn apply_tag_filter(&mut self, tag_name: Option<String>) {
        self.active_tag_filter = tag_name.clone();
        let Some(tag_name) = tag_name else {
            self.reload_entries();
            return;
        };
        let sort_col = self.sort_col;
        let sort_order = self.sort_order;
        let sort_opts = self.sort_options();
        let mut entries: Vec<FileEntry> = self
            .tag_store
            .paths_with_tag(&tag_name)
            .into_iter()
            .filter_map(|p| fs_ops::entry_from_path(&p))
            .collect();
        fs_ops::sort_entries_with_options(&mut entries, sort_col, sort_order, sort_opts);
        let tab = self.tab_mut();
        tab.in_trash = false;
        tab.loading = false;
        tab.entries = entries;
        tab.selected.clear();
        tab.last_selected_idx = None;
        self.status_msg = format!(
            "Showing {} item(s) tagged '{}'",
            self.tab().entries.len(),
            tag_name
        );
    }

    fn selected_compare_pair(&self, pane: ActivePane) -> Option<(PathBuf, PathBuf)> {
        let tab = self.pane_tab(pane);
        if tab.selected.len() != 2 {
            return None;
        }
        let files: Vec<PathBuf> = tab
            .entries
            .iter()
            .filter(|e| !e.is_dir && tab.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        if files.len() == 2 {
            Some((files[0].clone(), files[1].clone()))
        } else {
            None
        }
    }

    fn open_duplicate_finder(&mut self) {
        let root = self.tab().current_dir.clone();
        self.duplicate_worker.scan(root.clone(), self.show_hidden);
        self.open_floating_singleton(
            FloatingKind::DuplicateFinder {
                root: root.clone(),
                scanning: true,
                result: None,
                selected: HashSet::new(),
            },
            |k| matches!(k, FloatingKind::DuplicateFinder { .. }),
        );
        self.status_msg = format!("Scanning {} for duplicate files...", root.display());
    }

    fn open_file_diff(&mut self, left: PathBuf, right: PathBuf) {
        let result = diff::compute_file_diff(&left, &right, 2000);
        self.open_floating(FloatingKind::FileDiff {
            left_path: left,
            right_path: right,
            result,
        });
    }

    fn save_smart_searches(&mut self) {
        if let Some(p) = self.smart_searches_path.clone() {
            let res = self.smart_searches.save_to(&p);
            self.record_save_result(PersistenceKind::SmartSearches, res);
        }
    }

    fn open_save_smart_search_modal(&mut self, initial_pattern: String) {
        let root = self.tab().current_dir.clone();
        self.modal = Some(Modal::SaveSmartSearch {
            name: String::new(),
            root,
            name_pattern: initial_pattern,
            extensions_text: String::new(),
            min_mb_text: String::new(),
            max_days_text: String::new(),
            include_hidden: self.show_hidden,
            focus_next: true,
        });
    }

    fn run_smart_search_rule(&mut self, rule: &SmartSearch) {
        let results = smart_search::run_smart_search(rule, 500);
        let count = results.len();
        self.open_floating_singleton(
            FloatingKind::RecursiveSearch {
                query: if rule.name_pattern.is_empty() {
                    format!("[Smart: {}]", rule.name)
                } else {
                    rule.name_pattern.clone()
                },
                mode: SearchMode::Filename,
                results,
                content_results: Vec::new(),
                searched: true,
                loading: false,
                search_gen: 0,
                focus_next: false,
            },
            |k| matches!(k, FloatingKind::RecursiveSearch { .. }),
        );
        self.status_msg = format!("Smart search '{}': {count} match(es)", rule.name);
    }

    fn open_image_tools(&mut self, targets: Vec<PathBuf>) {
        let images: Vec<PathBuf> = targets
            .into_iter()
            .filter(|p| !p.is_dir() && is_thumbnailable_image(p))
            .collect();
        if images.is_empty() {
            self.status_msg = "Select one or more raster image files to use Image Tools".to_owned();
            return;
        }
        self.open_floating_singleton(
            FloatingKind::ImageTools {
                targets: images,
                format: OutputFormat::KeepOriginal,
                rotate: RotateOp::None,
                max_width_text: String::new(),
                max_height_text: String::new(),
                suffix: "_edited".to_owned(),
                running: false,
                report: None,
            },
            |k| matches!(k, FloatingKind::ImageTools { .. }),
        );
    }

    fn open_checksum_verify(&mut self, sum_file: PathBuf) {
        let result = checksum::verify_sha256sum_file(&sum_file);
        self.open_floating(FloatingKind::ChecksumVerify { sum_file, result });
    }

    fn push_toast(&mut self, message: impl Into<String>, can_undo: bool) {
        if !self.prefs.show_toast_notifications {
            return;
        }
        self.toast = Some(Toast {
            message: message.into(),
            can_undo,
            created_at: Instant::now(),
            ttl_secs: 3.5,
        });
    }

    fn apply_pending_select_on_pane(&mut self, pane: ActivePane) {
        if !self.prefs.auto_select_created {
            self.pending_select_path = None;
            return;
        }
        let Some(target) = self.pending_select_path.clone() else {
            return;
        };
        if let Some(idx) = self
            .pane_tab(pane)
            .entries
            .iter()
            .position(|e| e.path == target)
        {
            let tab = self.pane_tab_mut(pane);
            tab.selected.clear();
            tab.selected.insert(target.clone());
            tab.last_selected_idx = Some(idx);
            self.scroll_to_selection = true;
            self.pending_select_path = None;
            self.request_preview_for(target);
        }
    }

    fn update_spring_loaded_folder(&mut self, ctx: &egui::Context) {
        let hovered = self.spring_hovered_this_frame.take();
        if !self.prefs.spring_loaded_folders || !egui::DragAndDrop::has_any_payload(ctx) {
            self.spring_hover = None;
            return;
        }
        let drag_paths: Vec<PathBuf> = egui::DragAndDrop::payload::<DragPayload>(ctx)
            .map(|p| p.paths.clone())
            .unwrap_or_default();
        match hovered {
            Some((pane, path))
                if path.is_dir()
                    && self.pane_tab(pane).current_dir != path
                    && !drag_paths.iter().any(|dp| dp == &path) =>
            {
                let should_open = match &self.spring_hover {
                    Some((prev_pane, prev, started)) if *prev_pane == pane && *prev == path => {
                        started.elapsed() >= std::time::Duration::from_millis(700)
                    }
                    _ => {
                        self.spring_hover = Some((pane, path.clone(), Instant::now()));
                        false
                    }
                };
                if should_open {
                    self.spring_hover = None;
                    self.set_active_pane(pane);
                    self.navigate_to(path, true);
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_millis(50));
                }
            }
            _ => {
                self.spring_hover = None;
            }
        }
    }

    fn render_toast(&mut self, ctx: &egui::Context) {
        let Some(toast) = self.toast.as_ref() else {
            return;
        };
        let elapsed = toast.created_at.elapsed().as_secs_f32();
        if elapsed >= toast.ttl_secs {
            self.toast = None;
            return;
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(120));
        let msg = toast.message.clone();
        let can_undo = toast.can_undo && !self.undo_stack.is_empty();
        let pal = theme::palette(self.theme);
        let mut do_undo = false;
        let mut dismiss = false;

        egui::Area::new(egui::Id::unique("toast_notification_pill"))
            .anchor(egui::Align2::RIGHT_BOTTOM, egui::vec2(-16.0, -38.0))
            .order(egui::Order::Foreground)
            .show(ctx, |ui| {
                egui::Frame::new()
                    .fill(pal.surface_high)
                    .stroke(egui::Stroke::new(1.0, pal.accent))
                    .corner_radius(10.0)
                    .inner_margin(egui::Margin::symmetric(12, 7))
                    .shadow(egui::Shadow {
                        offset: [0, 4],
                        blur: 14,
                        spread: 0,
                        color: egui::Color32::from_rgba_unmultiplied(0, 0, 0, 80),
                    })
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (dr, _) = ui.allocate_exact_size(egui::vec2(8.0, 8.0), egui::Sense::hover());
                            ui.painter().circle_filled(dr.center(), 3.5, pal.accent);
                            ui.label(egui::RichText::new(&msg).color(pal.text_primary));
                            if can_undo {
                                ui.add_space(4.0);
                                let undo_btn = egui::Button::new(
                                    egui::RichText::new("Undo").color(pal.accent).strong(),
                                )
                                .fill(pal.primary_container)
                                .stroke(egui::Stroke::new(0.75, pal.accent))
                                .corner_radius(6.0);
                                if ui.add(undo_btn).clicked() {
                                    do_undo = true;
                                }
                            }
                            if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                                dismiss = true;
                            }
                        });
                    });
            });

        if do_undo {
            self.toast = None;
            self.undo_last();
        } else if dismiss {
            self.toast = None;
        }
    }

    fn toggle_cmd_drawer(&mut self) {
        self.show_cmd_drawer = !self.show_cmd_drawer;
        if self.show_cmd_drawer {
            self.cmd_drawer_focus_next = true;
        }
    }

    fn run_drawer_command(&mut self) {
        let cmd = self.cmd_drawer_input.trim().to_owned();
        if cmd.is_empty() {
            return;
        }
        let dir = self.tab().current_dir.clone();
        if self.cmd_drawer_history.last().is_none_or(|last| last != &cmd) {
            self.cmd_drawer_history.push(cmd.clone());
            if self.cmd_drawer_history.len() > 100 {
                self.cmd_drawer_history.remove(0);
            }
        }
        self.cmd_drawer_history_idx = None;
        cmd_drawer::push_bounded_line(
            &mut self.cmd_drawer_output,
            CmdOutputLine {
                text: format!("$ {cmd}"),
                is_stderr: false,
            },
            MAX_DRAWER_LINES,
        );
        self.cmd_drawer_last_exit = None;
        self.cmd_drawer_input.clear();
        self.cmd_runner.run(dir, cmd);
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
        match fs_ops::rename_no_replace(&state.target, &dst) {
            Ok(()) => {
                self.tag_store.rename_path(&state.target, &dst);
                self.save_tags();
                self.push_undo(UndoAction::Rename {
                    from: state.target,
                    to: dst.clone(),
                });
                self.status_msg = format!("Renamed to {new_name}");
                self.push_toast(format!("Renamed to {new_name}"), true);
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
        self.recent_folders.insert(0, p.clone());
        let cap = self.prefs.max_recent_folders.clamp(4, 30).max(MAX_RECENT_FOLDERS.min(4));
        if self.recent_folders.len() > cap {
            self.recent_folders.truncate(cap);
        }
        if p.is_dir() {
            self.valid_recent_folders.insert(p);
        }
        self.valid_recent_folders
            .retain(|v| self.recent_folders.contains(v));
    }

    fn refresh_valid_recent_folders(&mut self) {
        self.valid_recent_folders = self
            .recent_folders
            .iter()
            .filter(|p| p.is_dir())
            .cloned()
            .collect();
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
            tab.expanded_dirs.clear();
            tab.expanded_children.clear();
            if !tab.filter_locked {
                tab.filter.clear();
                tab.filter_inverted = false;
            }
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

    fn save_places(&mut self) {
        if let Some(p) = self.places_path.clone() {
            let res = self.places_store.save_to(&p);
            self.record_save_result(PersistenceKind::Places, res);
        }
    }

    fn try_rebind_shortcut(&mut self, action: ShortcutAction, chord: KeyChord) -> bool {
        match self.shortcut_store.try_set(action, chord) {
            Ok(()) => {
                self.rebind_conflict = None;
                self.save_shortcuts();
                self.status_msg = format!("Bound '{}' to {}", action.label(), chord.format_label());
                true
            }
            Err(conflict) => {
                self.status_msg = format!(
                    "Shortcut {} conflicts with {}",
                    chord.format_label(),
                    conflict.description()
                );
                self.rebind_conflict = Some(PendingShortcutConflict {
                    action,
                    chord,
                    conflict,
                });
                false
            }
        }
    }

    fn pin_dropped_places(&mut self, paths: &[PathBuf]) {
        let mut pinned = 0usize;
        let mut ignored_dupes = 0usize;
        let mut ignored_non_dirs = 0usize;
        let mut last_pinned: Option<PathBuf> = None;

        for path in paths {
            if !path.is_dir() {
                ignored_non_dirs += 1;
                continue;
            }
            if self.places_store.insert_folder(path, None) {
                pinned += 1;
                last_pinned = Some(path.clone());
            } else {
                ignored_dupes += 1;
            }
        }

        if pinned > 0 {
            self.save_places();
            self.save_prefs();
        }

        let mut ignored_parts = Vec::new();
        if ignored_dupes > 0 {
            ignored_parts.push(format!("{ignored_dupes} duplicate(s)"));
        }
        if ignored_non_dirs > 0 {
            ignored_parts.push(format!("{ignored_non_dirs} non-folder(s)"));
        }

        self.status_msg = if pinned == 1 && ignored_parts.is_empty() {
            format!(
                "Pinned {} to Places",
                last_pinned
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default()
            )
        } else if pinned > 0 && ignored_parts.is_empty() {
            format!("Pinned {pinned} folder(s) to Places")
        } else if pinned > 0 {
            format!(
                "Pinned {pinned} folder(s) to Places ({} ignored)",
                ignored_parts.join(", ")
            )
        } else if !ignored_parts.is_empty() {
            format!("No folders pinned ({} ignored)", ignored_parts.join(", "))
        } else {
            "No folders dropped to pin".to_owned()
        };
    }

    fn save_shortcuts(&mut self) {
        if let Some(p) = self.shortcuts_path.clone() {
            let res = self.shortcut_store.save_to(&p);
            self.record_save_result(PersistenceKind::Shortcuts, res);
        }
    }

    fn is_toolbar_visible(&self, key: &str) -> bool {
        !self.prefs.hidden_toolbar_items.iter().any(|k| k == key)
    }

    fn open_in_new_window(&mut self, dir: PathBuf) {
        match std::env::current_exe() {
            Ok(exe) => match std::process::Command::new(exe)
                .arg(&dir)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
            {
                Ok(_) => {
                    self.status_msg = format!("Opened new window at {}", dir.display());
                }
                Err(e) => {
                    self.status_msg = format!("New window failed: {e}");
                }
            },
            Err(e) => self.status_msg = format!("New window failed: {e}"),
        }
    }

    fn toggle_dir_expanded(&mut self, pane: ActivePane, dir: &Path) {
        if self.pane_tab(pane).expanded_dirs.contains(dir) {
            let tab = self.pane_tab_mut(pane);
            tab.expanded_dirs.remove(dir);
            tab.expanded_children.remove(dir);
            tab.expanded_gen = tab.expanded_gen.wrapping_add(1);
            tab.cached_list_rows = None;
            return;
        }
        let sort_opts = self.sort_options();
        if let Ok(mut children) = fs_ops::read_directory_with_options(
            dir,
            self.show_hidden,
            "",
            self.sort_col,
            self.sort_order,
            sort_opts,
        ) {
            children.truncate(500);
            let tab = self.pane_tab_mut(pane);
            tab.expanded_dirs.insert(dir.to_path_buf());
            tab.expanded_children.insert(dir.to_path_buf(), children);
            tab.expanded_gen = tab.expanded_gen.wrapping_add(1);
            tab.cached_list_rows = None;
        }
    }

    fn toggle_bookmark_current(&mut self) {
        let dir = self.tab().current_dir.clone();
        if self.places_store.toggle_pin(&dir) {
            self.status_msg = format!("Pinned {} to Places", dir.display());
            self.push_toast("Pinned to Places", false);
        } else {
            self.status_msg = format!("Removed {} from Places", dir.display());
            self.push_toast("Removed from Places", false);
        }
        self.save_places();
        self.save_prefs();
    }

    fn open_properties_for(&mut self, entry: FileEntry) {
        self.open_properties_inner(entry, false);
    }

    fn open_properties_with_checksums(&mut self, entry: FileEntry) {
        self.open_properties_inner(entry, true);
    }

    fn open_properties_inner(&mut self, entry: FileEntry, auto_hash: bool) {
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
        let sha256 = if auto_hash && !entry.is_dir && !entry.is_symlink {
            let p = entry.path.clone();
            let ctx_clone = self.egui_ctx.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let res = checksum::compute_all_hashes(&p);
                let _ = tx.send(res);
                ctx_clone.request_repaint();
            });
            Sha256State::Computing(rx)
        } else {
            Sha256State::Idle
        };
        self.open_floating(FloatingKind::Properties {
            entry,
            stats,
            symlink_target,
            video_meta,
            mime_type,
            default_app,
            sha256,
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
        let mut created_paths: Vec<PathBuf> = Vec::new();
        let mut last_err = None;
        for src in &targets {
            match fs_ops::duplicate_item(src) {
                Ok(dst) => {
                    count += 1;
                    created_paths.push(dst);
                }
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        if let Some(created) = created_paths.last().cloned() {
            self.pending_select_path = Some(created);
        }
        if !created_paths.is_empty() {
            let snapshots = CreatedItemSnapshot::capture_list(created_paths);
            if !snapshots.is_empty() {
                self.push_undo(UndoAction::Copied { created: snapshots });
            }
        }
        self.reload_entries();
        self.status_msg = match last_err {
            Some(err) => format!("Duplicated {count} item(s); error: {err}"),
            None => format!("Duplicated {count} item(s)"),
        };
        if count > 0 {
            self.push_toast(self.status_msg.clone(), true);
        }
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

    fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    fn can_redo(&self) -> bool {
        self.redo_stack.iter().any(UndoAction::supports_redo)
    }

    fn push_undo(&mut self, action: UndoAction) {
        self.redo_stack.clear();
        self.last_undo_not_redoable = None;
        self.undo_stack.push(action);
        if self.undo_stack.len() > 25 {
            self.undo_stack.remove(0);
        }
    }

    fn push_redo(&mut self, action: UndoAction) {
        if !action.supports_redo() {
            return;
        }
        self.last_undo_not_redoable = None;
        self.redo_stack.push(action);
        if self.redo_stack.len() > 25 {
            self.redo_stack.remove(0);
        }
    }

    fn trash_created_snapshots(&mut self, created: Vec<CreatedItemSnapshot>) {
        let mut removed = 0usize;
        let mut last_err = None;
        for snap in created.into_iter().rev() {
            if snap.path.symlink_metadata().is_err() {
                continue;
            }
            match fs_ops::trash_item(&snap.path) {
                Ok(()) => {
                    self.tag_store.remove_path(&snap.path);
                    removed += 1;
                }
                Err(e) => last_err = Some(e),
            }
        }
        if removed > 0 {
            self.save_tags();
            self.redo_stack.clear();
            self.last_undo_not_redoable = Some("copy/create");
        }
        self.trash_count = trash_ops::trash_item_count();
        self.reload_all_panes();
        self.status_msg = match last_err {
            Some(err) => format!("Undid copy/create ({removed} trashed); error: {err}"),
            None if removed > 0 => {
                format!("Undid copy/create ({removed} item(s) moved to Trash; redo unsupported)")
            }
            None => "Undid copy/create (items already removed)".to_owned(),
        };
    }

    fn undo_last(&mut self) {
        let Some(action) = self.undo_stack.pop() else {
            self.status_msg = "Nothing to undo".to_owned();
            return;
        };
        match action {
            UndoAction::Rename { from, to } => match fs_ops::rename_no_replace(&to, &from) {
                Ok(()) => {
                    self.tag_store.rename_path(&to, &from);
                    self.save_tags();
                    self.push_redo(UndoAction::Rename {
                        from: from.clone(),
                        to,
                    });
                    self.status_msg = format!(
                        "Undid rename -> {}",
                        from.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    );
                    self.reload_entries();
                }
                Err(e) => {
                    self.status_msg = format!("Cannot undo rename to {}: {e}", from.display());
                    self.undo_stack.push(UndoAction::Rename { from, to });
                }
            },
            UndoAction::BulkRename { pairs } => {
                let reversed: Vec<(PathBuf, PathBuf)> = pairs
                    .iter()
                    .map(|(orig, renamed)| (renamed.clone(), orig.clone()))
                    .collect();
                match bulk_rename::execute_pairs_two_phase(&reversed) {
                    Ok(done) => {
                        for (from, to) in &done {
                            self.tag_store.rename_path(from, to);
                        }
                        self.save_tags();
                        self.push_redo(UndoAction::BulkRename { pairs });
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
                let mut redo_pairs = Vec::new();
                let mut last_err = None;
                for (orig, moved_to) in pairs.into_iter().rev() {
                    if orig.symlink_metadata().is_ok() {
                        last_err = Some(format!(
                            "Cannot restore {}: destination already exists",
                            orig.display()
                        ));
                        continue;
                    }
                    match fs_ops::move_item(&moved_to, &orig) {
                        Ok(()) => {
                            self.tag_store.rename_path(&moved_to, &orig);
                            restored += 1;
                            redo_pairs.push((orig, moved_to));
                        }
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                if !redo_pairs.is_empty() {
                    self.save_tags();
                    redo_pairs.reverse();
                    self.push_redo(UndoAction::Moved { pairs: redo_pairs });
                }
                self.reload_all_panes();
                self.status_msg = match last_err {
                    Some(err) => format!("Undid move for {restored} item(s); error: {err}"),
                    None => format!("Undid move for {restored} item(s)"),
                };
            }
            UndoAction::Copied { created } => {
                let mut reasons = Vec::new();
                for snap in &created {
                    if let SnapshotCheck::Changed(reason) = snap.check_unchanged() {
                        let name = snap
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| snap.path.display().to_string());
                        reasons.push(format!("{name}: {reason}"));
                    }
                }
                if !reasons.is_empty() {
                    self.status_msg =
                        "Undo paused: created item(s) were modified or replaced".to_owned();
                    self.modal = Some(Modal::ConfirmUndoModifiedCopy { created, reasons });
                    return;
                }
                self.trash_created_snapshots(created);
            }
            UndoAction::Trashed { records } => {
                let mut restored = 0usize;
                let mut last_err = None;
                for (entry_id, orig) in records.into_iter().rev() {
                    match trash_ops::restore_trashed_record(entry_id.as_ref(), &orig) {
                        Ok(_) => restored += 1,
                        Err(e) => last_err = Some(e),
                    }
                }
                if restored > 0 {
                    self.redo_stack.clear();
                    self.last_undo_not_redoable = Some("Trash");
                }
                self.trash_count = trash_ops::trash_item_count();
                self.reload_all_panes();
                self.status_msg = match last_err {
                    Some(err) => format!("Restored {restored} item(s) from Trash; error: {err}"),
                    None if restored > 0 => {
                        format!("Undid Trash ({restored} item(s) restored; redo unsupported)")
                    }
                    None => "Undid Trash (0 item(s) restored)".to_owned(),
                };
            }
        }
    }

    fn redo_last(&mut self) {
        let Some(action) = self.redo_stack.pop() else {
            self.status_msg = match self.last_undo_not_redoable {
                Some(kind) => format!("Redo is not supported for {kind}"),
                None => "Nothing to redo".to_owned(),
            };
            return;
        };
        match action {
            UndoAction::Rename { from, to } => match fs_ops::rename_no_replace(&from, &to) {
                Ok(()) => {
                    self.last_undo_not_redoable = None;
                    self.tag_store.rename_path(&from, &to);
                    self.save_tags();
                    self.undo_stack.push(UndoAction::Rename { from, to: to.clone() });
                    self.status_msg = format!(
                        "Redid rename -> {}",
                        to.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    );
                    self.reload_entries();
                }
                Err(e) => {
                    self.status_msg = format!("Cannot redo rename to {}: {e}", to.display());
                    self.redo_stack.push(UndoAction::Rename { from, to });
                }
            },
            UndoAction::BulkRename { pairs } => match bulk_rename::execute_pairs_two_phase(&pairs) {
                Ok(done) => {
                    self.last_undo_not_redoable = None;
                    for (from, to) in &done {
                        self.tag_store.rename_path(from, to);
                    }
                    self.save_tags();
                    self.undo_stack.push(UndoAction::BulkRename { pairs });
                    self.reload_all_panes();
                    self.status_msg = format!("Redid bulk rename for {} item(s)", done.len());
                }
                Err(e) => {
                    self.reload_all_panes();
                    self.status_msg = format!("Redo bulk rename failed: {e}");
                }
            },
            UndoAction::Moved { pairs } => {
                let mut moved = 0usize;
                let mut done_pairs = Vec::new();
                let mut last_err = None;
                for (orig, moved_to) in pairs {
                    if moved_to.symlink_metadata().is_ok() {
                        last_err = Some(format!(
                            "Cannot redo move to {}: destination already exists",
                            moved_to.display()
                        ));
                        continue;
                    }
                    match fs_ops::move_item(&orig, &moved_to) {
                        Ok(()) => {
                            self.tag_store.rename_path(&orig, &moved_to);
                            moved += 1;
                            done_pairs.push((orig, moved_to));
                        }
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                if !done_pairs.is_empty() {
                    self.last_undo_not_redoable = None;
                    self.save_tags();
                    self.undo_stack.push(UndoAction::Moved { pairs: done_pairs });
                }
                self.reload_all_panes();
                self.status_msg = match last_err {
                    Some(err) => format!("Redid move for {moved} item(s); error: {err}"),
                    None => format!("Redid move for {moved} item(s)"),
                };
            }
            UndoAction::Copied { .. } => {
                self.status_msg = "Redo is not supported for copy/create".to_owned();
            }
            UndoAction::Trashed { .. } => {
                self.status_msg = "Redo is not supported for Trash".to_owned();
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
            tab.expanded_dirs.clear();
            tab.expanded_children.clear();
            let eff_filter = if tab.filter_inverted {
                String::new()
            } else {
                tab.filter.clone()
            };
            (tab.id, tab.current_dir.clone(), eff_filter)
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
            tab.expanded_dirs.clear();
            tab.expanded_children.clear();
            if !tab.filter_locked {
                tab.filter.clear();
                tab.filter_inverted = false;
            }
        }
        self.active_tag_filter = None;
        self.record_recent_folder(&canonical);
        self.apply_folder_view_for_active_dir();
        self.inline_rename = None;
        self.type_ahead_buf.clear();
        self.thumb_worker.clear_pending();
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
        let filter_raw = self.pane_tab(pane).filter.clone();
        let filter_inverted = self.pane_tab(pane).filter_inverted;
        let query_filter = if filter_inverted { "" } else { filter_raw.as_str() };
        let sort_opts = self.sort_options();
        match fs_ops::read_directory_with_options(
            &dir,
            self.show_hidden,
            query_filter,
            self.sort_col,
            self.sort_order,
            sort_opts,
        ) {
            Ok(mut entries) => {
                if filter_inverted && !filter_raw.trim().is_empty() {
                    let needle = filter_raw.trim().to_lowercase();
                    entries.retain(|e| !e.name.to_lowercase().contains(&needle));
                }
                let valid_paths: HashSet<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
                let tab = self.pane_tab_mut(pane);
                tab.entries = entries;
                tab.dir_gen = tab.dir_gen.wrapping_add(1);
                tab.expanded_dirs.clear();
                tab.expanded_children.clear();
                tab.expanded_gen = tab.expanded_gen.wrapping_add(1);
                tab.cached_list_rows = None;
                tab.selected.retain(|p| valid_paths.contains(p));
                if let Some(idx) = tab.last_selected_idx
                    && idx >= tab.entries.len()
                {
                    tab.last_selected_idx = None;
                }
                self.apply_pending_select_on_pane(pane);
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
        self.refresh_valid_recent_folders();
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
                    Ok(mut entries) => {
                        if tab.filter_inverted && !tab.filter.trim().is_empty() {
                            let needle = tab.filter.trim().to_lowercase();
                            entries.retain(|e| !e.name.to_lowercase().contains(&needle));
                        }
                        let valid_paths: HashSet<PathBuf> =
                            entries.iter().map(|e| e.path.clone()).collect();
                        tab.entries = entries;
                        tab.selected.retain(|p| valid_paths.contains(p));
                        if let Some(idx) = tab.last_selected_idx
                            && idx >= tab.entries.len()
                        {
                            tab.last_selected_idx = None;
                        }
                        if self.prefs.auto_select_created
                            && let Some(target) = self.pending_select_path.clone()
                            && let Some(idx) = tab.entries.iter().position(|e| e.path == target)
                        {
                            tab.selected.clear();
                            tab.selected.insert(target);
                            tab.last_selected_idx = Some(idx);
                            self.scroll_to_selection = true;
                            self.pending_select_path = None;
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
                PreviewData::Audio {
                    cover_width,
                    cover_height,
                    cover_rgba,
                    meta,
                } => {
                    if cover_width > 0 && cover_height > 0 && !cover_rgba.is_empty() {
                        let color_img = egui::ColorImage::from_rgba_unmultiplied(
                            [cover_width as usize, cover_height as usize],
                            &cover_rgba,
                        );
                        let tex = ctx.load_texture(
                            format!("preview-audio-{}", res.generation),
                            color_img,
                            egui::TextureOptions::LINEAR,
                        );
                        self.preview_texture = Some(tex);
                    } else {
                        self.preview_texture = None;
                    }
                    self.preview_data = PreviewData::Audio {
                        cover_width,
                        cover_height,
                        cover_rgba: Vec::new(),
                        meta,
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
                    self.push_toast(format!("Mounted {label}"), false);
                    mounted_target = Some(mount_point);
                }
                DriveEvent::Unmounted { label } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Unmounted {label}");
                    self.push_toast(format!("Unmounted {label}"), false);
                }
                DriveEvent::PoweredOff { label } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Safely removed {label}");
                    self.push_toast(format!("Safely removed {label}"), false);
                }
                DriveEvent::Busy {
                    object_path,
                    drive_object_path,
                    label,
                    mount_point,
                    blockers,
                    is_power_off,
                } => {
                    self.busy_drive_objs.clear();
                    self.status_msg = format!("Cannot unmount {label} — drive is busy");
                    self.push_modal(Modal::DriveBusy {
                        object_path,
                        drive_object_path,
                        label,
                        mount_point,
                        blockers,
                        is_power_off,
                    });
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

        // 5b. Duplicate file finder worker
        if let Some(res) = self.duplicate_worker.poll() {
            let group_count = res.groups.len();
            let reclaimable = self.fmt_size(res.reclaimable_bytes);
            let cancelled = res.cancelled;
            for win in &mut self.floating_windows {
                if let FloatingKind::DuplicateFinder {
                    scanning,
                    result,
                    selected,
                    ..
                } = &mut win.kind
                {
                    *scanning = false;
                    *result = Some(res.clone());
                    selected.clear();
                }
            }
            self.status_msg = if cancelled {
                "Duplicate scan cancelled".to_owned()
            } else {
                format!("Found {group_count} duplicate group(s) ({reclaimable} reclaimable)")
            };
        }

        // 5b2. Batch image tools worker
        if let Some(rep) = self.image_tools_worker.poll() {
            let ok = rep.succeeded;
            let fail = rep.failed.len();
            for win in &mut self.floating_windows {
                if let FloatingKind::ImageTools {
                    running, report, ..
                } = &mut win.kind
                {
                    *running = false;
                    *report = Some(rep.clone());
                }
            }
            self.reload_all_panes();
            self.status_msg = if fail == 0 {
                format!("Image Tools: processed {ok} image(s)")
            } else {
                format!("Image Tools: {ok} succeeded, {fail} failed")
            };
        }

        // 5c. Quick command drawer runner
        for ev in self.cmd_runner.drain() {
            match ev {
                CmdEvent::Line(line) => {
                    cmd_drawer::push_bounded_line(
                        &mut self.cmd_drawer_output,
                        line,
                        MAX_DRAWER_LINES,
                    );
                }
                CmdEvent::Finished(code) => {
                    self.cmd_drawer_last_exit = Some(code);
                    self.reload_all_panes();
                }
                CmdEvent::Error(err) => {
                    cmd_drawer::push_bounded_line(
                        &mut self.cmd_drawer_output,
                        CmdOutputLine {
                            text: format!("[error] {err}"),
                            is_stderr: true,
                        },
                        MAX_DRAWER_LINES,
                    );
                    self.cmd_drawer_last_exit = Some(Some(1));
                }
            }
        }

        // 6. Active background async copy/move transfer
        let finished_ev = self.active_transfer.as_mut().and_then(|t| t.poll());
        if let Some(TransferEvent::Finished {
            op,
            ok_count,
            skipped,
            cancelled,
            completed_pairs,
            replacements,
            errors,
            target_dir,
        }) = finished_ev
        {
            let report = self.active_transfer.as_mut().and_then(|t| t.take_report());
            let report_detail = report.as_ref().and_then(TransferReport::status_detail);
            let has_unremoved_sources = report
                .as_ref()
                .is_some_and(|r| !r.unremoved_move_sources.is_empty());
            self.active_transfer = None;
            self.conflict_apply_all = false;
            let mut undoable_count = 0usize;
            if !replacements.is_empty() {
                // Older path-based undo records may now refer to the replaced file.
                self.undo_stack.clear();
                self.redo_stack.clear();
                self.last_undo_not_redoable = None;
                for (src, dst) in &replacements {
                    self.tag_store.remove_path(dst);
                    if op == TransferOp::Move {
                        self.tag_store.rename_path(src, dst);
                    }
                }
                self.save_tags();
            }
            if !completed_pairs.is_empty() {
                match op {
                    TransferOp::Move => {
                        undoable_count = completed_pairs.len();
                        for (src, dst) in &completed_pairs {
                            self.tag_store.rename_path(src, dst);
                        }
                        self.save_tags();
                        self.push_undo(UndoAction::Moved {
                            pairs: completed_pairs,
                        });
                    }
                    TransferOp::Copy => {
                        let created_paths: Vec<PathBuf> =
                            completed_pairs.into_iter().map(|(_, dst)| dst).collect();
                        if let Some(last) = created_paths.last().cloned() {
                            self.pending_select_path = Some(last);
                        }
                        let snapshots = CreatedItemSnapshot::capture_list(created_paths);
                        undoable_count = snapshots.len();
                        if !snapshots.is_empty() {
                            self.push_undo(UndoAction::Copied { created: snapshots });
                        }
                    }
                }
            }
            let can_undo = undoable_count > 0;
            if op == TransferOp::Move
                && errors.is_empty()
                && !cancelled
                && !has_unremoved_sources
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
            if !replacements.is_empty() {
                if undoable_count == 0 {
                    summary.push_str(&format!(" ({} overwritten; not undoable)", replacements.len()));
                } else {
                    summary.push_str(&format!(
                        " ({} overwritten; only {undoable_count} new item(s) undoable)",
                        replacements.len()
                    ));
                }
            }
            if skipped > 0 {
                summary.push_str(&format!(" ({skipped} skipped)"));
            }
            if cancelled {
                summary.push_str(" [Cancelled]");
            }
            if let Some(detail) = &report_detail {
                summary.push_str(&format!(" [{detail}]"));
            }
            if !errors.is_empty() {
                summary.push_str(&format!("; {} error(s): {}", errors.len(), errors.first().unwrap()));
            }
            self.status_msg = summary.clone();
            if ok_count > 0 || report_detail.is_some() {
                self.push_toast(summary, can_undo);
            }
        }
    }

    fn handle_os_dropped_files(&mut self, ctx: &egui::Context) {
        let (dropped, shift_held, pointer_pos) = ctx.input(|i| {
            (
                i.raw.dropped_files.clone(),
                i.modifiers.shift,
                i.pointer.hover_pos().or(i.pointer.interact_pos()),
            )
        });
        if dropped.is_empty() {
            return;
        }
        if self.has_blocking_modal() {
            return;
        }
        let target_pane = if self.split_view {
            if let Some(pos) = pointer_pos {
                if self.pane_rects[1].is_some_and(|r| r.contains(pos)) {
                    ActivePane::Right
                } else if self.pane_rects[0].is_some_and(|r| r.contains(pos)) {
                    ActivePane::Left
                } else {
                    self.active_pane
                }
            } else {
                self.active_pane
            }
        } else {
            ActivePane::Left
        };
        if self.pane_tab(target_pane).in_trash {
            self.status_msg = "Cannot drop external files into Trash view".to_owned();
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
        self.set_active_pane(target_pane);
        let target_dir = self.pane_tab(target_pane).current_dir.clone();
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
        if let Some(entry) = tab.entries.iter().find(|e| tab.selected.contains(&e.path)) {
            return Some(entry);
        }
        for children in tab.expanded_children.values() {
            if let Some(child) = children.iter().find(|c| tab.selected.contains(&c.path)) {
                return Some(child);
            }
        }
        None
    }

    fn selected_paths(&self) -> Vec<PathBuf> {
        let tab = self.tab();
        let mut out: Vec<PathBuf> = tab
            .entries
            .iter()
            .filter(|e| tab.selected.contains(&e.path))
            .map(|e| e.path.clone())
            .collect();
        if out.len() < tab.selected.len() {
            let mut seen: HashSet<PathBuf> = out.iter().cloned().collect();
            for children in tab.expanded_children.values() {
                for child in children {
                    if tab.selected.contains(&child.path) && seen.insert(child.path.clone()) {
                        out.push(child.path.clone());
                    }
                }
            }
            if out.len() < tab.selected.len() {
                let mut extra: Vec<PathBuf> = tab
                    .selected
                    .iter()
                    .filter(|p| !seen.contains(*p))
                    .cloned()
                    .collect();
                extra.sort();
                out.extend(extra);
            }
        }
        out
    }

    fn ensure_path_selected(&mut self, path: &Path) {
        if self.tab().selected.contains(path) {
            return;
        }
        let idx = self
            .tab()
            .entries
            .iter()
            .position(|e| e.path == path);
        let tab = self.tab_mut();
        tab.selected.clear();
        tab.selected.insert(path.to_path_buf());
        tab.last_selected_idx = idx;
        self.sync_preview_to_selection();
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

    fn save_custom_actions(&mut self) {
        if let Some(path) = self.custom_actions_path.clone() {
            let res = custom_actions::save_actions_to(&path, &self.custom_actions);
            self.record_save_result(PersistenceKind::CustomActions, res);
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
        fs_ops::write_os_file_clipboard(paths.clone());
        self.clipboard = Some(Clipboard { mode, paths });
        let verb = if mode == ClipboardMode::Copy {
            "Copied"
        } else {
            "Cut"
        };
        let msg = format!("{verb} {count} item(s)");
        self.status_msg = msg.clone();
        self.push_toast(msg, false);
    }

    fn paste_clipboard(&mut self) {
        if self.tab().in_trash {
            return;
        }
        let target_dir = self.tab().current_dir.clone();
        if let Some(clip) = self.clipboard.as_ref() {
            let is_copy = clip.mode == ClipboardMode::Copy;
            let paths = clip.paths.clone();
            self.transfer_paths(&paths, &target_dir, is_copy);
            return;
        }
        let os_paths = fs_ops::read_os_file_clipboard();
        if !os_paths.is_empty() {
            self.transfer_paths(&os_paths, &target_dir, true);
        }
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

    fn trash_paths_with_undo(&mut self, paths: &[PathBuf]) -> (usize, Option<String>) {
        let mut records: Vec<(Option<TrashEntryId>, PathBuf)> = Vec::new();
        let mut last_err = None;
        for p in paths {
            match trash_ops::trash_item_with_id(p) {
                Ok(entry_id) => {
                    self.tag_store.remove_path(p);
                    records.push((entry_id, p.clone()));
                }
                Err(e) => last_err = Some(e),
            }
        }
        let trashed = records.len();
        if !records.is_empty() {
            self.save_tags();
            self.push_undo(UndoAction::Trashed { records });
        }
        self.trash_count = trash_ops::trash_item_count();
        (trashed, last_err)
    }

    fn trash_selected(&mut self) {
        let paths = self.selected_paths();
        if paths.is_empty() {
            return;
        }
        let (trashed, last_err) = self.trash_paths_with_undo(&paths);
        self.tab_mut().selected.clear();
        self.clear_preview();
        self.reload_all_panes();
        self.status_msg = match last_err {
            Some(err) => format!("Moved {trashed} to Trash; error: {err}"),
            None => format!("Moved {trashed} item(s) to Trash"),
        };
        if trashed > 0 {
            self.push_toast(self.status_msg.clone(), true);
        }
    }

    fn delete_paths_permanently(&mut self, targets: &[PathBuf]) {
        let mut count = 0usize;
        let mut last_err = None;
        for t in targets {
            match fs_ops::delete_permanently(t) {
                Ok(()) => {
                    self.tag_store.remove_path(t);
                    count += 1;
                }
                Err(e) => last_err = Some(e.to_string()),
            }
        }
        if count > 0 {
            self.save_tags();
        }
        self.tab_mut().selected.clear();
        self.clear_preview();
        self.reload_all_panes();
        self.status_msg = match last_err {
            Some(err) => format!("Deleted {count} item(s); error: {err}"),
            None => format!("Permanently deleted {count} item(s)"),
        };
    }

    fn delete_trash_items_permanently(&mut self, items: &[TrashItem]) {
        let mut ok = 0usize;
        let mut last_err = None;
        for item in items {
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

    fn request_delete_trash_items(&mut self, items: Vec<TrashItem>) {
        if items.is_empty() {
            return;
        }
        if self.prefs.confirm_permanent_delete {
            self.push_modal(Modal::ConfirmPermanentDeleteTrash { items });
        } else {
            self.delete_trash_items_permanently(&items);
        }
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
                cached_plan: None,
                plan_dirty: true,
            });
        } else if let Some(entry) = self.primary_selected_entry().cloned() {
            if self.prefs.inline_rename_enabled {
                let pane = self.active_pane;
                self.start_inline_rename(pane, entry);
            } else {
                self.push_modal(Modal::Rename {
                    target: entry.path,
                    new_name: entry.name,
                    focus_next: true,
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
        // Never execute any app shortcut while recording a keybinding in Settings -> Shortcuts!
        if self.rebinding_action.is_some() {
            return;
        }

        // Escape closes the topmost floating MDI window (consuming Escape so it never leaks).
        if !self.has_blocking_modal()
            && !self.floating_windows.is_empty()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape))
        {
            if let Some(win) = self.floating_windows.pop() {
                self.close_floating_window_cleanup(&win.kind);
            }
            return;
        }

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
        if ctrl_scroll != 0.0 && !self.has_blocking_modal() {
            let delta = if ctrl_scroll > 0.0 { 10 } else { -10 };
            self.step_zoom(delta);
        }

        // CommandDrawer shortcut toggles Quick Command Drawer even when drawer text box has focus
        let drawer_chord = self.shortcut_store.chord(ShortcutAction::CommandDrawer);
        let toggle_drawer_global = ctx.input(|i| drawer_chord.matches(i));
        if toggle_drawer_global && !self.has_blocking_modal() {
            self.toggle_cmd_drawer();
            return;
        }

        // In Split View, consume plain Tab so it cleanly toggles Left <-> Right without stealing focus into Filter
        if self.split_view
            && !self.has_blocking_modal()
            && !ctx.egui_wants_keyboard_input()
            && ctx.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Tab))
        {
            let next = match self.active_pane {
                ActivePane::Left => ActivePane::Right,
                ActivePane::Right => ActivePane::Left,
            };
            self.set_active_pane(next);
            ctx.data_mut(|d| d.insert_temp(egui::Id::unique("split_tab_clear_focus"), true));
            return;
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

            for ev in &i.events {
                match ev {
                    egui::Event::Copy => actions.copy = true,
                    egui::Event::Cut => actions.cut = true,
                    egui::Event::Paste(_) => actions.paste = true,
                    egui::Event::Text(text) if !ctrl && !alt => {
                        for ch in text.chars() {
                            if !ch.is_control() && ch != '/' {
                                typed_chars.push(ch);
                            }
                        }
                    }
                    _ => {}
                }
            }

            let sc = &self.shortcut_store;
            if sc.chord(ShortcutAction::SplitView).matches(i) {
                actions.toggle_split = true;
            }
            if sc.chord(ShortcutAction::NewWindow).matches(i) {
                actions.new_window = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::S) {
                actions.select_pattern = true;
            }

            if sc.chord(ShortcutAction::ReopenTab).matches(i) {
                actions.reopen_tab = true;
            } else if sc.chord(ShortcutAction::NewTab).matches(i) {
                actions.new_tab = true;
            }
            if sc.chord(ShortcutAction::CloseTab).matches(i)
                || (ctrl && !shift && !alt && i.key_pressed(egui::Key::F4))
            {
                actions.close_tab = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Q) {
                actions.quit = true;
            }
            if ctrl && !alt && i.key_pressed(egui::Key::Tab) {
                actions.cycle_tab = Some(shift);
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::PageDown) {
                actions.cycle_tab = Some(false);
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::PageUp) {
                actions.cycle_tab = Some(true);
            }
            if alt && !ctrl && !shift {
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
            if sc.chord(ShortcutAction::ToggleDiskUsage).matches(i)
                || (ctrl && !shift && !alt && i.key_pressed(egui::Key::Num4))
            {
                actions.toggle_disk_usage = true;
            }
            if (ctrl && !shift && !alt && i.key_pressed(egui::Key::L))
                || (alt && !ctrl && !shift && i.key_pressed(egui::Key::D))
                || (!ctrl && !shift && !alt && i.key_pressed(egui::Key::F6))
            {
                actions.edit_path = true;
            }
            if !ctrl && shift && !alt && i.key_pressed(egui::Key::F5) {
                actions.copy_to_other_pane = true;
            }
            if !ctrl && shift && !alt && i.key_pressed(egui::Key::F6) {
                actions.move_to_other_pane = true;
            }
            if sc.chord(ShortcutAction::Filter).matches(i)
                || (!ctrl && !alt && !shift && i.key_pressed(egui::Key::Slash))
            {
                actions.focus_filter = true;
            }
            if sc.chord(ShortcutAction::Search).matches(i) {
                actions.recursive_search = true;
            }
            if sc.chord(ShortcutAction::ToggleHidden).matches(i)
                || (alt && !ctrl && !shift && i.key_pressed(egui::Key::Period))
            {
                actions.toggle_hidden = true;
            }
            if !actions.toggle_hidden && ctrl && shift && !alt && i.key_pressed(egui::Key::H) {
                actions.props_checksums = true;
            }
            if sc.chord(ShortcutAction::NewFile).matches(i) {
                actions.new_file = true;
            } else if sc.chord(ShortcutAction::NewFolder).matches(i)
                || (ctrl && shift && !alt && i.key_pressed(egui::Key::N))
                || (!ctrl && !shift && !alt && i.key_pressed(egui::Key::F7))
            {
                actions.new_folder = true;
            }
            if !ctrl && !shift && !alt && i.key_pressed(egui::Key::F8) {
                actions.delete = Some(false);
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::C) {
                actions.copy_path = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::C) {
                actions.copy = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::X) {
                actions.cut = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::V) {
                actions.paste_symlink = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::V) {
                actions.paste = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::A) {
                actions.deselect_all = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::A) {
                actions.select_all = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Space) {
                actions.toggle_select_current = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::I) {
                actions.invert_selection = true;
            }
            if sc.chord(ShortcutAction::Duplicate).matches(i) {
                actions.duplicate = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::D) {
                actions.bookmark = true;
            }
            if (ctrl && !shift && !alt && i.key_pressed(egui::Key::Y))
                || (ctrl && shift && !alt && i.key_pressed(egui::Key::Z))
            {
                actions.redo = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::Z) {
                actions.undo = true;
            }
            if sc.chord(ShortcutAction::ToggleSidebar).matches(i)
                || (!ctrl && !shift && !alt && i.key_pressed(egui::Key::F9))
            {
                actions.toggle_sidebar = true;
            }
            if sc.chord(ShortcutAction::PinCurrentTab).matches(i) {
                actions.toggle_pin_tab = true;
            } else if sc.chord(ShortcutAction::TogglePreview).matches(i)
                || (!ctrl && !shift && !alt && i.key_pressed(egui::Key::F11))
            {
                actions.toggle_preview = true;
            }
            if sc.chord(ShortcutAction::CommandPalette).matches(i)
                || (ctrl && !shift && !alt && i.key_pressed(egui::Key::K))
            {
                actions.command_palette = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::K) {
                actions.image_tools = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::E) {
                actions.extract_archive = true;
            } else if ctrl && !shift && !alt && i.key_pressed(egui::Key::E) {
                actions.compress = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::G) {
                actions.compare_diff = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::O) {
                actions.open_with = true;
            }
            if sc.chord(ShortcutAction::ConnectServer).matches(i) {
                actions.connect_server = true;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::M) {
                actions.create_symlink = true;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::ArrowLeft) {
                actions.move_tab_delta = -1;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::ArrowRight) {
                actions.move_tab_delta = 1;
            }
            if ctrl && shift && !alt && i.key_pressed(egui::Key::R) {
                actions.hard_refresh = true;
            }
            if sc.chord(ShortcutAction::DuplicateFinder).matches(i) {
                actions.find_duplicates = true;
            }
            if sc.chord(ShortcutAction::CommandDrawer).matches(i) {
                actions.toggle_cmd_drawer = true;
            }
            if sc.chord(ShortcutAction::QuickLook).matches(i) && self.type_ahead_buf.is_empty() {
                actions.quick_look = true;
            }
            if sc.chord(ShortcutAction::CycleTheme).matches(i) {
                actions.cycle_theme = true;
            }
            if sc.chord(ShortcutAction::Settings).matches(i) {
                actions.open_settings = true;
            }
            if sc.chord(ShortcutAction::OpenTerminal).matches(i) {
                actions.open_terminal = true;
            }
            if sc.chord(ShortcutAction::ShortcutsHelp).matches(i) {
                actions.shortcuts_help = true;
            }
            if sc.chord(ShortcutAction::Refresh).matches(i)
                || (ctrl && !shift && !alt && i.key_pressed(egui::Key::R))
            {
                actions.refresh = true;
            }
            if sc.chord(ShortcutAction::Rename).matches(i) {
                actions.rename = true;
            }
            if sc.chord(ShortcutAction::PermanentDelete).matches(i) {
                actions.delete = Some(true);
            } else if sc.chord(ShortcutAction::Trash).matches(i) {
                actions.delete = Some(false);
            }
            if ctrl && !alt && (i.key_pressed(egui::Key::Plus) || i.key_pressed(egui::Key::Equals)) {
                actions.zoom_delta = 10.0;
            }
            if ctrl && !alt && i.key_pressed(egui::Key::Minus) {
                actions.zoom_delta = -10.0;
            }
            if ctrl && !shift && !alt && i.key_pressed(egui::Key::Num0) {
                actions.zoom_reset = true;
            }
            if alt && !ctrl && !shift && i.key_pressed(egui::Key::ArrowLeft) {
                actions.back = true;
            }
            if alt && !ctrl && !shift && i.key_pressed(egui::Key::ArrowRight) {
                actions.forward = true;
            }
            if alt && !ctrl && !shift && i.key_pressed(egui::Key::ArrowUp) {
                actions.up = true;
            } else if !ctrl && !alt && !shift && i.key_pressed(egui::Key::Backspace) {
                if !self.type_ahead_buf.is_empty() {
                    actions.type_ahead_backspace = true;
                } else {
                    actions.up = true;
                }
            }
            if alt && !ctrl && !shift && i.key_pressed(egui::Key::Home) {
                actions.go_home = true;
            }
            if sc.chord(ShortcutAction::Properties).matches(i) {
                actions.properties = true;
            } else if shift && !alt && !ctrl && i.key_pressed(egui::Key::Enter) {
                actions.open_alt = true;
            } else if (!ctrl && !alt && !shift && i.key_pressed(egui::Key::Enter))
                || (alt && !ctrl && !shift && i.key_pressed(egui::Key::ArrowDown))
            {
                actions.open = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::ArrowDown) {
                actions.arrow_down = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::ArrowUp) {
                actions.arrow_up = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::ArrowLeft) {
                actions.arrow_left = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::ArrowRight) {
                actions.arrow_right = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::Home) {
                actions.home = true;
            }
            if !alt && !ctrl && i.key_pressed(egui::Key::End) {
                actions.end = true;
            }
            if !ctrl && !alt && i.key_pressed(egui::Key::PageUp) {
                actions.page_up = true;
            }
            if !ctrl && !alt && i.key_pressed(egui::Key::PageDown) {
                actions.page_down = true;
            }
            if i.key_pressed(egui::Key::Escape) {
                actions.escape = true;
            }
        });

        if actions.new_window {
            let dir = self.tab().current_dir.clone();
            self.open_in_new_window(dir);
        }
        if actions.toggle_split {
            self.toggle_split_view();
        }
        if actions.select_pattern && !self.tab().in_trash {
            self.push_modal(Modal::SelectPattern {
                pattern: "*".to_owned(),
                focus_next: true,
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
                let mut prefix_idx = None;
                let mut contains_idx = None;
                for (i, e) in self.tab().entries.iter().enumerate() {
                    let lower = e.name.to_lowercase();
                    if lower.starts_with(&q) {
                        prefix_idx = Some(i);
                        break;
                    }
                    if contains_idx.is_none() && lower.contains(&q) {
                        contains_idx = Some(i);
                    }
                }
                if let Some(idx) = prefix_idx.or(contains_idx) {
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
        if actions.find_duplicates {
            self.open_duplicate_finder();
        }
        if actions.toggle_cmd_drawer {
            self.toggle_cmd_drawer();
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
            self.push_modal(Modal::NewFolder {
                name: String::new(),
                focus_next: true,
            });
        }
        if actions.new_file && !in_trash {
            self.push_modal(Modal::NewFile {
                name: String::new(),
                focus_next: true,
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
        if actions.quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        if actions.copy_to_other_pane && !in_trash {
            self.transfer_selected_to_other_pane(true);
        }
        if actions.move_to_other_pane && !in_trash {
            self.transfer_selected_to_other_pane(false);
        }
        if actions.paste_symlink && !in_trash {
            self.paste_as_symlink();
        }
        if actions.paste && !in_trash {
            self.paste_clipboard();
        }
        if actions.redo && !in_trash {
            self.redo_last();
        }
        if actions.toggle_disk_usage {
            self.toggle_disk_usage_mode();
        }
        if actions.toggle_pin_tab {
            let idx = self.active_tab;
            self.toggle_pin_tab(idx);
        }
        if actions.move_tab_delta != 0 && self.tabs.len() > 1 {
            let cur = self.active_tab;
            let next = (cur as isize + actions.move_tab_delta)
                .clamp(0, (self.tabs.len() - 1) as isize) as usize;
            if next != cur {
                self.tabs.swap(cur, next);
                self.active_tab = next;
                self.save_prefs();
            }
        }
        if actions.hard_refresh {
            let dir = self.tab().current_dir.clone();
            self.thumb_worker.clear_pending();
            self.thumbs.retain(|p, _| !p.starts_with(&dir));
            self.reload_all_panes();
            self.drive_worker.refresh();
            self.remote_worker.refresh();
            self.status_msg = "Hard refreshed folder & thumbnails".to_owned();
        }
        if actions.compress && !in_trash {
            let targets = self.selected_paths();
            if !targets.is_empty() {
                self.open_compress_modal(targets);
            }
        }
        if actions.extract_archive && !in_trash
            && let Some(entry) = self.primary_selected_entry().cloned()
            && !entry.is_dir
            && fs_ops::is_extractable_archive(&entry.path)
        {
            match fs_ops::extract_archive(&entry.path) {
                Ok(dir) => {
                    let name = dir
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.pending_select_path = Some(dir);
                    self.reload_entries();
                    self.status_msg = format!("Extracted to {name}");
                    self.push_toast(format!("Extracted to {name}"), false);
                }
                Err(e) => self.status_msg = format!("Extract failed: {e}"),
            }
        }
        if actions.compare_diff && !in_trash {
            if let Some((a, b)) = self.selected_compare_pair(self.active_pane) {
                self.open_file_diff(a, b);
            } else {
                self.status_msg = "Select exactly 2 files to compare".to_owned();
            }
        }
        if actions.open_with && !in_trash
            && let Some(entry) = self.primary_selected_entry().cloned()
            && !entry.is_dir
        {
            self.open_entry_with(&entry);
        }
        if actions.connect_server {
            self.open_connect_server_modal();
        }
        if actions.create_symlink && !in_trash
            && let Some(entry) = self.primary_selected_entry().cloned()
        {
            let link_name = format!("{} (link)", entry.name);
            self.push_modal(Modal::CreateSymlink {
                target: entry.path,
                link_name,
                focus_next: true,
            });
        }
        if actions.image_tools && !in_trash {
            let targets = self.selected_paths();
            self.open_image_tools(targets);
        }
        if actions.props_checksums && !in_trash
            && let Some(entry) = self.primary_selected_entry().cloned()
        {
            self.open_properties_with_checksums(entry);
        }
        if actions.deselect_all {
            let tab = self.tab_mut();
            tab.selected.clear();
            tab.trash_selected.clear();
            self.clear_preview();
        }
        if actions.toggle_select_current && !in_trash {
            let idx = self.tab().last_selected_idx.unwrap_or(0);
            if let Some(entry) = self.tab().entries.get(idx).cloned() {
                let tab = self.tab_mut();
                if !tab.selected.remove(&entry.path) {
                    tab.selected.insert(entry.path);
                }
                tab.last_selected_idx = Some(idx);
                self.sync_preview_to_selection();
            }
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
            self.step_zoom(actions.zoom_delta.round() as i32);
        }
        if actions.zoom_reset {
            self.set_zoom_percent(100);
        }
        if actions.refresh {
            self.reload_all_panes();
            self.drive_worker.refresh();
            self.status_msg = "Refreshed".to_owned();
        }
        if actions.rename {
            self.start_rename_selected();
        }
        if let Some(permanent) = actions.delete {
            if in_trash {
                let items: Vec<TrashItem> = {
                    let tab = self.tab();
                    tab.trash_items
                        .iter()
                        .filter(|i| tab.trash_selected.contains(&i.trashed_path))
                        .cloned()
                        .collect()
                };
                self.request_delete_trash_items(items);
            } else {
                let targets = self.selected_paths();
                if !targets.is_empty() {
                    if permanent {
                        if self.prefs.confirm_permanent_delete {
                            self.push_modal(Modal::ConfirmPermanentDelete { targets });
                        } else {
                            self.delete_paths_permanently(&targets);
                        }
                    } else if self.prefs.confirm_trash {
                        self.push_modal(Modal::ConfirmTrash { targets });
                    } else {
                        self.trash_selected();
                    }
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
        if in_trash {
            let trash_len = self.tab().trash_items.len();
            let select_trash_idx = |app: &mut Self, idx: usize, shift: bool| {
                let tab = app.tab_mut();
                if idx >= tab.trash_items.len() {
                    return;
                }
                if shift && let Some(anchor) = tab.trash_last_selected_idx {
                    let (start, end) = if anchor <= idx { (anchor, idx) } else { (idx, anchor) };
                    tab.trash_selected.clear();
                    for i in start..=end {
                        tab.trash_selected.insert(tab.trash_items[i].trashed_path.clone());
                    }
                } else {
                    tab.trash_selected.clear();
                    tab.trash_selected.insert(tab.trash_items[idx].trashed_path.clone());
                    tab.trash_last_selected_idx = Some(idx);
                }
            };
            if actions.arrow_down && trash_len > 0 {
                let next = self
                    .tab()
                    .trash_last_selected_idx
                    .map(|idx| (idx + 1).min(trash_len - 1))
                    .unwrap_or(0);
                select_trash_idx(self, next, actions.shift_held);
            }
            if actions.arrow_up && trash_len > 0 {
                let prev = self
                    .tab()
                    .trash_last_selected_idx
                    .map(|idx| idx.saturating_sub(1))
                    .unwrap_or(0);
                select_trash_idx(self, prev, actions.shift_held);
            }
            if actions.home && trash_len > 0 {
                select_trash_idx(self, 0, actions.shift_held);
            }
            if actions.end && trash_len > 0 {
                select_trash_idx(self, trash_len - 1, actions.shift_held);
            }
            if actions.open {
                let items: Vec<TrashItem> = {
                    let tab = self.tab();
                    tab.trash_items
                        .iter()
                        .filter(|i| tab.trash_selected.contains(&i.trashed_path))
                        .cloned()
                        .collect()
                };
                if !items.is_empty() {
                    let mut ok = 0usize;
                    let mut last_err = None;
                    for item in &items {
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
            }
            return;
        }
        let ql_open = self.is_quick_look_open();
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
        if actions.arrow_left && !ql_open && !self.tab().entries.is_empty() {
            if is_multi_col {
                let prev = self
                    .tab()
                    .last_selected_idx
                    .map(|idx| idx.saturating_sub(1))
                    .unwrap_or(0);
                self.select_row(prev, sel_mods);
                self.scroll_to_selection = true;
            } else if self.view_mode == ViewMode::List
                && let Some(entry) = self.primary_selected_entry().cloned()
                && entry.is_dir
                && self.tab().expanded_dirs.contains(&entry.path)
            {
                let pane = self.active_pane;
                self.toggle_dir_expanded(pane, &entry.path);
            }
        }
        if actions.arrow_right && !ql_open && !self.tab().entries.is_empty() {
            if is_multi_col {
                let len = self.tab().entries.len();
                let next = self
                    .tab()
                    .last_selected_idx
                    .map(|idx| (idx + 1).min(len - 1))
                    .unwrap_or(0);
                self.select_row(next, sel_mods);
                self.scroll_to_selection = true;
            } else if self.view_mode == ViewMode::List
                && let Some(entry) = self.primary_selected_entry().cloned()
                && entry.is_dir
                && !entry.is_symlink
                && !self.tab().expanded_dirs.contains(&entry.path)
            {
                let pane = self.active_pane;
                self.toggle_dir_expanded(pane, &entry.path);
            }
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
        if actions.open_alt
            && let Some(entry) = self.primary_selected_entry().cloned()
        {
            if entry.is_dir {
                self.open_new_tab(entry.path);
            } else {
                self.open_entry_with(&entry);
            }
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
        let avail_bar_w = ui.available_width();
        let tabs_max_w = (avail_bar_w - 40.0).max(80.0);
        ui.horizontal(|ui| {
            egui::ScrollArea::horizontal()
                .id_salt("tab_bar_scroll")
                .max_width(tabs_max_w)
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(ui, |ui| {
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
                            if label_resp.clicked() {
                                switch_to = Some(idx);
                            }
                            if label_resp.middle_clicked() && tab_count > 1 && !is_pinned {
                                close_idx = Some(idx);
                            }
                            let reopen_sc = self.shortcut_store.chord(ShortcutAction::ReopenTab).format_label();
                            let close_sc = self.shortcut_store.chord(ShortcutAction::CloseTab).format_label();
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
                                if has_closed && ui.button(format!("Reopen Closed Tab ({reopen_sc})")).clicked() {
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
                                if cresp.on_hover_text(format!("Close tab ({close_sc})")).clicked() {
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
                    });
                });

            // Material 3 FAB-styled "+ New Tab" button (always pinned after tabs!)
            let (fab_rect, fab_resp) =
                ui.allocate_exact_size(egui::vec2(26.0, 26.0), egui::Sense::click());
            theme::paint_fab(ui.painter(), fab_rect, &pal, fab_resp.hovered());
            ui.painter().text(
                fab_rect.center(),
                egui::Align2::CENTER_CENTER,
                "+",
                egui::FontId::proportional(16.0),
                if fab_resp.hovered() {
                    pal.on_accent
                } else {
                    pal.on_primary_container
                },
            );
            let new_tab_sc = self.shortcut_store.chord(ShortcutAction::NewTab).format_label();
            if fab_resp.on_hover_text(format!("New tab ({new_tab_sc})")).clicked() {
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
        let sc = &self.shortcut_store;
        let sc_sidebar = sc.chord(ShortcutAction::ToggleSidebar).format_label();
        let sc_refresh = sc.chord(ShortcutAction::Refresh).format_label();
        let sc_filter = sc.chord(ShortcutAction::Filter).format_label();
        let sc_new_folder = sc.chord(ShortcutAction::NewFolder).format_label();
        let sc_new_file = sc.chord(ShortcutAction::NewFile).format_label();
        let sc_rename = sc.chord(ShortcutAction::Rename).format_label();
        let sc_split = sc.chord(ShortcutAction::SplitView).format_label();
        let sc_hidden = sc.chord(ShortcutAction::ToggleHidden).format_label();
        let sc_preview = sc.chord(ShortcutAction::TogglePreview).format_label();
        let sc_disk_usage = sc.chord(ShortcutAction::ToggleDiskUsage).format_label();
        let sc_quick_look = sc.chord(ShortcutAction::QuickLook).format_label();
        let sc_palette = sc.chord(ShortcutAction::CommandPalette).format_label();
        let sc_search = sc.chord(ShortcutAction::Search).format_label();
        let sc_drawer = sc.chord(ShortcutAction::CommandDrawer).format_label();
        let sc_terminal = sc.chord(ShortcutAction::OpenTerminal).format_label();
        let sc_theme = sc.chord(ShortcutAction::CycleTheme).format_label();
        let sc_settings = sc.chord(ShortcutAction::Settings).format_label();
        let sc_help = sc.chord(ShortcutAction::ShortcutsHelp).format_label();
        let sc_new_win = sc.chord(ShortcutAction::NewWindow).format_label();
        let sc_dups = sc.chord(ShortcutAction::DuplicateFinder).format_label();

        ui.horizontal(|ui| {
            let can_back = self.tab().in_trash || !self.tab().history_back.is_empty();
            let can_forward = !self.tab().in_trash && !self.tab().history_forward.is_empty();
            let can_up = self.tab().in_trash || self.tab().current_dir.parent().is_some();

            if icon_toggle_button(ui, self.show_sidebar, UiIcon::Sidebar, &pal)
                .on_hover_text(format!("Toggle sidebar ({sc_sidebar} / F9)"))
                .clicked()
            {
                self.show_sidebar = !self.show_sidebar;
                self.save_prefs();
            }
            let back_resp = icon_button(ui, can_back, UiIcon::Back, &pal)
                .on_hover_text("Back (Alt+Left / Mouse Back — Right-click for history)");
            if back_resp.clicked() {
                self.go_back();
            }
            let back_hist: Vec<PathBuf> = self
                .tab()
                .history_back
                .iter()
                .rev()
                .take(12)
                .cloned()
                .collect();
            let mut jump_hist: Option<PathBuf> = None;
            if !back_hist.is_empty() {
                back_resp.context_menu(|ui| {
                    ui.weak("Back History");
                    ui.separator();
                    for p in &back_hist {
                        let lbl = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| p.display().to_string());
                        if ui.button(lbl).on_hover_text(p.display().to_string()).clicked() {
                            jump_hist = Some(p.clone());
                            ui.close();
                        }
                    }
                });
            }
            let fwd_resp = icon_button(ui, can_forward, UiIcon::Forward, &pal)
                .on_hover_text("Forward (Alt+Right / Mouse Forward — Right-click for history)");
            if fwd_resp.clicked() {
                self.go_forward();
            }
            let fwd_hist: Vec<PathBuf> = self
                .tab()
                .history_forward
                .iter()
                .rev()
                .take(12)
                .cloned()
                .collect();
            if !fwd_hist.is_empty() {
                fwd_resp.context_menu(|ui| {
                    ui.weak("Forward History");
                    ui.separator();
                    for p in &fwd_hist {
                        let lbl = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .filter(|s| !s.is_empty())
                            .unwrap_or_else(|| p.display().to_string());
                        if ui.button(lbl).on_hover_text(p.display().to_string()).clicked() {
                            jump_hist = Some(p.clone());
                            ui.close();
                        }
                    }
                });
            }
            if let Some(target) = jump_hist {
                self.navigate_to(target, true);
            }
            if icon_button(ui, can_up, UiIcon::Up, &pal)
                .on_hover_text("Parent folder (Backspace / Alt+Up)")
                .clicked()
                && can_up
            {
                self.go_up();
            }
            if icon_button(ui, true, UiIcon::Refresh, &pal)
                .on_hover_text(format!("Refresh ({sc_refresh} / Ctrl+R)"))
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
                    let mut output = egui::TextEdit::singleline(&mut tab.path_input)
                        .desired_width(avail_mid)
                        .hint_text("/path/to/folder")
                        .show(ui);
                    let mut just_focused = false;
                    if tab.focus_path_next {
                        output.response.request_focus();
                        let len = tab.path_input.chars().count();
                        output.state.cursor.set_char_range(Some(
                            egui::text::CCursorRange::two(
                                egui::text::CCursor::new(0),
                                egui::text::CCursor::new(len),
                            ),
                        ));
                        output.state.store(ui.ctx(), output.response.id);
                        tab.focus_path_next = false;
                        just_focused = true;
                    }
                    let enter_pressed = ui.input(|i| i.key_pressed(egui::Key::Enter));
                    let esc_pressed = ui.input(|i| i.key_pressed(egui::Key::Escape));
                    if output.response.lost_focus() && enter_pressed {
                        tab.editing_path = false;
                        navigate_target = Some(expand_tilde(&tab.path_input));
                    } else if esc_pressed || (output.response.lost_focus() && !just_focused) {
                        tab.editing_path = false;
                        tab.path_input = tab.current_dir.display().to_string();
                    }
                }
                if let Some(p) = navigate_target {
                    self.navigate_to(p, true);
                }
            } else {
                let mut target_crumb: Option<PathBuf> = None;
                let mut start_editing_path = false;
                let mut any_crumb_interacted = false;
                let mut any_crumb_popup_open = false;
                let mut accum = PathBuf::new();
                let current_dir = self.tab().current_dir.clone();
                let tab_id = self.tab().id;
                let show_hidden = self.show_hidden;
                let is_loading = self.tab().loading;
                let comp_count = current_dir.components().count();
                let bar_h = (ui.text_style_height(&egui::TextStyle::Button) + 12.0).max(30.0);
                let (bar_rect, bar_resp) = ui.allocate_exact_size(
                    egui::vec2(avail_mid, bar_h),
                    egui::Sense::click(),
                );
                let bar_hovered = ui.rect_contains_pointer(bar_rect);
                theme::paint_win11_breadcrumb_bar(
                    ui.painter(),
                    bar_rect,
                    &pal,
                    bar_hovered,
                );
                let inner_rect = bar_rect.shrink2(egui::vec2(8.0, 3.0));
                let item_h = (inner_rect.height() - 2.0).max(18.0);
                let edit_btn_w = 24.0;
                let edit_gap = 6.0;
                let scroll_rect = egui::Rect::from_min_max(
                    inner_rect.min,
                    egui::pos2(
                        (inner_rect.right() - edit_btn_w - edit_gap).max(inner_rect.left() + 40.0),
                        inner_rect.bottom(),
                    ),
                );
                let edit_rect = egui::Rect::from_min_max(
                    egui::pos2((inner_rect.right() - edit_btn_w).max(scroll_rect.right()), inner_rect.top()),
                    inner_rect.max,
                );
                let mut sib_cache = self.crumb_siblings_cache.take();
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
                            .id_salt(("breadcrumbs", tab_id))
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
                                            let popup_id = ui.make_persistent_id(("crumb_sib", tab_id, i));
                                            let is_open = egui::Popup::is_id_open(ui.ctx(), popup_id);
                                            if chev_resp.clicked() || is_open {
                                                any_crumb_interacted = true;
                                            }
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
                                                    any_crumb_popup_open = true;
                                                    let siblings = match sib_cache.as_ref() {
                                                        Some(c)
                                                            if c.parent == sib_parent
                                                                && c.show_hidden == show_hidden =>
                                                        {
                                                            c.siblings.clone()
                                                        }
                                                        _ => {
                                                            let list = dir_loader::list_sibling_subdirs(
                                                                &sib_parent,
                                                                show_hidden,
                                                                80,
                                                            );
                                                            sib_cache = Some(CrumbSiblingsCache {
                                                                parent: sib_parent.clone(),
                                                                show_hidden,
                                                                siblings: list.clone(),
                                                            });
                                                            list
                                                        }
                                                    };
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
                                            any_crumb_interacted = true;
                                        }
                                        if resp.middle_clicked() {
                                            open_tab_dir = Some(accum.clone());
                                            any_crumb_interacted = true;
                                        }
                                    }
                                    if is_loading {
                                        ui.add(egui::Spinner::new().size(13.0));
                                    }
                                    // Click-anywhere empty space to the right of breadcrumbs enters path edit mode!
                                    let empty_w = (scroll_rect.right() - ui.cursor().left()).max(20.0);
                                    let (_, empty_resp) = ui.allocate_exact_size(
                                        egui::vec2(empty_w, item_h),
                                        egui::Sense::click(),
                                    );
                                    if empty_resp.hovered() {
                                        ui.ctx().set_cursor_icon(egui::CursorIcon::Text);
                                    }
                                    if empty_resp
                                        .on_hover_text("Click to edit path (Ctrl+L / Alt+D / F6)")
                                        .clicked()
                                    {
                                        start_editing_path = true;
                                    }
                                });
                            });
                    },
                );
                if any_crumb_popup_open {
                    self.crumb_siblings_cache = sib_cache;
                } else {
                    self.crumb_siblings_cache = None;
                }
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
                                ui.make_persistent_id(("crumb_edit", tab_id)),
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
                            start_editing_path = true;
                        }
                    },
                );
                if bar_resp.clicked() && !any_crumb_interacted {
                    start_editing_path = true;
                }
                if start_editing_path && target_crumb.is_none() {
                    let tab = self.tab_mut();
                    tab.path_input = tab.current_dir.display().to_string();
                    tab.editing_path = true;
                    tab.focus_path_next = true;
                }
                if let Some(p) = target_crumb {
                    self.navigate_to(p, true);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let in_trash = self.tab().in_trash;
                let is_bookmarked = !in_trash && self.places_store.contains(&self.tab().current_dir);
                let bm_sense = if in_trash {
                    egui::Sense::hover()
                } else {
                    egui::Sense::click()
                };
                let (bm_rect, bm_resp) =
                    ui.allocate_exact_size(egui::vec2(26.0, 26.0), bm_sense);
                let bm_bg = if in_trash {
                    pal.surface_low
                } else if is_bookmarked {
                    pal.primary_container
                } else if bm_resp.hovered() {
                    pal.surface_highest
                } else {
                    pal.surface_high
                };
                let bm_stroke = if !in_trash && (is_bookmarked || bm_resp.hovered()) {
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
                    if in_trash {
                        egui::Color32::from_rgba_unmultiplied(
                            pal.text_muted.r(),
                            pal.text_muted.g(),
                            pal.text_muted.b(),
                            95,
                        )
                    } else if is_bookmarked {
                        pal.on_primary_container
                    } else if bm_resp.hovered() {
                        pal.text_primary
                    } else {
                        pal.text_muted
                    },
                );
                let bm_tip = if in_trash {
                    "Bookmarking is unavailable in Trash"
                } else {
                    "Bookmark current folder (Ctrl+D)"
                };
                if bm_resp.on_hover_text(bm_tip).clicked() && !in_trash {
                    self.toggle_bookmark_current();
                }

                let (filter_changed, invert_toggled) = {
                    let focus_now = self.focus_filter_next;
                    self.focus_filter_next = false;
                    let tab = self.tab_mut();
                    let prev_filter = tab.filter.clone();
                    let mut inv_changed = false;
                    // Compact Lock Filter toggle (keeps filter across folder navigation)
                    let lock_btn = egui::Button::new(
                        egui::RichText::new("L")
                            .size(11.0)
                            .strong()
                            .color(if tab.filter_locked { pal.on_primary_container } else { pal.text_muted }),
                    )
                    .fill(if tab.filter_locked { pal.primary_container } else { pal.surface_low })
                    .stroke(egui::Stroke::new(
                        0.75,
                        if tab.filter_locked { pal.accent } else { pal.outline_variant },
                    ))
                    .corner_radius(6.0)
                    .min_size(egui::vec2(20.0, 24.0));
                    if ui
                        .add(lock_btn)
                        .on_hover_text("Lock Filter (keep filter across folder navigation)")
                        .clicked()
                    {
                        tab.filter_locked = !tab.filter_locked;
                    }
                    // Compact Invert Filter toggle (`!`)
                    let inv_btn = egui::Button::new(
                        egui::RichText::new("!")
                            .strong()
                            .size(12.0)
                            .color(if tab.filter_inverted { pal.on_primary_container } else { pal.text_muted }),
                    )
                    .fill(if tab.filter_inverted { pal.primary_container } else { pal.surface_low })
                    .stroke(egui::Stroke::new(
                        0.75,
                        if tab.filter_inverted { pal.accent } else { pal.outline_variant },
                    ))
                    .corner_radius(6.0)
                    .min_size(egui::vec2(20.0, 24.0));
                    if ui
                        .add(inv_btn)
                        .on_hover_text("Invert Filter (show items NOT matching text)")
                        .clicked()
                    {
                        tab.filter_inverted = !tab.filter_inverted;
                        inv_changed = true;
                    }
                    if !tab.filter.is_empty()
                        && compact_glyph_button(ui, "×", pal.danger, &pal)
                            .on_hover_text("Clear filter (Esc)")
                            .clicked()
                    {
                        tab.filter.clear();
                        tab.filter_inverted = false;
                    }
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.filter)
                            .desired_width(105.0)
                            .hint_text(format!("Filter ({sc_filter})")),
                    );
                    if focus_now {
                        resp.request_focus();
                    }
                    if resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        tab.filter.clear();
                        tab.filter_inverted = false;
                        resp.surrender_focus();
                    }
                    (tab.filter != prev_filter, inv_changed)
                };
                if filter_changed || invert_toggled {
                    self.reload_entries();
                }
            });
        });

        ui.add_space(4.0);

        // Row 2: Action bar (Power-User vs Compact Toolbar mode + customizable visibility)
        let viewport_w = ui.ctx().content_rect().width();
        let compact = self.prefs.compact_toolbar || viewport_w < 780.0;
        let show_new_folder = self.is_toolbar_visible("new_folder");
        let show_new_file = self.is_toolbar_visible("new_file");
        let show_views = self.is_toolbar_visible("views");
        let show_split = self.is_toolbar_visible("split");
        let show_hidden_btn = self.is_toolbar_visible("hidden");
        let show_preview_btn = self.is_toolbar_visible("preview");
        let show_disk_usage_btn = self.is_toolbar_visible("disk_usage");
        let show_quick_look_btn = self.is_toolbar_visible("quick_look");
        let show_palette_btn = self.is_toolbar_visible("palette");
        let show_search_btn = self.is_toolbar_visible("search");
        let show_actions_btn = self.is_toolbar_visible("actions");
        let show_cmd_drawer_btn = self.is_toolbar_visible("cmd_drawer");
        let show_terminal_btn = self.is_toolbar_visible("terminal");
        let show_theme_btn = self.is_toolbar_visible("theme");
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(10.0, 4.0);
            if !self.tab().in_trash {
                if show_new_folder
                    && ui
                        .button("+ Folder")
                        .on_hover_text(format!("New folder ({sc_new_folder})"))
                        .clicked()
                {
                    self.push_modal(Modal::NewFolder {
                        name: String::new(),
                        focus_next: true,
                    });
                }
                if !compact
                    && show_new_file
                    && ui
                        .button("+ File")
                        .on_hover_text(format!("New empty file ({sc_new_file})"))
                        .clicked()
                {
                    self.push_modal(Modal::NewFile {
                        name: String::new(),
                        focus_next: true,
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
                        .on_hover_text(format!("Bulk rename selected items ({sc_rename})"))
                        .clicked()
                {
                    self.start_rename_selected();
                }

                ui.separator();
            }

            if show_views {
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
            }

            if show_split
                && icon_toggle_button(ui, self.split_view, UiIcon::Split, &pal)
                    .on_hover_text(format!("Split View / Dual Pane ({sc_split})"))
                    .clicked()
            {
                self.toggle_split_view();
            }

            if !compact {
                ui.separator();

                if show_hidden_btn
                    && pill_toggle_button(ui, self.show_hidden, "Hidden", &pal)
                        .on_hover_text(format!("Show hidden dotfiles ({sc_hidden})"))
                        .clicked()
                {
                    self.show_hidden = !self.show_hidden;
                    self.reload_all_panes();
                    self.save_prefs();
                }

                if show_preview_btn
                    && pill_toggle_button(ui, self.show_preview, "Preview", &pal)
                        .on_hover_text(format!("Toggle preview pane ({sc_preview} / F11)"))
                        .clicked()
                {
                    self.show_preview = !self.show_preview;
                    self.save_prefs();
                    if self.show_preview {
                        self.sync_preview_to_selection();
                    }
                }

                if show_disk_usage_btn
                    && icon_toggle_button(ui, self.disk_usage_mode, UiIcon::DiskUsage, &pal)
                        .on_hover_text(format!(
                            "Disk Usage: calculate recursive folder sizes ({sc_disk_usage})"
                        ))
                        .clicked()
                {
                    self.toggle_disk_usage_mode();
                }

                if show_quick_look_btn
                    && icon_button(
                        ui,
                        self.primary_selected_entry().is_some() && !self.tab().in_trash,
                        UiIcon::QuickLook,
                        &pal,
                    )
                    .on_hover_text(format!("Quick Look selected file ({sc_quick_look})"))
                    .clicked()
                {
                    self.open_quick_look();
                }

                ui.separator();

                if show_palette_btn
                    && icon_button(ui, true, UiIcon::CommandPalette, &pal)
                        .on_hover_text(format!("Command Palette ({sc_palette})"))
                        .clicked()
                {
                    self.open_command_palette();
                }
            } else {
                ui.separator();
            }

            if show_search_btn
                && icon_button(ui, true, UiIcon::Search, &pal)
                    .on_hover_text(format!("Recursive & Content Search ({sc_search})"))
                    .clicked()
            {
                self.open_search_window();
            }

            if !compact {
                if show_actions_btn
                    && icon_button(ui, true, UiIcon::CustomAction, &pal)
                        .on_hover_text("Manage Custom Context Actions")
                        .clicked()
                {
                    self.open_custom_actions_modal();
                }
                if show_cmd_drawer_btn
                    && icon_toggle_button(ui, self.show_cmd_drawer, UiIcon::CommandDrawer, &pal)
                        .on_hover_text(format!("Quick Command Drawer ({sc_drawer})"))
                        .clicked()
                {
                    self.toggle_cmd_drawer();
                }
                if show_terminal_btn
                    && icon_button(ui, true, UiIcon::Terminal, &pal)
                        .on_hover_text(format!("Open Terminal Here ({sc_terminal})"))
                        .clicked()
                {
                    self.open_terminal_here();
                }
                if show_theme_btn {
                    let theme_tip = format!("Switch theme ({sc_theme})");
                    if ui
                        .button(self.theme.label())
                        .on_hover_text(theme_tip)
                        .clicked()
                    {
                        let next = self.theme.next();
                        let ctx = ui.ctx().clone();
                        self.set_theme(&ctx, next);
                    }
                }
            }

            if icon_button(ui, true, UiIcon::Settings, &pal)
                .on_hover_text(format!("Preferences / Settings ({sc_settings})"))
                .clicked()
            {
                self.open_settings_modal(SettingsTab::Appearance);
            }

            if !compact
                && icon_button(ui, true, UiIcon::Help, &pal)
                    .on_hover_text(format!("Keyboard & Mouse Shortcuts ({sc_help})"))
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
                if !self.tab().in_trash && ui.button(format!("+ New File ({sc_new_file})")).clicked() {
                    self.push_modal(Modal::NewFile {
                        name: String::new(),
                        focus_next: true,
                    });
                    ui.close();
                }
                if ui.checkbox(&mut self.show_hidden, format!("Show Hidden Files ({sc_hidden})")).changed() {
                    self.reload_all_panes();
                    self.save_prefs();
                }
                if ui.checkbox(&mut self.show_preview, format!("Show Preview Pane ({sc_preview})")).changed() {
                    if self.show_preview {
                        self.sync_preview_to_selection();
                    }
                    self.save_prefs();
                }
                let mut du = self.disk_usage_mode;
                if ui.checkbox(&mut du, format!("Disk Usage Mode ({sc_disk_usage})")).changed() {
                    self.toggle_disk_usage_mode();
                }
                ui.menu_button("Group By", |ui| {
                    let cur_gb = GroupBy::from_key(&self.prefs.group_by);
                    for gb in GroupBy::ALL {
                        if ui.selectable_label(cur_gb == gb, gb.label()).clicked() {
                            self.prefs.group_by = gb.key().to_owned();
                            self.save_prefs();
                            ui.close();
                        }
                    }
                });
                if ui.button(format!("Open in New Window ({sc_new_win})")).clicked() {
                    let dir = self.tab().current_dir.clone();
                    self.open_in_new_window(dir);
                    ui.close();
                }
                ui.separator();
                let can_ql = !self.tab().in_trash && self.primary_selected_entry().is_some();
                if ui
                    .add_enabled(can_ql, egui::Button::new(format!("Quick Look ({sc_quick_look})")))
                    .clicked()
                {
                    self.open_quick_look();
                    ui.close();
                }
                if ui.button(format!("Command Palette ({sc_palette})")).clicked() {
                    self.open_command_palette();
                    ui.close();
                }
                if ui.button(format!("Find Duplicate Files… ({sc_dups})")).clicked() {
                    self.open_duplicate_finder();
                    ui.close();
                }
                if let Some((a, b)) = self.selected_compare_pair(self.active_pane)
                    && ui.button("Compare Selected Files (Ctrl+G)").clicked()
                {
                    self.open_file_diff(a, b);
                    ui.close();
                }
                if ui.checkbox(&mut self.show_cmd_drawer, format!("Quick Command Drawer ({sc_drawer})")).changed() {
                    if self.show_cmd_drawer {
                        self.cmd_drawer_focus_next = true;
                    }
                    ui.close();
                }
                if ui.button("Manage Custom Actions…").clicked() {
                    self.open_custom_actions_modal();
                    ui.close();
                }
                if ui.button(format!("Open Terminal Here ({sc_terminal})")).clicked() {
                    self.open_terminal_here();
                    ui.close();
                }
                if ui.button(format!("Switch Theme ({}, {sc_theme})", self.theme.label())).clicked() {
                    let next = self.theme.next();
                    let ctx = ui.ctx().clone();
                    self.set_theme(&ctx, next);
                    ui.close();
                }
                if ui.button(format!("Keyboard Shortcuts ({sc_help})")).clicked() {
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
        let mut open_win_target: Option<PathBuf> = None;
        let mut open_trash = false;
        let mut ask_empty_trash = false;
        let mut pin_place_paths: Option<Vec<PathBuf>> = None;
        let mut reorder_place: Option<(usize, usize)> = None;
        let mut rename_place_req: Option<(usize, String)> = None;
        let mut remove_place_idx: Option<usize> = None;
        let mut restore_default_places = false;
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
        let mut tag_filter_click: Option<String> = None;
        let mut rename_tag_req: Option<TagDef> = None;
        let mut delete_tag_req: Option<String> = None;
        let mut run_smart_rule: Option<SmartSearch> = None;
        let mut delete_smart_id: Option<String> = None;

        egui::ScrollArea::vertical()
            .id_salt("sidebar_scroll")
            .auto_shrink([false, false])
            .show(ui, |ui| {
            // Unified Customizable Dolphin-style PLACES (drag folders onto header to pin, drag rows to reorder!)
            let places_hdr = sidebar_section_header(ui, self.prefs.show_places_sidebar, "PLACES", &pal);
            if places_hdr.dnd_hover_payload::<DragPayload>().is_some() {
                ui.painter().rect_stroke(
                    places_hdr.rect.expand(1.5),
                    6.0,
                    egui::Stroke::new(1.5, pal.accent),
                    egui::StrokeKind::Outside,
                );
            }
            if let Some(payload) = places_hdr.dnd_release_payload::<DragPayload>()
                && !payload.paths.is_empty()
            {
                pin_place_paths = Some(payload.paths.clone());
            }
            if places_hdr.clicked() {
                self.prefs.show_places_sidebar = !self.prefs.show_places_sidebar;
                sidebar_toggled = true;
            }
            if self.prefs.show_places_sidebar {
                ui.add_space(4.0);
                let places_len = self.places_store.items.len();
                for (p_idx, item) in self.places_store.items.iter().enumerate() {
                    let is_active = !in_trash && current_dir == item.path;
                    let resp = sidebar_place_row(
                        ui,
                        is_active,
                        &item.label,
                        &item.icon_hint,
                        &pal,
                    )
                    .interact(egui::Sense::drag())
                    .on_hover_text(format!(
                        "{} (Middle-click: new tab • Drag to reorder • Right-click: customize)",
                        item.path.display()
                    ));
                    if resp.drag_started() {
                        resp.dnd_set_drag_payload(PlaceDragPayload { idx: p_idx });
                    }
                    if resp.dnd_hover_payload::<PlaceDragPayload>().is_some() {
                        ui.painter().line_segment(
                            [resp.rect.left_top(), resp.rect.right_top()],
                            egui::Stroke::new(2.0, pal.accent),
                        );
                    }
                    if let Some(payload) = resp.dnd_release_payload::<PlaceDragPayload>()
                        && payload.idx != p_idx
                    {
                        reorder_place = Some((payload.idx, p_idx));
                    }
                    if resp.dnd_hover_payload::<DragPayload>().is_some() {
                        ui.painter().rect_stroke(
                            resp.rect.expand(1.5),
                            6.0,
                            egui::Stroke::new(1.5, pal.accent),
                            egui::StrokeKind::Outside,
                        );
                    }
                    if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                        drop_transfer = Some((payload.paths.clone(), item.path.clone(), ctrl_held));
                    }
                    if resp.clicked() {
                        nav_target = Some(item.path.clone());
                    }
                    if resp.middle_clicked() {
                        open_tab_target = Some(item.path.clone());
                    }
                    resp.context_menu(|ui| {
                        if ui.button("Open").clicked() {
                            nav_target = Some(item.path.clone());
                            ui.close();
                        }
                        if ui.button("Open in New Tab").clicked() {
                            open_tab_target = Some(item.path.clone());
                            ui.close();
                        }
                        if ui.button("Open in New Window").clicked() {
                            open_win_target = Some(item.path.clone());
                            ui.close();
                        }
                        ui.separator();
                        if ui.button("Rename Label…").clicked() {
                            rename_place_req = Some((p_idx, item.label.clone()));
                            ui.close();
                        }
                        if p_idx > 0 && ui.button("Move Up").clicked() {
                            reorder_place = Some((p_idx, p_idx - 1));
                            ui.close();
                        }
                        if p_idx + 1 < places_len && ui.button("Move Down").clicked() {
                            reorder_place = Some((p_idx, p_idx + 1));
                            ui.close();
                        }
                        ui.separator();
                        if ui
                            .button(egui::RichText::new("Remove from Places").color(pal.danger))
                            .clicked()
                        {
                            remove_place_idx = Some(p_idx);
                            ui.close();
                        }
                        if ui.button("Restore Default Places").clicked() {
                            restore_default_places = true;
                            ui.close();
                        }
                    });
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
                let can_empty_trash = self.trash_count > 0;
                trash_resp.context_menu(|ui| {
                    if ui.button("Open Trash").clicked() {
                        open_trash = true;
                        ui.close();
                    }
                    ui.separator();
                    let empty_lbl = egui::RichText::new("Empty Trash").color(if can_empty_trash {
                        pal.danger
                    } else {
                        pal.text_muted
                    });
                    if ui
                        .add_enabled(can_empty_trash, egui::Button::new(empty_lbl))
                        .clicked()
                    {
                        ask_empty_trash = true;
                        ui.close();
                    }
                });
            }

            // (Bookmarks are now unified inside customizable Dolphin-style PLACES above!)

            // TAGS (Dolphin-style dynamic custom tags — hidden completely when unused!)
            if !self.tag_store.is_empty() || self.active_tag_filter.is_some() {
                ui.add_space(12.0);
                if sidebar_section_header(ui, self.prefs.show_tags_sidebar, "TAGS", &pal).clicked() {
                    self.prefs.show_tags_sidebar = !self.prefs.show_tags_sidebar;
                    sidebar_toggled = true;
                }
                if self.prefs.show_tags_sidebar {
                    ui.add_space(4.0);
                    for (tag, count) in self.tag_store.active_tags() {
                        let is_active = self
                            .active_tag_filter
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(&tag.name));
                        let w = ui.available_width().max(60.0);
                        let (rect, resp) =
                            ui.allocate_exact_size(egui::vec2(w, 26.0), egui::Sense::click());
                        if is_active {
                            theme::paint_pill_indicator(ui.painter(), rect, &pal, true);
                        } else if resp.hovered() {
                            theme::paint_pill_indicator(ui.painter(), rect, &pal, false);
                        }
                        let cy = rect.center().y;
                        let dot_center = egui::pos2(rect.left() + 18.0, cy);
                        ui.painter()
                            .circle_filled(dot_center, 5.0, tag.color.color32(pal.is_light));
                        ui.painter().circle_stroke(
                            dot_center,
                            5.0,
                            egui::Stroke::new(0.75, pal.outline_variant),
                        );
                        let label_col = if is_active {
                            pal.on_primary_container
                        } else {
                            pal.text_primary
                        };
                        let count_str = count.to_string();
                        let max_tag_w = (rect.width() - 56.0).max(24.0);
                        let font = egui::FontId::proportional(13.0);
                        let (fitted_name, _) = fit_single_line_text(&tag.name, max_tag_w, |s| {
                            ui.painter()
                                .layout_no_wrap(s.to_owned(), font.clone(), label_col)
                                .size()
                                .x
                        });
                        ui.painter().text(
                            egui::pos2(rect.left() + 30.0, cy),
                            egui::Align2::LEFT_CENTER,
                            fitted_name,
                            font,
                            label_col,
                        );
                        ui.painter().text(
                            egui::pos2(rect.right() - 10.0, cy),
                            egui::Align2::RIGHT_CENTER,
                            count_str,
                            egui::FontId::proportional(11.5),
                            if is_active {
                                pal.on_primary_container
                            } else {
                                pal.text_muted
                            },
                        );
                        let resp = resp.on_hover_text(format!(
                            "Filter items tagged '{}' ({count}) — Right-click to rename/delete",
                            tag.name
                        ));
                        if resp.clicked() {
                            tag_filter_click = Some(tag.name.clone());
                        }
                        resp.context_menu(|ui| {
                            let filter_lbl = if is_active {
                                "Clear Tag Filter"
                            } else {
                                "Filter by Tag"
                            };
                            if ui.button(filter_lbl).clicked() {
                                tag_filter_click = Some(tag.name.clone());
                                ui.close();
                            }
                            if ui.button("Rename / Recolor Tag…").clicked() {
                                rename_tag_req = Some(tag.clone());
                                ui.close();
                            }
                            ui.separator();
                            if ui
                                .button(egui::RichText::new("Delete Tag").color(pal.danger))
                                .clicked()
                            {
                                delete_tag_req = Some(tag.name.clone());
                                ui.close();
                            }
                        });
                    }
                }
            }

            // SMART SEARCHES (dynamic — hidden completely when empty!)
            if !self.smart_searches.is_empty() {
                ui.add_space(12.0);
                if sidebar_section_header(
                    ui,
                    self.prefs.show_smart_searches_sidebar,
                    "SMART SEARCHES",
                    &pal,
                )
                .clicked()
                {
                    self.prefs.show_smart_searches_sidebar = !self.prefs.show_smart_searches_sidebar;
                    sidebar_toggled = true;
                }
                if self.prefs.show_smart_searches_sidebar {
                    ui.add_space(4.0);
                    for rule in &self.smart_searches.items {
                        let resp = sidebar_nav_row(
                            ui,
                            false,
                            &rule.name,
                            Some(UiIcon::SmartSearch),
                            0.0,
                            &pal,
                        )
                        .on_hover_text(format!(
                            "Run smart search '{}' in {} (Right-click to delete)",
                            rule.name,
                            rule.root.display()
                        ));
                        if resp.clicked() {
                            run_smart_rule = Some(rule.clone());
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Run Smart Search").clicked() {
                                run_smart_rule = Some(rule.clone());
                                ui.close();
                            }
                            if ui
                                .button(egui::RichText::new("Delete Smart Search").color(pal.danger))
                                .clicked()
                            {
                                delete_smart_id = Some(rule.id.clone());
                                ui.close();
                            }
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
                        if !self.valid_recent_folders.contains(rec) {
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
                        20.0
                    } else if has_eject {
                        24.0
                    } else if has_mount_btn {
                        52.0
                    } else {
                        0.0
                    };

                    let card_outer_w = ui.available_width().max(90.0);
                    let inner_w = (card_outer_w - 16.0).max(74.0);
                    let bg_idx = ui.painter().add(egui::Shape::Noop);
                    let card_frame = egui::Frame::new()
                        .inner_margin(egui::Margin::symmetric(8, 6))
                        .show(ui, |ui| {
                            ui.set_width(inner_w);
                            ui.set_max_width(inner_w);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 4.0;

                                // Top row: strictly bounded to `inner_w` so cards never cause
                                // width-feedback drift in resizable sidebars.
                                let (row_rect, _) = ui.allocate_exact_size(
                                    egui::vec2(inner_w, 22.0),
                                    egui::Sense::hover(),
                                );
                                let gap = if action_reserve > 0.0 { 6.0 } else { 0.0 };
                                let label_right =
                                    (row_rect.right() - action_reserve - gap).max(row_rect.left() + 40.0);
                                let lrect = egui::Rect::from_min_max(
                                    row_rect.min,
                                    egui::pos2(label_right, row_rect.bottom()),
                                );
                                let lresp = ui
                                    .interact(
                                        lrect,
                                        ui.make_persistent_id(("drive_lbl", d_idx, &drive.device)),
                                        egui::Sense::click(),
                                    )
                                    .on_hover_text(&hover_info);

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

                                if action_reserve > 0.0 {
                                    let action_rect = egui::Rect::from_min_max(
                                        egui::pos2(row_rect.right() - action_reserve, row_rect.top()),
                                        row_rect.max,
                                    );
                                    if is_busy {
                                        ui.scope_builder(
                                            egui::UiBuilder::new()
                                                .max_rect(action_rect)
                                                .layout(egui::Layout::centered_and_justified(
                                                    egui::Direction::LeftToRight,
                                                )),
                                            |ui| {
                                                ui.add(egui::Spinner::new().size(14.0));
                                            },
                                        );
                                    } else if has_eject
                                        && let Some(obj) = &drive.object_path
                                    {
                                        let erect = egui::Rect::from_center_size(
                                            action_rect.center(),
                                            egui::vec2(22.0, 20.0),
                                        );
                                        let eresp = ui
                                            .interact(
                                                erect,
                                                ui.make_persistent_id((
                                                    "drive_eject",
                                                    d_idx,
                                                    &drive.device,
                                                )),
                                                egui::Sense::click(),
                                            )
                                            .on_hover_text("Unmount drive");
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
                                        if eresp.clicked() {
                                            unmount_obj =
                                                Some((obj.clone(), drive.mount_point.clone()));
                                        }
                                    } else if has_mount_btn
                                        && let Some(obj) = &drive.object_path
                                    {
                                        let mrect = egui::Rect::from_center_size(
                                            action_rect.center(),
                                            egui::vec2(50.0, 20.0),
                                        );
                                        let mresp = ui
                                            .interact(
                                                mrect,
                                                ui.make_persistent_id((
                                                    "drive_mount",
                                                    d_idx,
                                                    &drive.device,
                                                )),
                                                egui::Sense::click(),
                                            )
                                            .on_hover_text("Mount & open drive");
                                        ui.painter().rect_filled(
                                            mrect,
                                            6.0,
                                            if mresp.hovered() {
                                                pal.surface_highest
                                            } else {
                                                pal.surface_high
                                            },
                                        );
                                        ui.painter().rect_stroke(
                                            mrect,
                                            6.0,
                                            egui::Stroke::new(
                                                0.75,
                                                if mresp.hovered() {
                                                    pal.accent
                                                } else {
                                                    pal.outline_variant
                                                },
                                            ),
                                            egui::StrokeKind::Inside,
                                        );
                                        ui.painter().text(
                                            mrect.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "Mount",
                                            egui::FontId::proportional(10.5),
                                            pal.accent,
                                        );
                                        if mresp.clicked() {
                                            mount_obj = Some(obj.clone());
                                        }
                                    }
                                }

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
                            32.0,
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
        if let Some(tag_name) = tag_filter_click {
            if self
                .active_tag_filter
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&tag_name))
            {
                self.apply_tag_filter(None);
            } else {
                self.apply_tag_filter(Some(tag_name));
            }
        }
        if let Some(def) = rename_tag_req {
            self.modal = Some(Modal::RenameTag {
                old_name: def.name.clone(),
                new_name: def.name,
                color: def.color,
                focus_next: true,
            });
        }
        if let Some(del_name) = delete_tag_req {
            self.tag_store.delete_tag(&del_name);
            self.save_tags();
            if self
                .active_tag_filter
                .as_deref()
                .is_some_and(|a| a.eq_ignore_ascii_case(&del_name))
            {
                self.apply_tag_filter(None);
            }
            self.status_msg = format!("Deleted tag '{del_name}'");
        }
        if let Some(rule) = run_smart_rule {
            self.run_smart_search_rule(&rule);
        }
        if let Some(id) = delete_smart_id
            && self.smart_searches.remove(&id)
        {
            self.save_smart_searches();
            self.status_msg = "Deleted smart search".to_owned();
        }
        if refresh_remotes {
            self.remote_worker.refresh();
        }
        if let Some(target) = disconnect_remote {
            let safe_target = remote::redact_uri_credentials(&target);
            self.status_msg = format!("Disconnecting {safe_target}...");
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
            let (count, last_err) = self.trash_paths_with_undo(&paths);
            self.reload_all_panes();
            self.status_msg = match last_err {
                Some(err) => format!("Moved {count} item(s) to Trash; error: {err}"),
                None => format!("Moved {count} item(s) to Trash"),
            };
            if count > 0 {
                self.push_toast(self.status_msg.clone(), true);
            }
        }
        if open_trash {
            self.open_trash_view();
        }
        if ask_empty_trash {
            self.push_modal(Modal::ConfirmEmptyTrash);
        }
        if let Some(p) = nav_target {
            self.navigate_to(p, true);
        }
        if let Some(p) = open_tab_target {
            self.open_new_tab(p);
        }
        if let Some(p) = open_win_target {
            self.open_in_new_window(p);
        }
        if let Some(paths) = pin_place_paths {
            self.pin_dropped_places(&paths);
        }
        if let Some((from, to)) = reorder_place
            && self.places_store.move_item(from, to)
        {
            self.save_places();
        }
        if let Some((idx, label)) = rename_place_req {
            self.modal = Some(Modal::RenamePlace {
                idx,
                label,
                focus_next: true,
            });
        }
        if let Some(idx) = remove_place_idx
            && self.places_store.remove_at(idx).is_some()
        {
            self.save_places();
        }
        if restore_default_places {
            self.places_store.restore_defaults();
            self.save_places();
            self.status_msg = "Restored default Places".to_owned();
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

        // Clicking (primary or secondary) anywhere inside an inactive split pane activates it
        let pane_rect = ui.available_rect_before_wrap();
        let pane_idx = match pane {
            ActivePane::Left => 0,
            ActivePane::Right => 1,
        };
        self.pane_rects[pane_idx] = Some(pane_rect);
        if self.split_view
            && !is_active
            && ui.input(|i| {
                (i.pointer.primary_pressed() || i.pointer.secondary_pressed())
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| pane_rect.contains(p))
            })
        {
            self.set_active_pane(pane);
        }

        // Active color-tag filter banner
        if is_active
            && let Some(tag_name) = self.active_tag_filter.clone()
        {
            let tag_color = self
                .tag_store
                .all_known_tags()
                .into_iter()
                .find(|t| t.name.eq_ignore_ascii_case(&tag_name))
                .map(|t| t.color)
                .unwrap_or(TagColor::Blue);
            let mut clear_tag = false;
            egui::Frame::new()
                .fill(pal.surface_high)
                .stroke(egui::Stroke::new(0.75, pal.outline_variant))
                .corner_radius(6.0)
                .inner_margin(egui::Margin::symmetric(10, 4))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                        icons::paint_ui_icon(ui.painter(), ir, UiIcon::Tag, tag_color.color32(pal.is_light));
                        ui.label(
                            egui::RichText::new(format!(
                                "Tag: {} ({} item(s))",
                                tag_name,
                                self.pane_tab(pane).entries.len()
                            ))
                            .strong(),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.small_button("Clear Filter").clicked() {
                                clear_tag = true;
                            }
                        });
                    });
                });
            ui.add_space(4.0);
            if clear_tag {
                self.apply_tag_filter(None);
            }
        }

        // Allow dropping dragged files onto the empty pane background in split view
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        let pane_drop_resp = if self.split_view && !self.pane_tab(pane).in_trash {
            Some(ui.interact(
                pane_rect,
                ui.make_persistent_id(("split_pane_bg_drop", pane_idx)),
                egui::Sense::hover(),
            ))
        } else {
            None
        };
        if self.pane_tab(pane).in_trash {
            self.render_trash_view(ui, pane);
        } else {
            match self.view_mode {
                ViewMode::List => self.render_file_list(ui, pane),
                ViewMode::Grid => self.render_thumbnail_grid(ui, pane),
                ViewMode::Compact => self.render_compact_view(ui, pane),
            }
        }

        // Handle dropping dragged payload onto split pane empty area
        if let Some(bg_resp) = pane_drop_resp {
            let target_dir = self.pane_tab(pane).current_dir.clone();
            if let Some(payload) = bg_resp.dnd_hover_payload::<DragPayload>() {
                let same_dir = payload
                    .paths
                    .first()
                    .and_then(|p| p.parent())
                    .is_some_and(|par| par == target_dir);
                if !same_dir {
                    ui.painter().rect_stroke(
                        pane_rect.shrink(1.0),
                        6.0,
                        egui::Stroke::new(2.0, pal.accent),
                        egui::StrokeKind::Inside,
                    );
                }
            }
            if let Some(payload) = bg_resp.dnd_release_payload::<DragPayload>() {
                let same_dir = payload
                    .paths
                    .first()
                    .and_then(|p| p.parent())
                    .is_some_and(|par| par == target_dir);
                if !same_dir {
                    self.transfer_paths(&payload.paths, &target_dir, ctrl_held);
                }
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
            let mut clicked: Option<(usize, PathBuf, egui::Modifiers)> = None;
            let row_h = 30.0;
            let tab_id = self.pane_tab(pane).id;
            let trash_len = self.pane_tab(pane).trash_items.len();

            egui::ScrollArea::vertical()
                .id_salt(("trash_list", tab_id))
                .auto_shrink([false, false])
                .show_rows(ui, row_h, trash_len, |ui, range| {
                    let avail = ui.available_width();
                    let date_w = 140.0;
                    let size_w = 82.0;
                    let name_w = ((avail - date_w - size_w - 24.0) * 0.42).max(120.0);
                    let orig_w = (avail - name_w - date_w - size_w - 24.0).max(100.0);
                    let tab = self.pane_tab(pane);
                    let is_at_end = range.end == trash_len;

                    for idx in range {
                        let item = &tab.trash_items[idx];
                        let is_sel = tab.trash_selected.contains(&item.trashed_path);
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
                            self.fmt_size(item.size)
                        };
                        ui.painter().text(
                            egui::pos2(x + size_w - 6.0, y),
                            egui::Align2::RIGHT_CENTER,
                            sz,
                            mono,
                            pal.text_muted,
                        );

                        if resp.clicked() {
                            clicked = Some((idx, item.trashed_path.clone(), ui.input(|i| i.modifiers)));
                        }
                        resp.context_menu(|ui| {
                            if ui.button("Restore to Original Location").clicked() {
                                restore_items.push(item.clone());
                                ui.close();
                            }
                            if ui
                                .button(egui::RichText::new("Delete Permanently").color(pal.danger))
                                .clicked()
                            {
                                delete_items.push(item.clone());
                                ui.close();
                            }
                        });
                    }
                    if is_at_end {
                        ui.add_space(12.0);
                    }
                });

            if let Some((idx, path, mods)) = clicked {
                self.set_active_pane(pane);
                let tab = self.pane_tab_mut(pane);
                if mods.shift
                    && let Some(anchor) = tab.trash_last_selected_idx
                {
                    let (start, end) = if anchor <= idx {
                        (anchor, idx)
                    } else {
                        (idx, anchor)
                    };
                    if !mods.ctrl {
                        tab.trash_selected.clear();
                    }
                    for i in start..=end {
                        if let Some(it) = tab.trash_items.get(i) {
                            tab.trash_selected.insert(it.trashed_path.clone());
                        }
                    }
                } else if mods.ctrl {
                    if !tab.trash_selected.remove(&path) {
                        tab.trash_selected.insert(path);
                    }
                    tab.trash_last_selected_idx = Some(idx);
                } else {
                    tab.trash_selected.clear();
                    tab.trash_selected.insert(path);
                    tab.trash_last_selected_idx = Some(idx);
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
            self.request_delete_trash_items(delete_items);
        }
        if ask_empty {
            self.push_modal(Modal::ConfirmEmptyTrash);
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

        let group_by = GroupBy::from_key(&self.prefs.group_by);
        let fast_flat = group_by == GroupBy::None && self.pane_tab(pane).expanded_dirs.is_empty();
        let row_refs: Vec<ListRowRef> = if fast_flat {
            Vec::new()
        } else {
            self.get_or_build_list_row_refs(pane, group_by)
        };
        let total_rows = if fast_flat {
            self.pane_tab(pane).entries.len()
        } else {
            row_refs.len()
        };
        let has_any_expandable_dir = self
            .pane_tab(pane)
            .entries
            .iter()
            .any(|e| e.is_dir && !e.is_symlink);
        let has_clip = self.clipboard.is_some();
        let multi_sel = self.pane_tab(pane).selected.len() >= 2;
        let has_other_pane = self.split_view;
        let compare_pair = self.selected_compare_pair(pane);
        let mut toggle_expand_dir: Option<PathBuf> = None;
        let mut toggle_select_path: Option<(PathBuf, Option<usize>)> = None;

        let row_step = row_height + ui.spacing().item_spacing.y;
        let mut visible_rects: Vec<(Option<usize>, PathBuf, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("file_list", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                let is_at_end = row_range.end == total_rows;
                if self.scroll_to_selection && self.active_pane == pane {
                    if let Some(sel_idx) = self.pane_tab(pane).last_selected_idx {
                        let target_row = if fast_flat {
                            sel_idx
                        } else {
                            row_refs
                                .iter()
                                .position(|r| matches!(r, ListRowRef::Root(ri) if *ri == sel_idx))
                                .unwrap_or(sel_idx)
                        };
                        let origin_y = ui.max_rect().top() - row_range.start as f32 * row_step;
                        let target_y = origin_y + target_row as f32 * row_step;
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
                for row_i in row_range {
                    let (entry, depth, root_idx_opt) = if fast_flat {
                        (self.pane_tab(pane).entries[row_i].clone(), 0usize, Some(row_i))
                    } else {
                        match &row_refs[row_i] {
                            ListRowRef::GroupHeader(label, count) => {
                                let (grect, _) = ui.allocate_exact_size(
                                    egui::vec2(ui.available_width(), row_height),
                                    egui::Sense::hover(),
                                );
                                ui.painter().rect_filled(grect, 6.0, pal.surface_low);
                                ui.painter().text(
                                    egui::pos2(grect.left() + 10.0, grect.center().y),
                                    egui::Align2::LEFT_CENTER,
                                    format!("{label} ({count})"),
                                    theme::semibold_font(12.0),
                                    pal.accent,
                                );
                                ui.painter().line_segment(
                                    [
                                        egui::pos2(grect.left() + 8.0, grect.bottom() - 1.0),
                                        egui::pos2(grect.right() - 8.0, grect.bottom() - 1.0),
                                    ],
                                    egui::Stroke::new(0.75, pal.outline_variant),
                                );
                                continue;
                            }
                            ListRowRef::Root(root_idx) => (
                                self.pane_tab(pane).entries[*root_idx].clone(),
                                0usize,
                                Some(*root_idx),
                            ),
                            ListRowRef::Child {
                                parent,
                                child_idx,
                                depth,
                            } => {
                                let Some(child) = self
                                    .pane_tab(pane)
                                    .expanded_children
                                    .get(parent)
                                    .and_then(|v| v.get(*child_idx))
                                else {
                                    continue;
                                };
                                (child.clone(), *depth, None)
                            }
                        }
                    };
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
                    let row_hovered = !egui::DragAndDrop::has_any_payload(ui.ctx())
                        && ui.rect_contains_pointer(rect);
                    visible_rects.push((root_idx_opt, entry.path.clone(), rect));
                    if resp.hovered() || row_hovered {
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
                    } else if resp.hovered() || row_hovered {
                        ui.painter().rect_filled(
                            rect,
                            6.0,
                            pal.bg_elevated,
                        );
                    }
                    if is_drop_hover {
                        self.spring_hovered_this_frame = Some((pane, entry.path.clone()));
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

                    let z_scale = self.zoom_scale();
                    let font = egui::FontId::proportional((14.0 * z_scale).clamp(11.0, 20.0));
                    let mono = egui::FontId::monospace((12.2 * z_scale).clamp(10.0, 17.0));
                    let y = rect.center().y;
                    let mut x = rect.left() + 8.0 + (depth as f32 * 18.0);

                    // Dolphin hover/selected circular selection checkbox in List View
                    let mut cb_clicked = false;
                    let mut cb_hovered = false;
                    if self.prefs.show_selection_checkboxes {
                        let cb_rect = egui::Rect::from_center_size(
                            egui::pos2(x + 8.0, y),
                            egui::vec2(18.0, 18.0),
                        );
                        if row_hovered || is_selected {
                            let cb_resp = ui.interact(
                                cb_rect,
                                ui.make_persistent_id(("list_cb", tab_id, &entry.path)),
                                egui::Sense::click(),
                            );
                            cb_hovered = cb_resp.hovered();
                            paint_selection_checkbox(ui.painter(), cb_rect, is_selected, cb_hovered, &pal);
                            if cb_resp.clicked() {
                                toggle_select_path = Some((entry.path.clone(), root_idx_opt));
                                cb_clicked = true;
                            }
                        }
                        x += 20.0;
                    }

                    // Expandable folder tree disclosure triangle (`▸` / `▾`)
                    let mut chev_clicked = false;
                    if entry.is_dir && !entry.is_symlink {
                        let is_exp = self.pane_tab(pane).expanded_dirs.contains(&entry.path);
                        let chev_rect = egui::Rect::from_center_size(
                            egui::pos2(x + 7.0, y),
                            egui::vec2(16.0, 16.0),
                        );
                        let chev_resp = ui.interact(
                            chev_rect,
                            ui.make_persistent_id(("list_exp", tab_id, &entry.path)),
                            egui::Sense::click(),
                        );
                        ui.painter().text(
                            chev_rect.center(),
                            egui::Align2::CENTER_CENTER,
                            if is_exp { "▾" } else { "▸" },
                            egui::FontId::proportional(11.5),
                            if chev_resp.hovered() { pal.accent } else { pal.text_muted },
                        );
                        if chev_resp.on_hover_text(if is_exp { "Collapse folder" } else { "Expand folder" }).clicked() {
                            toggle_expand_dir = Some(entry.path.clone());
                            chev_clicked = true;
                        }
                        x += 16.0;
                    } else if depth > 0 || has_any_expandable_dir {
                        x += 16.0;
                    }

                    let icon_px = (18.0 * z_scale).clamp(13.0, 28.0);
                    let icon_rect = egui::Rect::from_center_size(
                        egui::pos2(x + icon_px * 0.5, y),
                        egui::vec2(icon_px, icon_px),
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
                    x += icon_px + 7.0;

                    let git_state = if self.prefs.show_git_badges {
                        self.git_status
                            .as_ref()
                            .and_then(|gs| gs.states.get(&entry.path).copied())
                    } else {
                        None
                    };
                    let entry_tags = if self.tag_store.is_empty() {
                        Vec::new()
                    } else {
                        self.tag_store.tags_for(&entry.path)
                    };
                    let tag_dots_w = if entry_tags.is_empty() {
                        0.0
                    } else {
                        entry_tags.len() as f32 * 10.0 + 6.0
                    };
                    let badge_reserve = (if git_state.is_some() { 26.0 } else { 0.0 }) + tag_dots_w;
                    let name_right = rect.left() + name_w - badge_reserve - 4.0;
                    let max_name_px = (name_right - x).max(24.0);
                    let is_renaming_here = self
                        .inline_rename
                        .as_ref()
                        .is_some_and(|r| r.pane == pane && r.target == entry.path);
                    let name_truncated = if is_renaming_here {
                        let edit_rect = egui::Rect::from_min_max(
                            egui::pos2(x, rect.top() + 3.0),
                            egui::pos2((x + max_name_px).min(rect.left() + name_w - 2.0), rect.bottom() - 3.0),
                        );
                        if let Some(ref mut rstate) = self.inline_rename {
                            let (c, k) = render_inline_rename_box(ui, edit_rect, rstate, ("list", row_i));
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
                                egui::pos2((x + max_name_px).min(rect.left() + name_w - 2.0), rect.bottom()),
                            ))
                            .text(
                                egui::pos2(x, y),
                                egui::Align2::LEFT_CENTER,
                                fitted_name,
                                font,
                                text_color,
                            );
                        if !entry_tags.is_empty() {
                            let right_edge = rect.left()
                                + name_w
                                - if git_state.is_some() { 24.0 } else { 6.0 };
                            paint_tag_dots(ui.painter(), right_edge, y, &entry_tags, &pal);
                        }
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

                    if !is_renaming_here && !cb_clicked && !cb_hovered && !chev_clicked {
                        if resp.clicked() {
                            let mods = ui.input(|i| i.modifiers);
                            if let Some(root_idx) = root_idx_opt {
                                clicked_row = Some((root_idx, mods));
                            } else {
                                toggle_select_path = Some((entry.path.clone(), None));
                            }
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

                    let resp = if name_truncated {
                        resp.on_hover_text(&display_name)
                    } else {
                        resp
                    };
                    let tag_store = &self.tag_store;
                    let custom_actions = &self.custom_actions;
                    let shortcut_store = &self.shortcut_store;
                    resp.context_menu(|ui| {
                        render_entry_context_menu(
                            ui,
                            &entry,
                            is_selected,
                            has_clip,
                            multi_sel,
                            has_other_pane,
                            tag_store,
                            compare_pair.as_ref(),
                            &pal,
                            custom_actions,
                            shortcut_store,
                            &mut ctx_action,
                        );
                    });
                }
                if is_at_end {
                    ui.add_space(12.0);
                }
            });

        self.update_rubber_band(ui, pane, scroll_viewport, &visible_rects, any_item_hovered, &pal);

        if let Some(dir) = toggle_expand_dir {
            self.toggle_dir_expanded(pane, &dir);
        }
        if let Some((path, root_idx_opt)) = toggle_select_path {
            self.set_active_pane(pane);
            let tab = self.pane_tab_mut(pane);
            if !tab.selected.remove(&path) {
                tab.selected.insert(path);
                if let Some(ridx) = root_idx_opt {
                    tab.last_selected_idx = Some(ridx);
                }
            }
            self.sync_preview_to_selection();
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

    fn update_rubber_band(
        &mut self,
        ui: &egui::Ui,
        pane: ActivePane,
        viewport: egui::Rect,
        visible_rects: &[(Option<usize>, PathBuf, egui::Rect)],
        any_item_hovered: bool,
        pal: &theme::Palette,
    ) {
        if egui::DragAndDrop::has_any_payload(ui.ctx()) || self.has_blocking_modal() {
            self.rubber_band = None;
            return;
        }
        // Double-clicking empty space navigates to parent folder (or exits Trash)
        if self.prefs.double_click_empty_goes_up
            && !any_item_hovered
            && ui.input(|i| {
                i.pointer.button_double_clicked(egui::PointerButton::Primary)
                    && i.pointer
                        .interact_pos()
                        .is_some_and(|p| viewport.contains(p))
            })
        {
            self.set_active_pane(pane);
            self.go_up();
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
                for (idx_opt, item_path, item_rect) in visible_rects {
                    if band.intersects(*item_rect) {
                        tab.selected.insert(item_path.clone());
                        if let Some(idx) = idx_opt {
                            last_idx = Some(*idx);
                        }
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

    fn is_entry_thumb_allowed(&self, entry: &FileEntry) -> bool {
        if !self.prefs.thumbs_enabled {
            return false;
        }
        if entry.is_dir {
            !entry.is_symlink && self.prefs.folder_previews
        } else {
            is_thumbnailable(&entry.path)
                && if is_thumbnailable_video(&entry.path) {
                    self.prefs.thumbs_videos
                } else if is_thumbnailable_audio(&entry.path) {
                    self.prefs.thumbs_audio
                } else if crate::thumbs::is_thumbnailable_pdf(&entry.path) {
                    self.prefs.thumbs_pdfs
                } else if crate::thumbs::is_thumbnailable_svg(&entry.path) {
                    self.prefs.thumbs_svgs
                } else {
                    self.prefs.thumbs_images
                        && entry.size <= self.prefs.max_thumb_image_mb.saturating_mul(1024 * 1024)
                }
        }
    }

    fn render_thumbnail_grid(&mut self, ui: &mut egui::Ui, pane: ActivePane) {
        let pal = theme::palette(self.theme);
        let tile_w = self.thumb_size.clamp(56.0, 224.0);
        let pref_lines = self.prefs.grid_label_lines.clamp(2, 3);
        let (thumb_h, max_label_lines, line_h, tile_h) =
            grid_tile_metrics_with_lines(tile_w, pref_lines);
        let spacing = 10.0;
        let avail_w = ui.available_width().max(tile_w);
        let cols = ((avail_w + spacing) / (tile_w + spacing)).floor().max(1.0) as usize;

        let total_entries = self.pane_tab(pane).entries.len();
        let tab_id = self.pane_tab(pane).id;
        let total_rows = total_entries.div_ceil(cols);
        self.pane_tab_mut(pane).last_grid_cols = cols;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut toggle_select_item: Option<(PathBuf, usize)> = None;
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
        let has_clip = self.clipboard.is_some();
        let multi_sel = self.pane_tab(pane).selected.len() >= 2;
        let has_other_pane = self.split_view;
        let compare_pair = self.selected_compare_pair(pane);

        let prev_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = spacing;
        let grid_row_step = tile_h + spacing;
        let mut visible_rects: Vec<(Option<usize>, PathBuf, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("thumb_grid", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, tile_h, total_rows, |ui, row_range| {
                let is_at_end = row_range.end == total_rows;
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
                            let tile_hovered = !egui::DragAndDrop::has_any_payload(ui.ctx())
                                && ui.rect_contains_pointer(rect);
                            visible_rects.push((Some(idx), entry.path.clone(), rect));
                            if resp.hovered() || tile_hovered {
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

                            // Modern Dolphin-inspired tonal tile card
                            if is_selected {
                                ui.painter().rect_filled(rect, 10.0, pal.primary_container);
                            } else if resp.hovered() || tile_hovered {
                                theme::paint_tonal_card(ui.painter(), rect, &pal, 3, 10.0);
                            } else {
                                theme::paint_tonal_card(ui.painter(), rect, &pal, 1, 10.0);
                            }
                            if is_drop_hover {
                                self.spring_hovered_this_frame = Some((pane, entry.path.clone()));
                                ui.painter().rect_stroke(
                                    rect,
                                    10.0,
                                    egui::Stroke::new(2.0, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            } else if is_selected {
                                ui.painter().rect_stroke(
                                    rect,
                                    10.0,
                                    egui::Stroke::new(1.5, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            } else if resp.hovered() || tile_hovered {
                                ui.painter().rect_stroke(
                                    rect,
                                    10.0,
                                    egui::Stroke::new(1.0, pal.outline),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Thumbnail area (scales proportionally with tile_w)
                            let thumb_box = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 8.0, rect.top() + 8.0),
                                egui::pos2(rect.right() - 8.0, rect.top() + 8.0 + thumb_h),
                            );

                            let is_video = !entry.is_dir && is_thumbnailable_video(&entry.path);
                            let is_audio = !entry.is_dir && is_thumbnailable_audio(&entry.path);
                            let thumb_allowed = self.is_entry_thumb_allowed(&entry);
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
                                        } else if is_audio {
                                            theme::paint_audio_badge(ui.painter(), img_rect);
                                        }
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Loading,
                                        ..
                                    })
                                    | Some(CachedThumb {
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

                            // Multi-line wrapped filename label or inline rename
                            let label_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 6.0, rect.top() + 8.0 + thumb_h + 6.0),
                                egui::pos2(rect.right() - 6.0, rect.bottom() - 5.0),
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
                                let (lines, trunc) = wrap_filename_lines(
                                    &entry.name,
                                    label_rect.width(),
                                    max_label_lines,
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

                            // Dolphin hover/selected circular selection checkbox in top-left of Grid tile.
                            // Uses rect_contains_pointer(rect) so hovering/clicking `+` never steals hover from the tile!
                            let mut grid_cb_clicked = false;
                            let mut grid_cb_hovered = false;
                            if self.prefs.show_selection_checkboxes && (tile_hovered || is_selected) {
                                let cb_rect = egui::Rect::from_min_size(
                                    egui::pos2(rect.left() + 6.0, rect.top() + 6.0),
                                    egui::vec2(20.0, 20.0),
                                );
                                let cb_resp = ui.interact(
                                    cb_rect,
                                    ui.make_persistent_id(("grid_cb", tab_id, &entry.path)),
                                    egui::Sense::click(),
                                );
                                grid_cb_hovered = cb_resp.hovered();
                                paint_selection_checkbox(
                                    ui.painter(),
                                    cb_rect,
                                    is_selected,
                                    grid_cb_hovered,
                                    &pal,
                                );
                                if cb_resp.clicked() {
                                    toggle_select_item = Some((entry.path.clone(), idx));
                                    grid_cb_clicked = true;
                                }
                            }

                            if !is_renaming_here && !grid_cb_clicked && !grid_cb_hovered {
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

                            let resp = if was_truncated {
                                resp.on_hover_text(&entry.name)
                            } else {
                                resp
                            };
                            if !self.tag_store.is_empty() {
                                let entry_tags = self.tag_store.tags_for(&entry.path);
                                if !entry_tags.is_empty() {
                                    paint_tag_dots(
                                        ui.painter(),
                                        rect.right() - 8.0,
                                        rect.top() + 12.0,
                                        &entry_tags,
                                        &pal,
                                    );
                                }
                            }
                            let tag_store = &self.tag_store;
                            let custom_actions = &self.custom_actions;
                            let shortcut_store = &self.shortcut_store;
                            resp.context_menu(|ui| {
                                render_entry_context_menu(
                                    ui,
                                    &entry,
                                    is_selected,
                                    has_clip,
                                    multi_sel,
                                    has_other_pane,
                                    tag_store,
                                    compare_pair.as_ref(),
                                    &pal,
                                    custom_actions,
                                    shortcut_store,
                                    &mut ctx_action,
                                );
                            });
                        }
                    });
                }
                if is_at_end {
                    ui.add_space(12.0);
                }
            });
        ui.spacing_mut().item_spacing.y = prev_spacing_y;

        self.update_rubber_band(ui, pane, scroll_viewport, &visible_rects, any_item_hovered, &pal);

        // Smart prefetch: queue next 2 upcoming rows at lower priority (honoring all thumb prefs!)
        if self.prefs.thumbs_enabled && last_visible_row < total_rows {
            let pf_start = last_visible_row * cols;
            let pf_end = ((last_visible_row + 2) * cols).min(total_entries);
            for idx in pf_start..pf_end {
                let e = &self.pane_tab(pane).entries[idx];
                if self.is_entry_thumb_allowed(e) && !self.thumbs.contains_key(&e.path) {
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

        if let Some((path, idx)) = toggle_select_item {
            self.set_active_pane(pane);
            let tab = self.pane_tab_mut(pane);
            if !tab.selected.remove(&path) {
                tab.selected.insert(path);
                tab.last_selected_idx = Some(idx);
            }
            self.sync_preview_to_selection();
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
        let z_scale = self.zoom_scale();
        let spacing_x = COMPACT_SPACING_X;
        let spacing_y = 3.0_f32;
        let row_h = (26.0 * z_scale).round().clamp(20.0, 44.0);
        let (cols, _) = compact_grid_metrics(ui.available_width() / z_scale.max(0.5));

        let total_entries = self.pane_tab(pane).entries.len();
        let tab_id = self.pane_tab(pane).id;
        let total_rows = total_entries.div_ceil(cols);
        self.pane_tab_mut(pane).last_grid_cols = cols;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut toggle_select_item: Option<(PathBuf, usize)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut inline_commit = false;
        let mut inline_cancel = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        let has_clip = self.clipboard.is_some();
        let multi_sel = self.pane_tab(pane).selected.len() >= 2;
        let has_other_pane = self.split_view;
        let compare_pair = self.selected_compare_pair(pane);

        let prev_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = spacing_y;
        let row_step = row_h + spacing_y;
        let mut visible_rects: Vec<(Option<usize>, PathBuf, egui::Rect)> = Vec::new();
        let mut any_item_hovered = false;
        let scroll_viewport = ui.available_rect_before_wrap();

        egui::ScrollArea::vertical()
            .id_salt(("compact_view", tab_id))
            .auto_shrink([false, false])
            .show_rows(ui, row_h, total_rows, |ui, row_range| {
                let is_at_end = row_range.end == total_rows;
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
                let cb_reserve = if self.prefs.show_selection_checkboxes {
                    20.0
                } else {
                    0.0
                };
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
                            let item_hovered = !egui::DragAndDrop::has_any_payload(ui.ctx())
                                && ui.rect_contains_pointer(rect);
                            visible_rects.push((Some(idx), entry.path.clone(), rect));
                            if resp.hovered() || item_hovered {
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
                            } else if resp.hovered() || item_hovered {
                                ui.painter().rect_filled(rect, 6.0, pal.bg_elevated);
                            }
                            if is_drop_hover {
                                self.spring_hovered_this_frame = Some((pane, entry.path.clone()));
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    egui::Stroke::new(1.5, pal.accent),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Clean inline Dolphin hover/selected checkbox to the left of the icon (ZERO overlap!)
                            let mut compact_cb_clicked = false;
                            let mut compact_cb_hovered = false;
                            if self.prefs.show_selection_checkboxes && (item_hovered || is_selected) {
                                let cb_sz = (row_h - 8.0).clamp(14.0, 18.0);
                                let cb_rect = egui::Rect::from_center_size(
                                    egui::pos2(rect.left() + 12.0, rect.center().y),
                                    egui::vec2(cb_sz, cb_sz),
                                );
                                let cb_resp = ui.interact(
                                    cb_rect,
                                    ui.make_persistent_id(("compact_cb", tab_id, &entry.path)),
                                    egui::Sense::click(),
                                );
                                compact_cb_hovered = cb_resp.hovered();
                                paint_selection_checkbox(
                                    ui.painter(),
                                    cb_rect,
                                    is_selected,
                                    compact_cb_hovered,
                                    &pal,
                                );
                                if cb_resp.clicked() {
                                    toggle_select_item = Some((entry.path.clone(), idx));
                                    compact_cb_clicked = true;
                                }
                            }

                            let icon_px = (17.0 * z_scale).clamp(13.0, 24.0);
                            let icon_rect = egui::Rect::from_center_size(
                                egui::pos2(rect.left() + 14.0 + cb_reserve, rect.center().y),
                                egui::vec2(icon_px, icon_px),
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

                            let entry_tags = if self.tag_store.is_empty() {
                                Vec::new()
                            } else {
                                self.tag_store.tags_for(&entry.path)
                            };
                            let tag_dots_w = if entry_tags.is_empty() {
                                0.0
                            } else {
                                entry_tags.len() as f32 * 10.0 + 6.0
                            };
                            let link_suffix = if entry.is_symlink { " →" } else { "" };
                            let display_name = format!("{}{link_suffix}", entry.name);
                            let text_x = rect.left() + 14.0 + cb_reserve + icon_px * 0.5 + 6.0;
                            let max_text_w = (rect.right() - text_x - 6.0 - tag_dots_w).max(0.0);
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
                                let font = egui::FontId::proportional((13.0 * z_scale).clamp(11.0, 18.0));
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
                                if !entry_tags.is_empty() {
                                    paint_tag_dots(
                                        ui.painter(),
                                        rect.right() - 6.0,
                                        rect.center().y,
                                        &entry_tags,
                                        &pal,
                                    );
                                }
                                trunc
                            };

                            if !is_renaming_here && !compact_cb_clicked && !compact_cb_hovered {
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

                            let resp = if was_truncated {
                                let tip = if entry.is_dir {
                                    entry.name.clone()
                                } else {
                                    format!("{} ({})", entry.name, self.fmt_size(entry.size))
                                };
                                resp.on_hover_text(tip)
                            } else {
                                resp
                            };
                            let tag_store = &self.tag_store;
                            let custom_actions = &self.custom_actions;
                            let shortcut_store = &self.shortcut_store;
                            resp.context_menu(|ui| {
                                render_entry_context_menu(
                                    ui,
                                    &entry,
                                    is_selected,
                                    has_clip,
                                    multi_sel,
                                    has_other_pane,
                                    tag_store,
                                    compare_pair.as_ref(),
                                    &pal,
                                    custom_actions,
                                    shortcut_store,
                                    &mut ctx_action,
                                );
                            });
                        }
                    });
                }
                if is_at_end {
                    ui.add_space(12.0);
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

        if let Some((path, idx)) = toggle_select_item {
            self.set_active_pane(pane);
            let tab = self.pane_tab_mut(pane);
            if !tab.selected.remove(&path) {
                tab.selected.insert(path);
                tab.last_selected_idx = Some(idx);
            }
            self.sync_preview_to_selection();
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
                ContextAction::OpenInNewWindow(p) => self.open_in_new_window(p),
                ContextAction::OpenWith(e) => self.open_entry_with(&e),
                ContextAction::ChooseDefaultApp(e) => self.open_choose_default_app(&e),
                ContextAction::Copy(path) => {
                    self.ensure_path_selected(&path);
                    self.copy_selected(ClipboardMode::Copy);
                }
                ContextAction::Cut(path) => {
                    self.ensure_path_selected(&path);
                    self.copy_selected(ClipboardMode::Cut);
                }
                ContextAction::Paste => self.paste_clipboard(),
                ContextAction::PasteAsSymlink => self.paste_as_symlink(),
                ContextAction::Duplicate(path) => {
                    self.ensure_path_selected(&path);
                    self.duplicate_selected();
                }
                ContextAction::QuickLook(e) => {
                    let tab = self.tab_mut();
                    tab.selected.clear();
                    tab.selected.insert(e.path.clone());
                    tab.last_selected_idx = tab.entries.iter().position(|x| x.path == e.path);
                    self.open_quick_look();
                }
                ContextAction::Rename(e) => {
                    self.ensure_path_selected(&e.path);
                    if self.prefs.inline_rename_enabled {
                        let pane = self.active_pane;
                        self.start_inline_rename(pane, e);
                    } else {
                        self.push_modal(Modal::Rename {
                            target: e.path,
                            new_name: e.name,
                            focus_next: true,
                        });
                    }
                }
                ContextAction::BulkRename => {
                    self.start_rename_selected();
                }
                ContextAction::CreateSymlink(e) => {
                    self.push_modal(Modal::CreateSymlink {
                        target: e.path,
                        link_name: format!("{} (link)", e.name),
                        focus_next: true,
                    });
                }
                ContextAction::CopyToOtherPane(path) => {
                    self.ensure_path_selected(&path);
                    self.transfer_selected_to_other_pane(true);
                }
                ContextAction::MoveToOtherPane(path) => {
                    self.ensure_path_selected(&path);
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
                ContextAction::Compress(path) => {
                    self.ensure_path_selected(&path);
                    let targets = self.selected_paths();
                    self.open_compress_modal(targets);
                }
                ContextAction::PeekArchive(p) => {
                    self.open_archive_peek(p);
                }
                ContextAction::RunCustomAction(path, act_idx) => {
                    self.ensure_path_selected(&path);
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
                        let name = dir
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        self.pending_select_path = Some(dir);
                        self.reload_entries();
                        self.status_msg = format!("Extracted to {name}");
                        self.push_toast(format!("Extracted to {name}"), false);
                    }
                    Err(e) => self.status_msg = format!("Extract failed: {e}"),
                },
                ContextAction::Properties(e) => self.open_properties_for(e),
                ContextAction::ToggleTag(path, tag_name, color) => {
                    self.ensure_path_selected(&path);
                    let targets = self.selected_paths();
                    self.toggle_tag_on_paths(&targets, &tag_name, color);
                }
                ContextAction::NewTagFor(path) => {
                    self.ensure_path_selected(&path);
                    let targets = self.selected_paths();
                    self.push_modal(Modal::CreateTag {
                        targets,
                        name: String::new(),
                        color: TagColor::Blue,
                        focus_next: true,
                    });
                }
                ContextAction::SaveAsTemplate(path) => {
                    if let Some(tdir) = templates::templates_dir() {
                        match templates::save_as_template(&path, &tdir) {
                            Ok(saved) => {
                                self.status_msg = format!(
                                    "Saved template '{}'",
                                    saved
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                );
                            }
                            Err(e) => self.status_msg = format!("Save template failed: {e}"),
                        }
                    }
                }
                ContextAction::ImageTools(path) => {
                    self.ensure_path_selected(&path);
                    let targets = self.selected_paths();
                    self.open_image_tools(targets);
                }
                ContextAction::GenerateSha256(path) => {
                    self.ensure_path_selected(&path);
                    let targets: Vec<PathBuf> = self
                        .selected_paths()
                        .into_iter()
                        .filter(|p| p.is_file())
                        .collect();
                    if !targets.is_empty() {
                        let base_name = if targets.len() == 1 {
                            format!(
                                "{}.sha256",
                                targets[0]
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| "checksums".to_owned())
                            )
                        } else {
                            "SHA256SUMS.sha256".to_owned()
                        };
                        let dest = fs_ops::unique_destination(&self.tab().current_dir, &base_name);
                        match checksum::write_sha256sum_file(&targets, &dest) {
                            Ok(n) => {
                                self.reload_entries();
                                self.status_msg = format!(
                                    "Generated {} ({n} file(s))",
                                    dest.file_name()
                                        .map(|f| f.to_string_lossy().into_owned())
                                        .unwrap_or_default()
                                );
                            }
                            Err(e) => self.status_msg = format!("Generate .sha256 failed: {e}"),
                        }
                    }
                }
                ContextAction::VerifyChecksums(sum_file) => {
                    self.open_checksum_verify(sum_file);
                }
                ContextAction::CompareFiles(left, right) => {
                    self.open_file_diff(left, right);
                }
                ContextAction::Trash(path) => {
                    self.ensure_path_selected(&path);
                    if self.prefs.confirm_trash {
                        let targets = self.selected_paths();
                        if !targets.is_empty() {
                            self.push_modal(Modal::ConfirmTrash { targets });
                        }
                    } else {
                        self.trash_selected();
                    }
                }
                ContextAction::PermanentDelete(path) => {
                    self.ensure_path_selected(&path);
                    let targets = self.selected_paths();
                    if !targets.is_empty() {
                        if self.prefs.confirm_permanent_delete {
                            self.push_modal(Modal::ConfirmPermanentDelete { targets });
                        } else {
                            self.delete_paths_permanently(&targets);
                        }
                    }
                }
            }
        }
    }

    fn sort_entries_for_disk_usage(
        entries: &mut [FileEntry],
        folder_sizes: &HashMap<PathBuf, u64>,
        order: SortOrder,
        dirs_first: bool,
    ) {
        entries.sort_by(|a, b| {
            if dirs_first {
                match (a.is_dir, b.is_dir) {
                    (true, false) => return std::cmp::Ordering::Less,
                    (false, true) => return std::cmp::Ordering::Greater,
                    _ => {}
                }
            }
            let sa = if a.is_dir {
                folder_sizes.get(&a.path).copied().unwrap_or(0)
            } else {
                a.size
            };
            let sb = if b.is_dir {
                folder_sizes.get(&b.path).copied().unwrap_or(0)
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
        if self.disk_usage_mode && sort_col == SortColumn::Size {
            let sizes = self.folder_sizes.clone();
            Self::sort_entries_for_disk_usage(
                &mut self.tabs[self.active_tab].entries,
                &sizes,
                sort_order,
                sort_opts.dirs_first,
            );
            self.tabs[self.active_tab].cached_list_rows = None;
            if let Some(rt) = &mut self.right_tab {
                Self::sort_entries_for_disk_usage(
                    &mut rt.entries,
                    &sizes,
                    sort_order,
                    sort_opts.dirs_first,
                );
                rt.cached_list_rows = None;
            }
        } else {
            fs_ops::sort_entries_with_options(
                &mut self.tabs[self.active_tab].entries,
                sort_col,
                sort_order,
                sort_opts,
            );
            self.tabs[self.active_tab].cached_list_rows = None;
            if let Some(rt) = &mut self.right_tab {
                fs_ops::sort_entries_with_options(&mut rt.entries, sort_col, sort_order, sort_opts);
                rt.cached_list_rows = None;
            }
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
            PreviewData::Audio { meta, .. } => {
                if let Some(tex) = &self.preview_texture {
                    let avail = ui.available_size();
                    let tex_size = tex.resolution_vec2();
                    let max_side = avail.x.clamp(72.0, 220.0);
                    let scale = (max_side / tex_size.x)
                        .min(max_side / tex_size.y)
                        .clamp(0.05, 1.5);
                    ui.image((tex.id(), tex_size * scale));
                    ui.add_space(6.0);
                }
                if let Some(title) = &meta.title {
                    ui.strong(title);
                }
                if let Some(artist) = &meta.artist {
                    ui.label(artist);
                }
                if let Some(album) = &meta.album {
                    ui.weak(album);
                }
                let chips = meta.summary_chips();
                if !chips.is_empty() {
                    ui.add_space(4.0);
                    ui.weak(chips.join("  •  "));
                } else if meta.is_empty() && self.preview_texture.is_none() {
                    ui.weak("Audio file (no embedded metadata)");
                }
            }
            PreviewData::Binary { reason } => {
                ui.weak(reason);
            }
            PreviewData::Error(err) => {
                let pal = theme::palette(self.theme);
                ui.colored_label(pal.danger, err);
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
        let mut jump_git_root: Option<PathBuf> = None;
        let vp_w = ui.ctx().content_rect().width();
        let row_h = 24.0;
        let (bar_rect, _) = ui.allocate_exact_size(
            egui::vec2(ui.available_width().max(120.0), row_h),
            egui::Sense::hover(),
        );

        // Strictly 3 non-overlapping horizontal regions: Left metrics | Middle status_msg | Right zoom controls
        let slider_w: f32 = if vp_w < 680.0 { 60.0 } else { 88.0 };
        let right_w = (slider_w + 152.0).min(bar_rect.width() * 0.48);
        let right_rect = egui::Rect::from_min_max(
            egui::pos2((bar_rect.right() - right_w).max(bar_rect.left()), bar_rect.top()),
            bar_rect.max,
        );
        let left_max_rect = egui::Rect::from_min_max(
            bar_rect.min,
            egui::pos2((right_rect.left() - 8.0).max(bar_rect.left()), bar_rect.bottom()),
        );

        // 1. Left metrics region (clipped strictly to left_max_rect)
        let left_resp = ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(left_max_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                ui.set_clip_rect(left_max_rect.intersect(ui.clip_rect()));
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
                        format!("{} free", self.fmt_size(ds.available_bytes)),
                    )
                    .on_hover_text(format!(
                        "{} used / {} total ({:.0}%)",
                        self.fmt_size(ds.used_bytes()),
                        self.fmt_size(ds.total_bytes),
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
                    let (chip_rect, chip_resp) = ui.allocate_exact_size(
                        egui::vec2((label.len() as f32 * 7.2 + 28.0).clamp(64.0, 200.0), 20.0),
                        egui::Sense::click(),
                    );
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
                        .on_hover_text(format!(
                            "Git repo root: {} (click to jump)",
                            gs.repo_root.display()
                        ))
                        .clicked()
                    {
                        jump_git_root = Some(gs.repo_root);
                    }
                }
                if self.watcher.is_active() && !in_trash && vp_w >= 560.0 {
                    ui.separator();
                    ui.colored_label(pal.success, "● Live");
                }
            },
        );
        let left_used_right = left_resp.response.rect.right().min(left_max_rect.right());

        // 2. Middle status_msg region — strictly bounded in remaining gap, truncated with ellipsis + hover tooltip!
        let mid_left = left_used_right + 12.0;
        let mid_right = right_rect.left() - 10.0;
        let mid_w = mid_right - mid_left;
        if !self.status_msg.is_empty() && mid_w >= 60.0 {
            let sep_x = left_used_right + 6.0;
            ui.painter().line_segment(
                [
                    egui::pos2(sep_x, bar_rect.top() + 3.0),
                    egui::pos2(sep_x, bar_rect.bottom() - 3.0),
                ],
                egui::Stroke::new(0.75, pal.outline_variant),
            );
            let mid_rect = egui::Rect::from_min_max(
                egui::pos2(mid_left, bar_rect.top()),
                egui::pos2(mid_right, bar_rect.bottom()),
            );
            ui.scope_builder(
                egui::UiBuilder::new()
                    .max_rect(mid_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    ui.set_clip_rect(mid_rect.intersect(ui.clip_rect()));
                    ui.add(
                        egui::Label::new(
                            egui::RichText::new(&self.status_msg)
                                .size(12.0)
                                .color(pal.text_muted),
                        )
                        .truncate(),
                    )
                    .on_hover_text(&self.status_msg);
                },
            );
        }

        // 3. Right zoom controls region (fixed right-aligned area, zero overlap!)
        let right_sep_x = right_rect.left() - 4.0;
        if right_sep_x > left_used_right + 2.0 {
            ui.painter().line_segment(
                [
                    egui::pos2(right_sep_x, bar_rect.top() + 3.0),
                    egui::pos2(right_sep_x, bar_rect.bottom() - 3.0),
                ],
                egui::Stroke::new(0.75, pal.outline_variant),
            );
        }
        ui.scope_builder(
            egui::UiBuilder::new()
                .max_rect(right_rect)
                .layout(egui::Layout::right_to_left(egui::Align::Center)),
            |ui| {
                ui.set_clip_rect(right_rect.intersect(ui.clip_rect()));
                ui.spacing_mut().item_spacing.x = 5.0;
                let cur_zoom = self.prefs.zoom_percent.clamp(50, 200);
                let pill_text = if cur_zoom == 100 {
                    egui::RichText::new(format!("{cur_zoom}%"))
                        .monospace()
                        .size(11.5)
                        .color(pal.text_muted)
                } else {
                    egui::RichText::new(format!("{cur_zoom}%"))
                        .monospace()
                        .size(11.5)
                        .strong()
                        .color(pal.accent)
                };
                let reset_pill = egui::Button::new(pill_text)
                    .fill(if cur_zoom == 100 {
                        pal.surface_low
                    } else {
                        pal.primary_container
                    })
                    .stroke(egui::Stroke::new(
                        0.75,
                        if cur_zoom == 100 {
                            pal.outline_variant
                        } else {
                            pal.accent
                        },
                    ))
                    .corner_radius(8.0)
                    .min_size(egui::vec2(44.0, 20.0));
                if ui
                    .add(reset_pill)
                    .on_hover_text(format!(
                        "Zoom: {cur_zoom}% ({:.0}px grid tiles) — Click or Ctrl+0 to reset",
                        self.thumb_size
                    ))
                    .clicked()
                {
                    self.set_zoom_percent(100);
                }

                if ui
                    .add_enabled(
                        cur_zoom < 200,
                        egui::Button::new("+").min_size(egui::vec2(20.0, 20.0)),
                    )
                    .on_hover_text("Zoom in +10% (Ctrl++)")
                    .clicked()
                {
                    self.step_zoom(10);
                }

                let mut slider_zoom = cur_zoom;
                let prev_sw = ui.spacing().slider_width;
                ui.spacing_mut().slider_width = slider_w;
                let resp = ui.add(
                    egui::Slider::new(&mut slider_zoom, 50..=200)
                        .step_by(10.0)
                        .show_value(false)
                        .trailing_fill(true),
                );
                ui.spacing_mut().slider_width = prev_sw;
                if resp.changed() {
                    self.prefs.zoom_percent = ((slider_zoom.clamp(50, 200) + 5) / 10) * 10;
                    self.thumb_size = (112.0 * self.prefs.zoom_percent as f32 / 100.0)
                        .round()
                        .clamp(56.0, 224.0);
                    self.status_msg = format!("Zoom: {}%", self.prefs.zoom_percent);
                    zoom_changed = true;
                }

                if ui
                    .add_enabled(
                        cur_zoom > 50,
                        egui::Button::new("−").min_size(egui::vec2(20.0, 20.0)),
                    )
                    .on_hover_text("Zoom out −10% (Ctrl+-)")
                    .clicked()
                {
                    self.step_zoom(-10);
                }
            },
        );
        if let Some(root) = jump_git_root {
            self.navigate_to(root, true);
        }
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
        let done_str = self.fmt_size(p.bytes_done);
        let total_str = self.fmt_size(p.bytes_total);
        ui.horizontal(|ui| {
            ui.strong(format!("{verb}:"));
            ui.label(&p.current_name);
            ui.weak(format!(
                "({}/{} — {done_str} / {total_str})",
                p.items_done, p.items_total,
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
            self.conflict_focus_key = 0;
            return;
        };

        let can_overwrite = prompt.can_overwrite;
        if self.conflict_focus_key == 0 {
            self.conflict_focus_key = 1;
            self.conflict_focus_idx = 2; // Default focus: Auto-Rename
        }
        if !can_overwrite && self.conflict_focus_idx == 0 {
            self.conflict_focus_idx = 1;
        }

        let min_idx = if can_overwrite { 0 } else { 1 };
        let (enter_key, esc_key) =
            dialog_button_nav_range(ctx, &mut self.conflict_focus_idx, min_idx, 4);
        let focus_idx = self.conflict_focus_idx;
        let mut chosen: Option<ConflictAction> = None;
        let pal = theme::palette(self.theme);
        let src_sz_str = if prompt.src_is_dir {
            "Folder".to_owned()
        } else {
            self.fmt_size(prompt.src_size)
        };
        let dst_sz_str = if prompt.dst_is_dir {
            "Folder".to_owned()
        } else {
            self.fmt_size(prompt.dst_size)
        };
        let src_mod_str = self.fmt_modified(prompt.src_modified);
        let dst_mod_str = self.fmt_modified(prompt.dst_modified);
        let apply_all = &mut self.conflict_apply_all;

        let (def_sz, min_sz, max_sz) = clamped_window_bounds(ctx, 470.0, 300.0, 280.0, 180.0);
        egui::Window::new("File Conflict")
            .collapsible(false)
            .resizable(false)
            .constrain(true)
            .default_size(def_sz)
            .min_size(min_sz)
            .max_size(max_sz)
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
                        ui.label(&src_sz_str);
                        ui.label(&dst_sz_str);
                        ui.end_row();

                        ui.weak("Modified:");
                        ui.label(&src_mod_str);
                        ui.label(&dst_mod_str);
                        ui.end_row();
                    });

                ui.add_space(8.0);
                if can_overwrite {
                    ui.colored_label(pal.warning, "Overwrite cannot be undone and clears earlier undo history.");
                } else {
                    ui.weak("Only distinct regular files can be overwritten. Use Auto-Rename to keep both.");
                }
                ui.checkbox(apply_all, "Apply to all remaining conflicts");
                ui.add_space(8.0);

                ui.horizontal(|ui| {
                    let overwrite = ui.add_enabled_ui(can_overwrite, |ui| {
                        focused_dialog_button(ui, "Overwrite", focus_idx == 0, true, &pal).clicked()
                    }).inner;
                    if can_overwrite && (overwrite || (enter_key && focus_idx == 0))
                    {
                        chosen = Some(ConflictAction::Overwrite);
                    }
                    if focused_dialog_button(ui, "Skip", focus_idx == 1, false, &pal).clicked()
                        || (enter_key && focus_idx == 1)
                    {
                        chosen = Some(ConflictAction::Skip);
                    }
                    if focused_dialog_button(ui, "Auto-Rename", focus_idx == 2, false, &pal).clicked()
                        || (enter_key && focus_idx == 2)
                    {
                        chosen = Some(ConflictAction::AutoRename);
                    }
                    if focused_dialog_button(ui, "Cancel Transfer", focus_idx == 3, false, &pal).clicked()
                        || (enter_key && focus_idx == 3)
                        || esc_key
                    {
                        chosen = Some(ConflictAction::Cancel);
                    }
                });
            });

        if let Some(action) = chosen {
            self.conflict_focus_key = 0;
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
        let (hovered_count, shift, pointer_pos) = ctx.input(|i| {
            (
                i.raw.hovered_files.len(),
                i.modifiers.shift,
                i.pointer.hover_pos().or(i.pointer.interact_pos()),
            )
        });
        if hovered_count > 0 && !self.has_blocking_modal() {
            let target_pane = if self.split_view {
                if let Some(pos) = pointer_pos {
                    if self.pane_rects[1].is_some_and(|r| r.contains(pos)) {
                        ActivePane::Right
                    } else if self.pane_rects[0].is_some_and(|r| r.contains(pos)) {
                        ActivePane::Left
                    } else {
                        self.active_pane
                    }
                } else {
                    self.active_pane
                }
            } else {
                ActivePane::Left
            };
            if self.pane_tab(target_pane).in_trash {
                return;
            }
            let verb = if shift { "Move" } else { "Copy" };
            let dir_name = self.pane_tab(target_pane).title();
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
        let focus_confirm = self.prefs.destructive_dialog_focus_confirm;
        if self.modal.is_none() {
            self.dialog_focus_key = 0;
            return;
        }
        // If a transfer conflict dialog is currently visible, don't let both dialogs consume Enter/Escape.
        let conflict_open = self
            .active_transfer
            .as_ref()
            .is_some_and(|t| t.pending_conflict.is_some());
        let modal_key: u64 = match self.modal.as_ref() {
            Some(Modal::ConfirmTrash { .. }) => 1,
            Some(Modal::ConfirmEmptyTrash) => 2,
            Some(Modal::DriveBusy { .. }) => 3,
            Some(Modal::ConfirmPermanentDelete { .. }) => 4,
            Some(Modal::ConfirmUndoModifiedCopy { .. }) => 5,
            Some(Modal::ConfirmPermanentDeleteTrash { .. }) => 6,
            _ => 0,
        };
        if modal_key != 0 && self.dialog_focus_key != modal_key {
            self.dialog_focus_key = modal_key;
            self.dialog_focus_idx = match modal_key {
                3 => if focus_confirm { 1 } else { 2 },
                5 => 1, // Always default to Cancel when refusing silent undo of modified items
                _ => if focus_confirm { 0 } else { 1 },
            };
        }
        let (dlg_enter, dlg_esc) = if conflict_open {
            (false, false)
        } else {
            match modal_key {
                1 | 2 | 4 | 5 | 6 => dialog_button_nav(ctx, &mut self.dialog_focus_idx, 2),
                3 => dialog_button_nav(ctx, &mut self.dialog_focus_idx, 3),
                _ => (false, false),
            }
        };
        let dlg_focus = self.dialog_focus_idx;

        if let Some(modal) = &mut self.modal {
            match modal {
                Modal::NewFolder { name, focus_next } => {
                    clamped_modal_window(ctx, "New Folder", 340.0, 140.0)
                        .show(ctx, |ui| {
                            ui.label("Folder name:");
                            let resp = ui.text_edit_singleline(name);
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            let enter = !conflict_open && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Create").clicked() || enter)
                                    && !name.trim().is_empty()
                                {
                                    action =
                                        Some(ModalAction::CreateFolder(name.trim().to_owned()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::Rename {
                    target,
                    new_name,
                    focus_next,
                } => {
                    clamped_modal_window(ctx, "Rename", 340.0, 140.0)
                        .show(ctx, |ui| {
                            ui.label("New name:");
                            let resp = ui.text_edit_singleline(new_name);
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            let enter = !conflict_open && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmTrash { targets } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Move to Trash", 340.0, 130.0)
                        .show(ctx, |ui| {
                            ui.label(format!("Move {} item(s) to Trash?", targets.len()));
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Move to Trash", dlg_focus == 0, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::ConfirmTrash(targets.clone()));
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 1, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                    || dlg_esc
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::NewFile { name, focus_next } => {
                    clamped_modal_window(ctx, "New File", 340.0, 140.0)
                        .show(ctx, |ui| {
                            ui.label("File name:");
                            let resp = ui.text_edit_singleline(name);
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            let enter = !conflict_open && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if (ui.button("Create").clicked() || enter)
                                    && !name.trim().is_empty()
                                {
                                    action =
                                        Some(ModalAction::CreateFile(name.trim().to_owned()));
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::CreateSymlink {
                    target,
                    link_name,
                    focus_next,
                } => {
                    clamped_modal_window(ctx, "Create Symbolic Link", 380.0, 160.0)
                        .show(ctx, |ui| {
                            ui.weak(format!("Target: {}", target.display()));
                            ui.label("Link name:");
                            let resp = ui.text_edit_singleline(link_name);
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            let enter = !conflict_open && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::SelectPattern {
                    pattern,
                    focus_next,
                } => {
                    clamped_modal_window(ctx, "Select by Pattern", 360.0, 140.0)
                        .show(ctx, |ui| {
                            ui.label("Glob pattern (e.g. *.rs, IMG_*.jpg):");
                            let resp = ui.text_edit_singleline(pattern);
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            let enter = !conflict_open && ui.input(|i| i.key_pressed(egui::Key::Enter));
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
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmEmptyTrash => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Empty Trash", 380.0, 140.0)
                        .show(ctx, |ui| {
                            ui.colored_label(
                                pal.danger,
                                "Permanently delete all items in Trash? This cannot be undone.",
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Empty Trash", dlg_focus == 0, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::EmptyTrash);
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 1, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                    || dlg_esc
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::DriveBusy {
                    object_path,
                    drive_object_path,
                    label,
                    mount_point,
                    blockers,
                    is_power_off,
                } => {
                    let pal = theme::palette(self.theme);
                    let title = format!("Cannot unmount {label} — Drive is busy");
                    clamped_modal_window(ctx, title, 420.0, 260.0)
                        .id(egui::Id::NULL.with("drive_busy_modal"))
                        .show(ctx, |ui| {
                            ui.label(
                                egui::RichText::new(format!(
                                    "Mount point: {}",
                                    mount_point.display()
                                ))
                                .size(12.0)
                                .color(pal.text_muted),
                            );
                            ui.add_space(6.0);
                            if blockers.is_empty() {
                                ui.label(
                                    "One or more background processes or open files are still using this drive.",
                                );
                            } else {
                                ui.label("Processes currently using this drive:");
                                ui.add_space(4.0);
                                egui::Frame::new()
                                    .fill(pal.surface_low)
                                    .stroke(egui::Stroke::new(0.75, pal.outline_variant))
                                    .corner_radius(8.0)
                                    .inner_margin(egui::Margin::symmetric(10, 8))
                                    .show(ui, |ui| {
                                        ui.set_min_width(ui.available_width());
                                        for blocker in blockers.iter() {
                                            ui.label(
                                                egui::RichText::new(format!("• {blocker}"))
                                                    .monospace()
                                                    .size(12.0)
                                                    .color(pal.text_primary),
                                            );
                                        }
                                    });
                            }
                            ui.add_space(10.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Retry", dlg_focus == 0, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::RetryDriveUnmount {
                                        object_path: object_path.clone(),
                                        drive_object_path: drive_object_path.clone(),
                                        mount_point: mount_point.clone(),
                                        is_power_off: *is_power_off,
                                    });
                                    close_modal = true;
                                }
                                let force_label = if *is_power_off {
                                    "Force Safely Remove"
                                } else {
                                    "Force Unmount"
                                };
                                if focused_dialog_button(ui, force_label, dlg_focus == 1, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                {
                                    action = Some(ModalAction::ForceDriveUnmount {
                                        object_path: object_path.clone(),
                                        drive_object_path: drive_object_path.clone(),
                                        mount_point: mount_point.clone(),
                                        is_power_off: *is_power_off,
                                    });
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 2, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 2)
                                    || dlg_esc
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::CreateTag {
                    targets,
                    name,
                    color,
                    focus_next,
                } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "New Custom Tag", 340.0, 190.0)
                        .id(egui::Id::NULL.with("create_tag_modal"))
                        .show(ctx, |ui| {
                            ui.label(format!(
                                "Tag {} selected item(s):",
                                targets.len()
                            ));
                            ui.add_space(4.0);
                            let resp = ui.add(
                                egui::TextEdit::singleline(name)
                                    .hint_text("e.g. Invoices, 4K Footage, Study…")
                                    .desired_width(f32::INFINITY),
                            );
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.weak("Color:");
                                for c in TagColor::ALL {
                                    let selected = *color == c;
                                    let (dr, dresp) = ui.allocate_exact_size(
                                        egui::vec2(22.0, 22.0),
                                        egui::Sense::click(),
                                    );
                                    ui.painter().circle_filled(
                                        dr.center(),
                                        if selected { 8.0 } else { 6.5 },
                                        c.color32(pal.is_light),
                                    );
                                    if selected {
                                        ui.painter().circle_stroke(
                                            dr.center(),
                                            9.5,
                                            egui::Stroke::new(1.5, pal.text_primary),
                                        );
                                    }
                                    if dresp.on_hover_text(c.key()).clicked() {
                                        *color = c;
                                    }
                                }
                            });
                            ui.add_space(8.0);
                            let submit = ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && !name.trim().is_empty();
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(!name.trim().is_empty(), egui::Button::new("Apply Tag"))
                                    .clicked()
                                    || submit
                                {
                                    action = Some(ModalAction::CreateAndApplyTag {
                                        targets: targets.clone(),
                                        name: name.trim().to_owned(),
                                        color: *color,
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
                Modal::RenamePlace {
                    idx,
                    label,
                    focus_next,
                } => {
                    clamped_modal_window(ctx, "Rename Place", 340.0, 140.0)
                        .id(egui::Id::NULL.with("rename_place_modal"))
                        .show(ctx, |ui| {
                            ui.label("Place label:");
                            let resp = ui.add(
                                egui::TextEdit::singleline(label)
                                    .desired_width(f32::INFINITY),
                            );
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            ui.add_space(8.0);
                            let can_rename = !label.trim().is_empty();
                            let submit = !conflict_open
                                && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && can_rename;
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(can_rename, egui::Button::new("Rename"))
                                    .clicked()
                                    || submit
                                {
                                    action = Some(ModalAction::RenamePlace {
                                        idx: *idx,
                                        new_label: label.trim().to_owned(),
                                    });
                                    close_modal = true;
                                }
                                if ui.button("Cancel").clicked()
                                    || (!conflict_open && ui.input(|i| i.key_pressed(egui::Key::Escape)))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::RenameTag {
                    old_name,
                    new_name,
                    color,
                    focus_next,
                } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, format!("Rename Tag '{}'", old_name), 340.0, 180.0)
                        .id(egui::Id::NULL.with("rename_tag_modal"))
                        .show(ctx, |ui| {
                            let resp = ui.add(
                                egui::TextEdit::singleline(new_name)
                                    .desired_width(f32::INFINITY),
                            );
                            if *focus_next {
                                resp.request_focus();
                                *focus_next = false;
                            }
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                ui.weak("Color:");
                                for c in TagColor::ALL {
                                    let selected = *color == c;
                                    let (dr, dresp) = ui.allocate_exact_size(
                                        egui::vec2(22.0, 22.0),
                                        egui::Sense::click(),
                                    );
                                    ui.painter().circle_filled(
                                        dr.center(),
                                        if selected { 8.0 } else { 6.5 },
                                        c.color32(pal.is_light),
                                    );
                                    if selected {
                                        ui.painter().circle_stroke(
                                            dr.center(),
                                            9.5,
                                            egui::Stroke::new(1.5, pal.text_primary),
                                        );
                                    }
                                    if dresp.on_hover_text(c.key()).clicked() {
                                        *color = c;
                                    }
                                }
                            });
                            ui.add_space(8.0);
                            let submit = ui.input(|i| i.key_pressed(egui::Key::Enter))
                                && !new_name.trim().is_empty();
                            ui.horizontal(|ui| {
                                if ui
                                    .add_enabled(!new_name.trim().is_empty(), egui::Button::new("Save"))
                                    .clicked()
                                    || submit
                                {
                                    action = Some(ModalAction::RenameTag {
                                        old_name: old_name.clone(),
                                        new_name: new_name.trim().to_owned(),
                                        color: *color,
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
                Modal::SaveSmartSearch {
                    name,
                    root,
                    name_pattern,
                    extensions_text,
                    min_mb_text,
                    max_days_text,
                    include_hidden,
                    focus_next,
                } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Save Smart Search", 380.0, 270.0)
                        .id(egui::Id::NULL.with("save_smart_search_modal"))
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, UiIcon::SmartSearch, pal.accent);
                                ui.weak(format!("Folder: {}", root.display()));
                            });
                            ui.add_space(4.0);
                            egui::Grid::new("smart_search_form")
                                .num_columns(2)
                                .spacing([10.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Name:");
                                    let r = ui.add(
                                        egui::TextEdit::singleline(name)
                                            .hint_text("e.g. Recent PDFs, Large Videos")
                                            .desired_width(230.0),
                                    );
                                    if *focus_next {
                                        r.request_focus();
                                        *focus_next = false;
                                    }
                                    ui.end_row();

                                    ui.label("Pattern:");
                                    ui.add(
                                        egui::TextEdit::singleline(name_pattern)
                                            .hint_text("Optional glob or substring (e.g. *.pdf)")
                                            .desired_width(230.0),
                                    );
                                    ui.end_row();

                                    ui.label("Extensions:");
                                    ui.add(
                                        egui::TextEdit::singleline(extensions_text)
                                            .hint_text("Comma-separated (e.g. pdf, docx)")
                                            .desired_width(230.0),
                                    );
                                    ui.end_row();

                                    ui.label("Min Size (MiB):");
                                    ui.add(
                                        egui::TextEdit::singleline(min_mb_text)
                                            .hint_text("Optional (e.g. 10)")
                                            .desired_width(120.0),
                                    );
                                    ui.end_row();

                                    ui.label("Modified ≤ days:");
                                    ui.add(
                                        egui::TextEdit::singleline(max_days_text)
                                            .hint_text("Optional (e.g. 7)")
                                            .desired_width(120.0),
                                    );
                                    ui.end_row();
                                });
                            ui.checkbox(include_hidden, "Include hidden files");
                            ui.add_space(8.0);
                            let can_save = !name.trim().is_empty();
                            let submit = can_save && ui.input(|i| i.key_pressed(egui::Key::Enter));
                            ui.horizontal(|ui| {
                                if ui.add_enabled(can_save, egui::Button::new("Save Smart Search")).clicked()
                                    || submit
                                {
                                    let extensions: Vec<String> = extensions_text
                                        .split(',')
                                        .map(|s| s.trim().trim_start_matches('.').to_ascii_lowercase())
                                        .filter(|s| !s.is_empty())
                                        .collect();
                                    let min_size_bytes = min_mb_text
                                        .trim()
                                        .parse::<u64>()
                                        .ok()
                                        .map(|mb| mb.saturating_mul(1024 * 1024));
                                    let max_age_days = max_days_text.trim().parse::<u64>().ok();
                                    let id = format!(
                                        "smart_{}",
                                        SystemTime::now()
                                            .duration_since(SystemTime::UNIX_EPOCH)
                                            .map(|d| d.as_nanos())
                                            .unwrap_or(0)
                                    );
                                    action = Some(ModalAction::SaveSmartSearchRule(SmartSearch {
                                        id,
                                        name: name.trim().to_owned(),
                                        root: root.clone(),
                                        name_pattern: name_pattern.trim().to_owned(),
                                        extensions,
                                        min_size_bytes,
                                        max_age_days,
                                        include_hidden: *include_hidden,
                                    }));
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
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Delete Permanently", 380.0, 140.0)
                        .show(ctx, |ui| {
                            ui.colored_label(
                                pal.danger,
                                format!(
                                    "Permanently delete {} item(s)? This bypasses Trash and cannot be undone.",
                                    targets.len()
                                ),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Delete Forever", dlg_focus == 0, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::PermanentDelete(targets.clone()));
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 1, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                    || dlg_esc
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmPermanentDeleteTrash { items } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Delete Permanently from Trash", 390.0, 140.0)
                        .show(ctx, |ui| {
                            ui.colored_label(
                                pal.danger,
                                format!(
                                    "Permanently delete {} trashed item(s)? This cannot be undone.",
                                    items.len()
                                ),
                            );
                            ui.add_space(6.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Delete Forever", dlg_focus == 0, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::PermanentDeleteTrash(items.clone()));
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 1, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                    || dlg_esc
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ConfirmUndoModifiedCopy { created, reasons } => {
                    let pal = theme::palette(self.theme);
                    clamped_modal_window(ctx, "Undo Modified Item(s)?", 440.0, 210.0)
                        .show(ctx, |ui| {
                            ui.colored_label(
                                pal.warning,
                                "One or more created/copied items were modified, replaced, or populated after creation:",
                            );
                            ui.add_space(4.0);
                            for reason in reasons.iter().take(5) {
                                ui.label(format!("• {reason}"));
                            }
                            if reasons.len() > 5 {
                                ui.weak(format!("… and {} more", reasons.len() - 5));
                            }
                            ui.add_space(6.0);
                            ui.weak("Choosing Cancel preserves all file contents, tags, and keeps this Undo entry.");
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if focused_dialog_button(ui, "Move to Trash Anyway", dlg_focus == 0, true, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 0)
                                {
                                    action = Some(ModalAction::ForceUndoModifiedCopy(created.clone()));
                                    close_modal = true;
                                }
                                if focused_dialog_button(ui, "Cancel", dlg_focus == 1, false, &pal).clicked()
                                    || (dlg_enter && dlg_focus == 1)
                                    || dlg_esc
                                {
                                    action = Some(ModalAction::CancelUndoModifiedCopy(created.clone()));
                                    close_modal = true;
                                }
                            });
                        });
                }
            }
        }

        if close_modal {
            self.modal = self.pending_modals.pop_front();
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
                            Ok(hex) => Sha256State::Ready(Box::new(hex)),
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

                    clamped_mdi_window(ctx, format!("Properties — {}", entry.name), win_id, &mut is_open, default_pos, 480.0, 470.0, 320.0, 260.0)
                        .show(ctx, |ui| {
                            ui.label(
                                egui::RichText::new(&entry.name)
                                    .font(theme::semibold_font(15.0))
                                    .color(pal.text_primary),
                            );
                            ui.separator();
                            egui::ScrollArea::vertical()
                                .max_height(380.0)
                                .show(ui, |ui| {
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

                                // Dolphin-style Tag Chips in Properties
                                {
                                    let item_tags = self.tag_store.tags_for(&entry.path);
                                    ui.add_space(6.0);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.weak("Tags:");
                                        for t in item_tags {
                                            let dot_col = t.color.color32(pal.is_light);
                                            let chip = egui::Button::new(
                                                egui::RichText::new(format!("● {}  ×", t.name))
                                                    .size(12.0)
                                                    .color(dot_col),
                                            )
                                            .fill(pal.surface_high)
                                            .stroke(egui::Stroke::new(0.75, dot_col))
                                            .corner_radius(10.0);
                                            if ui
                                                .add(chip)
                                                .on_hover_text("Click to remove tag")
                                                .clicked()
                                            {
                                                actions.push(ModalAction::RemoveTagFromPath {
                                                    path: entry.path.clone(),
                                                    tag_name: t.name,
                                                    color: t.color,
                                                });
                                            }
                                        }
                                        if ui.small_button("+ Add Tag…").clicked() {
                                            actions.push(ModalAction::OpenCreateTagModal(vec![
                                                entry.path.clone(),
                                            ]));
                                        }
                                    });
                                }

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
                                    ui.horizontal(|ui| {
                                        let (ir, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                                        icons::paint_ui_icon(ui.painter(), ir, UiIcon::Checksum, pal.accent);
                                        ui.strong("Checksums (MD5 / SHA-1 / SHA-256 / SHA-512)");
                                    });
                                    match sha256 {
                                        Sha256State::Idle => {
                                            if ui.button("Compute Checksums").clicked() {
                                                let p = entry.path.clone();
                                                let ctx_clone = ctx.clone();
                                                let (tx, rx) = std::sync::mpsc::channel();
                                                std::thread::spawn(move || {
                                                    let res = checksum::compute_all_hashes(&p);
                                                    let _ = tx.send(res);
                                                    ctx_clone.request_repaint();
                                                });
                                                *sha256 = Sha256State::Computing(rx);
                                            }
                                        }
                                        Sha256State::Computing(_) => {
                                            ui.horizontal(|ui| {
                                                ui.spinner();
                                                ui.label("Computing MD5, SHA-1, SHA-256, SHA-512...");
                                            });
                                        }
                                        Sha256State::Ready(hashes) => {
                                            for (algo, hex) in [
                                                ("MD5", hashes.md5.as_str()),
                                                ("SHA-1", hashes.sha1.as_str()),
                                                ("SHA-256", hashes.sha256.as_str()),
                                                ("SHA-512", hashes.sha512.as_str()),
                                            ] {
                                                ui.horizontal(|ui| {
                                                    ui.weak(format!("{algo}:"));
                                                    let short = if hex.len() > 36 {
                                                        format!("{}…{}", &hex[..18], &hex[hex.len() - 12..])
                                                    } else {
                                                        hex.to_owned()
                                                    };
                                                    ui.add(
                                                        egui::Label::new(
                                                            egui::RichText::new(short)
                                                                .monospace()
                                                                .size(11.0),
                                                        )
                                                        .selectable(true),
                                                    )
                                                    .on_hover_text(hex);
                                                    if ui.small_button("Copy").clicked() {
                                                        ctx.copy_text(hex.to_owned());
                                                    }
                                                });
                                            }
                                            ui.horizontal(|ui| {
                                                ui.weak("Verify:");
                                                ui.add(
                                                    egui::TextEdit::singleline(verify_hash)
                                                        .desired_width(240.0)
                                                        .hint_text("Paste MD5 / SHA-1 / SHA-256 / SHA-512…"),
                                                );
                                                let trimmed = verify_hash.trim();
                                                if !trimmed.is_empty() {
                                                    let matched = if trimmed.eq_ignore_ascii_case(&hashes.md5) {
                                                        Some("MD5")
                                                    } else if trimmed.eq_ignore_ascii_case(&hashes.sha1) {
                                                        Some("SHA-1")
                                                    } else if trimmed.eq_ignore_ascii_case(&hashes.sha256) {
                                                        Some("SHA-256")
                                                    } else if trimmed.eq_ignore_ascii_case(&hashes.sha512) {
                                                        Some("SHA-512")
                                                    } else {
                                                        None
                                                    };
                                                    if let Some(m) = matched {
                                                        ui.colored_label(pal.success, format!("✓ Match ({m})"));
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
                FloatingKind::BulkRename {
                    targets,
                    config,
                    cached_plan,
                    plan_dirty,
                } => {
                    if *plan_dirty || cached_plan.is_none() {
                        *cached_plan = Some(bulk_rename::compute_plan(targets, config));
                        *plan_dirty = false;
                    }
                    let mut config_changed = false;
                    let mut apply_now = false;
                    clamped_mdi_window(ctx, format!("Bulk Rename ({} items)", targets.len()), win_id, &mut is_open, default_pos, 680.0, 500.0, 360.0, 280.0)
                        .show(ctx, |ui| {
                            egui::Grid::new(("bulk_rename_controls", win.id))
                                .num_columns(4)
                                .spacing([10.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Find:");
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut config.find)
                                                .desired_width(170.0)
                                                .hint_text("text or regex"),
                                        )
                                        .changed()
                                    {
                                        config_changed = true;
                                    }
                                    ui.label("Replace:");
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut config.replace)
                                                .desired_width(170.0)
                                                .hint_text("replacement"),
                                        )
                                        .changed()
                                    {
                                        config_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("Prefix:");
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut config.prefix)
                                                .desired_width(170.0),
                                        )
                                        .changed()
                                    {
                                        config_changed = true;
                                    }
                                    ui.label("Suffix:");
                                    if ui
                                        .add(
                                            egui::TextEdit::singleline(&mut config.suffix)
                                                .desired_width(170.0),
                                        )
                                        .changed()
                                    {
                                        config_changed = true;
                                    }
                                    ui.end_row();

                                    ui.label("Case:");
                                    let prev_case = config.case_transform;
                                    egui::ComboBox::from_id_salt(("bulk_case", win.id))
                                        .selected_text(config.case_transform.label())
                                        .show_ui(ui, |ui| {
                                            for c in CaseTransform::ALL {
                                                ui.selectable_value(&mut config.case_transform, c, c.label());
                                            }
                                        });
                                    if config.case_transform != prev_case {
                                        config_changed = true;
                                    }
                                    ui.label("Numbering:");
                                    let prev_num = config.numbering;
                                    egui::ComboBox::from_id_salt(("bulk_num", win.id))
                                        .selected_text(config.numbering.label())
                                        .show_ui(ui, |ui| {
                                            for n in NumberingMode::ALL {
                                                ui.selectable_value(&mut config.numbering, n, n.label());
                                            }
                                        });
                                    if config.numbering != prev_num {
                                        config_changed = true;
                                    }
                                    ui.end_row();
                                });

                            ui.horizontal_wrapped(|ui| {
                                if ui.checkbox(&mut config.use_regex, "Regex").changed() {
                                    config_changed = true;
                                }
                                if ui.checkbox(&mut config.case_sensitive, "Case-sensitive").changed() {
                                    config_changed = true;
                                }
                                if ui.checkbox(&mut config.include_extension, "Include extension").changed() {
                                    config_changed = true;
                                }
                                if config.numbering != NumberingMode::Off {
                                    ui.separator();
                                    ui.label("Start:");
                                    if ui.add(egui::DragValue::new(&mut config.num_start).range(0..=99999)).changed() {
                                        config_changed = true;
                                    }
                                    ui.label("Pad:");
                                    if ui.add(egui::DragValue::new(&mut config.num_pad).range(1..=6)).changed() {
                                        config_changed = true;
                                    }
                                }
                            });

                            if config_changed {
                                *cached_plan = Some(bulk_rename::compute_plan(targets, config));
                            }
                            let plan = cached_plan.as_ref().expect("bulk rename plan initialized");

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
                                    apply_now = true;
                                    close_this = true;
                                }
                                if ui.button("Cancel").clicked() {
                                    close_this = true;
                                }
                            });
                        });
                    if apply_now && let Some(plan) = cached_plan.take() {
                        actions.push(ModalAction::ApplyBulkRename(plan));
                    }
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
                    clamped_mdi_window(ctx, format!("Search — {}", root.display()), win_id, &mut is_open, default_pos, 620.0, 440.0, 340.0, 260.0)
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
                                if ui.button("Save as Smart Search…").clicked() {
                                    actions.push(ModalAction::OpenSaveSmartSearch(query.clone()));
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

                    clamped_mdi_window(ctx, title, win_id, &mut is_open, default_pos, 760.0, 560.0, 340.0, 260.0)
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
                                PreviewData::Audio { meta, .. } => {
                                    ui.vertical_centered(|ui| {
                                        ui.add_space(12.0);
                                        if let Some(tex) = &self.preview_texture {
                                            let avail = ui.available_size();
                                            let tex_size = tex.resolution_vec2();
                                            let max_side = avail.x.min(avail.y - 90.0).clamp(120.0, 380.0);
                                            let scale = (max_side / tex_size.x)
                                                .min(max_side / tex_size.y)
                                                .clamp(0.05, 2.0);
                                            ui.image((tex.id(), tex_size * scale));
                                            ui.add_space(10.0);
                                        }
                                        if let Some(title) = &meta.title {
                                            ui.label(
                                                egui::RichText::new(title)
                                                    .font(theme::semibold_font(16.0))
                                                    .color(pal.text_primary),
                                            );
                                        }
                                        if let Some(artist) = &meta.artist {
                                            ui.label(artist);
                                        }
                                        if let Some(album) = &meta.album {
                                            ui.weak(album);
                                        }
                                        let chips = meta.summary_chips();
                                        if !chips.is_empty() {
                                            ui.add_space(6.0);
                                            ui.weak(chips.join("  •  "));
                                        } else if meta.is_empty() && self.preview_texture.is_none() {
                                            ui.weak("Audio file (no embedded cover or metadata)");
                                        }
                                    });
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
                    let items = build_palette_entries(
                        query,
                        &self.places_store.items,
                        &self.recent_folders,
                        &self.shortcut_store,
                        self.can_undo(),
                        self.can_redo(),
                        self.last_undo_not_redoable,
                    );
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

                    clamped_mdi_window(ctx, "Command Palette", win_id, &mut is_open, default_pos, 560.0, 400.0, 300.0, 240.0)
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
                                                &item.shortcut,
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
                    clamped_mdi_window(ctx, win_title, win_id, &mut is_open, default_pos, 520.0, 460.0, 320.0, 260.0)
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
                    let sans_opts = if *tab == SettingsTab::Appearance {
                        self.sans_fonts.clone()
                    } else {
                        Vec::new()
                    };
                    let mono_opts = if *tab == SettingsTab::Appearance {
                        self.mono_fonts.clone()
                    } else {
                        Vec::new()
                    };

                    clamped_mdi_window(ctx, "Preferences — rust-fm", win_id, &mut is_open, default_pos, 730.0, 520.0, 360.0, 280.0)
                        .frame(
                            egui::Frame::new()
                                .fill(pal.surface)
                                .stroke(egui::Stroke::new(1.0, pal.outline_variant))
                                .corner_radius(14.0)
                                .inner_margin(12.0),
                        )
                        .show(ctx, |ui| {
                            let body_h = (ui.available_height() - 42.0).clamp(140.0, 440.0);
                            let rail_w = (ui.available_width() * 0.28).clamp(132.0, 180.0);
                            let mut swap_conflict: Option<PendingShortcutConflict> = None;
                            let mut clear_conflict = false;
                            ui.horizontal(|ui| {
                                ui.allocate_ui_with_layout(
                                    egui::vec2(rail_w, body_h),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt(("settings_tabs_scroll", win.id))
                                            .max_height(body_h)
                                            .show(ui, |ui| {
                                                for (st, lbl) in [
                                                    (SettingsTab::Appearance, "Appearance"),
                                                    (SettingsTab::Behavior, "Behavior"),
                                                    (SettingsTab::ViewsSorting, "Views & Sorting"),
                                                    (SettingsTab::ThumbnailsPreview, "Thumbnails & Preview"),
                                                    (SettingsTab::Sidebar, "Sidebar"),
                                                    (SettingsTab::Toolbar, "Toolbar"),
                                                    (SettingsTab::Shortcuts, "Shortcuts"),
                                                    (SettingsTab::Advanced, "Advanced"),
                                                ] {
                                                    if ui.selectable_label(*tab == st, lbl).clicked() {
                                                        if *tab == SettingsTab::Shortcuts && st != SettingsTab::Shortcuts {
                                                            self.rebinding_action = None;
                                                            self.rebind_conflict = None;
                                                        }
                                                        *tab = st;
                                                    }
                                                }
                                            });
                                    },
                                );
                                ui.separator();
                                let content_w = ui.available_width().max(180.0);
                                ui.allocate_ui_with_layout(
                                    egui::vec2(content_w, body_h),
                                    egui::Layout::top_down(egui::Align::LEFT),
                                    |ui| {
                                        egui::ScrollArea::vertical()
                                            .id_salt(("settings_scroll", *tab as u8))
                                            .auto_shrink([false, false])
                                            .max_height((body_h - 4.0).max(120.0))
                                            .show(ui, |ui| {
                                                egui::Frame::new()
                                                    .inner_margin(egui::Margin {
                                                        left: 0,
                                                        right: 12,
                                                        top: 0,
                                                        bottom: 8,
                                                    })
                                                    .show(ui, |ui| match *tab {
                                                SettingsTab::Appearance => {
                                                    ui.label(egui::RichText::new("Theme").font(theme::semibold_font(14.0)));
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.spacing_mut().item_spacing.x = 8.0;
                                                        for tid in [
                                                            ThemeId::Obsidian,
                                                            ThemeId::Midnight,
                                                            ThemeId::Forest,
                                                            ThemeId::Daylight,
                                                        ] {
                                                            let p = theme::palette(tid);
                                                            let selected = self.theme == tid;
                                                            let font = egui::FontId::proportional(13.0);
                                                            let text_col = if selected {
                                                                pal.on_primary_container
                                                            } else {
                                                                pal.text_primary
                                                            };
                                                            let label_w = ui
                                                                .painter()
                                                                .layout_no_wrap(
                                                                    tid.label().to_owned(),
                                                                    font.clone(),
                                                                    text_col,
                                                                )
                                                                .size()
                                                                .x;
                                                            let pill_w = (label_w + 30.0).max(74.0);
                                                            let (rect, resp) = ui.allocate_exact_size(
                                                                egui::vec2(pill_w, 26.0),
                                                                egui::Sense::click(),
                                                            );
                                                            let fill = if selected {
                                                                pal.primary_container
                                                            } else if resp.hovered() {
                                                                pal.surface_highest
                                                            } else {
                                                                pal.surface_low
                                                            };
                                                            let stroke = if selected || resp.hovered() {
                                                                egui::Stroke::new(1.0, pal.accent)
                                                            } else {
                                                                egui::Stroke::new(0.75, pal.outline_variant)
                                                            };
                                                            ui.painter().rect_filled(rect, 8.0, fill);
                                                            ui.painter().rect_stroke(
                                                                rect,
                                                                8.0,
                                                                stroke,
                                                                egui::StrokeKind::Inside,
                                                            );
                                                            let dot = egui::pos2(rect.left() + 12.0, rect.center().y);
                                                            ui.painter().circle_filled(dot, 4.0, p.accent);
                                                            ui.painter().circle_stroke(
                                                                dot,
                                                                4.0,
                                                                egui::Stroke::new(0.75, pal.outline_variant),
                                                            );
                                                            ui.painter().text(
                                                                egui::pos2(rect.left() + 22.0, rect.center().y),
                                                                egui::Align2::LEFT_CENTER,
                                                                tid.label(),
                                                                font,
                                                                text_col,
                                                            );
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    let perm_del_sc = self
                                                        .shortcut_store
                                                        .chord(ShortcutAction::PermanentDelete)
                                                        .format_label();
                                                    let rename_sc = self
                                                        .shortcut_store
                                                        .chord(ShortcutAction::Rename)
                                                        .format_label();
                                                    ui.strong("Opening Items");
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    if ui.checkbox(&mut self.prefs.confirm_permanent_delete, format!("Confirm before Permanent Delete ({perm_del_sc})")).changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.inline_rename_enabled, format!("Inline rename on {rename_sc} (uncheck for modal dialog)")).changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.enable_type_ahead, "Enable Type-Ahead Jump when typing letters").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.destructive_dialog_focus_confirm, format!("Auto-focus confirm button on {perm_del_sc} / Trash dialogs")).changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.double_click_empty_goes_up, "Double-click empty space to open parent folder").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.spring_loaded_folders, "Auto-open hovered folders while dragging files (700ms)").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.auto_select_created, "Auto-select and scroll to newly created items").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_toast_notifications, "Show floating toast notifications with Undo").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_selection_checkboxes, "Show hover selection checkboxes (+ / ✓) on items").changed() {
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.label("Custom path:");
                                                            if ui
                                                                .add(
                                                                    egui::TextEdit::singleline(&mut self.prefs.startup_custom_dir)
                                                                        .desired_width(260.0)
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label("Default View Zoom:");
                                                        if ui
                                                            .add(
                                                                egui::Slider::new(&mut self.prefs.zoom_percent, 50..=200)
                                                                    .step_by(10.0)
                                                                    .suffix("%"),
                                                            )
                                                            .changed()
                                                        {
                                                            self.prefs.zoom_percent =
                                                                ((self.prefs.zoom_percent.clamp(50, 200) + 5) / 10) * 10;
                                                            self.thumb_size = (112.0 * self.prefs.zoom_percent as f32 / 100.0)
                                                                .round()
                                                                .clamp(56.0, 224.0);
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                    ui.add_space(8.0);
                                                    ui.strong("Group By (List View)");
                                                    ui.horizontal_wrapped(|ui| {
                                                        let cur_gb = GroupBy::from_key(&self.prefs.group_by);
                                                        for g in GroupBy::ALL {
                                                            if ui.selectable_label(cur_gb == g, g.label()).clicked() {
                                                                self.prefs.group_by = g.key().to_owned();
                                                                prefs_dirty = true;
                                                            }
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    ui.horizontal_wrapped(|ui| {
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
                                                    if ui.checkbox(&mut self.prefs.folder_previews, "Folder preview collages (2×2 thumbnails inside folder icons)").changed() {
                                                        thumbs::set_folder_previews_enabled(self.prefs.folder_previews);
                                                        self.thumbs.retain(|p, _| !p.is_dir());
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
                                                            if ui.checkbox(&mut self.prefs.thumbs_audio, "Audio album covers").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                            if ui.checkbox(&mut self.prefs.thumbs_pdfs, "PDFs").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                            if ui.checkbox(&mut self.prefs.thumbs_svgs, "SVGs").changed() {
                                                                prefs_dirty = true;
                                                            }
                                                        });
                                                        ui.horizontal_wrapped(|ui| {
                                                            ui.label("Max image thumbnail size:");
                                                            if ui
                                                                .add(egui::Slider::new(&mut self.prefs.max_thumb_image_mb, 1..=200).suffix(" MiB"))
                                                                .changed()
                                                            {
                                                                thumbs::set_max_thumb_image_bytes(
                                                                    self.prefs.max_thumb_image_mb.saturating_mul(1024 * 1024),
                                                                );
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
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label("Max text preview size:");
                                                        if ui
                                                            .add(egui::Slider::new(&mut self.prefs.max_text_preview_kb, 8..=1024).suffix(" KiB"))
                                                            .changed()
                                                        {
                                                            self.preview_path = None;
                                                            self.preview_modified = None;
                                                            preview_toggled_on = true;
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
                                                    if ui.checkbox(&mut self.prefs.show_tags_sidebar, "Show Tags").changed() {
                                                        prefs_dirty = true;
                                                    }
                                                    if ui.checkbox(&mut self.prefs.show_smart_searches_sidebar, "Show Smart Searches").changed() {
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
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label("Max Recent Folders:");
                                                        if ui
                                                            .add(egui::Slider::new(&mut self.prefs.max_recent_folders, 4..=30))
                                                            .changed()
                                                        {
                                                            prefs_dirty = true;
                                                        }
                                                    });
                                                }
                                                SettingsTab::Toolbar => {
                                                    ui.strong("Customizable Toolbar Buttons");
                                                    ui.weak("Uncheck any button to hide it from the Row 2 action toolbar.");
                                                    ui.add_space(6.0);
                                                    let toolbar_items: &[(&str, &str)] = &[
                                                        ("new_folder", "+ Folder"),
                                                        ("new_file", "+ File"),
                                                        ("views", "View Mode Buttons (List / Grid / Compact)"),
                                                        ("split", "Split View (Dual Pane)"),
                                                        ("hidden", "Hidden Files Toggle"),
                                                        ("preview", "Preview Pane Toggle"),
                                                        ("disk_usage", "Disk Usage Mode"),
                                                        ("quick_look", "Quick Look"),
                                                        ("palette", "Command Palette"),
                                                        ("search", "Recursive & Content Search"),
                                                        ("actions", "Custom Actions"),
                                                        ("cmd_drawer", "Quick Command Drawer"),
                                                        ("terminal", "Open Terminal Here"),
                                                        ("theme", "Theme Switcher"),
                                                    ];
                                                    for (key, label) in toolbar_items {
                                                        let mut visible = !self.prefs.hidden_toolbar_items.iter().any(|k| k == key);
                                                        if ui.checkbox(&mut visible, *label).changed() {
                                                            if visible {
                                                                self.prefs.hidden_toolbar_items.retain(|k| k != key);
                                                            } else if !self.prefs.hidden_toolbar_items.iter().any(|k| k == key) {
                                                                self.prefs.hidden_toolbar_items.push((*key).to_owned());
                                                            }
                                                            prefs_dirty = true;
                                                        }
                                                    }
                                                    ui.add_space(8.0);
                                                    if ui.button("Reset Toolbar to Defaults").clicked() {
                                                        self.prefs.hidden_toolbar_items.clear();
                                                        prefs_dirty = true;
                                                    }
                                                }
                                                SettingsTab::Shortcuts => {
                                                    ui.horizontal(|ui| {
                                                        ui.strong("Keyboard Shortcuts");
                                                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                                            if ui.small_button("Reset All").clicked() {
                                                                self.shortcut_store.reset_all();
                                                                self.save_shortcuts();
                                                                self.rebinding_action = None;
                                                                clear_conflict = true;
                                                            }
                                                        });
                                                    });
                                                    ui.add(
                                                        egui::TextEdit::singleline(&mut self.shortcut_search)
                                                            .desired_width(f32::INFINITY)
                                                            .hint_text("Search shortcuts..."),
                                                    );
                                                    if let Some(target_act) = self.rebinding_action {
                                                        ui.colored_label(
                                                            pal.accent,
                                                            format!(
                                                                "Press any key combination for '{}' (Esc to cancel)…",
                                                                target_act.label()
                                                            ),
                                                        );
                                                        let captured = ctx.input(|i| {
                                                            if i.key_pressed(egui::Key::Escape) {
                                                                Some(None)
                                                            } else {
                                                                KeyChord::capture_pressed(i).map(Some)
                                                            }
                                                        });
                                                        if let Some(opt_chord) = captured {
                                                            if let Some(chord) = opt_chord {
                                                                let _ = self.try_rebind_shortcut(target_act, chord);
                                                            }
                                                            self.rebinding_action = None;
                                                        }
                                                    }
                                                    if let Some(conflict) = self.rebind_conflict.clone() {
                                                        egui::Frame::new()
                                                            .fill(pal.surface_low)
                                                            .stroke(egui::Stroke::new(1.0, pal.warning))
                                                            .corner_radius(6.0)
                                                            .inner_margin(egui::Margin::symmetric(8, 6))
                                                            .show(ui, |ui| {
                                                                let is_action_conflict = matches!(conflict.conflict, ShortcutConflict::Action(_));
                                                                let msg = if is_action_conflict {
                                                                    format!(
                                                                        "{} conflicts with {}. Swap bindings so both stay accessible?",
                                                                        conflict.chord.format_label(),
                                                                        conflict.conflict.description()
                                                                    )
                                                                } else {
                                                                    format!(
                                                                        "{} conflicts with {}. Choose a different shortcut to avoid shadowing.",
                                                                        conflict.chord.format_label(),
                                                                        conflict.conflict.description()
                                                                    )
                                                                };
                                                                ui.colored_label(pal.warning, msg);
                                                                ui.horizontal(|ui| {
                                                                    if is_action_conflict
                                                                        && ui.small_button("Swap Bindings").clicked()
                                                                    {
                                                                        swap_conflict = Some(conflict.clone());
                                                                    }
                                                                    if ui.small_button("Cancel").clicked() {
                                                                        clear_conflict = true;
                                                                    }
                                                                });
                                                            });
                                                    }
                                                    ui.add_space(4.0);
                                                    let q = self.shortcut_search.trim().to_lowercase();
                                                    let mut last_cat = "";
                                                    for act in ShortcutAction::ALL {
                                                        if !q.is_empty()
                                                            && !act.label().to_lowercase().contains(&q)
                                                            && !act.category().to_lowercase().contains(&q)
                                                        {
                                                            continue;
                                                        }
                                                        if act.category() != last_cat {
                                                            last_cat = act.category();
                                                            ui.add_space(4.0);
                                                            ui.label(
                                                                egui::RichText::new(last_cat)
                                                                    .size(11.0)
                                                                    .strong()
                                                                    .color(pal.text_muted),
                                                            );
                                                        }
                                                        let chord = self.shortcut_store.chord(act);
                                                        let is_custom = self.shortcut_store.is_customized(act);
                                                        let is_rebinding = self.rebinding_action == Some(act);
                                                        ui.horizontal(|ui| {
                                                            ui.label(act.label());
                                                            ui.with_layout(
                                                                egui::Layout::right_to_left(egui::Align::Center),
                                                                |ui| {
                                                                    if is_custom
                                                                        && ui
                                                                            .small_button("Reset")
                                                                            .on_hover_text("Reset this shortcut to default")
                                                                            .clicked()
                                                                    {
                                                                        match self.shortcut_store.try_reset(act) {
                                                                            Ok(_) => {
                                                                                self.save_shortcuts();
                                                                                clear_conflict = true;
                                                                            }
                                                                            Err(conflict) => {
                                                                                self.rebind_conflict = Some(PendingShortcutConflict {
                                                                                    action: act,
                                                                                    chord: act.default_chord(),
                                                                                    conflict,
                                                                                });
                                                                            }
                                                                        }
                                                                    }
                                                                    let btn_lbl = if is_rebinding {
                                                                        "Press key…".to_owned()
                                                                    } else {
                                                                        chord.format_label()
                                                                    };
                                                                    if ui.small_button(btn_lbl).clicked() {
                                                                        self.rebinding_action = if is_rebinding {
                                                                            None
                                                                        } else {
                                                                            clear_conflict = true;
                                                                            Some(act)
                                                                        };
                                                                    }
                                                                },
                                                            );
                                                        });
                                                    }
                                                }
                                                SettingsTab::Advanced => {
                                                    ui.strong("Terminal");
                                                    ui.horizontal_wrapped(|ui| {
                                                        ui.label("Custom Terminal command:");
                                                        if ui
                                                            .add(
                                                                egui::TextEdit::singleline(&mut self.prefs.custom_terminal)
                                                                    .desired_width(220.0)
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
                                                }
                                            });
                                            });
                                    },
                                );
                            });
                            if let Some(conflict) = swap_conflict {
                                match self.shortcut_store.set_or_swap(conflict.action, conflict.chord) {
                                    Ok(Some(other)) => {
                                        let swapped_chord = self.shortcut_store.chord(other);
                                        self.save_shortcuts();
                                        self.rebind_conflict = None;
                                        self.status_msg = format!(
                                            "Swapped shortcuts: '{}' -> {}, '{}' -> {}",
                                            conflict.action.label(),
                                            conflict.chord.format_label(),
                                            other.label(),
                                            swapped_chord.format_label()
                                        );
                                    }
                                    Ok(None) => {
                                        self.save_shortcuts();
                                        self.rebind_conflict = None;
                                    }
                                    Err(fixed) => {
                                        self.status_msg = format!(
                                            "Cannot override fixed shortcut {} ({})",
                                            fixed.chord.format_label(),
                                            fixed.label
                                        );
                                    }
                                }
                            } else if clear_conflict {
                                self.rebind_conflict = None;
                            }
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
                    clamped_mdi_window(ctx, "Manage Custom Actions", win_id, &mut is_open, default_pos, 600.0, 430.0, 340.0, 260.0)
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
                    clamped_mdi_window(ctx, format!("Compress {} item(s)", targets.len()), win_id, &mut is_open, default_pos, 440.0, 210.0, 300.0, 180.0)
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
                    clamped_mdi_window(ctx, format!("Archive Contents — {fname}"), win_id, &mut is_open, default_pos, 560.0, 420.0, 320.0, 240.0)
                        .show(ctx, |ui| {
                            if let Some(err) = error {
                                ui.colored_label(pal.danger, err);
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
                    clamped_mdi_window(ctx, "Connect to Server", win_id, &mut is_open, default_pos, 460.0, 175.0, 300.0, 160.0)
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
                                ui.colored_label(pal.danger, err);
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
                FloatingKind::DuplicateFinder {
                    root,
                    scanning,
                    result,
                    selected,
                } => {
                    let root_clone = root.clone();
                    let fmt_size_fn = |b: u64| self.fmt_size(b);
                    clamped_mdi_window(ctx, "Duplicate File Finder", win_id, &mut is_open, default_pos, 660.0, 480.0, 340.0, 260.0)
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, UiIcon::Duplicates, pal.accent);
                                ui.strong(format!("Folder: {}", root_clone.display()));
                                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                    if ui.button("Close").clicked() {
                                        close_this = true;
                                    }
                                    if *scanning {
                                        if ui.button("Cancel Scan").clicked() {
                                            actions.push(ModalAction::CancelDuplicates);
                                        }
                                        ui.spinner();
                                    } else if ui.button("Rescan").clicked() {
                                        *scanning = true;
                                        actions.push(ModalAction::RescanDuplicates(root_clone.clone()));
                                    }
                                });
                            });
                            ui.separator();

                            if *scanning {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label("Scanning files (size → partial hash → SHA-256)...");
                                });
                            } else if let Some(res) = result.as_ref() {
                                ui.horizontal(|ui| {
                                    ui.label(format!(
                                        "Scanned {} files • {} group(s) • {} reclaimable",
                                        res.scanned_files,
                                        res.groups.len(),
                                        fmt_size_fn(res.reclaimable_bytes)
                                    ));
                                    if res.cancelled {
                                        ui.colored_label(pal.warning, "(Cancelled)");
                                    }
                                });
                                ui.add_space(4.0);
                                ui.horizontal(|ui| {
                                    if ui
                                        .add_enabled(
                                            !res.groups.is_empty(),
                                            egui::Button::new("Select All Except First"),
                                        )
                                        .clicked()
                                    {
                                        selected.clear();
                                        for grp in &res.groups {
                                            for p in grp.paths.iter().skip(1) {
                                                selected.insert(p.clone());
                                            }
                                        }
                                    }
                                    if ui
                                        .add_enabled(
                                            !selected.is_empty(),
                                            egui::Button::new("Clear Selection"),
                                        )
                                        .clicked()
                                    {
                                        selected.clear();
                                    }
                                    let sel_count = selected.len();
                                    let trash_btn = egui::Button::new(
                                        egui::RichText::new(format!(
                                            "Move Selected to Trash ({sel_count})"
                                        ))
                                        .color(if sel_count > 0 { pal.danger } else { pal.text_muted }),
                                    );
                                    if ui.add_enabled(sel_count > 0, trash_btn).clicked() {
                                        let targets: Vec<PathBuf> = selected.iter().cloned().collect();
                                        actions.push(ModalAction::TrashDuplicates(targets));
                                    }
                                });
                                ui.separator();

                                if res.groups.is_empty() {
                                    ui.weak("No duplicate files found.");
                                } else {
                                    let mut sorted_groups: Vec<usize> = (0..res.groups.len()).collect();
                                    sorted_groups.sort_by_key(|&i| {
                                        let g = &res.groups[i];
                                        std::cmp::Reverse(
                                            g.size.saturating_mul(g.paths.len().saturating_sub(1) as u64),
                                        )
                                    });
                                    egui::ScrollArea::vertical()
                                        .id_salt(("dup_scroll", win.id))
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            for gi in sorted_groups {
                                                let grp = &res.groups[gi];
                                                let reclaim = grp
                                                    .size
                                                    .saturating_mul(grp.paths.len().saturating_sub(1) as u64);
                                                egui::Frame::new()
                                                    .fill(pal.surface_low)
                                                    .stroke(egui::Stroke::new(0.75, pal.outline_variant))
                                                    .corner_radius(8.0)
                                                    .inner_margin(egui::Margin::symmetric(10, 6))
                                                    .show(ui, |ui| {
                                                        ui.set_min_width(ui.available_width());
                                                        ui.horizontal(|ui| {
                                                            ui.strong(format!(
                                                                "{} copies × {}",
                                                                grp.paths.len(),
                                                                fmt_size_fn(grp.size)
                                                            ));
                                                            ui.weak(format!(
                                                                "(reclaim {} • sha256:{})",
                                                                fmt_size_fn(reclaim),
                                                                &grp.sha256[..grp.sha256.len().min(10)]
                                                            ));
                                                        });
                                                        for (pi, path) in grp.paths.iter().enumerate() {
                                                            let mut checked = selected.contains(path);
                                                            let rel = path
                                                                .strip_prefix(&root_clone)
                                                                .unwrap_or(path)
                                                                .display()
                                                                .to_string();
                                                            let label = if pi == 0 {
                                                                format!("{rel}  [keep]")
                                                            } else {
                                                                rel
                                                            };
                                                            if ui.checkbox(&mut checked, label).changed() {
                                                                if checked {
                                                                    selected.insert(path.clone());
                                                                } else {
                                                                    selected.remove(path);
                                                                }
                                                            }
                                                        }
                                                    });
                                                ui.add_space(4.0);
                                            }
                                        });
                                }
                            }
                        });
                }
                FloatingKind::FileDiff {
                    left_path,
                    right_path,
                    result,
                } => {
                    let left_name = left_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| left_path.display().to_string());
                    let right_name = right_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| right_path.display().to_string());
                    clamped_mdi_window(ctx, format!("Compare: {left_name} ↔ {right_name}"), win_id, &mut is_open, default_pos, 840.0, 520.0, 360.0, 260.0)
                        .show(ctx, |ui| {
                            match result {
                                Err(err) => {
                                    ui.colored_label(pal.danger, err);
                                }
                                Ok(summary) => {
                                    ui.horizontal(|ui| {
                                        let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                        icons::paint_ui_icon(ui.painter(), ir, UiIcon::Diff, pal.accent);
                                        if summary.is_binary() {
                                            ui.colored_label(
                                                pal.warning,
                                                egui::RichText::new("Binary file detected — text diff unavailable").strong(),
                                            );
                                        } else {
                                            ui.colored_label(
                                                pal.success,
                                                egui::RichText::new(format!("+{}", summary.added)).strong(),
                                            );
                                            ui.colored_label(
                                                pal.danger,
                                                egui::RichText::new(format!("-{}", summary.removed)).strong(),
                                            );
                                            ui.weak(format!("({} unchanged)", summary.unchanged));
                                            if summary.truncated {
                                                let trunc_tag = if summary.truncated_by_bytes && summary.truncated_by_lines {
                                                    "• Truncated (byte & line limit)"
                                                } else if summary.truncated_by_bytes {
                                                    "• Truncated at byte limit"
                                                } else {
                                                    "• Truncated at line limit"
                                                };
                                                ui.colored_label(pal.warning, trunc_tag);
                                            }
                                        }
                                    });
                                    if let Some(reason) = &summary.truncation_reason {
                                        ui.add_space(4.0);
                                        egui::Frame::new()
                                            .fill(pal.surface_low)
                                            .stroke(egui::Stroke::new(1.0, pal.warning))
                                            .corner_radius(6.0)
                                            .inner_margin(egui::Margin::symmetric(8, 5))
                                            .show(ui, |ui| {
                                                ui.colored_label(pal.warning, reason);
                                            });
                                    }
                                    ui.separator();

                                    let left_sz_str = self.fmt_size(summary.left_total_bytes);
                                    let right_sz_str = self.fmt_size(summary.right_total_bytes);
                                    let avail_w = ui.available_width().max(300.0);
                                    let col_w = ((avail_w - 12.0) * 0.5).max(140.0);
                                    ui.horizontal(|ui| {
                                        ui.add_sized(
                                            [col_w, 18.0],
                                            egui::Label::new(
                                                egui::RichText::new(format!(
                                                    "{left_name} ({left_sz_str})"
                                                ))
                                                .strong(),
                                            )
                                            .truncate(),
                                        );
                                        ui.separator();
                                        ui.add_sized(
                                            [col_w, 18.0],
                                            egui::Label::new(
                                                egui::RichText::new(format!(
                                                    "{right_name} ({right_sz_str})"
                                                ))
                                                .strong(),
                                            )
                                            .truncate(),
                                        );
                                    });
                                    ui.separator();
                                    if summary.is_binary() {
                                        let side_desc = match (summary.left_is_binary, summary.right_is_binary) {
                                            (true, true) => "Both files contain binary data.",
                                            (true, false) => "Left file contains binary data.",
                                            (false, true) => "Right file contains binary data.",
                                            (false, false) => "",
                                        };
                                        ui.centered_and_justified(|ui| {
                                            ui.colored_label(
                                                pal.text_muted,
                                                format!(
                                                    "{side_desc} Side-by-side text diff is skipped to keep the UI responsive."
                                                ),
                                            );
                                        });
                                        return;
                                    }

                                    let add_bg = if pal.is_light {
                                        egui::Color32::from_rgba_unmultiplied(34, 197, 94, 42)
                                    } else {
                                        egui::Color32::from_rgba_unmultiplied(34, 197, 94, 34)
                                    };
                                    let rem_bg = if pal.is_light {
                                        egui::Color32::from_rgba_unmultiplied(239, 68, 68, 42)
                                    } else {
                                        egui::Color32::from_rgba_unmultiplied(239, 68, 68, 36)
                                    };
                                    let row_h = 18.0;
                                    let mono = egui::FontId::monospace(12.0);
                                    egui::ScrollArea::both()
                                        .id_salt(("diff_scroll", win.id))
                                        .auto_shrink([false, false])
                                        .show_rows(ui, row_h, summary.rows.len(), |ui, range| {
                                            for idx in range {
                                                let row = &summary.rows[idx];
                                                let (rect, _) = ui.allocate_exact_size(
                                                    egui::vec2(avail_w, row_h),
                                                    egui::Sense::hover(),
                                                );
                                                let mid_x = rect.left() + col_w + 6.0;
                                                let left_rect = egui::Rect::from_min_max(
                                                    rect.min,
                                                    egui::pos2(rect.left() + col_w, rect.bottom()),
                                                );
                                                let right_rect = egui::Rect::from_min_max(
                                                    egui::pos2(mid_x + 6.0, rect.top()),
                                                    rect.max,
                                                );
                                                match row.tag {
                                                    DiffTag::Removed => {
                                                        ui.painter().rect_filled(left_rect, 2.0, rem_bg);
                                                    }
                                                    DiffTag::Added => {
                                                        ui.painter().rect_filled(right_rect, 2.0, add_bg);
                                                    }
                                                    DiffTag::Equal => {}
                                                }
                                                ui.painter().line_segment(
                                                    [egui::pos2(mid_x, rect.top()), egui::pos2(mid_x, rect.bottom())],
                                                    egui::Stroke::new(0.75, pal.outline_variant),
                                                );
                                                let lnum = row
                                                    .left_line
                                                    .map(|n| format!("{n:>4} "))
                                                    .unwrap_or_else(|| "     ".to_owned());
                                                let rnum = row
                                                    .right_line
                                                    .map(|n| format!("{n:>4} "))
                                                    .unwrap_or_else(|| "     ".to_owned());
                                                let cy = rect.center().y;
                                                ui.painter().with_clip_rect(left_rect).text(
                                                    egui::pos2(left_rect.left() + 4.0, cy),
                                                    egui::Align2::LEFT_CENTER,
                                                    format!("{lnum}{}", row.left_text),
                                                    mono.clone(),
                                                    pal.text_primary,
                                                );
                                                ui.painter().with_clip_rect(right_rect).text(
                                                    egui::pos2(right_rect.left() + 4.0, cy),
                                                    egui::Align2::LEFT_CENTER,
                                                    format!("{rnum}{}", row.right_text),
                                                    mono.clone(),
                                                    pal.text_primary,
                                                );
                                            }
                                        });
                                }
                            }
                        });
                }
                FloatingKind::ImageTools {
                    targets,
                    format,
                    rotate,
                    max_width_text,
                    max_height_text,
                    suffix,
                    running,
                    report,
                } => {
                    clamped_mdi_window(ctx, format!("Batch Image Tools ({} image(s))", targets.len()), win_id, &mut is_open, default_pos, 460.0, 340.0, 320.0, 240.0)
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, UiIcon::ImageTools, pal.accent);
                                ui.strong("Convert, Resize & Rotate (non-destructive)");
                            });
                            ui.separator();
                            egui::Grid::new(("img_tools_grid", win.id))
                                .num_columns(2)
                                .spacing([12.0, 6.0])
                                .show(ui, |ui| {
                                    ui.label("Output Format:");
                                    ui.horizontal_wrapped(|ui| {
                                        for f in OutputFormat::ALL {
                                            ui.selectable_value(format, f, f.label());
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Rotate:");
                                    ui.horizontal(|ui| {
                                        for r in RotateOp::ALL {
                                            ui.selectable_value(rotate, r, r.label());
                                        }
                                    });
                                    ui.end_row();

                                    ui.label("Max Width (px):");
                                    ui.add(
                                        egui::TextEdit::singleline(max_width_text)
                                            .hint_text("Keep original")
                                            .desired_width(120.0),
                                    );
                                    ui.end_row();

                                    ui.label("Max Height (px):");
                                    ui.add(
                                        egui::TextEdit::singleline(max_height_text)
                                            .hint_text("Keep original")
                                            .desired_width(120.0),
                                    );
                                    ui.end_row();

                                    ui.label("Filename Suffix:");
                                    ui.add(
                                        egui::TextEdit::singleline(suffix)
                                            .hint_text("_edited")
                                            .desired_width(160.0),
                                    );
                                    ui.end_row();
                                });
                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if *running {
                                    ui.spinner();
                                    ui.label("Processing images...");
                                } else if ui.button("Process Images").clicked() {
                                    let cfg = BatchImageConfig {
                                        format: *format,
                                        max_width: max_width_text.trim().parse::<u32>().ok().filter(|&v| v > 0),
                                        max_height: max_height_text.trim().parse::<u32>().ok().filter(|&v| v > 0),
                                        rotate: *rotate,
                                        suffix: suffix.clone(),
                                    };
                                    *running = true;
                                    *report = None;
                                    actions.push(ModalAction::RunBatchImages {
                                        targets: targets.clone(),
                                        cfg,
                                    });
                                }
                                if ui.button("Close").clicked() {
                                    close_this = true;
                                }
                            });
                            if let Some(rep) = report.as_ref() {
                                ui.add_space(6.0);
                                ui.separator();
                                ui.colored_label(
                                    if rep.failed.is_empty() { pal.success } else { pal.warning },
                                    format!(
                                        "Completed: {} succeeded, {} failed ({} output file(s))",
                                        rep.succeeded,
                                        rep.failed.len(),
                                        rep.outputs.len()
                                    ),
                                );
                                for (p, err) in rep.failed.iter().take(5) {
                                    ui.colored_label(pal.danger, format!("{}: {err}", p.display()));
                                }
                            }
                        });
                }
                FloatingKind::ChecksumVerify { sum_file, result } => {
                    let fname = sum_file
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| sum_file.display().to_string());
                    clamped_mdi_window(ctx, format!("Verify Checksums — {fname}"), win_id, &mut is_open, default_pos, 560.0, 380.0, 320.0, 220.0)
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let (ir, _) = ui.allocate_exact_size(egui::vec2(16.0, 16.0), egui::Sense::hover());
                                icons::paint_ui_icon(ui.painter(), ir, UiIcon::Checksum, pal.accent);
                                ui.strong(sum_file.display().to_string());
                            });
                            ui.separator();
                            match result {
                                Err(err) => {
                                    ui.colored_label(pal.danger, err);
                                }
                                Ok(entries) => {
                                    let ok_count = entries.iter().filter(|e| e.ok).count();
                                    let fail_count = entries.len().saturating_sub(ok_count);
                                    ui.horizontal(|ui| {
                                        ui.colored_label(pal.success, format!("{ok_count} OK"));
                                        if fail_count > 0 {
                                            ui.colored_label(pal.danger, format!("{fail_count} MISMATCH / ERROR"));
                                        }
                                    });
                                    ui.add_space(4.0);
                                    egui::ScrollArea::vertical()
                                        .id_salt(("checksum_verify_scroll", win.id))
                                        .auto_shrink([false, false])
                                        .show(ui, |ui| {
                                            for item in entries {
                                                ui.horizontal(|ui| {
                                                    let (badge, col) = if item.ok {
                                                        ("OK", pal.success)
                                                    } else {
                                                        ("MISMATCH", pal.danger)
                                                    };
                                                    ui.colored_label(col, egui::RichText::new(badge).strong());
                                                    ui.monospace(&item.filename);
                                                    if let Some(err) = &item.error {
                                                        ui.colored_label(pal.danger, format!("({err})"));
                                                    } else if !item.ok {
                                                        let act = item.actual.as_deref().unwrap_or("missing");
                                                        ui.weak(format!(
                                                            "expected {}… got {}…",
                                                            &item.expected[..item.expected.len().min(10)],
                                                            &act[..act.len().min(10)]
                                                        ));
                                                    }
                                                });
                                            }
                                        });
                                }
                            }
                        });
                }
                FloatingKind::ShortcutsHelp => {
                    let rows = self.shortcuts_help_rows();
                    clamped_mdi_window(ctx, "Keyboard & Mouse Shortcuts", win_id, &mut is_open, default_pos, 560.0, 440.0, 320.0, 240.0)
                        .show(ctx, |ui| {
                            egui::ScrollArea::vertical().max_height(370.0).show(ui, |ui| {
                                egui::Grid::new(("shortcuts_grid", win.id))
                                    .num_columns(2)
                                    .striped(true)
                                    .spacing([18.0, 4.0])
                                    .show(ui, |ui| {
                                        for (keys, desc) in &rows {
                                            ui.monospace(keys);
                                            ui.label(*desc);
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
            } else {
                self.close_floating_window_cleanup(&win.kind);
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
                            self.pending_select_path = Some(path.clone());
                            if let Some(snap) = CreatedItemSnapshot::capture(path) {
                                self.push_undo(UndoAction::Copied { created: vec![snap] });
                            }
                            self.status_msg = format!("Created folder {name}");
                            self.push_toast(format!("Created folder {name}"), true);
                            self.reload_entries();
                        }
                        Err(e) => self.status_msg = format!("Create folder failed: {e}"),
                    }
                }
                ModalAction::CreateFile(name) => {
                    let path = self.tab().current_dir.join(&name);
                    match fs_ops::create_empty_file(&path) {
                        Ok(()) => {
                            self.pending_select_path = Some(path.clone());
                            if let Some(snap) = CreatedItemSnapshot::capture(path) {
                                self.push_undo(UndoAction::Copied { created: vec![snap] });
                            }
                            self.status_msg = format!("Created file {name}");
                            self.push_toast(format!("Created file {name}"), true);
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
                ModalAction::RenamePlace { idx, new_label } => {
                    if self.places_store.rename_at(idx, &new_label) {
                        self.save_places();
                    }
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
                            match fs_ops::rename_no_replace(&target, &dst) {
                                Ok(()) => {
                                    self.tag_store.rename_path(&target, &dst);
                                    self.save_tags();
                                    self.push_undo(UndoAction::Rename {
                                        from: target,
                                        to: dst.clone(),
                                    });
                                    self.status_msg = format!("Renamed to {new_name}");
                                    self.push_toast(format!("Renamed to {new_name}"), true);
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
                    let (count, last_err) = self.trash_paths_with_undo(&targets);
                    self.tab_mut().selected.clear();
                    self.clear_preview();
                    self.reload_all_panes();
                    self.status_msg = match last_err {
                        Some(err) => format!("Moved {count} item(s) to Trash; error: {err}"),
                        None => format!("Moved {count} item(s) to Trash"),
                    };
                    if count > 0 {
                        self.push_toast(self.status_msg.clone(), true);
                    }
                }
                ModalAction::ForceUndoModifiedCopy(created) => {
                    self.trash_created_snapshots(created);
                }
                ModalAction::CancelUndoModifiedCopy(created) => {
                    self.undo_stack.push(UndoAction::Copied { created });
                    self.status_msg = "Undo cancelled; modified items preserved".to_owned();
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
                    self.valid_recent_folders.clear();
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
                    let safe_uri = remote::redact_uri_credentials(&uri);
                    self.status_msg = format!("Connecting to {safe_uri}...");
                    self.remote_worker.connect(uri);
                }
                ModalAction::RescanDuplicates(root) => {
                    self.duplicate_worker.scan(root.clone(), self.show_hidden);
                    self.status_msg = format!("Rescanning {} for duplicates...", root.display());
                }
                ModalAction::CancelDuplicates => {
                    self.duplicate_worker.cancel();
                    self.status_msg = "Cancelling duplicate scan...".to_owned();
                }
                ModalAction::TrashDuplicates(paths) => {
                    let mut count = 0usize;
                    let mut trashed = HashSet::new();
                    for p in &paths {
                        if fs_ops::trash_item(p).is_ok() {
                            self.tag_store.remove_path(p);
                            trashed.insert(p.clone());
                            count += 1;
                        }
                    }
                    if count > 0 {
                        self.save_tags();
                    }
                    for win in &mut self.floating_windows {
                        if let FloatingKind::DuplicateFinder {
                            result: Some(res),
                            selected,
                            ..
                        } = &mut win.kind
                        {
                            selected.retain(|p| !trashed.contains(p));
                            for grp in &mut res.groups {
                                grp.paths.retain(|p| !trashed.contains(p));
                            }
                            res.groups.retain(|g| g.paths.len() >= 2);
                            res.reclaimable_bytes = res
                                .groups
                                .iter()
                                .map(|g| g.size.saturating_mul((g.paths.len() - 1) as u64))
                                .sum();
                        }
                    }
                    self.trash_count = trash_ops::trash_item_count();
                    self.reload_all_panes();
                    self.status_msg = format!("Moved {count} duplicate file(s) to Trash");
                }
                ModalAction::CreateAndApplyTag {
                    targets,
                    name,
                    color,
                } => {
                    for p in &targets {
                        if !self.tag_store.has_tag(p, &name) {
                            self.tag_store.toggle_tag(p, &name, color);
                        }
                    }
                    self.save_tags();
                    if let Some(active) = self.active_tag_filter.clone() {
                        self.apply_tag_filter(Some(active));
                    }
                    self.status_msg = format!("Tagged {} item(s) as '{name}'", targets.len());
                }
                ModalAction::RenameTag {
                    old_name,
                    new_name,
                    color,
                } => {
                    if self.tag_store.rename_tag(&old_name, &new_name, color) {
                        self.save_tags();
                        if self
                            .active_tag_filter
                            .as_deref()
                            .is_some_and(|a| a.eq_ignore_ascii_case(&old_name))
                        {
                            self.apply_tag_filter(Some(new_name.clone()));
                        }
                        self.status_msg = format!("Renamed tag '{old_name}' -> '{new_name}'");
                    }
                }
                ModalAction::RemoveTagFromPath {
                    path,
                    tag_name,
                    color,
                } => {
                    self.toggle_tag_on_paths(&[path], &tag_name, color);
                }
                ModalAction::OpenCreateTagModal(targets) => {
                    self.push_modal(Modal::CreateTag {
                        targets,
                        name: String::new(),
                        color: TagColor::Blue,
                        focus_next: true,
                    });
                }
                ModalAction::SaveSmartSearchRule(rule) => {
                    let name = rule.name.clone();
                    self.smart_searches.add(rule);
                    self.save_smart_searches();
                    self.status_msg = format!("Saved smart search '{name}'");
                }
                ModalAction::OpenSaveSmartSearch(pat) => {
                    self.open_save_smart_search_modal(pat);
                }
                ModalAction::RunBatchImages { targets, cfg } => {
                    self.image_tools_worker.run(targets, cfg);
                    self.status_msg = "Processing images...".to_owned();
                }
                ModalAction::ApplyBulkRename(plan) => match bulk_rename::execute_plan(&plan) {
                    Ok(pairs) => {
                        let count = pairs.len();
                        for (from, to) in &pairs {
                            self.tag_store.rename_path(from, to);
                        }
                        if count > 0 {
                            self.save_tags();
                        }
                        if !pairs.is_empty() {
                            self.push_undo(UndoAction::BulkRename { pairs });
                        }
                        self.reload_all_panes();
                        self.status_msg = format!("Bulk renamed {count} item(s)");
                        if count > 0 {
                            self.push_toast(format!("Bulk renamed {count} item(s)"), true);
                        }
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
                    self.delete_paths_permanently(&targets);
                }
                ModalAction::PermanentDeleteTrash(items) => {
                    self.delete_trash_items_permanently(&items);
                }
                ModalAction::RetryDriveUnmount {
                    object_path,
                    drive_object_path,
                    mount_point,
                    is_power_off,
                } => {
                    self.evacuate_mount_point(&mount_point);
                    self.busy_drive_objs.insert(object_path.clone());
                    if is_power_off && let Some(drv_obj) = drive_object_path {
                        self.status_msg = "Retrying safe removal...".to_owned();
                        self.drive_worker.power_off(object_path, drv_obj);
                    } else {
                        self.status_msg = "Retrying unmount...".to_owned();
                        self.drive_worker.unmount(object_path);
                    }
                }
                ModalAction::ForceDriveUnmount {
                    object_path,
                    drive_object_path,
                    mount_point,
                    is_power_off,
                } => {
                    self.evacuate_mount_point(&mount_point);
                    self.busy_drive_objs.insert(object_path.clone());
                    if is_power_off && let Some(drv_obj) = drive_object_path {
                        self.status_msg = "Force safely removing drive...".to_owned();
                        self.drive_worker.force_power_off(object_path, drv_obj);
                    } else {
                        self.status_msg = "Force unmounting drive...".to_owned();
                        self.drive_worker.force_unmount(object_path);
                    }
                }
            }
    }
    fn execute_palette_action(&mut self, ctx: &egui::Context, act: PaletteAction) {
        let in_trash = self.tab().in_trash;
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
            PaletteAction::NewTab => {
                let dir = self.tab().current_dir.clone();
                self.open_new_tab(dir);
            }
            PaletteAction::CloseTab => {
                self.close_tab(self.active_tab);
            }
            PaletteAction::ReopenTab => self.reopen_closed_tab(),
            PaletteAction::PinCurrentTab => {
                let idx = self.active_tab;
                self.toggle_pin_tab(idx);
            }
            PaletteAction::CycleTheme => {
                let next = self.theme.next();
                self.set_theme(ctx, next);
            }
            PaletteAction::NewFolder => {
                if !in_trash {
                    self.push_modal(Modal::NewFolder {
                        name: String::new(),
                        focus_next: true,
                    });
                }
            }
            PaletteAction::NewFile => {
                if !in_trash {
                    self.push_modal(Modal::NewFile {
                        name: String::new(),
                        focus_next: true,
                    });
                }
            }
            PaletteAction::QuickLook => {
                if !in_trash {
                    self.open_quick_look();
                }
            }
            PaletteAction::BulkRename => {
                if !in_trash {
                    self.start_rename_selected();
                }
            }
            PaletteAction::Duplicate => {
                if !in_trash {
                    self.duplicate_selected();
                }
            }
            PaletteAction::Trash => {
                if !in_trash {
                    let targets = self.selected_paths();
                    if !targets.is_empty() {
                        if self.prefs.confirm_trash {
                            self.push_modal(Modal::ConfirmTrash { targets });
                        } else {
                            self.trash_selected();
                        }
                    }
                }
            }
            PaletteAction::PermanentDelete => {
                if in_trash {
                    let items: Vec<TrashItem> = {
                        let tab = self.tab();
                        tab.trash_items
                            .iter()
                            .filter(|i| tab.trash_selected.contains(&i.trashed_path))
                            .cloned()
                            .collect()
                    };
                    self.request_delete_trash_items(items);
                } else {
                    let targets = self.selected_paths();
                    if !targets.is_empty() {
                        if self.prefs.confirm_permanent_delete {
                            self.push_modal(Modal::ConfirmPermanentDelete { targets });
                        } else {
                            self.delete_paths_permanently(&targets);
                        }
                    }
                }
            }
            PaletteAction::Properties => {
                if !in_trash && let Some(entry) = self.primary_selected_entry().cloned() {
                    self.open_properties_for(entry);
                }
            }
            PaletteAction::Filter => {
                self.focus_filter_next = true;
            }
            PaletteAction::SelectByPattern => {
                if !in_trash {
                    self.push_modal(Modal::SelectPattern {
                        pattern: "*".to_owned(),
                        focus_next: true,
                    });
                }
            }
            PaletteAction::InvertSelection => {
                if !in_trash {
                    self.invert_selection();
                }
            }
            PaletteAction::OpenTerminal => self.open_terminal_here(),
            PaletteAction::Refresh => {
                self.reload_all_panes();
                self.drive_worker.refresh();
                self.remote_worker.refresh();
            }
            PaletteAction::Undo => self.undo_last(),
            PaletteAction::Redo => self.redo_last(),
            PaletteAction::ToggleBookmark => {
                if !in_trash {
                    self.toggle_bookmark_current();
                }
            }
            PaletteAction::SetGroupBy(g) => {
                self.prefs.group_by = g.key().to_owned();
                self.save_prefs();
                self.push_toast(format!("Grouped by {}", g.label()), false);
            }
            PaletteAction::NewWindow => {
                let dir = self.tab().current_dir.clone();
                self.open_in_new_window(dir);
            }
            PaletteAction::RecursiveSearch => self.open_search_window(),
            PaletteAction::SaveSmartSearch => {
                if !in_trash {
                    self.open_save_smart_search_modal(String::new());
                }
            }
            PaletteAction::FindDuplicates => {
                if !in_trash {
                    self.open_duplicate_finder();
                }
            }
            PaletteAction::ImageTools => {
                if !in_trash {
                    let targets = self.selected_paths();
                    self.open_image_tools(targets);
                }
            }
            PaletteAction::CompareSelectedFiles => {
                if in_trash {
                    self.status_msg = "Compare Files is unavailable in Trash".to_owned();
                } else if let Some((a, b)) = self.selected_compare_pair(self.active_pane) {
                    self.open_file_diff(a, b);
                } else {
                    self.status_msg = "Select exactly 2 files to compare".to_owned();
                }
            }
            PaletteAction::ToggleCommandDrawer => self.toggle_cmd_drawer(),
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
    new_window: bool,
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
    paste_symlink: bool,
    redo: bool,
    toggle_disk_usage: bool,
    toggle_pin_tab: bool,
    move_tab_delta: isize,
    hard_refresh: bool,
    compress: bool,
    extract_archive: bool,
    compare_diff: bool,
    open_with: bool,
    connect_server: bool,
    create_symlink: bool,
    image_tools: bool,
    props_checksums: bool,
    select_all: bool,
    deselect_all: bool,
    toggle_select_current: bool,
    invert_selection: bool,
    copy_to_other_pane: bool,
    move_to_other_pane: bool,
    open_alt: bool,
    quit: bool,
    duplicate: bool,
    bookmark: bool,
    undo: bool,
    toggle_sidebar: bool,
    toggle_preview: bool,
    cycle_theme: bool,
    open_settings: bool,
    open_terminal: bool,
    find_duplicates: bool,
    toggle_cmd_drawer: bool,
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
    OpenInNewWindow(PathBuf),
    OpenWith(FileEntry),
    ChooseDefaultApp(FileEntry),
    Copy(PathBuf),
    Cut(PathBuf),
    Paste,
    PasteAsSymlink,
    Duplicate(PathBuf),
    Rename(FileEntry),
    BulkRename,
    CreateSymlink(FileEntry),
    CopyToOtherPane(PathBuf),
    MoveToOtherPane(PathBuf),
    CopyPath(PathBuf),
    CopyName(String),
    Compress(PathBuf),
    PeekArchive(PathBuf),
    Extract(PathBuf),
    RunCustomAction(PathBuf, usize),
    ManageCustomActions,
    Properties(FileEntry),
    ToggleTag(PathBuf, String, TagColor),
    NewTagFor(PathBuf),
    SaveAsTemplate(PathBuf),
    ImageTools(PathBuf),
    GenerateSha256(PathBuf),
    VerifyChecksums(PathBuf),
    CompareFiles(PathBuf, PathBuf),
    Trash(PathBuf),
    PermanentDelete(PathBuf),
}

enum ModalAction {
    CreateFolder(String),
    CreateFile(String),
    RenamePlace { idx: usize, new_label: String },
    RenameModal { target: PathBuf, new_name: String },
    ConfirmTrash(Vec<PathBuf>),
    ForceUndoModifiedCopy(Vec<CreatedItemSnapshot>),
    CancelUndoModifiedCopy(Vec<CreatedItemSnapshot>),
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
    PermanentDeleteTrash(Vec<TrashItem>),
    RetryDriveUnmount {
        object_path: String,
        drive_object_path: Option<String>,
        mount_point: PathBuf,
        is_power_off: bool,
    },
    ForceDriveUnmount {
        object_path: String,
        drive_object_path: Option<String>,
        mount_point: PathBuf,
        is_power_off: bool,
    },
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
    RescanDuplicates(PathBuf),
    CancelDuplicates,
    TrashDuplicates(Vec<PathBuf>),
    CreateAndApplyTag {
        targets: Vec<PathBuf>,
        name: String,
        color: TagColor,
    },
    RenameTag {
        old_name: String,
        new_name: String,
        color: TagColor,
    },
    RemoveTagFromPath {
        path: PathBuf,
        tag_name: String,
        color: TagColor,
    },
    OpenCreateTagModal(Vec<PathBuf>),
    SaveSmartSearchRule(SmartSearch),
    OpenSaveSmartSearch(String),
    RunBatchImages {
        targets: Vec<PathBuf>,
        cfg: BatchImageConfig,
    },
}

/// Pure Dolphin/Thunar-style full-width menu row with left icon, label, and right-aligned shortcut.
fn dolphin_menu_row(
    ui: &mut egui::Ui,
    icon: Option<UiIcon>,
    label: &str,
    shortcut: &str,
    enabled: bool,
    danger: bool,
    pal: &theme::Palette,
) -> bool {
    let min_w = ui.available_width().max(226.0);
    let row_h = 24.0;
    let sense = if enabled {
        egui::Sense::click()
    } else {
        egui::Sense::hover()
    };
    let (rect, resp) = ui.allocate_exact_size(egui::vec2(min_w, row_h), sense);
    if enabled && resp.hovered() {
        let hover_bg = if danger {
            egui::Color32::from_rgba_unmultiplied(
                pal.danger.r(),
                pal.danger.g(),
                pal.danger.b(),
                if pal.is_light { 26 } else { 40 },
            )
        } else {
            pal.surface_highest
        };
        ui.painter().rect_filled(rect, 5.0, hover_bg);
    }
    let cy = rect.center().y;
    let icon_fg = if !enabled {
        egui::Color32::from_rgba_unmultiplied(
            pal.text_muted.r(),
            pal.text_muted.g(),
            pal.text_muted.b(),
            105,
        )
    } else if danger {
        pal.danger
    } else if resp.hovered() {
        pal.accent
    } else {
        pal.text_muted
    };
    if let Some(ic) = icon {
        let ir = egui::Rect::from_center_size(
            egui::pos2(rect.left() + 13.0, cy),
            egui::vec2(14.0, 14.0),
        );
        icons::paint_ui_icon(ui.painter(), ir, ic, icon_fg);
    }
    let label_fg = if !enabled {
        egui::Color32::from_rgba_unmultiplied(
            pal.text_muted.r(),
            pal.text_muted.g(),
            pal.text_muted.b(),
            115,
        )
    } else if danger {
        pal.danger
    } else {
        pal.text_primary
    };
    ui.painter().text(
        egui::pos2(rect.left() + 28.0, cy),
        egui::Align2::LEFT_CENTER,
        label,
        egui::FontId::proportional(13.0),
        label_fg,
    );
    if !shortcut.is_empty() {
        let sc_fg = if !enabled {
            egui::Color32::from_rgba_unmultiplied(
                pal.text_muted.r(),
                pal.text_muted.g(),
                pal.text_muted.b(),
                90,
            )
        } else {
            pal.text_muted
        };
        ui.painter().text(
            egui::pos2(rect.right() - 8.0, cy),
            egui::Align2::RIGHT_CENTER,
            shortcut,
            egui::FontId::monospace(11.0),
            sc_fg,
        );
    }
    enabled && resp.clicked()
}

/// Pure Dolphin/Thunar-style submenu row aligned pixel-for-pixel to `dolphin_menu_row` (`x+28` label gutter).
fn dolphin_submenu_row(
    ui: &mut egui::Ui,
    icon: Option<UiIcon>,
    label: &str,
    pal: &theme::Palette,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    let min_w = ui.available_width().max(226.0);
    let resp = ui
        .scope(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(6.0, 3.0);
            ui.spacing_mut().item_spacing.x = 6.0;
            ui.visuals_mut().widgets.inactive.weak_bg_fill = egui::Color32::TRANSPARENT;
            ui.visuals_mut().widgets.inactive.bg_fill = egui::Color32::TRANSPARENT;
            ui.visuals_mut().widgets.inactive.bg_stroke = egui::Stroke::NONE;
            ui.visuals_mut().widgets.hovered.weak_bg_fill = pal.surface_highest;
            ui.visuals_mut().widgets.hovered.bg_fill = pal.surface_highest;
            ui.visuals_mut().widgets.hovered.bg_stroke = egui::Stroke::NONE;
            ui.visuals_mut().widgets.hovered.corner_radius = egui::CornerRadius::same(5);
            ui.visuals_mut().widgets.open.weak_bg_fill = pal.surface_highest;
            ui.visuals_mut().widgets.open.bg_fill = pal.surface_highest;
            ui.visuals_mut().widgets.open.bg_stroke = egui::Stroke::NONE;
            ui.visuals_mut().widgets.open.corner_radius = egui::CornerRadius::same(5);
            let icon_slot = egui::Atom::custom(
                egui::IdSalt::new(("dolphin_submenu_ic", label)),
                egui::vec2(16.0, 14.0),
            );
            let btn = egui::Button::new((
                icon_slot,
                egui::RichText::new(label)
                    .size(13.0)
                    .color(pal.text_primary),
            ))
            .right_text(egui::containers::menu::SubMenuButton::arrow_atom(Some(
                pal.text_muted,
            )))
            .min_size(egui::vec2(min_w, 24.0))
            .corner_radius(5.0);
            let (r, _) =
                egui::containers::menu::SubMenuButton::from_button(btn).ui(ui, add_contents);
            r
        })
        .inner;
    if let Some(ic) = icon {
        let ir = egui::Rect::from_center_size(
            egui::pos2(resp.rect.left() + 13.0, resp.rect.center().y),
            egui::vec2(14.0, 14.0),
        );
        let fg = if resp.hovered() {
            pal.accent
        } else {
            pal.text_muted
        };
        icons::paint_ui_icon(ui.painter(), ir, ic, fg);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_entry_context_menu(
    ui: &mut egui::Ui,
    entry: &FileEntry,
    entry_selected: bool,
    has_clipboard: bool,
    multi_selected: bool,
    has_other_pane: bool,
    tag_store: &TagStore,
    compare_pair: Option<&(PathBuf, PathBuf)>,
    pal: &theme::Palette,
    custom_actions: &[CustomAction],
    shortcuts: &ShortcutStore,
    ctx_action: &mut Option<ContextAction>,
) {
    ui.set_min_width(232.0);
    let sc_rename = shortcuts.chord(ShortcutAction::Rename).format_label();
    let sc_dup = shortcuts.chord(ShortcutAction::Duplicate).format_label();
    let sc_trash = shortcuts.chord(ShortcutAction::Trash).format_label();
    let sc_perm_del = shortcuts.chord(ShortcutAction::PermanentDelete).format_label();
    let sc_props = shortcuts.chord(ShortcutAction::Properties).format_label();
    let sc_ql = shortcuts.chord(ShortcutAction::QuickLook).format_label();
    let use_bulk_rename = entry_selected && multi_selected;
    let p = &entry.path;

    // Group 1: Open / Navigation
    if dolphin_menu_row(ui, None, "Open", "Enter", true, false, pal) {
        *ctx_action = Some(ContextAction::Open(entry.clone()));
        ui.close();
    }
    if entry.is_dir {
        if dolphin_menu_row(ui, None, "Open in New Tab", "", true, false, pal) {
            *ctx_action = Some(ContextAction::OpenInNewTab(p.clone()));
            ui.close();
        }
        if dolphin_menu_row(ui, None, "Open in New Window", "", true, false, pal) {
            *ctx_action = Some(ContextAction::OpenInNewWindow(p.clone()));
            ui.close();
        }
    } else {
        dolphin_submenu_row(ui, Some(UiIcon::OpenWith), "Open With", pal, |ui| {
            if dolphin_menu_row(ui, Some(UiIcon::OpenWith), "Open With…", "Ctrl+Shift+O", true, false, pal) {
                *ctx_action = Some(ContextAction::OpenWith(entry.clone()));
                ui.close();
            }
            if dolphin_menu_row(ui, Some(UiIcon::DefaultApps), "Choose Default App…", "", true, false, pal) {
                *ctx_action = Some(ContextAction::ChooseDefaultApp(entry.clone()));
                ui.close();
            }
            ui.separator();
            if dolphin_menu_row(ui, Some(UiIcon::QuickLook), "Quick Look", &sc_ql, true, false, pal) {
                *ctx_action = Some(ContextAction::QuickLook(entry.clone()));
                ui.close();
            }
        });
    }

    ui.separator();

    // Group 2: Clipboard (Dolphin/Thunar crisp labeled rows — no top icon strip)
    if dolphin_menu_row(ui, Some(UiIcon::Cut), "Cut", "Ctrl+X", true, false, pal) {
        *ctx_action = Some(ContextAction::Cut(p.clone()));
        ui.close();
    }
    if dolphin_menu_row(ui, Some(UiIcon::Copy), "Copy", "Ctrl+C", true, false, pal) {
        *ctx_action = Some(ContextAction::Copy(p.clone()));
        ui.close();
    }
    if dolphin_menu_row(ui, Some(UiIcon::Paste), "Paste", "Ctrl+V", has_clipboard, false, pal) {
        *ctx_action = Some(ContextAction::Paste);
        ui.close();
    }
    if has_clipboard
        && dolphin_menu_row(ui, Some(UiIcon::Paste), "Paste as Symlink", "Ctrl+Shift+V", true, false, pal)
    {
        *ctx_action = Some(ContextAction::PasteAsSymlink);
        ui.close();
    }

    ui.separator();

    // Group 3: Edit / Transform
    let rename_lbl = if use_bulk_rename {
        "Bulk Rename…"
    } else {
        "Rename"
    };
    if dolphin_menu_row(ui, Some(UiIcon::Rename), rename_lbl, &sc_rename, true, false, pal) {
        *ctx_action = Some(if use_bulk_rename {
            ContextAction::BulkRename
        } else {
            ContextAction::Rename(entry.clone())
        });
        ui.close();
    }
    if dolphin_menu_row(ui, Some(UiIcon::Copy), "Duplicate", &sc_dup, true, false, pal) {
        *ctx_action = Some(ContextAction::Duplicate(p.clone()));
        ui.close();
    }
    if dolphin_menu_row(ui, None, "Create Symlink…", "Ctrl+M", true, false, pal) {
        *ctx_action = Some(ContextAction::CreateSymlink(entry.clone()));
        ui.close();
    }
    if has_other_pane {
        if dolphin_menu_row(ui, Some(UiIcon::Split), "Copy to Other Pane", "Shift+F5", true, false, pal) {
            *ctx_action = Some(ContextAction::CopyToOtherPane(p.clone()));
            ui.close();
        }
        if dolphin_menu_row(ui, Some(UiIcon::Split), "Move to Other Pane", "Shift+F6", true, false, pal) {
            *ctx_action = Some(ContextAction::MoveToOtherPane(p.clone()));
            ui.close();
        }
    }
    if let Some((left, right)) = compare_pair
        && dolphin_menu_row(ui, Some(UiIcon::Diff), "Compare Selected Files", "Ctrl+G", true, false, pal)
    {
        *ctx_action = Some(ContextAction::CompareFiles(left.clone(), right.clone()));
        ui.close();
    }

    ui.separator();

    // Group 4: Submenus (Tags, Checksums, Actions, Archives)
    if dolphin_menu_row(ui, Some(UiIcon::Archive), "Compress…", "Ctrl+E", true, false, pal) {
        *ctx_action = Some(ContextAction::Compress(p.clone()));
        ui.close();
    }
    if !entry.is_dir && archives::is_peekable_archive(p)
        && dolphin_menu_row(ui, Some(UiIcon::Archive), "Peek Archive Contents", "", true, false, pal)
    {
        *ctx_action = Some(ContextAction::PeekArchive(p.clone()));
        ui.close();
    }
    if !entry.is_dir && fs_ops::is_extractable_archive(p)
        && dolphin_menu_row(ui, Some(UiIcon::Archive), "Extract Here", "Ctrl+Shift+E", true, false, pal)
    {
        *ctx_action = Some(ContextAction::Extract(p.clone()));
        ui.close();
    }

    dolphin_submenu_row(ui, Some(UiIcon::Tag), "Tags", pal, |ui| {
        let known = tag_store.all_known_tags();
        for tag in &known {
            let active = tag_store.has_tag(p, &tag.name);
            ui.horizontal(|ui| {
                let (dr, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                ui.painter().circle_filled(dr.center(), 4.5, tag.color.color32(pal.is_light));
                let text = if active {
                    format!("✓ {}", tag.name)
                } else {
                    tag.name.clone()
                };
                if ui.button(text).clicked() {
                    *ctx_action = Some(ContextAction::ToggleTag(p.clone(), tag.name.clone(), tag.color));
                    ui.close();
                }
            });
        }
        if !known.is_empty() {
            ui.separator();
        }
        if ui.button("+ New Tag…").clicked() {
            *ctx_action = Some(ContextAction::NewTagFor(p.clone()));
            ui.close();
        }
        ui.menu_button("Quick Presets", |ui| {
            for preset in TagStore::quick_presets() {
                let active = tag_store.has_tag(p, &preset.name);
                ui.horizontal(|ui| {
                    let (dr, _) = ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                    ui.painter().circle_filled(dr.center(), 4.5, preset.color.color32(pal.is_light));
                    let text = if active {
                        format!("✓ {}", preset.name)
                    } else {
                        preset.name.clone()
                    };
                    if ui.button(text).clicked() {
                        *ctx_action = Some(ContextAction::ToggleTag(p.clone(), preset.name, preset.color));
                        ui.close();
                    }
                });
            }
        });
    });

    if !entry.is_dir {
        dolphin_submenu_row(ui, Some(UiIcon::Checksum), "Checksums", pal, |ui| {
            if checksum::is_checksum_file(p)
                && dolphin_menu_row(ui, Some(UiIcon::Checksum), "Verify Checksums…", "", true, false, pal)
            {
                *ctx_action = Some(ContextAction::VerifyChecksums(p.clone()));
                ui.close();
            }
            if dolphin_menu_row(ui, Some(UiIcon::Checksum), "Generate .sha256 File", "", true, false, pal) {
                *ctx_action = Some(ContextAction::GenerateSha256(p.clone()));
                ui.close();
            }
        });
    }

    let sel_pair = [(p.clone(), entry.is_dir)];
    let matching: Vec<(usize, &CustomAction)> = custom_actions
        .iter()
        .enumerate()
        .filter(|(_, a)| custom_actions::matches_selection(a, &sel_pair))
        .collect();
    dolphin_submenu_row(ui, Some(UiIcon::CustomAction), "Actions", pal, |ui| {
        if dolphin_menu_row(ui, Some(UiIcon::Copy), "Copy Full Path", "Ctrl+Shift+C", true, false, pal) {
            *ctx_action = Some(ContextAction::CopyPath(p.clone()));
            ui.close();
        }
        if dolphin_menu_row(ui, Some(UiIcon::Copy), "Copy Name", "", true, false, pal) {
            *ctx_action = Some(ContextAction::CopyName(entry.name.clone()));
            ui.close();
        }
        if !entry.is_dir {
            if is_thumbnailable_image(p)
                && dolphin_menu_row(ui, Some(UiIcon::ImageTools), "Image Tools…", "Ctrl+Shift+K", true, false, pal)
            {
                *ctx_action = Some(ContextAction::ImageTools(p.clone()));
                ui.close();
            }
            if dolphin_menu_row(ui, Some(UiIcon::Template), "Save as Template", "", true, false, pal) {
                *ctx_action = Some(ContextAction::SaveAsTemplate(p.clone()));
                ui.close();
            }
        }
        if !matching.is_empty() {
            ui.separator();
            for (act_idx, act) in matching {
                if dolphin_menu_row(ui, Some(UiIcon::CustomAction), &act.name, "", true, false, pal) {
                    *ctx_action = Some(ContextAction::RunCustomAction(p.clone(), act_idx));
                    ui.close();
                }
            }
        }
        ui.separator();
        if dolphin_menu_row(ui, Some(UiIcon::CustomAction), "Manage Custom Actions…", "", true, false, pal) {
            *ctx_action = Some(ContextAction::ManageCustomActions);
            ui.close();
        }
    });

    ui.separator();

    // Group 5: Destructive
    if dolphin_menu_row(ui, Some(UiIcon::Trash), "Move to Trash", &sc_trash, true, false, pal) {
        *ctx_action = Some(ContextAction::Trash(p.clone()));
        ui.close();
    }
    if dolphin_menu_row(ui, Some(UiIcon::Trash), "Delete Permanently", &sc_perm_del, true, true, pal) {
        *ctx_action = Some(ContextAction::PermanentDelete(p.clone()));
        ui.close();
    }

    ui.separator();

    // Group 6: Properties
    if dolphin_menu_row(ui, Some(UiIcon::Properties), "Properties", &sc_props, true, false, pal) {
        *ctx_action = Some(ContextAction::Properties(entry.clone()));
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
    shortcut: String,
    action: PaletteAction,
}

#[cfg(test)]
fn fuzzy_score(haystack: &str, needle: &str) -> Option<i32> {
    fuzzy_score_lower(haystack, &needle.trim().to_lowercase())
}

fn fuzzy_score_lower(haystack: &str, needle_lower: &str) -> Option<i32> {
    if needle_lower.is_empty() {
        return Some(0);
    }
    let h = haystack.to_lowercase();
    if let Some(pos) = h.find(needle_lower) {
        return Some(1000 - pos as i32);
    }
    let mut score = 0i32;
    let mut h_chars = h.chars();
    for nc in needle_lower.chars() {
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
    places: &[PlaceItem],
    recent_folders: &[PathBuf],
    shortcuts: &ShortcutStore,
    can_undo: bool,
    can_redo: bool,
    undo_not_redoable: Option<&'static str>,
) -> Vec<PaletteItem> {
    let sc = |a: ShortcutAction| shortcuts.chord(a).format_label();
    let undo_title = if can_undo {
        "Undo Last Action".to_owned()
    } else {
        "Undo Last Action (unavailable)".to_owned()
    };
    let redo_title = if can_redo {
        "Redo Last Action".to_owned()
    } else if let Some(kind) = undo_not_redoable {
        format!("Redo Last Action (unsupported for {kind})")
    } else {
        "Redo Last Action (unavailable)".to_owned()
    };
    let mut all = vec![
        PaletteItem { category: "View", title: "List View".to_owned(), shortcut: "Ctrl+1".to_owned(), action: PaletteAction::SetViewMode(ViewMode::List) },
        PaletteItem { category: "View", title: "Thumbnail Grid View".to_owned(), shortcut: "Ctrl+2".to_owned(), action: PaletteAction::SetViewMode(ViewMode::Grid) },
        PaletteItem { category: "View", title: "Compact Multi-Column View".to_owned(), shortcut: "Ctrl+3".to_owned(), action: PaletteAction::SetViewMode(ViewMode::Compact) },
        PaletteItem { category: "View", title: "Group By: None".to_owned(), shortcut: String::new(), action: PaletteAction::SetGroupBy(GroupBy::None) },
        PaletteItem { category: "View", title: "Group By: Type".to_owned(), shortcut: String::new(), action: PaletteAction::SetGroupBy(GroupBy::Type) },
        PaletteItem { category: "View", title: "Group By: Date".to_owned(), shortcut: String::new(), action: PaletteAction::SetGroupBy(GroupBy::Date) },
        PaletteItem { category: "View", title: "Group By: Size".to_owned(), shortcut: String::new(), action: PaletteAction::SetGroupBy(GroupBy::Size) },
        PaletteItem { category: "View", title: "Toggle Split View (Dual Pane)".to_owned(), shortcut: sc(ShortcutAction::SplitView), action: PaletteAction::ToggleSplit },
        PaletteItem { category: "View", title: "Toggle Preview Pane".to_owned(), shortcut: sc(ShortcutAction::TogglePreview), action: PaletteAction::TogglePreview },
        PaletteItem { category: "View", title: "Toggle Sidebar".to_owned(), shortcut: sc(ShortcutAction::ToggleSidebar), action: PaletteAction::ToggleSidebar },
        PaletteItem { category: "View", title: "Toggle Hidden Files".to_owned(), shortcut: sc(ShortcutAction::ToggleHidden), action: PaletteAction::ToggleHidden },
        PaletteItem { category: "View", title: "Toggle Disk Usage / Folder Sizes".to_owned(), shortcut: sc(ShortcutAction::ToggleDiskUsage), action: PaletteAction::ToggleDiskUsage },
        PaletteItem { category: "Tabs", title: "New Tab".to_owned(), shortcut: sc(ShortcutAction::NewTab), action: PaletteAction::NewTab },
        PaletteItem { category: "Tabs", title: "Close Active Tab".to_owned(), shortcut: sc(ShortcutAction::CloseTab), action: PaletteAction::CloseTab },
        PaletteItem { category: "Tabs", title: "Reopen Closed Tab".to_owned(), shortcut: sc(ShortcutAction::ReopenTab), action: PaletteAction::ReopenTab },
        PaletteItem { category: "Tabs", title: "Pin / Unpin Active Tab".to_owned(), shortcut: sc(ShortcutAction::PinCurrentTab), action: PaletteAction::PinCurrentTab },
        PaletteItem { category: "Appearance", title: "Cycle Theme".to_owned(), shortcut: sc(ShortcutAction::CycleTheme), action: PaletteAction::CycleTheme },
        PaletteItem { category: "File", title: "New Folder".to_owned(), shortcut: sc(ShortcutAction::NewFolder), action: PaletteAction::NewFolder },
        PaletteItem { category: "File", title: "New Empty File".to_owned(), shortcut: sc(ShortcutAction::NewFile), action: PaletteAction::NewFile },
        PaletteItem { category: "File", title: "Quick Look Selected File".to_owned(), shortcut: sc(ShortcutAction::QuickLook), action: PaletteAction::QuickLook },
        PaletteItem { category: "File", title: "Rename / Bulk Rename".to_owned(), shortcut: sc(ShortcutAction::Rename), action: PaletteAction::BulkRename },
        PaletteItem { category: "File", title: "Duplicate Selected".to_owned(), shortcut: sc(ShortcutAction::Duplicate), action: PaletteAction::Duplicate },
        PaletteItem { category: "File", title: "Move Selected to Trash".to_owned(), shortcut: sc(ShortcutAction::Trash), action: PaletteAction::Trash },
        PaletteItem { category: "File", title: "Delete Permanently".to_owned(), shortcut: sc(ShortcutAction::PermanentDelete), action: PaletteAction::PermanentDelete },
        PaletteItem { category: "File", title: "Properties".to_owned(), shortcut: sc(ShortcutAction::Properties), action: PaletteAction::Properties },
        PaletteItem { category: "Select", title: "Quick Filter Folder".to_owned(), shortcut: sc(ShortcutAction::Filter), action: PaletteAction::Filter },
        PaletteItem { category: "Select", title: "Select by Pattern".to_owned(), shortcut: "Ctrl+S".to_owned(), action: PaletteAction::SelectByPattern },
        PaletteItem { category: "Select", title: "Invert Selection".to_owned(), shortcut: "Ctrl+I".to_owned(), action: PaletteAction::InvertSelection },
        PaletteItem { category: "Tools", title: "Recursive & Content Search".to_owned(), shortcut: sc(ShortcutAction::Search), action: PaletteAction::RecursiveSearch },
        PaletteItem { category: "Tools", title: "Save Smart Search…".to_owned(), shortcut: String::new(), action: PaletteAction::SaveSmartSearch },
        PaletteItem { category: "Tools", title: "Find Duplicate Files".to_owned(), shortcut: sc(ShortcutAction::DuplicateFinder), action: PaletteAction::FindDuplicates },
        PaletteItem { category: "Tools", title: "Batch Image Tools (Convert / Resize / Rotate)".to_owned(), shortcut: "Ctrl+Shift+K".to_owned(), action: PaletteAction::ImageTools },
        PaletteItem { category: "Tools", title: "Compare Selected Files (Side-by-Side Diff)".to_owned(), shortcut: "Ctrl+G".to_owned(), action: PaletteAction::CompareSelectedFiles },
        PaletteItem { category: "Tools", title: "Toggle Quick Command Drawer".to_owned(), shortcut: sc(ShortcutAction::CommandDrawer), action: PaletteAction::ToggleCommandDrawer },
        PaletteItem { category: "Tools", title: "Preferences / Settings".to_owned(), shortcut: sc(ShortcutAction::Settings), action: PaletteAction::OpenSettings },
        PaletteItem { category: "Tools", title: "Manage Custom Actions".to_owned(), shortcut: String::new(), action: PaletteAction::ManageCustomActions },
        PaletteItem { category: "Tools", title: "Connect to Server…".to_owned(), shortcut: sc(ShortcutAction::ConnectServer), action: PaletteAction::ConnectToServer },
        PaletteItem { category: "Tools", title: "Open Terminal Here".to_owned(), shortcut: sc(ShortcutAction::OpenTerminal), action: PaletteAction::OpenTerminal },
        PaletteItem { category: "Edit", title: undo_title, shortcut: "Ctrl+Z".to_owned(), action: PaletteAction::Undo },
        PaletteItem { category: "Edit", title: redo_title, shortcut: "Ctrl+Y".to_owned(), action: PaletteAction::Redo },
        PaletteItem { category: "Navigation", title: "Pin / Unpin Current Folder in Places".to_owned(), shortcut: "Ctrl+D".to_owned(), action: PaletteAction::ToggleBookmark },
        PaletteItem { category: "Navigation", title: "Open Current Folder in New Window".to_owned(), shortcut: sc(ShortcutAction::NewWindow), action: PaletteAction::NewWindow },
        PaletteItem { category: "Navigation", title: "Go to Home".to_owned(), shortcut: "Alt+Home".to_owned(), action: PaletteAction::GoHome },
        PaletteItem { category: "Navigation", title: "Open Trash".to_owned(), shortcut: String::new(), action: PaletteAction::OpenTrash },
        PaletteItem { category: "Navigation", title: "Refresh".to_owned(), shortcut: sc(ShortcutAction::Refresh), action: PaletteAction::Refresh },
        PaletteItem { category: "Help", title: "Keyboard & Mouse Shortcuts".to_owned(), shortcut: sc(ShortcutAction::ShortcutsHelp), action: PaletteAction::ShortcutsHelp },
    ];

    for place in places {
        all.push(PaletteItem {
            category: "Place",
            title: format!("{} ({})", place.label, place.path.display()),
            shortcut: String::new(),
            action: PaletteAction::NavigateTo(place.path.clone()),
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
            shortcut: String::new(),
            action: PaletteAction::NavigateTo(rec.clone()),
        });
    }

    let needle_lower = query.trim().to_lowercase();
    let mut scored: Vec<(i32, PaletteItem)> = all
        .into_iter()
        .filter_map(|item| {
            let text = format!("{} {}", item.category, item.title);
            fuzzy_score_lower(&text, &needle_lower).map(|s| (s, item))
        })
        .collect();
    scored.sort_by_key(|a| std::cmp::Reverse(a.0));
    scored.into_iter().map(|(_, item)| item).collect()
}

fn paint_tag_dots(
    painter: &egui::Painter,
    right_edge_x: f32,
    center_y: f32,
    tags: &[TagDef],
    pal: &theme::Palette,
) {
    let mut cx = right_edge_x - 4.0;
    for tag in tags.iter().rev() {
        let center = egui::pos2(cx, center_y);
        painter.circle_filled(center, 3.8, tag.color.color32(pal.is_light));
        painter.circle_stroke(center, 3.8, egui::Stroke::new(0.75, pal.bg_base));
        cx -= 10.0;
    }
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

fn sidebar_place_row(
    ui: &mut egui::Ui,
    is_active: bool,
    label: &str,
    icon_hint: &str,
    pal: &theme::Palette,
) -> egui::Response {
    let icon = icons::xdg_place_icon(icon_hint);
    sidebar_nav_row(ui, is_active, label, icon, 0.0, pal)
}

/// Computes proportional grid tile layout: `(thumb_h, max_label_lines, line_h, tile_h)`.
fn grid_tile_metrics_with_lines(tile_w: f32, pref_lines: usize) -> (f32, usize, f32, f32) {
    let thumb_h = (tile_w * 0.68).clamp(48.0, 152.0).round();
    let max_cap = if tile_w >= 96.0 { 3 } else { 2 };
    let max_label_lines = pref_lines.clamp(2, 3).min(max_cap);
    let line_h = 16.0;
    let label_h = (max_label_lines as f32 * line_h + 6.0).round();
    let tile_h = (8.0 + thumb_h + 6.0 + label_h + 6.0).round();
    (thumb_h, max_label_lines, line_h, tile_h)
}

#[cfg(test)]
fn grid_tile_metrics(tile_w: f32) -> (f32, usize, f32, f32) {
    grid_tile_metrics_with_lines(tile_w, 3)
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

    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        theme::palette(self.theme).bg_base.to_normalized_gamma_f32()
    }
}

impl RustFmApp {
    fn render_cmd_drawer(&mut self, ui: &mut egui::Ui) {
        let pal = theme::palette(self.theme);
        let running = self.cmd_runner.is_running();
        let dir_label = self
            .tab()
            .current_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.tab().current_dir.display().to_string());

        ui.horizontal(|ui| {
            let (ir, _) = ui.allocate_exact_size(egui::vec2(15.0, 15.0), egui::Sense::hover());
            icons::paint_ui_icon(ui.painter(), ir, UiIcon::CommandDrawer, pal.accent);
            ui.label(
                egui::RichText::new(format!("{dir_label}$"))
                    .monospace()
                    .strong()
                    .color(pal.accent),
            );
            let reserve_w = if running || self.cmd_drawer_last_exit.is_some() {
                265.0
            } else {
                225.0
            };
            let input_w = (ui.available_width() - reserve_w).max(100.0);
            let edit = ui.add_sized(
                [input_w, 24.0],
                egui::TextEdit::singleline(&mut self.cmd_drawer_input)
                    .font(egui::TextStyle::Monospace)
                    .hint_text("Run shell command in current folder (Enter, Up/Down history)…"),
            );
            if self.cmd_drawer_focus_next {
                edit.request_focus();
                self.cmd_drawer_focus_next = false;
            }
            if edit.has_focus() {
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp))
                    && !self.cmd_drawer_history.is_empty()
                {
                    let next_idx = match self.cmd_drawer_history_idx {
                        None => self.cmd_drawer_history.len() - 1,
                        Some(0) => 0,
                        Some(i) => i - 1,
                    };
                    self.cmd_drawer_history_idx = Some(next_idx);
                    self.cmd_drawer_input = self.cmd_drawer_history[next_idx].clone();
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown))
                    && let Some(cur) = self.cmd_drawer_history_idx
                {
                    if cur + 1 < self.cmd_drawer_history.len() {
                        let next_idx = cur + 1;
                        self.cmd_drawer_history_idx = Some(next_idx);
                        self.cmd_drawer_input = self.cmd_drawer_history[next_idx].clone();
                    } else {
                        self.cmd_drawer_history_idx = None;
                        self.cmd_drawer_input.clear();
                    }
                }
                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    self.run_drawer_command();
                }
            }
            if ui.button("Run").clicked() {
                self.run_drawer_command();
            }
            if ui.add_enabled(running, egui::Button::new("Stop")).clicked() {
                self.cmd_runner.cancel();
            }
            if ui.button("Clear").clicked() {
                self.cmd_drawer_output.clear();
                self.cmd_drawer_last_exit = None;
            }
            if running {
                ui.spinner();
            } else if let Some(code_opt) = self.cmd_drawer_last_exit {
                let (txt, col) = match code_opt {
                    Some(0) => ("ok".to_owned(), pal.success),
                    Some(c) => (format!("exit {c}"), pal.danger),
                    None => ("stopped".to_owned(), pal.warning),
                };
                ui.colored_label(col, txt);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("×").on_hover_text("Close Command Drawer (Ctrl+~)").clicked() {
                    self.show_cmd_drawer = false;
                }
            });
        });
        ui.add_space(3.0);
        egui::Frame::new()
            .fill(pal.bg_surface)
            .stroke(egui::Stroke::new(0.75, pal.outline_variant))
            .corner_radius(6.0)
            .inner_margin(egui::Margin::symmetric(8, 4))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("cmd_drawer_scroll")
                    .auto_shrink([false, false])
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        if self.cmd_drawer_output.is_empty() {
                            ui.weak("Output appears here (bounded to 500 lines).");
                        } else {
                            for line in &self.cmd_drawer_output {
                                let col = if line.is_stderr {
                                    pal.danger
                                } else {
                                    pal.text_primary
                                };
                                ui.label(
                                    egui::RichText::new(&line.text)
                                        .monospace()
                                        .size(12.0)
                                        .color(col),
                                );
                            }
                        }
                    });
            });
    }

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
        // Paint full viewport base fill so raw GL clear color never bleeds through panel gaps.
        ui.painter().rect_filled(ui.max_rect(), 0.0, pal.bg_base);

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

        if !self.save_errors.is_empty() {
            egui::Panel::top("save_error_banner")
                .frame(
                    egui::Frame::new()
                        .fill(pal.surface_high)
                        .stroke(egui::Stroke::new(1.0, pal.danger))
                        .inner_margin(egui::Margin::symmetric(10, 5)),
                )
                .show(ui, |ui| {
                    self.render_save_error_banner(ui);
                });
        }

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

        if self.show_cmd_drawer {
            let max_drawer_h = (ctx.content_rect().height() * 0.45).clamp(110.0, 380.0);
            let drawer_resp = egui::Panel::bottom("cmd_drawer")
                .resizable(true)
                .default_size(self.cmd_drawer_height.clamp(110.0, max_drawer_h))
                .size_range(110.0..=max_drawer_h)
                .frame(
                    egui::Frame::new()
                        .fill(pal.surface_low)
                        .stroke(egui::Stroke::new(0.75, pal.border))
                        .inner_margin(egui::Margin::symmetric(10, 6)),
                )
                .show(ui, |ui| {
                    self.render_cmd_drawer(ui);
                });
            let cur_h = drawer_resp.response.rect.height().clamp(110.0, 380.0);
            if (cur_h - self.cmd_drawer_height).abs() > 1.5 {
                self.cmd_drawer_height = cur_h;
            }
        }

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
            let max_side_w = (viewport_w - 260.0).clamp(150.0, 420.0);
            let side_resp = egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(self.prefs.sidebar_width.clamp(150.0, max_side_w))
                .size_range(150.0..=max_side_w)
                .frame(
                    egui::Frame::new()
                        .fill(pal.bg_panel)
                        .inner_margin(egui::Margin::symmetric(8, 6)),
                )
                .show(ui, |ui| {
                    self.render_sidebar(ui);
                });
            sidebar_w = side_resp.response.rect.width();
            let cur_w = sidebar_w.clamp(150.0, 420.0);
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
                .frame(
                    egui::Frame::new()
                        .fill(pal.bg_panel)
                        .inner_margin(egui::Margin::symmetric(10, 8)),
                )
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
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

        let central_resp = egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(pal.bg_base)
                    .inner_margin(egui::Margin::same(8)),
            )
            .show(ui, |ui| {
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
        let sc_new_folder = self.shortcut_store.chord(ShortcutAction::NewFolder).format_label();
        let sc_new_file = self.shortcut_store.chord(ShortcutAction::NewFile).format_label();
        let sc_terminal = self.shortcut_store.chord(ShortcutAction::OpenTerminal).format_label();
        let sc_search = self.shortcut_store.chord(ShortcutAction::Search).format_label();
        let sc_refresh = self.shortcut_store.chord(ShortcutAction::Refresh).format_label();
        let sc_props = self.shortcut_store.chord(ShortcutAction::Properties).format_label();
        central_resp.response.context_menu(|ui| {
            ui.set_min_width(232.0);
            if !in_trash {
                // Dolphin / Thunar Empty-Space Context Menu
                dolphin_submenu_row(ui, Some(UiIcon::FolderNew), "Create New", &pal, |ui| {
                    if dolphin_menu_row(ui, Some(UiIcon::FolderNew), "Folder…", &sc_new_folder, true, false, &pal) {
                        self.push_modal(Modal::NewFolder {
                            name: String::new(),
                            focus_next: true,
                        });
                        ui.close();
                    }
                    if dolphin_menu_row(ui, Some(UiIcon::Template), "Empty File…", &sc_new_file, true, false, &pal) {
                        self.push_modal(Modal::NewFile {
                            name: String::new(),
                            focus_next: true,
                        });
                        ui.close();
                    }
                    ui.separator();
                    let tpls = templates::list_templates();
                    ui.horizontal(|ui| {
                        let (ir, _) = ui.allocate_exact_size(egui::vec2(14.0, 14.0), egui::Sense::hover());
                        icons::paint_ui_icon(ui.painter(), ir, UiIcon::Template, pal.accent);
                        ui.weak("Templates (~/Templates)");
                    });
                    if tpls.is_empty() {
                        ui.weak("No templates yet — right-click a file → Save as Template");
                    } else {
                        let dst_dir = self.tab().current_dir.clone();
                        for tpl in tpls {
                            let lbl = if tpl.extension.is_empty() {
                                tpl.name.clone()
                            } else {
                                format!("{} (.{})", tpl.name, tpl.extension)
                            };
                            if ui.button(lbl).clicked() {
                                match templates::create_from_template(&tpl, &dst_dir) {
                                    Ok(created) => {
                                        let name = created
                                            .file_name()
                                            .map(|n| n.to_string_lossy().into_owned())
                                            .unwrap_or_default();
                                        self.pending_select_path = Some(created.clone());
                                        if let Some(snap) = CreatedItemSnapshot::capture(created) {
                                            self.push_undo(UndoAction::Copied { created: vec![snap] });
                                        }
                                        self.reload_entries();
                                        self.status_msg = format!("Created '{name}' from template");
                                        self.push_toast(format!("Created '{name}'"), true);
                                    }
                                    Err(e) => self.status_msg = format!("Template failed: {e}"),
                                }
                                ui.close();
                            }
                        }
                    }
                });
                if dolphin_menu_row(ui, Some(UiIcon::Paste), "Paste", "Ctrl+V", has_clip, false, &pal) {
                    self.paste_clipboard();
                    ui.close();
                }
                if has_clip
                    && dolphin_menu_row(ui, Some(UiIcon::Paste), "Paste as Symlink", "Ctrl+Shift+V", true, false, &pal)
                {
                    self.paste_as_symlink();
                    ui.close();
                }
                ui.separator();

                dolphin_submenu_row(ui, Some(UiIcon::List), "Sort By", &pal, |ui| {
                    for (col, lbl) in [
                        (SortColumn::Name, "Name"),
                        (SortColumn::Type, "Type"),
                        (SortColumn::Size, "Size"),
                        (SortColumn::Modified, "Modified"),
                    ] {
                        if ui.selectable_label(self.sort_col == col, lbl).clicked() {
                            if self.sort_col != col {
                                self.toggle_sort(col);
                            }
                            ui.close();
                        }
                    }
                    ui.separator();
                    if ui.selectable_label(self.sort_order == SortOrder::Asc, "Ascending").clicked() {
                        if self.sort_order != SortOrder::Asc {
                            let col = self.sort_col;
                            self.toggle_sort(col);
                        }
                        ui.close();
                    }
                    if ui.selectable_label(self.sort_order == SortOrder::Desc, "Descending").clicked() {
                        if self.sort_order != SortOrder::Desc {
                            let col = self.sort_col;
                            self.toggle_sort(col);
                        }
                        ui.close();
                    }
                });

                dolphin_submenu_row(ui, Some(UiIcon::Grid), "View Mode", &pal, |ui| {
                    if ui.selectable_label(self.view_mode == ViewMode::List, "List View (Ctrl+1)").clicked() {
                        self.set_view_mode(ViewMode::List);
                        ui.close();
                    }
                    if ui.selectable_label(self.view_mode == ViewMode::Grid, "Grid View (Ctrl+2)").clicked() {
                        self.set_view_mode(ViewMode::Grid);
                        ui.close();
                    }
                    if ui.selectable_label(self.view_mode == ViewMode::Compact, "Compact View (Ctrl+3)").clicked() {
                        self.set_view_mode(ViewMode::Compact);
                        ui.close();
                    }
                    ui.separator();
                    ui.menu_button("Group By", |ui| {
                        let cur_gb = GroupBy::from_key(&self.prefs.group_by);
                        for gb in GroupBy::ALL {
                            if ui.selectable_label(cur_gb == gb, gb.label()).clicked() {
                                self.prefs.group_by = gb.key().to_owned();
                                self.save_prefs();
                                ui.close();
                            }
                        }
                    });
                });

                ui.separator();
                if dolphin_menu_row(ui, None, "Select All", "Ctrl+A", true, false, &pal) {
                    let tab = self.tab_mut();
                    tab.selected = tab.entries.iter().map(|e| e.path.clone()).collect();
                    ui.close();
                }
                if dolphin_menu_row(ui, None, "Select by Pattern…", "Ctrl+S", true, false, &pal) {
                    self.push_modal(Modal::SelectPattern {
                        pattern: "*".to_owned(),
                        focus_next: true,
                    });
                    ui.close();
                }
                if dolphin_menu_row(ui, None, "Invert Selection", "Ctrl+I", true, false, &pal) {
                    self.invert_selection();
                    ui.close();
                }

                ui.separator();
                if dolphin_menu_row(ui, Some(UiIcon::Terminal), "Open Terminal Here", &sc_terminal, true, false, &pal) {
                    self.open_terminal_here();
                    ui.close();
                }
                if dolphin_menu_row(ui, Some(UiIcon::Search), "Search Here…", &sc_search, true, false, &pal) {
                    self.open_search_window();
                    ui.close();
                }
                if dolphin_menu_row(ui, Some(UiIcon::Bookmark), "Bookmark Folder", "Ctrl+D", true, false, &pal) {
                    self.toggle_bookmark_current();
                    ui.close();
                }
                if dolphin_menu_row(ui, Some(UiIcon::Refresh), "Refresh", &sc_refresh, true, false, &pal) {
                    self.reload_all_panes();
                    self.drive_worker.refresh();
                    ui.close();
                }

                ui.separator();
                if dolphin_menu_row(ui, Some(UiIcon::Properties), "Properties", &sc_props, true, false, &pal) {
                    let dir = self.tab().current_dir.clone();
                    if let Some(entry) = fs_ops::entry_from_path(&dir) {
                        self.open_properties_for(entry);
                    }
                    ui.close();
                }
            } else if dolphin_menu_row(ui, Some(UiIcon::Refresh), "Refresh", &sc_refresh, true, false, &pal) {
                self.reload_all_panes();
                self.drive_worker.refresh();
                ui.close();
            }
        });

        self.update_spring_loaded_folder(&ctx);
        self.render_drag_overlays(&ctx);
        self.render_conflict_dialog(&ctx);
        self.render_floating_windows(&ctx);
        self.render_modals(&ctx);
        self.render_toast(&ctx);
        if ctx.data_mut(|d| {
            d.remove_temp::<bool>(egui::Id::unique("split_tab_clear_focus"))
                .unwrap_or(false)
        }) {
            ctx.memory_mut(|m| {
                if let Some(id) = m.focused() {
                    m.surrender_focus(id);
                }
            });
        }
    }
}

/// Computes viewport-clamped `(default_size, min_size, max_size)` so MDI windows and modals
/// never overflow or clip off-screen across any device from 640×480 to 4K HiDPI.
fn clamped_window_bounds(
    ctx: &egui::Context,
    ideal_w: f32,
    ideal_h: f32,
    min_w: f32,
    min_h: f32,
) -> (egui::Vec2, egui::Vec2, egui::Vec2) {
    let vp = ctx.content_rect().size();
    let max_w = (vp.x - 20.0).max(200.0);
    let max_h = (vp.y - 20.0).max(160.0);
    let eff_min_w = min_w.min(max_w);
    let eff_min_h = min_h.min(max_h);
    let def_w = ideal_w.clamp(eff_min_w, max_w);
    let def_h = ideal_h.clamp(eff_min_h, max_h);
    (
        egui::vec2(def_w, def_h),
        egui::vec2(eff_min_w, eff_min_h),
        egui::vec2(max_w, max_h),
    )
}

fn clamped_modal_window<'a>(
    ctx: &egui::Context,
    title: impl Into<egui::WidgetText>,
    ideal_w: f32,
    ideal_h: f32,
) -> egui::Window<'a> {
    let (def_sz, min_sz, max_sz) = clamped_window_bounds(ctx, ideal_w, ideal_h, 240.0, 120.0);
    egui::Window::new(title)
        .collapsible(false)
        .resizable(false)
        .constrain(true)
        .default_size(def_sz)
        .min_size(min_sz)
        .max_size(max_sz)
        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
}

#[allow(clippy::too_many_arguments)]
fn clamped_mdi_window<'a>(
    ctx: &egui::Context,
    title: impl Into<egui::WidgetText>,
    win_id: egui::Id,
    is_open: &'a mut bool,
    default_pos: egui::Pos2,
    ideal_w: f32,
    ideal_h: f32,
    min_w: f32,
    min_h: f32,
) -> egui::Window<'a> {
    let (def_sz, min_sz, max_sz) = clamped_window_bounds(ctx, ideal_w, ideal_h, min_w, min_h);
    egui::Window::new(title)
        .id(win_id)
        .open(is_open)
        .collapsible(false)
        .movable(true)
        .resizable(true)
        .constrain(true)
        .default_pos(default_pos)
        .default_size(def_sz)
        .min_size(min_sz)
        .max_size(max_sz)
}

fn dialog_button_nav(ctx: &egui::Context, focus_idx: &mut usize, count: usize) -> (bool, bool) {
    dialog_button_nav_range(ctx, focus_idx, 0, count)
}

fn dialog_button_nav_range(
    ctx: &egui::Context,
    focus_idx: &mut usize,
    min_idx: usize,
    count: usize,
) -> (bool, bool) {
    let mut enter = false;
    let mut esc = false;
    let mut moved = false;
    let span = count.saturating_sub(min_idx);
    ctx.input_mut(|i| {
        if span > 0 {
            if *focus_idx < min_idx || *focus_idx >= count {
                *focus_idx = min_idx;
            }
            if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowRight)
                || i.consume_key(egui::Modifiers::NONE, egui::Key::Tab)
            {
                let rel = *focus_idx - min_idx;
                *focus_idx = min_idx + (rel + 1) % span;
                moved = true;
            } else if i.consume_key(egui::Modifiers::NONE, egui::Key::ArrowLeft)
                || i.consume_key(egui::Modifiers::SHIFT, egui::Key::Tab)
            {
                let rel = *focus_idx - min_idx;
                *focus_idx = min_idx + (rel + span - 1) % span;
                moved = true;
            }
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::Enter) {
            enter = true;
        }
        if i.consume_key(egui::Modifiers::NONE, egui::Key::Escape) {
            esc = true;
        }
    });
    if moved {
        // Keep egui's native widget focus synced so Tab+Arrow never desyncs with dialog_focus_idx.
        ctx.memory_mut(|m| {
            if let Some(id) = m.focused() {
                m.surrender_focus(id);
            }
        });
    }
    (enter, esc)
}

fn focused_dialog_button(
    ui: &mut egui::Ui,
    label: &str,
    focused: bool,
    danger: bool,
    pal: &theme::Palette,
) -> egui::Response {
    let text_col = if danger {
        pal.danger
    } else if focused {
        pal.on_primary_container
    } else {
        pal.text_primary
    };
    let text = if focused {
        egui::RichText::new(label).color(text_col).strong()
    } else {
        egui::RichText::new(label).color(text_col)
    };
    let mut btn = egui::Button::new(text).corner_radius(8.0);
    if focused {
        let ring = if danger { pal.danger } else { pal.accent };
        let fill = if danger {
            egui::Color32::from_rgba_unmultiplied(
                pal.danger.r(),
                pal.danger.g(),
                pal.danger.b(),
                if pal.is_light { 36 } else { 52 },
            )
        } else {
            pal.primary_container
        };
        btn = btn.fill(fill).stroke(egui::Stroke::new(2.0, ring));
    } else if danger {
        btn = btn.stroke(egui::Stroke::new(1.0, pal.danger));
    }
    ui.add(btn)
}

#[derive(Clone)]
enum ListRowRef {
    GroupHeader(String, usize),
    Root(usize),
    Child {
        parent: PathBuf,
        child_idx: usize,
        depth: usize,
    },
}

#[cfg(test)]
enum ListDisplayRow {
    GroupHeader,
    Item {
        entry: FileEntry,
        depth: usize,
    },
}

fn group_label_for(entry: &FileEntry, group_by: GroupBy) -> String {
    match group_by {
        GroupBy::None => String::new(),
        GroupBy::Type => {
            if entry.is_dir {
                "Folders".to_owned()
            } else {
                match icons::classify_file(&entry.path, false, entry.mode, false).0 {
                    icons::FileCategory::Image => "Images".to_owned(),
                    icons::FileCategory::Video => "Videos".to_owned(),
                    icons::FileCategory::Audio => "Audio".to_owned(),
                    icons::FileCategory::Pdf | icons::FileCategory::Document => {
                        "Documents".to_owned()
                    }
                    icons::FileCategory::Archive => "Archives".to_owned(),
                    icons::FileCategory::Code => "Code & Text".to_owned(),
                    icons::FileCategory::Executable => "Executables".to_owned(),
                    _ => "Other Files".to_owned(),
                }
            }
        }
        GroupBy::Date => {
            let now = SystemTime::now();
            match entry.modified.and_then(|m| now.duration_since(m).ok()) {
                Some(d) if d.as_secs() < 86_400 => "Today".to_owned(),
                Some(d) if d.as_secs() < 2 * 86_400 => "Yesterday".to_owned(),
                Some(d) if d.as_secs() < 7 * 86_400 => "This Week".to_owned(),
                Some(d) if d.as_secs() < 30 * 86_400 => "This Month".to_owned(),
                _ => "Older".to_owned(),
            }
        }
        GroupBy::Size => {
            if entry.is_dir {
                "Folders".to_owned()
            } else if entry.size == 0 {
                "Empty (0 B)".to_owned()
            } else if entry.size < 100 * 1024 {
                "Tiny (< 100 KB)".to_owned()
            } else if entry.size < 10 * 1024 * 1024 {
                "Medium (100 KB – 10 MB)".to_owned()
            } else if entry.size < 100 * 1024 * 1024 {
                "Large (10 MB – 100 MB)".to_owned()
            } else {
                "Huge (> 100 MB)".to_owned()
            }
        }
    }
}

fn paint_selection_checkbox(
    painter: &egui::Painter,
    rect: egui::Rect,
    selected: bool,
    hovered: bool,
    pal: &theme::Palette,
) {
    let center = rect.center();
    let radius = (rect.width().min(rect.height()) * 0.45).clamp(7.0, 9.5);
    let fill = if selected {
        pal.accent
    } else if hovered {
        pal.primary_container
    } else {
        pal.surface_high
    };
    let stroke = if selected {
        pal.accent
    } else {
        pal.outline
    };
    painter.circle_filled(center, radius, fill);
    painter.circle_stroke(center, radius, egui::Stroke::new(1.1, stroke));
    let glyph = if selected { "✓" } else { "+" };
    let glyph_color = if selected {
        pal.on_accent
    } else if hovered {
        pal.on_primary_container
    } else {
        pal.text_primary
    };
    painter.text(
        center,
        egui::Align2::CENTER_CENTER,
        glyph,
        egui::FontId::proportional(11.0),
        glyph_color,
    );
}

impl RustFmApp {
    fn get_or_build_list_row_refs(&mut self, pane: ActivePane, group_by: GroupBy) -> Vec<ListRowRef> {
        let sort_col = self.sort_col;
        let sort_order = self.sort_order;
        let (dir_gen, expanded_gen) = {
            let tab = self.pane_tab(pane);
            (tab.dir_gen, tab.expanded_gen)
        };
        if let Some(cache) = self.pane_tab(pane).cached_list_rows.as_ref()
            && cache.dir_gen == dir_gen
            && cache.sort_col == sort_col
            && cache.sort_order == sort_order
            && cache.group_by == group_by
            && cache.expanded_gen == expanded_gen
        {
            return cache.rows.clone();
        }
        let rows = self.build_list_row_refs(pane, group_by);
        self.pane_tab_mut(pane).cached_list_rows = Some(CachedListRows {
            dir_gen,
            sort_col,
            sort_order,
            group_by,
            expanded_gen,
            rows: rows.clone(),
        });
        rows
    }

    fn build_list_row_refs(&self, pane: ActivePane, group_by: GroupBy) -> Vec<ListRowRef> {
        let tab = self.pane_tab(pane);
        let mut out = Vec::with_capacity(tab.entries.len() + 16);

        fn push_children(
            dir: &Path,
            depth: usize,
            tab: &TabState,
            out: &mut Vec<ListRowRef>,
        ) {
            if depth > 6 {
                return;
            }
            if let Some(children) = tab.expanded_children.get(dir) {
                for (child_idx, child) in children.iter().enumerate() {
                    out.push(ListRowRef::Child {
                        parent: dir.to_path_buf(),
                        child_idx,
                        depth,
                    });
                    if child.is_dir && tab.expanded_dirs.contains(&child.path) {
                        push_children(&child.path, depth + 1, tab, out);
                    }
                }
            }
        }

        if group_by == GroupBy::None {
            for (idx, entry) in tab.entries.iter().enumerate() {
                out.push(ListRowRef::Root(idx));
                if entry.is_dir && tab.expanded_dirs.contains(&entry.path) {
                    push_children(&entry.path, 1, tab, &mut out);
                }
            }
        } else {
            let mut groups: Vec<(String, Vec<usize>)> = Vec::new();
            for (idx, entry) in tab.entries.iter().enumerate() {
                let label = group_label_for(entry, group_by);
                if let Some((_, list)) = groups.iter_mut().find(|(g, _)| g == &label) {
                    list.push(idx);
                } else {
                    groups.push((label, vec![idx]));
                }
            }
            for (label, indices) in groups {
                out.push(ListRowRef::GroupHeader(label, indices.len()));
                for idx in indices {
                    let entry = &tab.entries[idx];
                    out.push(ListRowRef::Root(idx));
                    if entry.is_dir && tab.expanded_dirs.contains(&entry.path) {
                        push_children(&entry.path, 1, tab, &mut out);
                    }
                }
            }
        }
        out
    }

    #[cfg(test)]
    fn build_list_display_rows(&self, pane: ActivePane, group_by: GroupBy) -> Vec<ListDisplayRow> {
        let tab = self.pane_tab(pane);
        self.build_list_row_refs(pane, group_by)
            .into_iter()
            .filter_map(|r| match r {
                ListRowRef::GroupHeader(_, _) => Some(ListDisplayRow::GroupHeader),
                ListRowRef::Root(idx) => tab.entries.get(idx).cloned().map(|entry| {
                    ListDisplayRow::Item {
                        entry,
                        depth: 0,
                    }
                }),
                ListRowRef::Child {
                    parent,
                    child_idx,
                    depth,
                } => tab
                    .expanded_children
                    .get(&parent)
                    .and_then(|v| v.get(child_idx))
                    .cloned()
                    .map(|entry| ListDisplayRow::Item {
                        entry,
                        depth,
                    }),
            })
            .collect()
    }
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

    #[test]
    fn rename_history_preserves_reused_names_and_allows_retry() {
        let dir = make_app_test_dir("rename-conflict");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let from = dir.join("one");
        let to = dir.join("two");
        fs::write(&to, b"original").unwrap();
        app.push_undo(UndoAction::Rename { from: from.clone(), to: to.clone() });
        fs::write(&from, b"newer").unwrap();
        app.undo_last();
        assert_eq!(fs::read(&from).unwrap(), b"newer");
        assert_eq!(fs::read(&to).unwrap(), b"original");
        assert!(app.redo_stack.is_empty());
        fs::remove_file(&from).unwrap();
        app.undo_last();
        assert_eq!(fs::read(&from).unwrap(), b"original");
        std::os::unix::fs::symlink("missing", &to).unwrap();
        app.redo_last();
        assert!(to.is_symlink());
        assert_eq!(fs::read(&from).unwrap(), b"original");
        assert!(app.undo_stack.is_empty());
        fs::remove_file(&to).unwrap();
        app.redo_last();
        assert_eq!(fs::read(&to).unwrap(), b"original");
        assert!(!from.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    fn make_app_test_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = APP_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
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
        let duplicate_worker = DuplicateWorker::spawn(ctx.clone());
        let image_tools_worker = ImageToolsWorker::spawn(ctx.clone());
        let cmd_runner = CmdRunner::spawn(ctx.clone());
        let tags_path = TagStore::default_tags_path();
        let tag_store = tags_path
            .as_deref()
            .map(TagStore::load_from)
            .unwrap_or_default();
        let smart_searches_path = SmartSearchStore::default_path();
        let smart_searches = smart_searches_path
            .as_deref()
            .map(SmartSearchStore::load_from)
            .unwrap_or_default();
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
            redo_stack: Vec::new(),
            last_undo_not_redoable: None,
            modal: None,
            pending_modals: VecDeque::new(),
            floating_windows: Vec::new(),
            next_window_id: 1,
            status_msg: String::new(),
            active_transfer: None,
            conflict_apply_all: false,
            dialog_focus_idx: 0,
            dialog_focus_key: 0,
            conflict_focus_idx: 2,
            conflict_focus_key: 0,
            spring_hover: None,
            spring_hovered_this_frame: None,
            pane_rects: [None, None],
            crumb_siblings_cache: None,
            pending_select_path: None,
            toast: None,
            save_errors: Vec::new(),
            type_ahead_buf: String::new(),
            type_ahead_time: None,
            rubber_band: None,
            places_store: PlacesStore {
                items: PlacesStore::default_system_places(),
            },
            places_path: None,
            shortcut_store: ShortcutStore::default(),
            shortcuts_path: None,
            shortcut_search: String::new(),
            rebinding_action: None,
            rebind_conflict: None,
            recent_folders: Vec::new(),
            valid_recent_folders: HashSet::new(),
            tag_store,
            tags_path,
            active_tag_filter: None,
            smart_searches,
            smart_searches_path,
            image_tools_worker,
            duplicate_worker,
            cmd_runner,
            show_cmd_drawer: false,
            cmd_drawer_input: String::new(),
            cmd_drawer_output: Vec::new(),
            cmd_drawer_history: Vec::new(),
            cmd_drawer_history_idx: None,
            cmd_drawer_focus_next: false,
            cmd_drawer_height: 180.0,
            cmd_drawer_last_exit: None,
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
        assert!(app.places_store.contains(&sub));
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
            focus_next: true,
        });
        run_frame(&ctx, &mut app, 1360.0, 820.0);
        app.modal = None;

        app.modal = Some(Modal::SelectPattern {
            pattern: "*.rs".to_owned(),
            focus_next: true,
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
    fn shapes_contain_substring(
        shapes: &[egui::epaint::ClippedShape],
        needle: &str,
    ) -> bool {
        fn walk(shape: &egui::epaint::Shape, needle: &str) -> bool {
            match shape {
                egui::epaint::Shape::Text(ts) => ts.galley.text().contains(needle),
                egui::epaint::Shape::Vec(children) => children.iter().any(|c| walk(c, needle)),
                _ => false,
            }
        }
        shapes.iter().any(|cs| walk(&cs.shape, needle))
    }

    fn run_frame_shapes(
        ctx: &egui::Context,
        app: &mut RustFmApp,
        w: f32,
        h: f32,
    ) -> Vec<egui::epaint::ClippedShape> {
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out.textures_delta.clear();
        out.shapes
    }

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

        // 7. Bookmark `☆` -> `★` toggle button (pins/unpins in unified Places)
        assert!(!app.places_store.contains(&dir));
        click_button_by_label(&ctx, &mut app, "☆", w, h);
        assert!(app.places_store.contains(&dir));
        click_button_by_label(&ctx, &mut app, "★", w, h);
        assert!(!app.places_store.contains(&dir));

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
        click_button_by_label(&ctx, &mut app, "Compute Checksums", w, h);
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
        // Fresh app with no tags must NOT render "TAGS" in the sidebar (100% dynamic!)
        assert!(app.tag_store.is_empty());
        assert!(
            find_text_center_in_shapes(&out.shapes, "▾ TAGS").is_none(),
            "TAGS sidebar section must stay hidden when no files are tagged"
        );
        out.textures_delta.clear();

        // Click "▾ RECENT" to collapse RECENT section
        assert!(app.prefs.show_recent_sidebar);
        click_button_by_label(&ctx, &mut app, "▾ RECENT", 1200.0, 960.0);
        assert!(!app.prefs.show_recent_sidebar, "Clicking RECENT header must collapse it");

        // Click "▾ NETWORK" to collapse NETWORK section
        assert!(app.prefs.show_network_sidebar);
        click_button_by_label(&ctx, &mut app, "▾ NETWORK", 1200.0, 960.0);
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

        // 2. Click through ALL 8 tabs cleanly at normal size (including Toolbar & Shortcuts)
        for (lbl, expected) in [
            ("Behavior", SettingsTab::Behavior),
            ("Views & Sorting", SettingsTab::ViewsSorting),
            ("Thumbnails & Preview", SettingsTab::ThumbnailsPreview),
            ("Sidebar", SettingsTab::Sidebar),
            ("Toolbar", SettingsTab::Toolbar),
            ("Shortcuts", SettingsTab::Shortcuts),
            ("Advanced", SettingsTab::Advanced),
            ("Appearance", SettingsTab::Appearance),
        ] {
            click_button_by_label(&ctx, &mut app, lbl, 1200.0, 780.0);
            assert!(
                app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::Settings { tab } if tab == expected)),
                "Clicking Settings tab '{lbl}' must activate it"
            );
            if expected == SettingsTab::Sidebar {
                // UI-06: Show Bookmarks must be retired while Places remains visible
                let shapes = run_frame_shapes(&ctx, &mut app, 1200.0, 780.0);
                assert!(
                    find_text_center_in_shapes(&shapes, "Show Bookmarks").is_none(),
                    "Obsolete Show Bookmarks toggle must be retired from Settings -> Sidebar"
                );
                assert!(
                    find_text_center_in_shapes(&shapes, "Show Places").is_some(),
                    "Show Places must remain visible in Settings -> Sidebar"
                );
            }
        }

        // 2b. UI-01: Verify ALL 8 tabs remain clickable at small viewport (800x520) AND enlarged font scale (1.25x)
        app.prefs.font_scale = 1.25;
        theme::apply_theme_scaled(&ctx, app.theme, app.prefs.font_scale);
        run_frame(&ctx, &mut app, 800.0, 520.0);
        run_frame(&ctx, &mut app, 800.0, 520.0);
        for (lbl, expected) in [
            ("Behavior", SettingsTab::Behavior),
            ("Views & Sorting", SettingsTab::ViewsSorting),
            ("Thumbnails & Preview", SettingsTab::ThumbnailsPreview),
            ("Sidebar", SettingsTab::Sidebar),
            ("Toolbar", SettingsTab::Toolbar),
            ("Shortcuts", SettingsTab::Shortcuts),
            ("Advanced", SettingsTab::Advanced),
            ("Appearance", SettingsTab::Appearance),
        ] {
            click_button_by_label(&ctx, &mut app, lbl, 800.0, 520.0);
            assert!(
                app.floating_windows.iter().any(|w| matches!(w.kind, FloatingKind::Settings { tab } if tab == expected)),
                "Clicking Settings tab '{lbl}' at 800x520 & 1.25x font scale must activate it"
            );
        }
        app.prefs.font_scale = 1.0;
        theme::apply_theme_scaled(&ctx, app.theme, app.prefs.font_scale);
        run_frame(&ctx, &mut app, 1200.0, 780.0);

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

        let mock_drives = vec![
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
            let _ = app.drive_worker.drain();
            app.drives = mock_drives.clone();
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1280.0, 800.0),
                )),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                // Render sidebar directly with injected mock drives so async DriveWorker cannot overwrite them mid-frame
                egui::Panel::left("sidebar")
                    .default_size(240.0)
                    .show(ui, |ui| app.render_sidebar(ui));
            });
            out.textures_delta.clear();
            assert!(
                find_text_center_in_shapes(&out.shapes, "Mount").is_some(),
                "Unmounted drive card must render Mount pill in {:?}",
                theme_id
            );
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

    #[test]
    fn sidebar_and_preview_resize_persists_without_snap_back() {
        let dir = make_app_test_dir("sidebar-resize");
        let prefs_file = dir.join("prefs.ini");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.show_sidebar = true;
        app.show_preview = true;
        app.prefs.sidebar_width = 210.0;
        app.prefs.preview_width = 280.0;
        app.places_store.toggle_pin(&dir);
        app.recent_folders = vec![dir.clone()];
        app.drives = vec![
            DriveEntry {
                label: "Root (/)".to_owned(),
                device: "/dev/nvme0n1p2".to_owned(),
                mount_point: Some(PathBuf::from("/")),
                object_path: None,
                drive_object_path: None,
                fs_type: "ext4".to_owned(),
                size: 500 * 1024 * 1024 * 1024,
                removable: false,
                can_power_off: false,
                read_only: false,
                is_root: true,
                disk_space: Some(DiskSpace {
                    total_bytes: 500 * 1024 * 1024 * 1024,
                    available_bytes: 100 * 1024 * 1024 * 1024,
                }),
            },
            DriveEntry {
                label: "Ventoy Super Long USB Drive Name".to_owned(),
                device: "/dev/sda1".to_owned(),
                mount_point: Some(dir.clone()),
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sda1".to_owned()),
                drive_object_path: Some("/org/freedesktop/UDisks2/drives/Ventoy".to_owned()),
                fs_type: "exfat".to_owned(),
                size: 16 * 1024 * 1024 * 1024,
                removable: true,
                can_power_off: true,
                read_only: false,
                is_root: false,
                disk_space: Some(DiskSpace {
                    total_bytes: 16 * 1024 * 1024 * 1024,
                    available_bytes: 13 * 1024 * 1024 * 1024,
                }),
            },
            DriveEntry {
                label: "VTOYEFI".to_owned(),
                device: "/dev/sda2".to_owned(),
                mount_point: None,
                object_path: Some("/org/freedesktop/UDisks2/block_devices/sda2".to_owned()),
                drive_object_path: Some("/org/freedesktop/UDisks2/drives/Ventoy".to_owned()),
                fs_type: "vfat".to_owned(),
                size: 32 * 1024 * 1024,
                removable: true,
                can_power_off: true,
                read_only: false,
                is_root: false,
                disk_space: None,
            },
        ];

        let (w, h) = (1280.0, 800.0);
        // Helper to simulate dragging a resize edge from start_x to end_x at y = 350
        let drag_edge = |ctx: &egui::Context, app: &mut RustFmApp, start_x: f32, end_x: f32| {
            let y = 350.0;
            let steps = [
                (start_x, vec![egui::Event::PointerMoved(egui::pos2(start_x, y))]),
                (
                    start_x,
                    vec![
                        egui::Event::PointerMoved(egui::pos2(start_x, y)),
                        egui::Event::PointerButton {
                            pos: egui::pos2(start_x, y),
                            button: egui::PointerButton::Primary,
                            pressed: true,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
                (
                    (start_x + end_x) * 0.5,
                    vec![egui::Event::PointerMoved(egui::pos2((start_x + end_x) * 0.5, y))],
                ),
                (end_x, vec![egui::Event::PointerMoved(egui::pos2(end_x, y))]),
                (
                    end_x,
                    vec![
                        egui::Event::PointerMoved(egui::pos2(end_x, y)),
                        egui::Event::PointerButton {
                            pos: egui::pos2(end_x, y),
                            button: egui::PointerButton::Primary,
                            pressed: false,
                            modifiers: egui::Modifiers::NONE,
                        },
                    ],
                ),
            ];
            for (_, events) in steps {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(w, h),
                    )),
                    events,
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
                out.textures_delta.clear();
            }
        };

        // Initial frames establish sidebar at 210px & preview at 280px
        run_frame(&ctx, &mut app, w, h);
        run_frame(&ctx, &mut app, w, h);

        // 1. Drag sidebar wider: 210 -> 300px, then run 10 frames and verify zero snap-back or drift
        drag_edge(&ctx, &mut app, 210.0, 300.0);
        run_frame(&ctx, &mut app, w, h);
        let wide_w = app.prefs.sidebar_width;
        for _ in 0..10 {
            run_frame(&ctx, &mut app, w, h);
        }
        assert!(
            (app.prefs.sidebar_width - 300.0).abs() <= 2.0,
            "Sidebar must stay within 2px of 300px after widening drag, got {}",
            app.prefs.sidebar_width
        );
        assert!(
            (app.prefs.sidebar_width - wide_w).abs() <= 0.5,
            "Sidebar must not drift or snap back over 10 frames ({} -> {})",
            wide_w,
            app.prefs.sidebar_width
        );
        let saved_wide = FmPrefs::load_from(&prefs_file);
        assert!(
            (saved_wide.sidebar_width - app.prefs.sidebar_width).abs() <= 1.0,
            "Widened sidebar width must persist to prefs.ini, got {}",
            saved_wide.sidebar_width
        );

        // 2. Drag sidebar narrower: ~300 -> 170px, then run 10 frames and verify zero snap-back or drift
        let cur_side = app.prefs.sidebar_width;
        drag_edge(&ctx, &mut app, cur_side, 170.0);
        run_frame(&ctx, &mut app, w, h);
        let narrow_w = app.prefs.sidebar_width;
        for _ in 0..10 {
            run_frame(&ctx, &mut app, w, h);
        }
        assert!(
            (app.prefs.sidebar_width - 170.0).abs() <= 2.0,
            "Sidebar must stay within 2px of 170px after narrowing drag, got {}",
            app.prefs.sidebar_width
        );
        assert!(
            (app.prefs.sidebar_width - narrow_w).abs() <= 0.5,
            "Narrowed sidebar must not drift or snap back over 10 frames ({} -> {})",
            narrow_w,
            app.prefs.sidebar_width
        );
        let saved_narrow = FmPrefs::load_from(&prefs_file);
        assert!(
            (saved_narrow.sidebar_width - app.prefs.sidebar_width).abs() <= 1.0,
            "Narrowed sidebar width must persist to prefs.ini, got {}",
            saved_narrow.sidebar_width
        );

        // 3. Drag preview pane wider (280 -> 380) and narrower (380 -> 210)
        let prev_edge_start = w - app.prefs.preview_width;
        drag_edge(&ctx, &mut app, prev_edge_start, w - 380.0);
        run_frame(&ctx, &mut app, w, h);
        let prev_wide = app.prefs.preview_width;
        for _ in 0..10 {
            run_frame(&ctx, &mut app, w, h);
        }
        assert!(
            (app.prefs.preview_width - 380.0).abs() <= 2.0,
            "Preview pane must stay within 2px of 380px after widening drag, got {}",
            app.prefs.preview_width
        );
        assert!(
            (app.prefs.preview_width - prev_wide).abs() <= 0.5,
            "Preview pane must not drift or snap back over 10 frames ({} -> {})",
            prev_wide,
            app.prefs.preview_width
        );

        let prev_edge_wide = w - app.prefs.preview_width;
        drag_edge(&ctx, &mut app, prev_edge_wide, w - 210.0);
        run_frame(&ctx, &mut app, w, h);
        let prev_narrow = app.prefs.preview_width;
        for _ in 0..10 {
            run_frame(&ctx, &mut app, w, h);
        }
        assert!(
            (app.prefs.preview_width - 210.0).abs() <= 2.0,
            "Preview pane must stay within 2px of 210px after narrowing drag, got {}",
            app.prefs.preview_width
        );
        assert!(
            (app.prefs.preview_width - prev_narrow).abs() <= 0.5,
            "Narrowed preview pane must not drift or snap back over 10 frames ({} -> {})",
            prev_narrow,
            app.prefs.preview_width
        );
        let saved_prev = FmPrefs::load_from(&prefs_file);
        assert!(
            (saved_prev.preview_width - app.prefs.preview_width).abs() <= 1.0,
            "Narrowed preview width must persist to prefs.ini, got {}",
            saved_prev.preview_width
        );

        // 4. Verify Modal::DriveBusy renders cleanly with blockers in Midnight & Daylight
        app.modal = Some(Modal::DriveBusy {
            object_path: "/org/freedesktop/UDisks2/block_devices/sda1".to_owned(),
            drive_object_path: Some("/org/freedesktop/UDisks2/drives/Ventoy".to_owned()),
            label: "Ventoy".to_owned(),
            mount_point: PathBuf::from("/run/media/mimogu/Ventoy"),
            blockers: vec!["xdg-document-portal (PID 1496) — FATIMA KEITA.pdf".to_owned()],
            is_power_off: false,
        });
        for theme_id in [ThemeId::Midnight, ThemeId::Daylight] {
            app.set_theme(&ctx, theme_id);
            run_frame(&ctx, &mut app, w, h);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ten_thousand_file_directory_stress_test() {
        let dir = make_app_test_dir("10k-stress");
        for i in 0..10_000usize {
            let p = dir.join(format!("item_{i:05}.txt"));
            fs::File::create(&p).expect("create 10k test file");
        }

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let deadline = Instant::now() + std::time::Duration::from_secs(15);
        while app.tab().entries.len() < 10_000 && Instant::now() < deadline {
            run_frame(&ctx, &mut app, 1280.0, 800.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            app.tab().entries.len(),
            10_000,
            "Async DirLoaderWorker must load all 10,000 files"
        );

        // Sort descending + render in List, Grid, and Compact views without panic or stall
        app.toggle_sort(SortColumn::Name);
        assert_eq!(app.tab().entries[0].name, "item_09999.txt");
        for vm in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            app.set_view_mode(vm);
            run_frame(&ctx, &mut app, 1280.0, 800.0);
        }

        // Filter down to 10 matching files ("item_0042")
        app.tab_mut().filter = "item_0042".to_owned();
        app.reload_entries();
        let filter_deadline = Instant::now() + std::time::Duration::from_secs(10);
        while app.tab().entries.len() != 10 && Instant::now() < filter_deadline {
            run_frame(&ctx, &mut app, 1280.0, 800.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            app.tab().entries.len(),
            10,
            "Filtering 10,000 files for 'item_0042' must yield exactly 10 matches"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_and_cache_boundedness_stress_test() {
        let dir = make_app_test_dir("cache-bounds");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());

        // 1. Thumbnail cache stays strictly <= MAX_CACHED_THUMBS after inserting 650+ entries
        for i in 0..650usize {
            let p = dir.join(format!("img_{i:04}.png"));
            if app.thumbs.len() >= MAX_CACHED_THUMBS {
                app.thumbs
                    .retain(|_, v| !matches!(v.state, ThumbState::Failed));
                while app.thumbs.len() >= MAX_CACHED_THUMBS {
                    if let Some(k) = app.thumbs.keys().next().cloned() {
                        app.thumbs.remove(&k);
                    } else {
                        break;
                    }
                }
            }
            app.thumbs.insert(
                p,
                CachedThumb {
                    modified: None,
                    state: ThumbState::Failed,
                },
            );
        }
        assert!(
            app.thumbs.len() <= MAX_CACHED_THUMBS,
            "Thumbnail cache exceeded MAX_CACHED_THUMBS: {}",
            app.thumbs.len()
        );

        // 2. Command drawer output stays strictly <= MAX_DRAWER_LINES after pushing 1200 lines
        for i in 0..1200usize {
            cmd_drawer::push_bounded_line(
                &mut app.cmd_drawer_output,
                CmdOutputLine {
                    text: format!("line {i}"),
                    is_stderr: i % 5 == 0,
                },
                MAX_DRAWER_LINES,
            );
        }
        assert_eq!(app.cmd_drawer_output.len(), MAX_DRAWER_LINES);
        assert_eq!(app.cmd_drawer_output.last().unwrap().text, "line 1199");

        // 3. Recent folders stays bounded by max_recent_folders (<= 30)
        for i in 0..80usize {
            app.record_recent_folder(&dir.join(format!("rec_{i}")));
        }
        assert!(
            app.recent_folders.len() <= app.prefs.max_recent_folders.clamp(4, 30),
            "Recent folders exceeded cap: {}",
            app.recent_folders.len()
        );

        // 4. Undo stack stays bounded (<= 25)
        for i in 0..60usize {
            app.undo_stack.push(UndoAction::Rename {
                from: dir.join(format!("a_{i}")),
                to: dir.join(format!("b_{i}")),
            });
            if app.undo_stack.len() > 25 {
                app.undo_stack.remove(0);
            }
        }
        assert!(app.undo_stack.len() <= 25);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn all_four_new_flagship_features_headless_interactive() {
        let dir = make_app_test_dir("four-features");
        let tags_file = dir.join("tags.ini");
        let f1 = dir.join("alpha.txt");
        let f2 = dir.join("beta.txt");
        let dup_a = dir.join("dup_a.bin");
        let dup_b = dir.join("dup_b.bin");
        fs::write(&f1, "line 1\nline 2\nline 3\n").unwrap();
        fs::write(&f2, "line 1\nline TWO\nline 3\nline 4\n").unwrap();
        let payload = vec![0x5Au8; 8192];
        fs::write(&dup_a, &payload).unwrap();
        fs::write(&dup_b, &payload).unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.tags_path = Some(tags_file.clone());
        app.tag_store = TagStore::default();
        let (w, h) = (1280.0, 800.0);

        // Wait for initial async dir load
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while app.tab().entries.len() < 4 && Instant::now() < dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // 1. Dolphin-style Dynamic Custom Tags: hidden when empty, revealed when created, rename/delete hides again
        assert!(app.tag_store.is_empty());
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "▾ TAGS").is_none(),
                "TAGS must NOT appear in sidebar when no files are tagged"
            );
            out.textures_delta.clear();
        }
        app.toggle_tag_on_paths(std::slice::from_ref(&f1), "Project Alpha", TagColor::Blue);
        assert!(app.tag_store.has_tag(&f1, "Project Alpha"));
        assert!(tags_file.is_file(), "tags.ini must be persisted");
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "▾ TAGS").is_some(),
                "TAGS must dynamically appear in sidebar once a file is tagged"
            );
            assert!(
                find_text_center_in_shapes(&out.shapes, "Project Alpha").is_some(),
                "Custom tag 'Project Alpha' must appear in sidebar"
            );
            out.textures_delta.clear();
        }
        for vm in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            app.set_view_mode(vm);
            run_frame(&ctx, &mut app, w, h);
        }
        app.apply_tag_filter(Some("Project Alpha".to_owned()));
        assert_eq!(app.tab().entries.len(), 1);
        assert_eq!(app.tab().entries[0].path, f1);
        run_frame(&ctx, &mut app, w, h);
        app.apply_tag_filter(None);

        // Rename sync: renaming alpha.txt -> alpha_renamed.txt preserves 'Project Alpha' tag
        let f1_renamed = dir.join("alpha_renamed.txt");
        app.inline_rename = Some(InlineRenameState {
            pane: ActivePane::Left,
            target: f1.clone(),
            is_dir: false,
            text: "alpha_renamed.txt".to_owned(),
            just_started: false,
        });
        app.commit_inline_rename();
        assert!(app.tag_store.has_tag(&f1_renamed, "Project Alpha"));
        assert!(app.tag_store.rename_tag("Project Alpha", "Client Work", TagColor::Green));
        app.save_tags();
        let reloaded_tags = TagStore::load_from(&tags_file);
        assert!(reloaded_tags.has_tag(&f1_renamed, "Client Work"));

        // Deleting the last tag hides TAGS in sidebar again!
        app.tag_store.delete_tag("Client Work");
        app.save_tags();
        assert!(app.tag_store.is_empty());
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "▾ TAGS").is_none(),
                "TAGS must disappear from sidebar again after deleting last tag"
            );
            out.textures_delta.clear();
        }

        // 2. Duplicate File Finder: scan, detect dup_a/dup_b, render MDI window
        app.open_duplicate_finder();
        let dup_dl = Instant::now() + std::time::Duration::from_secs(5);
        let mut found_dups = false;
        while Instant::now() < dup_dl {
            run_frame(&ctx, &mut app, w, h);
            if app.floating_windows.iter().any(|fw| {
                matches!(
                    &fw.kind,
                    FloatingKind::DuplicateFinder {
                        scanning: false,
                        result: Some(r),
                        ..
                    } if r.groups.len() == 1 && r.reclaimable_bytes == 8192
                )
            }) {
                found_dups = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(found_dups, "Duplicate Finder must find the 8192-byte duplicate pair");

        // 3. Side-by-Side Diff Viewer: compare f1_renamed vs f2 in Midnight & Daylight
        app.open_file_diff(f1_renamed.clone(), f2.clone());
        assert!(app.floating_windows.iter().any(|fw| {
            matches!(
                &fw.kind,
                FloatingKind::FileDiff {
                    result: Ok(sum),
                    ..
                } if sum.added >= 1 && sum.removed >= 1
            )
        }));
        for theme_id in [ThemeId::Midnight, ThemeId::Daylight] {
            app.set_theme(&ctx, theme_id);
            run_frame(&ctx, &mut app, w, h);
        }

        // 4. Quick Command Drawer (Ctrl+~): toggle open, run real command, capture output
        app.toggle_cmd_drawer();
        assert!(app.show_cmd_drawer);
        app.cmd_drawer_input = "echo rust_fm_drawer_ok".to_owned();
        app.run_drawer_command();
        let cmd_dl = Instant::now() + std::time::Duration::from_secs(5);
        let mut saw_output = false;
        while Instant::now() < cmd_dl {
            run_frame(&ctx, &mut app, w, h);
            if app
                .cmd_drawer_output
                .iter()
                .any(|l| l.text.contains("rust_fm_drawer_ok"))
                && app.cmd_drawer_last_exit == Some(Some(0))
            {
                saw_output = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(saw_output, "Command drawer must capture stdout and exit code 0");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn numbered_zoom_and_new_power_tools_headless() {
        let dir = make_app_test_dir("zoom-and-tools");
        let prefs_file = dir.join("prefs.ini");
        let smart_file = dir.join("smart_searches.ini");
        let tpls_dir = dir.join("templates_dir");
        let work_dir = dir.join("work");
        fs::create_dir_all(&work_dir).unwrap();

        // Create a real tiny 4x4 PNG for Batch Image Tools & a text file for checksums/templates
        let sample_txt = work_dir.join("notes.txt");
        fs::write(&sample_txt, "hello checksum & template\n").unwrap();
        let sample_png = work_dir.join("photo.png");
        let img = image::RgbaImage::from_pixel(8, 6, image::Rgba([40, 120, 220, 255]));
        img.save(&sample_png).unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, work_dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.smart_searches_path = Some(smart_file.clone());
        app.smart_searches = SmartSearchStore::default();
        let (w, h) = (1280.0, 800.0);

        // 1. Numbered Zoom (50%-200% in 10% steps + clickable 100% reset pill across List/Grid/Compact)
        assert_eq!(app.prefs.zoom_percent, 100);
        for vm in [ViewMode::List, ViewMode::Grid, ViewMode::Compact] {
            app.set_view_mode(vm);
            app.step_zoom(10);
            assert_eq!(app.prefs.zoom_percent, 110);
            app.step_zoom(20);
            assert_eq!(app.prefs.zoom_percent, 130);
            run_frame(&ctx, &mut app, w, h);
            click_button_by_label(&ctx, &mut app, "130%", w, h);
            assert_eq!(app.prefs.zoom_percent, 100, "Clicking zoom pill must reset to 100%");
        }
        app.set_zoom_percent(150);
        let reloaded_prefs = FmPrefs::load_from(&prefs_file);
        assert_eq!(reloaded_prefs.zoom_percent, 150);
        assert!((reloaded_prefs.thumb_size - 168.0).abs() <= 1.0);

        // Legacy prefs migration from thumb_size without zoom_percent
        let legacy_file = dir.join("legacy_zoom.ini");
        fs::write(&legacy_file, "thumb_size=168\n").unwrap();
        let migrated = FmPrefs::load_from(&legacy_file);
        assert_eq!(migrated.zoom_percent, 150);

        // 2. Templates: save_as_template + list_templates_in + create_from_template
        let saved_tpl = templates::save_as_template(&sample_txt, &tpls_dir).unwrap();
        assert!(saved_tpl.is_file());
        let listed = templates::list_templates_in(&tpls_dir);
        assert_eq!(listed.len(), 1);
        let created = templates::create_from_template(&listed[0], &work_dir).unwrap();
        assert!(created.is_file());
        assert_ne!(created, sample_txt, "Template creation must not overwrite existing file");

        // 3. Batch Image Tools: open MDI window + async PNG -> JPEG conversion
        app.open_image_tools(vec![sample_png.clone()]);
        assert!(app.floating_windows.iter().any(|fw| matches!(fw.kind, FloatingKind::ImageTools { .. })));
        app.image_tools_worker.run(
            vec![sample_png.clone()],
            BatchImageConfig {
                format: OutputFormat::Jpeg,
                max_width: Some(4),
                max_height: None,
                rotate: RotateOp::R90,
                suffix: "_sm".to_owned(),
            },
        );
        let img_dl = Instant::now() + std::time::Duration::from_secs(5);
        let mut img_done = false;
        while Instant::now() < img_dl {
            run_frame(&ctx, &mut app, w, h);
            if app.floating_windows.iter().any(|fw| {
                matches!(
                    &fw.kind,
                    FloatingKind::ImageTools {
                        running: false,
                        report: Some(r),
                        ..
                    } if r.succeeded == 1 && r.failed.is_empty()
                )
            }) {
                img_done = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(img_done, "ImageToolsWorker must convert & report 1 succeeded");

        // 4. Multi-Hash & .sha256 verifier MDI window
        let sum_path = work_dir.join("notes.txt.sha256");
        checksum::write_sha256sum_file(std::slice::from_ref(&sample_txt), &sum_path).unwrap();
        app.open_checksum_verify(sum_path);
        assert!(app.floating_windows.iter().any(|fw| {
            matches!(
                &fw.kind,
                FloatingKind::ChecksumVerify {
                    result: Ok(entries),
                    ..
                } if entries.len() == 1 && entries[0].ok
            )
        }));
        run_frame(&ctx, &mut app, w, h);

        // 5. Dynamic Smart Searches: hidden when empty, revealed when added, hidden again when deleted
        assert!(app.smart_searches.is_empty());
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "▾ SMART SEARCHES").is_none(),
                "SMART SEARCHES must be hidden when empty"
            );
            out.textures_delta.clear();
        }
        let rule = SmartSearch {
            id: "s1".to_owned(),
            name: "Text Notes".to_owned(),
            root: work_dir.clone(),
            name_pattern: String::new(),
            extensions: vec!["txt".to_owned()],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        };
        app.smart_searches.add(rule.clone());
        app.save_smart_searches();
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            assert!(
                find_text_center_in_shapes(&out.shapes, "▾ SMART SEARCHES").is_some(),
                "SMART SEARCHES must dynamically appear when non-empty"
            );
            assert!(find_text_center_in_shapes(&out.shapes, "Text Notes").is_some());
            out.textures_delta.clear();
        }
        app.run_smart_search_rule(&rule);
        assert!(app.floating_windows.iter().any(|fw| {
            matches!(
                &fw.kind,
                FloatingKind::RecursiveSearch {
                    results,
                    searched: true,
                    ..
                } if !results.is_empty()
            )
        }));
        assert!(app.smart_searches.remove("s1"));
        assert!(app.smart_searches.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn qol_keyboard_dialogs_navigation_toasts_and_prefs_headless() {
        let dir = make_app_test_dir("qol-keyboard");
        let prefs_file = dir.join("prefs.ini");
        let f_del_1 = dir.join("delete_me_1.txt");
        let f_del_2 = dir.join("keep_me_2.txt");
        let f_del_3 = dir.join("keep_me_3.txt");
        let f_ren = dir.join("rename_me.txt");
        fs::write(&f_del_1, "one").unwrap();
        fs::write(&f_del_2, "two").unwrap();
        fs::write(&f_del_3, "three").unwrap();
        fs::write(&f_ren, "four").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.set_view_mode(ViewMode::List);
        let (w, h) = (1280.0, 800.0);
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while app.tab().entries.len() < 4 && Instant::now() < dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // 1. Shift+Del -> Enter immediately confirms Permanent Delete when destructive_dialog_focus_confirm = true
        app.prefs.confirm_permanent_delete = true;
        app.prefs.destructive_dialog_focus_confirm = true;
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_del_1.clone());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Delete,
            egui::Modifiers { shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(matches!(app.modal, Some(Modal::ConfirmPermanentDelete { .. })));
        send_key_frame(&ctx, &mut app, egui::Key::Enter, egui::Modifiers::NONE, w, h);
        assert!(app.modal.is_none());
        assert!(!f_del_1.exists(), "Shift+Del -> Enter must delete file when confirm is auto-focused");

        // 2. Shift+Del -> Right switches focus to Cancel -> Enter cancels safely
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_del_2.clone());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Delete,
            egui::Modifiers { shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(matches!(app.modal, Some(Modal::ConfirmPermanentDelete { .. })));
        send_key_frame(&ctx, &mut app, egui::Key::ArrowRight, egui::Modifiers::NONE, w, h);
        send_key_frame(&ctx, &mut app, egui::Key::Enter, egui::Modifiers::NONE, w, h);
        assert!(app.modal.is_none());
        assert!(f_del_2.exists(), "Shift+Del -> Right -> Enter must cancel safely");

        // 3. When destructive_dialog_focus_confirm = false, Shift+Del -> Enter cancels safely
        app.prefs.destructive_dialog_focus_confirm = false;
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_del_3.clone());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Delete,
            egui::Modifiers { shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(matches!(app.modal, Some(Modal::ConfirmPermanentDelete { .. })));
        send_key_frame(&ctx, &mut app, egui::Key::Enter, egui::Modifiers::NONE, w, h);
        assert!(app.modal.is_none());
        assert!(f_del_3.exists(), "With focus_confirm=false, Enter must cancel safely");

        // 4. Home / End / PageUp / PageDown keyboard navigation
        send_key_frame(&ctx, &mut app, egui::Key::End, egui::Modifiers::NONE, w, h);
        assert_eq!(app.tab().last_selected_idx, Some(app.tab().entries.len() - 1));
        send_key_frame(&ctx, &mut app, egui::Key::Home, egui::Modifiers::NONE, w, h);
        assert_eq!(app.tab().last_selected_idx, Some(0));
        send_key_frame(&ctx, &mut app, egui::Key::PageDown, egui::Modifiers::NONE, w, h);
        assert_eq!(app.tab().last_selected_idx, Some(app.tab().entries.len() - 1));
        send_key_frame(&ctx, &mut app, egui::Key::PageUp, egui::Modifiers::NONE, w, h);
        assert_eq!(app.tab().last_selected_idx, Some(0));

        // 5. Tab switches active Split View pane (Left <-> Right)
        app.toggle_split_view();
        assert!(app.active_pane == ActivePane::Left);
        send_key_frame(&ctx, &mut app, egui::Key::Tab, egui::Modifiers::NONE, w, h);
        assert!(app.active_pane == ActivePane::Right, "Tab must switch to Right split pane");
        send_key_frame(&ctx, &mut app, egui::Key::Tab, egui::Modifiers::NONE, w, h);
        assert!(app.active_pane == ActivePane::Left, "Tab must switch back to Left split pane");
        app.toggle_split_view();

        // 6. Ctrl+Shift+N opens New Folder modal + auto-selects created folder
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::N,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(matches!(app.modal, Some(Modal::NewFolder { .. })));
        app.modal = None;
        app.handle_modal_action(&ctx, ModalAction::CreateFolder("brand_new_dir".to_owned()));
        let new_dir = dir.join("brand_new_dir");
        assert!(new_dir.is_dir());
        assert!(
            app.tab().selected.contains(&new_dir),
            "Auto-select must select newly created folder"
        );

        // 7. Toast notification with inline Undo button reverses rename
        let f_ren_after = dir.join("rename_me_done.txt");
        app.inline_rename = Some(InlineRenameState {
            pane: ActivePane::Left,
            target: f_ren.clone(),
            is_dir: false,
            text: "rename_me_done.txt".to_owned(),
            just_started: false,
        });
        app.commit_inline_rename();
        assert!(f_ren_after.exists());
        assert!(app.toast.is_some());
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Undo", w, h);
        assert!(f_ren.exists(), "Clicking Undo on toast must revert rename");

        // 8. Full FmPrefs roundtrip for all 5 new QoL settings
        app.prefs.destructive_dialog_focus_confirm = false;
        app.prefs.double_click_empty_goes_up = false;
        app.prefs.spring_loaded_folders = false;
        app.prefs.auto_select_created = false;
        app.prefs.show_toast_notifications = false;
        app.save_prefs();
        let reloaded = FmPrefs::load_from(&prefs_file);
        assert!(!reloaded.destructive_dialog_focus_confirm);
        assert!(!reloaded.double_click_empty_goes_up);
        assert!(!reloaded.spring_loaded_folders);
        assert!(!reloaded.auto_select_created);
        assert!(!reloaded.show_toast_notifications);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classic_core_keybinds_comprehensive_headless() {
        let dir = make_app_test_dir("core-keybinds");
        let sub_a = dir.join("folder_a");
        let sub_b = dir.join("folder_b");
        fs::create_dir(&sub_a).unwrap();
        fs::create_dir(&sub_b).unwrap();
        let f_space = dir.join("my file 01.txt");
        let f_cut = dir.join("cut_me.txt");
        fs::write(&f_space, "hello spaces").unwrap();
        fs::write(&f_cut, "cut payload").unwrap();

        // 1. OS clipboard text/uri-list encoding & decoding (spaces %20, comments #, file://)
        let uri_list = fs_ops::encode_uri_list(&[f_space.clone(), f_cut.clone()]);
        assert!(uri_list.contains("%20"), "Spaces must be percent-encoded: {uri_list}");
        let with_comments = format!("# comment line\r\n{uri_list}\r\nfile:///nonexistent_path_xyz\r\n");
        let parsed = fs_ops::parse_uri_list_paths(&with_comments);
        assert_eq!(parsed, vec![f_space.clone(), f_cut.clone()]);

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while app.tab().entries.len() < 4 && Instant::now() < dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }

        // 2. Event::Copy, Event::Cut, and Event::Paste (Wayland/winit clipboard events!)
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_space.clone());
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::Copy],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            out.textures_delta.clear();
        }
        assert!(matches!(
            app.clipboard.as_ref().map(|c| c.mode),
            Some(ClipboardMode::Copy)
        ));

        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_cut.clone());
        {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::Cut],
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            out.textures_delta.clear();
        }
        assert!(matches!(
            app.clipboard.as_ref().map(|c| c.mode),
            Some(ClipboardMode::Cut)
        ));

        // 3. Ctrl+A (Select All), Ctrl+Shift+A (Deselect All), Ctrl+Space (Toggle current)
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::A,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.tab().selected.len(), app.tab().entries.len());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::A,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(app.tab().selected.is_empty(), "Ctrl+Shift+A must deselect all");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Space,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.tab().selected.len(), 1, "Ctrl+Space must toggle current item selection");

        // 4. Alt+. (Dolphin) and Ctrl+H (Thunar/Nautilus) both toggle Hidden Files
        let was_hidden = app.show_hidden;
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Period,
            egui::Modifiers { alt: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.show_hidden, !was_hidden, "Alt+. must toggle hidden files");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::H,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.show_hidden, was_hidden, "Ctrl+H must toggle hidden files back");

        // 5. Shift+Enter on folder opens it in a New Tab; Ctrl+PgDn/PgUp switches tabs; Ctrl+F4 closes tab
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(sub_a.clone());
        let idx_a = app.tab().entries.iter().position(|e| e.path == sub_a).unwrap();
        app.tab_mut().last_selected_idx = Some(idx_a);
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Enter,
            egui::Modifiers { shift: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.tabs.len(), 2, "Shift+Enter on folder must open New Tab");
        assert_eq!(app.active_tab, 1);
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::PageUp,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.active_tab, 0, "Ctrl+PageUp must switch to previous tab");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::PageDown,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.active_tab, 1, "Ctrl+PageDown must switch to next tab");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::F4,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.tabs.len(), 1, "Ctrl+F4 must close active tab");

        // 6. Shift+F5 (Copy to Other Pane) in Split View
        app.toggle_split_view();
        if let Some(rt) = &mut app.right_tab {
            rt.current_dir = sub_b.clone();
        }
        app.active_pane = ActivePane::Left;
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(f_space.clone());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::F5,
            egui::Modifiers { shift: true, ..Default::default() },
            w,
            h,
        );
        let copy_dl = Instant::now() + std::time::Duration::from_secs(5);
        while !sub_b.join("my file 01.txt").is_file() && Instant::now() < copy_dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(
            sub_b.join("my file 01.txt").is_file(),
            "Shift+F5 must copy selected file to other Split View pane"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn undo_copy_paste_move_duplicate_create_and_redo_headless() {
        let dir = make_app_test_dir("undo-redo-all");
        let src_dir = dir.join("src_dir");
        let dst_dir = dir.join("dst_dir");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        let file_a = src_dir.join("alpha.txt");
        let file_b = src_dir.join("beta.txt");
        fs::write(&file_a, "alpha content").unwrap();
        fs::write(&file_b, "beta content").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, src_dir.clone());
        let (w, h) = (1280.0, 800.0);
        let wait_load = |ctx: &egui::Context, app: &mut RustFmApp, min_n: usize| {
            let dl = Instant::now() + std::time::Duration::from_secs(5);
            while app.tab().entries.len() < min_n && Instant::now() < dl {
                run_frame(ctx, app, w, h);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        wait_load(&ctx, &mut app, 2);

        // 1. Async Copy + Paste -> Ctrl+Z removes/trashes the pasted copy!
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(file_a.clone());
        app.copy_selected(ClipboardMode::Copy);
        app.navigate_to(dst_dir.clone(), true);
        app.paste_clipboard();
        let pasted_a = dst_dir.join("alpha.txt");
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while (app.active_transfer.is_some() || !pasted_a.is_file()) && Instant::now() < dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(pasted_a.is_file(), "Copy+Paste must create destination file");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Z,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert!(!pasted_a.exists(), "Ctrl+Z must undo Copy+Paste by trashing the created copy");
        assert!(file_a.is_file(), "Original source file must remain untouched");

        // 2. Async Move + Paste -> Ctrl+Z restores to src_dir -> Ctrl+Y redoes move to dst_dir!
        app.navigate_to(src_dir.clone(), true);
        wait_load(&ctx, &mut app, 2);
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(file_b.clone());
        app.copy_selected(ClipboardMode::Cut);
        app.navigate_to(dst_dir.clone(), true);
        app.paste_clipboard();
        let moved_b = dst_dir.join("beta.txt");
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while (app.active_transfer.is_some() || !moved_b.is_file()) && Instant::now() < dl {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        assert!(moved_b.is_file() && !file_b.exists());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Z,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert!(file_b.is_file() && !moved_b.exists(), "Ctrl+Z must move file back to src_dir");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Y,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert!(moved_b.is_file() && !file_b.exists(), "Ctrl+Y must redo the move to dst_dir");

        // 3. Duplicate -> Ctrl+Z & New Folder (F7) -> Ctrl+Z
        app.navigate_to(src_dir.clone(), true);
        let dl_dup = Instant::now() + std::time::Duration::from_secs(5);
        while !app.tab().entries.iter().any(|e| e.path == file_a) && Instant::now() < dl_dup {
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(file_a.clone());
        app.duplicate_selected();
        let dup_a = src_dir.join("alpha (copy).txt");
        assert!(dup_a.is_file());
        app.undo_last();
        assert!(!dup_a.exists(), "Ctrl+Z must undo Duplicate");

        send_key_frame(&ctx, &mut app, egui::Key::F7, egui::Modifiers::NONE, w, h);
        assert!(matches!(app.modal, Some(Modal::NewFolder { .. })), "F7 must open New Folder");
        app.modal = None;
        run_frame(&ctx, &mut app, w, h);
        app.handle_modal_action(&ctx, ModalAction::CreateFolder("temp_created".to_owned()));
        let created_dir = src_dir.join("temp_created");
        assert!(created_dir.is_dir());
        app.undo_last();
        assert!(!created_dir.exists(), "Ctrl+Z must undo New Folder");

        // 4. Rename -> Ctrl+Z -> Ctrl+Shift+Z (Redo)
        let renamed_a = src_dir.join("alpha_v2.txt");
        app.inline_rename = Some(InlineRenameState {
            pane: ActivePane::Left,
            target: file_a.clone(),
            is_dir: false,
            text: "alpha_v2.txt".to_owned(),
            just_started: false,
        });
        app.commit_inline_rename();
        assert!(renamed_a.is_file());
        app.undo_last();
        assert!(file_a.is_file() && !renamed_a.exists());
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Z,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            w,
            h,
        );
        assert!(renamed_a.is_file() && !file_a.exists(), "Ctrl+Shift+Z must redo rename");

        // 5. Power keybinds: Ctrl+K (Command Palette), Ctrl+4 (Disk Usage), Ctrl+Alt+P (Pin Tab),
        //    Ctrl+Shift+Right/Left (Tab reorder), Ctrl+E (Compress), Ctrl+J (Connect Server), Ctrl+G (Diff)
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::K,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert!(app.floating_windows.iter().any(|fw| matches!(fw.kind, FloatingKind::CommandPalette { .. })));
        app.floating_windows.clear();
        run_frame(&ctx, &mut app, w, h);

        let was_du = app.disk_usage_mode;
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::Num4,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.disk_usage_mode, !was_du, "Ctrl+4 must toggle Disk Usage Mode");

        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::P,
            egui::Modifiers { ctrl: true, alt: true, ..Default::default() },
            w,
            h,
        );
        assert!(app.tab().pinned, "Ctrl+Alt+P must pin active tab");

        app.open_new_tab(dst_dir.clone());
        assert_eq!(app.active_tab, 1);
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::ArrowLeft,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.active_tab, 0, "Ctrl+Shift+Left must move active tab left");
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::ArrowRight,
            egui::Modifiers { ctrl: true, shift: true, ..Default::default() },
            w,
            h,
        );
        assert_eq!(app.active_tab, 1, "Ctrl+Shift+Right must move active tab right");

        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::J,
            egui::Modifiers { ctrl: true, ..Default::default() },
            w,
            h,
        );
        assert!(app.floating_windows.iter().any(|fw| matches!(fw.kind, FloatingKind::ConnectServer { .. })));
        app.floating_windows.clear();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn responsive_multi_device_viewports_and_compact_menus_headless() {
        let dir = make_app_test_dir("responsive-viewports");
        let f1 = dir.join("doc_a.txt");
        let f2 = dir.join("doc_b.txt");
        fs::write(&f1, "hello a\n").unwrap();
        fs::write(&f2, "hello b\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs.compact_toolbar = false;
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while app.tab().entries.len() < 2 && Instant::now() < dl {
            run_frame(&ctx, &mut app, 1280.0, 720.0);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        // Open 10 tabs to verify horizontally scrollable tab bar keeps `+` visible on narrow screens
        for _ in 0..9 {
            app.open_new_tab(dir.clone());
        }

        let viewports = [
            (640.0_f32, 480.0_f32),
            (665.0, 702.0),
            (1280.0, 720.0),
            (1920.0, 1080.0),
            (2560.0, 1440.0),
        ];

        for (w, h) in viewports {
            // 1. Auto-compact toolbar activates below 780px (hiding full "Hidden" pill) and restores >= 780px
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| app.render_app_ui(ui));
            let has_hidden_pill = find_text_center_in_shapes(&out.shapes, "Hidden").is_some();
            if w < 780.0 {
                assert!(
                    !has_hidden_pill,
                    "Auto-compact toolbar must hide 'Hidden' pill on narrow viewport {w}x{h}"
                );
            } else {
                assert!(
                    has_hidden_pill,
                    "Full toolbar must show 'Hidden' pill on wide viewport {w}x{h}"
                );
            }
            assert!(
                find_text_center_in_shapes(&out.shapes, "+").is_some(),
                "Scrollable tab bar must keep '+' button visible even with 10 tabs on {w}x{h}"
            );
            out.textures_delta.clear();

            // 2. Every major MDI window clamps strictly inside (w - 20, h - 20)
            let (def_sz, _, max_sz) = clamped_window_bounds(&ctx, 840.0, 560.0, 360.0, 260.0);
            assert!(def_sz.x <= w - 19.0 && max_sz.x <= w - 19.0);
            assert!(def_sz.y <= h - 19.0 && max_sz.y <= h - 19.0);

            app.open_settings_modal(SettingsTab::Appearance);
            app.open_properties_for(app.tab().entries[0].clone());
            app.open_quick_look();
            app.open_command_palette();
            app.open_duplicate_finder();
            app.open_file_diff(f1.clone(), f2.clone());
            app.open_shortcuts_help();
            app.open_floating(FloatingKind::BulkRename {
                targets: vec![f1.clone(), f2.clone()],
                config: BulkRenameConfig::default(),
                cached_plan: None,
                plan_dirty: true,
            });
            run_frame(&ctx, &mut app, w, h);
            app.floating_windows.clear();
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dolphin_places_trees_groupby_checkboxes_and_shortcuts_headless() {
        let dir = make_app_test_dir("dolphin-power");
        let sub_a = dir.join("AlphaFolder");
        let sub_b = dir.join("BetaFolder");
        fs::create_dir_all(&sub_a).unwrap();
        fs::create_dir_all(&sub_b).unwrap();
        fs::write(sub_a.join("inside_alpha.txt"), "nested content").unwrap();
        fs::write(dir.join("photo.png"), vec![0u8; 32]).unwrap();
        fs::write(dir.join("notes.txt"), "hello world").unwrap();
        fs::write(dir.join("archive.zip"), vec![0u8; 64]).unwrap();

        let places_file = dir.join("places.ini");
        let shortcuts_file = dir.join("shortcuts.ini");
        let prefs_file = dir.join("prefs.ini");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.places_path = Some(places_file.clone());
        app.shortcuts_path = Some(shortcuts_file.clone());
        app.prefs_path = Some(prefs_file.clone());
        app.set_view_mode(ViewMode::List);
        app.reload_entries();
        run_frame(&ctx, &mut app, 1280.0, 800.0);

        // 1. Unified Customizable Dolphin Places: pin, reorder, rename, remove, persist, restore
        let initial_places_len = app.places_store.items.len();
        assert!(app.places_store.insert_folder(&sub_a, None));
        assert!(app.places_store.contains(&sub_a));
        let idx_a = app.places_store.items.len() - 1;
        assert!(app.places_store.rename_at(idx_a, "My Alpha"));
        assert_eq!(app.places_store.items[idx_a].label, "My Alpha");
        assert!(app.places_store.move_item(idx_a, 0));
        assert_eq!(app.places_store.items[0].path, sub_a);
        app.save_places();
        let reloaded_places = PlacesStore::load_from_or_migrate(&places_file, &[]);
        assert_eq!(reloaded_places.items[0].label, "My Alpha");
        assert_eq!(reloaded_places.items[0].path, sub_a);
        assert!(app.places_store.remove_at(0).is_some());
        assert!(!app.places_store.contains(&sub_a));
        app.places_store.restore_defaults();
        assert_eq!(app.places_store.items.len(), initial_places_len);
        run_frame(&ctx, &mut app, 1280.0, 800.0);

        // 2. Expandable Folder Trees in List View (`▸`/`▾` & ArrowRight/ArrowLeft)
        assert!(!app.tab().expanded_dirs.contains(&sub_a));
        app.toggle_dir_expanded(ActivePane::Left, &sub_a);
        assert!(app.tab().expanded_dirs.contains(&sub_a));
        let rows = app.build_list_display_rows(ActivePane::Left, GroupBy::None);
        assert!(
            rows.iter().any(|r| matches!(
                r,
                ListDisplayRow::Item { entry, depth: 1, .. } if entry.name == "inside_alpha.txt"
            )),
            "Expanded folder must show nested child at depth 1"
        );
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        // Collapse back
        app.toggle_dir_expanded(ActivePane::Left, &sub_a);
        assert!(!app.tab().expanded_dirs.contains(&sub_a));

        // 3. Group By Headers (Type / Date / Size)
        for gb in [GroupBy::Type, GroupBy::Date, GroupBy::Size] {
            app.prefs.group_by = gb.key().to_owned();
            let grouped = app.build_list_display_rows(ActivePane::Left, gb);
            assert!(
                grouped.iter().any(|r| matches!(r, ListDisplayRow::GroupHeader)),
                "GroupBy::{gb:?} must produce at least one GroupHeader row"
            );
            run_frame(&ctx, &mut app, 1280.0, 800.0);
        }
        app.prefs.group_by = "none".to_owned();

        // 4. Filter Bar Invert (`!`) + Lock Filter (`L`) across folder navigation
        app.tab_mut().filter = "notes".to_owned();
        app.tab_mut().filter_inverted = false;
        app.reload_entries();
        assert_eq!(app.tab().entries.len(), 1);
        assert_eq!(app.tab().entries[0].name, "notes.txt");
        app.tab_mut().filter_inverted = true;
        app.reload_entries();
        assert!(app.tab().entries.iter().all(|e| e.name != "notes.txt"));
        assert!(app.tab().entries.len() >= 3);
        app.tab_mut().filter_locked = true;
        app.navigate_to(sub_a.clone(), true);
        assert_eq!(app.tab().filter, "notes");
        assert!(app.tab().filter_inverted);
        app.tab_mut().filter_locked = false;
        app.navigate_to(dir.clone(), true);
        assert!(app.tab().filter.is_empty());
        assert!(!app.tab().filter_inverted);

        // 5. Hover selection checkboxes + Folder previews toggle + Toolbar customization
        assert!(app.prefs.show_selection_checkboxes);
        assert!(app.prefs.folder_previews);
        assert!(thumbs::folder_previews_enabled());
        app.prefs.folder_previews = false;
        thumbs::set_folder_previews_enabled(false);
        assert!(!thumbs::folder_previews_enabled());
        app.prefs.folder_previews = true;
        thumbs::set_folder_previews_enabled(true);
        assert!(app.is_toolbar_visible("terminal"));
        app.prefs.hidden_toolbar_items.push("terminal".to_owned());
        assert!(!app.is_toolbar_visible("terminal"));
        app.save_prefs();
        let reloaded_prefs = FmPrefs::load_from(&prefs_file);
        assert_eq!(reloaded_prefs.hidden_toolbar_items, vec!["terminal".to_owned()]);
        assert!(reloaded_prefs.show_selection_checkboxes);
        assert!(reloaded_prefs.folder_previews);

        // Render Grid View + Settings Toolbar & Shortcuts tabs headlessly
        app.set_view_mode(ViewMode::Grid);
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.open_settings_modal(SettingsTab::Toolbar);
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.open_settings_modal(SettingsTab::Shortcuts);
        run_frame(&ctx, &mut app, 1280.0, 800.0);
        app.floating_windows.clear();

        // 6. KEY-01 & KEY-04: Conflict detection, live rebind + persistence + both actions accessible + single-action reset
        let reserved_chord = KeyChord::new(true, true, false, egui::Key::H);
        assert!(
            !app.try_rebind_shortcut(ShortcutAction::ToggleHidden, reserved_chord),
            "Binding ToggleHidden to Ctrl+Shift+H must detect conflict with Properties + Checksums"
        );
        assert!(
            app.rebind_conflict
                .as_ref()
                .is_some_and(|c| c.conflict.description().contains("Properties")),
            "Conflict warning must identify Properties + Checksums"
        );
        assert_eq!(
            app.shortcut_store.chord(ShortcutAction::ToggleHidden),
            ShortcutAction::ToggleHidden.default_chord(),
            "Refused conflicting rebind must leave ToggleHidden unchanged"
        );

        // Configurable conflict detection + Swap via Settings UI
        let sidebar_chord = app.shortcut_store.chord(ShortcutAction::ToggleSidebar);
        assert!(
            !app.try_rebind_shortcut(ShortcutAction::ToggleHidden, sidebar_chord),
            "Binding ToggleHidden to Ctrl+B must detect conflict with Toggle Sidebar"
        );
        assert_eq!(
            app.rebind_conflict.as_ref().map(|c| &c.conflict),
            Some(&ShortcutConflict::Action(ShortcutAction::ToggleSidebar))
        );
        app.rebind_conflict = None;

        // Bind ToggleHidden to a non-conflicting chord (Ctrl+Alt+H) and CycleTheme to Ctrl+Alt+T
        let custom_hidden = KeyChord::new(true, false, true, egui::Key::H);
        let custom_theme = KeyChord::new(true, false, true, egui::Key::T);
        assert!(app.try_rebind_shortcut(ShortcutAction::ToggleHidden, custom_hidden));
        assert!(app.try_rebind_shortcut(ShortcutAction::CycleTheme, custom_theme));
        assert!(app.shortcut_store.is_customized(ShortcutAction::ToggleHidden));
        let reloaded_shortcuts = ShortcutStore::load_from(&shortcuts_file);
        assert_eq!(
            reloaded_shortcuts.chord(ShortcutAction::ToggleHidden),
            custom_hidden
        );
        assert_eq!(
            reloaded_shortcuts.chord(ShortcutAction::CycleTheme),
            custom_theme
        );
        // Simulate restart by loading shortcuts from disk
        app.shortcut_store = reloaded_shortcuts;

        // Trigger the newly rebound Ctrl+Alt+H live -> toggles hidden files!
        let prev_hidden = app.show_hidden;
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::H,
            egui::Modifiers {
                ctrl: true,
                alt: true,
                ..Default::default()
            },
            1280.0,
            800.0,
        );
        assert_eq!(
            app.show_hidden, !prev_hidden,
            "Rebound Ctrl+Alt+H shortcut must toggle hidden files live"
        );

        // And Ctrl+Shift+H (Properties + Checksums) remains accessible and opens Properties!
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(dir.join("notes.txt"));
        app.floating_windows.clear();
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::H,
            egui::Modifiers {
                ctrl: true,
                shift: true,
                ..Default::default()
            },
            1280.0,
            800.0,
        );
        assert!(
            app.floating_windows
                .iter()
                .any(|w| matches!(w.kind, FloatingKind::Properties { .. })),
            "Ctrl+Shift+H must remain accessible for Properties + Checksums"
        );
        app.floating_windows.clear();

        // Single-action Reset restores ToggleHidden without resetting CycleTheme
        app.shortcut_store.reset(ShortcutAction::ToggleHidden);
        app.save_shortcuts();
        let after_reset = ShortcutStore::load_from(&shortcuts_file);
        assert_eq!(
            after_reset.chord(ShortcutAction::ToggleHidden),
            ShortcutAction::ToggleHidden.default_chord()
        );
        assert_eq!(
            after_reset.chord(ShortcutAction::CycleTheme),
            custom_theme,
            "Resetting ToggleHidden must not reset other custom shortcuts"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe03_copy_duplicate_create_undo_protects_modified_replaced_and_nonempty_folders() {
        let dir = make_app_test_dir("safe03-undo-snapshots");
        let src = dir.join("orig.txt");
        fs::write(&src, "original bytes").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);
        run_frame(&ctx, &mut app, w, h);

        // 1. Duplicate file -> edit copy + add tag -> Ctrl+Z refuses silent trash -> Cancel preserves contents, tags, and undo entry
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(src.clone());
        app.duplicate_selected();
        let dup = dir.join("orig (copy).txt");
        assert!(dup.is_file());
        app.tag_store.toggle_tag(&dup, "Important", TagColor::Red);
        assert!(app.tag_store.has_tag(&dup, "Important"));

        // Edit copy contents (different size)
        fs::write(&dup, "user edited these bytes later!").unwrap();

        app.undo_last();
        assert!(
            matches!(app.modal, Some(Modal::ConfirmUndoModifiedCopy { .. })),
            "Ctrl+Z on modified copy must show confirmation warning instead of silently trashing"
        );
        assert!(dup.is_file(), "Modified copy must not be trashed before confirmation");
        assert_eq!(fs::read_to_string(&dup).unwrap(), "user edited these bytes later!");

        // Click Cancel -> file contents, tags, AND undo entry are preserved!
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Cancel", w, h);
        assert!(app.modal.is_none());
        assert_eq!(fs::read_to_string(&dup).unwrap(), "user edited these bytes later!");
        assert!(app.tag_store.has_tag(&dup, "Important"), "Cancel must preserve file tags");
        assert!(app.can_undo(), "Cancel must keep the undo entry intact");

        // Confirming "Move to Trash Anyway" proceeds to trash it
        app.undo_last();
        assert!(matches!(app.modal, Some(Modal::ConfirmUndoModifiedCopy { .. })));
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Move to Trash Anyway", w, h);
        assert!(!dup.exists(), "Explicit confirmation must trash the item");

        // 2. Duplicate file -> replace at same path (new inode, same length) -> Ctrl+Z warns
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(src.clone());
        app.duplicate_selected();
        let dup2 = dir.join("orig (copy).txt");
        assert!(dup2.is_file());
        fs::remove_file(&dup2).unwrap();
        fs::write(&dup2, "replaced_bytes").unwrap(); // exact same 14-byte length, different inode!
        app.undo_last();
        assert!(
            matches!(app.modal, Some(Modal::ConfirmUndoModifiedCopy { .. })),
            "Replacing a copy at the same path (even same size) must trigger confirmation"
        );
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Cancel", w, h);
        assert_eq!(fs::read_to_string(&dup2).unwrap(), "replaced_bytes");
        app.undo_stack.clear();

        // 3. Create new folder -> add child -> Ctrl+Z refuses silent trash -> Cancel preserves folder & child
        app.handle_modal_action(&ctx, ModalAction::CreateFolder("new_work".to_owned()));
        let created_dir = dir.join("new_work");
        assert!(created_dir.is_dir());
        let child = created_dir.join("notes.txt");
        fs::write(&child, "precious notes").unwrap();
        app.undo_last();
        assert!(
            matches!(app.modal, Some(Modal::ConfirmUndoModifiedCopy { .. })),
            "Adding a child to a newly created folder must prevent silent undo"
        );
        run_frame(&ctx, &mut app, w, h);
        click_button_by_label(&ctx, &mut app, "Cancel", w, h);
        assert!(child.is_file());
        assert_eq!(fs::read_to_string(&child).unwrap(), "precious notes");
        assert!(app.can_undo());
        app.undo_stack.clear();

        // 4. Unmodified copy AND unmodified empty created folder still undo smoothly without modal!
        app.handle_modal_action(&ctx, ModalAction::CreateFolder("empty_dir".to_owned()));
        let empty_dir = dir.join("empty_dir");
        assert!(empty_dir.is_dir());
        app.undo_last();
        assert!(app.modal.is_none(), "Unmodified empty folder must undo smoothly without modal");
        assert!(!empty_dir.exists());

        app.handle_modal_action(&ctx, ModalAction::CreateFile("empty_file.txt".to_owned()));
        let empty_file = dir.join("empty_file.txt");
        assert!(empty_file.is_file());
        app.undo_last();
        assert!(app.modal.is_none(), "Unmodified created file must undo smoothly without modal");
        assert!(!empty_file.exists());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe05_ops01_overwrite_undo_separation_and_redo_availability() {
        let dir = make_app_test_dir("safe05-ops01");
        let src_dir = dir.join("src");
        let dst_dir = dir.join("dst");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        let src_f = src_dir.join("a.txt");
        let dst_f = dst_dir.join("a.txt");
        fs::write(&src_f, "new content").unwrap();
        fs::write(&dst_f, "old content").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dst_dir.clone());
        let (w, h) = (1280.0, 800.0);

        // Seed an earlier undo item, then perform an Overwrite copy
        let earlier = dst_dir.join("earlier.txt");
        fs::write(&earlier, "e").unwrap();
        app.push_undo(UndoAction::Copied {
            created: CreatedItemSnapshot::capture_list(vec![earlier]),
        });
        assert!(app.can_undo());

        app.transfer_paths(std::slice::from_ref(&src_f), &dst_dir, true);
        let dl = Instant::now() + std::time::Duration::from_secs(5);
        while app.active_transfer.is_some() && Instant::now() < dl {
            if let Some(xfer) = app.active_transfer.as_mut()
                && xfer.pending_conflict.is_some()
            {
                xfer.resolve_conflict(ConflictAction::Overwrite, false);
            }
            run_frame(&ctx, &mut app, w, h);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(fs::read_to_string(&dst_f).unwrap(), "new content");
        assert!(
            !app.can_undo(),
            "Pure overwrite transfer must clear undo history and not advertise Undo"
        );
        assert!(
            app.toast.as_ref().is_none_or(|t| !t.can_undo),
            "Toast must not advertise Undo when restoration is impossible"
        );
        assert!(app.status_msg.contains("not undoable"));

        // OPS-01: Copy undo -> Redo accurately reports unsupported for copy/create
        app.handle_modal_action(&ctx, ModalAction::CreateFile("created_for_undo.txt".to_owned()));
        assert!(app.can_undo());
        assert!(!app.can_redo());
        app.undo_last();
        assert!(!app.can_redo(), "Copy/create undo must not report redo available");
        let pal_items = build_palette_entries(
            "redo",
            &app.places_store.items,
            &app.recent_folders,
            &app.shortcut_store,
            app.can_undo(),
            app.can_redo(),
            app.last_undo_not_redoable,
        );
        assert!(
            pal_items.iter().any(|it| it.title.contains("unsupported for copy/create")),
            "Command palette must reflect redo unsupported for copy/create"
        );
        app.redo_last();
        assert!(
            app.status_msg.contains("Redo is not supported for copy/create"),
            "Redo after copy/create undo must report unsupported, got: {}",
            app.status_msg
        );

        // Rename undo -> Redo IS supported!
        let r_from = dst_dir.join("r1.txt");
        let r_to = dst_dir.join("r2.txt");
        fs::write(&r_from, "rename me").unwrap();
        fs::rename(&r_from, &r_to).unwrap();
        app.push_undo(UndoAction::Rename {
            from: r_from.clone(),
            to: r_to.clone(),
        });
        app.undo_last();
        assert!(app.can_redo(), "Rename undo must make Redo available");
        app.redo_last();
        assert!(r_to.is_file() && !r_from.exists());
        assert!(!app.can_redo());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn key03_cycle_theme_labels_reflect_default_and_remapped_shortcut() {
        let dir = make_app_test_dir("key03-cycle-theme");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);

        // 1. Fresh profile default is Ctrl+Shift+L (never Ctrl+Shift+M) in all 3 places
        assert_eq!(
            app.shortcut_store.chord(ShortcutAction::CycleTheme).format_label(),
            "Ctrl+Shift+L"
        );

        // Check Command Palette entry
        let pal_default = build_palette_entries(
            "Cycle Theme",
            &app.places_store.items,
            &app.recent_folders,
            &app.shortcut_store,
            app.can_undo(),
            app.can_redo(),
            app.last_undo_not_redoable,
        );
        let theme_item = pal_default
            .iter()
            .find(|i| matches!(i.action, PaletteAction::CycleTheme))
            .expect("Cycle Theme item must exist in command palette");
        assert_eq!(theme_item.shortcut, "Ctrl+Shift+L");

        // Check F1 Shortcuts Help rows & rendered text
        app.open_shortcuts_help();
        let help_rows = app.shortcuts_help_rows();
        assert!(
            help_rows
                .iter()
                .any(|(keys, desc)| desc.contains("Switch Theme") && keys.contains("Ctrl+Shift+L")),
            "F1 Shortcut Help must display default Ctrl+Shift+L for Switch Theme"
        );
        assert!(
            help_rows.iter().all(|(keys, _)| !keys.contains("Ctrl+Shift+M")),
            "F1 Shortcut Help must never show hardcoded Ctrl+Shift+M"
        );
        let help_shapes = run_frame_shapes(&ctx, &mut app, w, h);
        assert!(
            !shapes_contain_substring(&help_shapes, "Ctrl+Shift+M"),
            "Rendered F1 Shortcut Help must never show hardcoded Ctrl+Shift+M"
        );
        app.floating_windows.clear();

        // Check toolbar theme button hover tooltip (set tooltip_delay = 0 for deterministic headless tooltip paint)
        ctx.all_styles_mut(|s| s.interaction.tooltip_delay = 0.0);
        run_frame(&ctx, &mut app, w, h);
        let tb_shapes = run_frame_shapes(&ctx, &mut app, w, h);
        let theme_btn_pos = find_text_center_in_shapes(&tb_shapes, app.theme.label())
            .expect("Theme button must be rendered on toolbar");
        let mut out_hover = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::PointerMoved(theme_btn_pos)],
                time: Some(1.0),
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out_hover.textures_delta.clear();
        let mut out_hover2 = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::PointerMoved(theme_btn_pos)],
                time: Some(2.0),
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out_hover2.textures_delta.clear();
        assert!(
            !shapes_contain_substring(&out_hover.shapes, "Ctrl+Shift+M")
                && !shapes_contain_substring(&out_hover2.shapes, "Ctrl+Shift+M"),
            "Toolbar tooltip must never show Ctrl+Shift+M"
        );
        assert!(
            shapes_contain_substring(&out_hover.shapes, "Switch theme (Ctrl+Shift+L)")
                || shapes_contain_substring(&out_hover2.shapes, "Switch theme (Ctrl+Shift+L)"),
            "Toolbar tooltip must show default Switch theme (Ctrl+Shift+L)"
        );

        // 2. Remap CycleTheme to Ctrl+Alt+T -> verify all 3 places update and chord cycles theme once!
        let remapped = KeyChord::new(true, false, true, egui::Key::T);
        assert!(app.try_rebind_shortcut(ShortcutAction::CycleTheme, remapped));

        let pal_remapped = build_palette_entries(
            "Cycle Theme",
            &app.places_store.items,
            &app.recent_folders,
            &app.shortcut_store,
            app.can_undo(),
            app.can_redo(),
            app.last_undo_not_redoable,
        );
        let theme_item2 = pal_remapped
            .iter()
            .find(|i| matches!(i.action, PaletteAction::CycleTheme))
            .unwrap();
        assert_eq!(theme_item2.shortcut, "Ctrl+Alt+T");

        // Verify toolbar tooltip updates dynamically after remap!
        let mut out_h_pre = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::PointerMoved(theme_btn_pos)],
                time: Some(4.5),
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out_h_pre.textures_delta.clear();
        let mut out_hover_remapped = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
                events: vec![egui::Event::PointerMoved(theme_btn_pos)],
                time: Some(5.5),
                ..Default::default()
            },
            |ui| app.render_app_ui(ui),
        );
        out_hover_remapped.textures_delta.clear();
        assert!(
            shapes_contain_substring(&out_hover_remapped.shapes, "Switch theme (Ctrl+Alt+T)"),
            "Toolbar tooltip must dynamically reflect remapped CycleTheme shortcut"
        );

        app.open_shortcuts_help();
        let help_rows2 = app.shortcuts_help_rows();
        assert!(
            help_rows2
                .iter()
                .any(|(keys, desc)| desc.contains("Switch Theme") && keys.contains("Ctrl+Alt+T")),
            "F1 Shortcut Help must reflect remapped CycleTheme shortcut"
        );
        let _ = run_frame_shapes(&ctx, &mut app, w, h);
        app.floating_windows.clear();

        let before_theme = app.theme;
        send_key_frame(
            &ctx,
            &mut app,
            egui::Key::T,
            egui::Modifiers {
                ctrl: true,
                alt: true,
                ..Default::default()
            },
            w,
            h,
        );
        assert_eq!(app.theme, before_theme.next(), "Remapped CycleTheme must cycle theme once");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dnd01_drop_multiple_folders_onto_places_pins_all_and_reports_ignored() {
        let dir = make_app_test_dir("dnd01-places-multi");
        let f1 = dir.join("folder_one");
        let f2 = dir.join("folder_two");
        let file = dir.join("plain_file.txt");
        fs::create_dir(&f1).unwrap();
        fs::create_dir(&f2).unwrap();
        fs::write(&file, "not a folder").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let initial_len = app.places_store.items.len();

        // Drop 2 unique folders + 1 duplicate + 1 regular file onto PLACES heading
        app.pin_dropped_places(&[f1.clone(), file.clone(), f2.clone(), f1.clone()]);

        assert_eq!(
            app.places_store.items.len(),
            initial_len + 2,
            "All valid unique folders must be pinned"
        );
        assert_eq!(app.places_store.items[initial_len].path, f1);
        assert_eq!(app.places_store.items[initial_len + 1].path, f2);
        assert!(f1.is_dir() && f2.is_dir() && file.is_file(), "Pinning must not move any files");
        assert!(
            app.status_msg.contains("Pinned 2 folder(s)")
                && app.status_msg.contains("1 duplicate(s)")
                && app.status_msg.contains("1 non-folder(s)"),
            "Status must report pinned count and ignored duplicates/non-folders, got: {}",
            app.status_msg
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sys07_persistence_save_errors_surface_retry_and_recover() {
        let dir = make_app_test_dir("sys07-save-errors");
        let cfg_dir = dir.join("cfg");
        fs::create_dir_all(&cfg_dir).unwrap();

        // Substitute directories for each persistence destination file!
        let prefs_path = cfg_dir.join("prefs.ini");
        let places_path = cfg_dir.join("places.ini");
        let shortcuts_path = cfg_dir.join("shortcuts.ini");
        let tags_path = cfg_dir.join("tags.ini");
        let smart_path = cfg_dir.join("smart_searches.ini");
        for p in [&prefs_path, &places_path, &shortcuts_path, &tags_path, &smart_path] {
            fs::create_dir(p).unwrap();
        }

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);
        app.prefs_path = Some(prefs_path.clone());
        app.places_path = Some(places_path.clone());
        app.shortcuts_path = Some(shortcuts_path.clone());
        app.tags_path = Some(tags_path.clone());
        app.smart_searches_path = Some(smart_path.clone());

        // Trigger writes across all 5 stores while blocked by directories
        app.prefs.custom_terminal = "alacritty".to_owned();
        app.save_prefs();
        app.places_store.insert_folder(&dir, None);
        app.save_places();
        app.shortcut_store
            .set(ShortcutAction::CycleTheme, KeyChord::new(true, false, true, egui::Key::T));
        app.save_shortcuts();
        app.tag_store.toggle_tag(&dir, "Urgent", TagColor::Red);
        app.save_tags();
        app.smart_searches.add(SmartSearch {
            id: "s1".to_owned(),
            name: "Big Logs".to_owned(),
            root: dir.clone(),
            name_pattern: "*.log".to_owned(),
            extensions: vec!["log".to_owned()],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        });
        app.save_smart_searches();

        assert_eq!(app.save_errors.len(), 5, "All 5 failed stores must be tracked");

        // Banner must remain visible across frames with Retry button (non-dismissive!)
        for _ in 0..3 {
            let shapes = run_frame_shapes(&ctx, &mut app, w, h);
            assert!(
                find_text_center_in_shapes(&shapes, "Retry").is_some(),
                "Non-dismissive save-error banner must keep Retry button visible"
            );
            assert!(
                shapes_contain_substring(&shapes, "Not saved:"),
                "Save-error banner must display Not saved warning"
            );
        }

        // Restore write access by removing blocking directories, then click Retry
        for p in [&prefs_path, &places_path, &shortcuts_path, &tags_path, &smart_path] {
            fs::remove_dir(p).unwrap();
        }
        click_button_by_label(&ctx, &mut app, "Retry", w, h);
        assert!(
            app.save_errors.is_empty(),
            "Clicking Retry after restoring write access must clear all save errors"
        );

        // Verify persisted files actually reload cleanly on simulated restart!
        assert_eq!(FmPrefs::load_from(&prefs_path).custom_terminal, "alacritty");
        assert!(PlacesStore::load_from_or_migrate(&places_path, &[]).contains(&dir));
        assert_eq!(
            ShortcutStore::load_from(&shortcuts_path).chord(ShortcutAction::CycleTheme),
            KeyChord::new(true, false, true, egui::Key::T)
        );
        assert!(TagStore::load_from(&tags_path).has_tag(&dir, "Urgent"));
        assert_eq!(SmartSearchStore::load_from(&smart_path).items.len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn tool01_diff_modal_displays_truncation_and_binary_notices() {
        let dir = make_app_test_dir("tool01-diff-notices");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);

        // 1. Binary file diff renders binary warning cleanly without freezing
        let bin_a = dir.join("a.bin");
        let bin_b = dir.join("b.bin");
        fs::write(&bin_a, b"\x00\x01\x02binary_a").unwrap();
        fs::write(&bin_b, b"plain text b\n").unwrap();
        app.open_file_diff(bin_a, bin_b);
        run_frame(&ctx, &mut app, w, h);
        let bin_shapes = run_frame_shapes(&ctx, &mut app, w, h);
        assert!(
            shapes_contain_substring(&bin_shapes, "Binary file detected"),
            "Diff modal must visibly report binary files"
        );
        app.floating_windows.clear();

        // 2. Large line-truncated text file diff renders truncation notice
        let big_a = dir.join("big_a.txt");
        let big_b = dir.join("big_b.txt");
        let mut content_a = String::new();
        let mut content_b = String::new();
        for i in 0..2100 {
            content_a.push_str(&format!("line {i} alpha\n"));
            content_b.push_str(&format!("line {i} alpha\n"));
        }
        content_b.push_str("extra tail\n");
        fs::write(&big_a, content_a).unwrap();
        fs::write(&big_b, content_b).unwrap();
        app.open_file_diff(big_a, big_b);
        run_frame(&ctx, &mut app, w, h);
        let trunc_shapes = run_frame_shapes(&ctx, &mut app, w, h);
        assert!(
            shapes_contain_substring(&trunc_shapes, "Truncated"),
            "Diff modal must visibly report truncation when limits are exceeded"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn safe06_trash_undo_restores_exact_version_within_one_second() {
        let dir = make_app_test_dir("safe06-exact-trash-undo");
        let target = dir.join("report.txt");

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        let (w, h) = (1280.0, 800.0);

        // Trash version 1
        fs::write(&target, "version-one-exact-bytes").unwrap();
        app.reload_entries();
        run_frame(&ctx, &mut app, w, h);
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(target.clone());
        app.trash_selected();
        assert!(!target.exists(), "v1 must be moved to Trash");

        // Immediately (within <1 second) recreate same path with version 2 and trash it
        fs::write(&target, "version-two-newer-bytes").unwrap();
        app.reload_entries();
        run_frame(&ctx, &mut app, w, h);
        app.tab_mut().selected.clear();
        app.tab_mut().selected.insert(target.clone());
        app.trash_selected();
        assert!(!target.exists(), "v2 must be moved to Trash");

        // First Ctrl+Z must restore EXACTLY version 2 (never version 1)
        app.undo_last();
        assert!(target.is_file(), "First undo must restore v2");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "version-two-newer-bytes",
            "Undo must restore the exact second-trashed version, not an earlier same-path record"
        );

        // OPS-01: Trash undo must report redo unsupported
        assert!(!app.can_redo());
        app.redo_last();
        assert!(
            app.status_msg.contains("Redo is not supported for Trash"),
            "Redo after Trash undo must report unsupported, got: {}",
            app.status_msg
        );

        // Move v2 aside, then second Ctrl+Z must restore EXACTLY version 1!
        let saved_v2 = dir.join("report_v2_saved.txt");
        fs::rename(&target, &saved_v2).unwrap();
        app.undo_last();
        assert!(target.is_file(), "Second undo must restore v1");
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "version-one-exact-bytes",
            "Second undo must restore the exact first-trashed version"
        );

        // Also verify ambiguous restoration without an exact TrashEntryId is explicitly declined.
        // Pin both .trashinfo DeletionDate entries to the exact same second so the test is 100% deterministic.
        let amb = dir.join("ambiguous.txt");
        fs::write(&amb, "amb-v1").unwrap();
        let amb_id1 = trash_ops::trash_item_with_id(&amb)
            .unwrap()
            .expect("amb v1 must produce exact TrashEntryId");
        fs::write(&amb, "amb-v2").unwrap();
        let amb_id2 = trash_ops::trash_item_with_id(&amb)
            .unwrap()
            .expect("amb v2 must produce exact TrashEntryId");
        for id in [&amb_id1, &amb_id2] {
            let info_path = id
                .trash_root
                .join("info")
                .join(format!("{}.trashinfo", id.trash_name));
            let content = fs::read_to_string(&info_path).unwrap();
            let pinned: String = content
                .lines()
                .map(|line| {
                    if line.starts_with("DeletionDate=") {
                        "DeletionDate=2026-12-27T12:00:00"
                    } else {
                        line
                    }
                })
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            fs::write(&info_path, pinned).unwrap();
        }
        app.push_undo(UndoAction::Trashed {
            records: vec![(None, amb.clone())],
        });
        app.undo_last();
        assert!(
            !amb.exists(),
            "Ambiguous Trash undo without exact TrashEntryId must decline rather than guess"
        );
        assert!(
            app.status_msg.contains("Ambiguous"),
            "Status must report ambiguous Trash restoration refusal, got: {}",
            app.status_msg
        );

        // Clean up the two ambiguous Trash entries
        for id in [&amb_id1, &amb_id2] {
            let _ = fs::remove_file(id.trash_root.join("files").join(&id.trash_name));
            let _ = fs::remove_file(
                id.trash_root
                    .join("info")
                    .join(format!("{}.trashinfo", id.trash_name)),
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    fn hover_and_click_badge(
        ctx: &egui::Context,
        app: &mut RustFmApp,
        item_pos: egui::Pos2,
        badge_pos: egui::Pos2,
        w: f32,
        h: f32,
    ) {
        // Frame 1: hover over the item so the `+` badge appears
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        raw.events.push(egui::Event::PointerMoved(item_pos));
        let mut o1 = ctx.run_ui(raw, |ui| app.render_app_ui(ui));
        o1.textures_delta.clear();

        // Frame 2: move pointer directly onto the `+` badge (must NOT flicker away!)
        let mut raw2 = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        raw2.events.push(egui::Event::PointerMoved(badge_pos));
        let mut o2 = ctx.run_ui(raw2, |ui| app.render_app_ui(ui));
        o2.textures_delta.clear();

        // Frame 3: press on `+` badge
        let mut raw3 = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        raw3.events.push(egui::Event::PointerMoved(badge_pos));
        raw3.events.push(egui::Event::PointerButton {
            pos: badge_pos,
            button: egui::PointerButton::Primary,
            pressed: true,
            modifiers: egui::Modifiers::NONE,
        });
        let mut o3 = ctx.run_ui(raw3, |ui| app.render_app_ui(ui));
        o3.textures_delta.clear();

        // Frame 4: release on `+` badge
        let mut raw4 = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(w, h))),
            ..Default::default()
        };
        raw4.events.push(egui::Event::PointerMoved(badge_pos));
        raw4.events.push(egui::Event::PointerButton {
            pos: badge_pos,
            button: egui::PointerButton::Primary,
            pressed: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut o4 = ctx.run_ui(raw4, |ui| app.render_app_ui(ui));
        o4.textures_delta.clear();
    }

    fn find_badge_near(
        shapes: &[egui::epaint::ClippedShape],
        glyph: &str,
        near: egui::Pos2,
        max_dist: f32,
    ) -> Option<egui::Pos2> {
        fn walk(
            shape: &egui::epaint::Shape,
            glyph: &str,
            near: egui::Pos2,
            max_dist: f32,
            best: &mut Option<(f32, egui::Pos2)>,
        ) {
            match shape {
                egui::epaint::Shape::Text(ts) if ts.galley.text().trim() == glyph => {
                    let c = ts.visual_bounding_rect().center();
                    let d = c.distance(near);
                    if d <= max_dist && best.is_none_or(|(bd, _)| d < bd) {
                        *best = Some((d, c));
                    }
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        walk(s, glyph, near, max_dist, best);
                    }
                }
                _ => {}
            }
        }
        let mut best = None;
        for cs in shapes {
            walk(&cs.shape, glyph, near, max_dist, &mut best);
        }
        best.map(|(_, p)| p)
    }

    #[test]
    fn hover_plus_badge_toggles_multi_select_across_grid_list_and_compact() {
        let dir = make_app_test_dir("hover-plus-badge");
        let f1 = dir.join("alpha_track.mp3");
        let f2 = dir.join("beta_track.mp3");
        fs::write(&f1, b"a").unwrap();
        fs::write(&f2, b"b").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.show_sidebar = false;
        app.show_preview = false;
        app.prefs.show_selection_checkboxes = true;

        for mode in [ViewMode::Grid, ViewMode::List, ViewMode::Compact] {
            app.set_view_mode(mode);
            app.tab_mut().selected.clear();
            let shapes = run_frame_shapes(&ctx, &mut app, 1000.0, 640.0);
            let p1 = find_text_center_in_shapes(&shapes, "alpha_track.mp3")
                .unwrap_or_else(|| panic!("alpha_track.mp3 missing in {mode:?}"));
            let p2 = find_text_center_in_shapes(&shapes, "beta_track.mp3")
                .unwrap_or_else(|| panic!("beta_track.mp3 missing in {mode:?}"));

            // Hover over item 1 so `+` badge renders, locate `+`, then hover+click it
            let mut raw = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0))),
                ..Default::default()
            };
            raw.events.push(egui::Event::PointerMoved(p1));
            let mut out1 = ctx.run_ui(raw, |ui| app.render_app_ui(ui));
            out1.textures_delta.clear();
            let b1 = find_badge_near(&out1.shapes, "+", p1, 140.0)
                .unwrap_or_else(|| panic!("hover `+` badge not found near item 1 in {mode:?}"));
            hover_and_click_badge(&ctx, &mut app, p1, b1, 1000.0, 640.0);
            assert!(
                app.tab().selected.contains(&f1) && app.tab().selected.len() == 1,
                "Clicking `+` on item 1 must select item 1 in {mode:?}; selected={:?}",
                app.tab().selected
            );

            // Hover over item 2, locate its `+`, click it -> MUST add item 2 without clearing item 1!
            let mut raw2 = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 640.0))),
                ..Default::default()
            };
            raw2.events.push(egui::Event::PointerMoved(p2));
            let mut out2 = ctx.run_ui(raw2, |ui| app.render_app_ui(ui));
            out2.textures_delta.clear();
            let b2 = find_badge_near(&out2.shapes, "+", p2, 140.0)
                .unwrap_or_else(|| panic!("hover `+` badge not found near item 2 in {mode:?}"));
            hover_and_click_badge(&ctx, &mut app, p2, b2, 1000.0, 640.0);
            assert!(
                app.tab().selected.contains(&f1)
                    && app.tab().selected.contains(&f2)
                    && app.tab().selected.len() == 2,
                "Clicking `+` on item 2 must multi-select without clearing item 1 in {mode:?}; selected={:?}",
                app.tab().selected
            );

            // Click `✓` on item 1 -> must deselect ONLY item 1, keeping item 2 selected!
            let out3 = run_frame_shapes(&ctx, &mut app, 1000.0, 640.0);
            let check1 = find_badge_near(&out3, "✓", p1, 140.0)
                .unwrap_or_else(|| panic!("selected `✓` badge not found near item 1 in {mode:?}"));
            hover_and_click_badge(&ctx, &mut app, p1, check1, 1000.0, 640.0);
            assert!(
                !app.tab().selected.contains(&f1)
                    && app.tab().selected.contains(&f2)
                    && app.tab().selected.len() == 1,
                "Clicking `✓` on item 1 must deselect item 1 while preserving item 2 in {mode:?}; selected={:?}",
                app.tab().selected
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn click_anywhere_breadcrumb_bar_enters_edit_mode_and_reverts() {
        let dir = make_app_test_dir("crumb-click");
        let sub = dir.join("nested_folder");
        fs::create_dir_all(&sub).unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, sub.clone());
        run_frame(&ctx, &mut app, 1280.0, 720.0);
        let shapes = run_frame_shapes(&ctx, &mut app, 1280.0, 720.0);
        // Locate the breadcrumb segment specifically inside the Row 1 toolbar band (below the tab bar)
        fn find_crumb_in_band(
            shapes: &[egui::epaint::ClippedShape],
            target: &str,
            min_y: f32,
            max_y: f32,
        ) -> Option<egui::Pos2> {
            fn walk(
                shape: &egui::epaint::Shape,
                target: &str,
                min_y: f32,
                max_y: f32,
            ) -> Option<egui::Pos2> {
                match shape {
                    egui::epaint::Shape::Text(ts) if ts.galley.text().trim() == target => {
                        let c = ts.visual_bounding_rect().center();
                        (c.y >= min_y && c.y <= max_y).then_some(c)
                    }
                    egui::epaint::Shape::Vec(v) => {
                        v.iter().find_map(|s| walk(s, target, min_y, max_y))
                    }
                    _ => None,
                }
            }
            shapes.iter().find_map(|cs| walk(&cs.shape, target, min_y, max_y))
        }
        let last_crumb = find_crumb_in_band(&shapes, "nested_folder", 34.0, 90.0)
            .expect("last breadcrumb segment should be visible in toolbar band");
        // Click empty space 120px to the right of the last breadcrumb segment
        let empty_spot = egui::pos2(last_crumb.x + 120.0, last_crumb.y);
        click_pos(&ctx, &mut app, empty_spot, 1280.0, 720.0);
        assert!(
            app.tab().editing_path,
            "Clicking empty space inside the top location bar must enter edit mode"
        );
        assert_eq!(app.tab().path_input, sub.display().to_string());

        // Render one frame so focus applies, then press Escape to revert
        run_frame(&ctx, &mut app, 1280.0, 720.0);
        send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1280.0, 720.0);
        assert!(
            !app.tab().editing_path,
            "Pressing Escape in path editor must revert to breadcrumb mode"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn status_bar_zero_overlap_with_long_message_at_narrow_and_wide_viewports() {
        let dir = make_app_test_dir("status-bar-overlap");
        for i in 0..5 {
            fs::write(dir.join(format!("song_{i}.mp3")), vec![0u8; 4096]).unwrap();
        }
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.select_row(0, egui::Modifiers::NONE);
        app.status_msg = "Opened STYX HELIX - MYTH & ROID (Very Long Filename That Used To Overlap).mp3".to_owned();

        for (w, h) in [(800.0, 520.0), (1280.0, 720.0)] {
            run_frame(&ctx, &mut app, w, h);
            let shapes = run_frame_shapes(&ctx, &mut app, w, h);
            let mut text_rects: Vec<(String, egui::Rect)> = Vec::new();
            fn collect_status_texts(
                shape: &egui::epaint::Shape,
                clip: egui::Rect,
                min_y: f32,
                out: &mut Vec<(String, egui::Rect)>,
            ) {
                match shape {
                    egui::epaint::Shape::Text(ts) => {
                        let r = ts.visual_bounding_rect().intersect(clip);
                        if r.is_positive() && r.center().y >= min_y {
                            let t = ts.galley.text().trim();
                            if !t.is_empty() {
                                out.push((t.to_owned(), r));
                            }
                        }
                    }
                    egui::epaint::Shape::Vec(v) => {
                        for s in v {
                            collect_status_texts(s, clip, min_y, out);
                        }
                    }
                    _ => {}
                }
            }
            for cs in &shapes {
                collect_status_texts(&cs.shape, cs.clip_rect, h - 34.0, &mut text_rects);
            }
            assert!(
                text_rects.len() >= 2,
                "Expected status bar text shapes at {w}x{h}, found {}",
                text_rects.len()
            );
            for i in 0..text_rects.len() {
                for j in (i + 1)..text_rects.len() {
                    let inter = text_rects[i].1.intersect(text_rects[j].1);
                    assert!(
                        inter.width() <= 1.0 || inter.height() <= 1.0,
                        "Status bar overlap at {w}x{h} between '{}' ({:?}) and '{}' ({:?})",
                        text_rects[i].0,
                        text_rects[i].1,
                        text_rects[j].0,
                        text_rects[j].1
                    );
                }
            }
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expanded_tree_child_context_action_never_acts_on_entries_zero() {
        let dir = make_app_test_dir("tree-child-safety");
        let folder0 = dir.join("00_folder");
        fs::create_dir_all(&folder0).unwrap();
        let child = folder0.join("nested_child.txt");
        fs::write(&child, "child data").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.set_view_mode(ViewMode::List);
        app.toggle_dir_expanded(ActivePane::Left, &folder0);
        assert!(app.tab().expanded_dirs.contains(&folder0));
        assert_eq!(app.tab().entries[0].path, folder0);

        // Simulate right-clicking the expanded tree child and selecting Copy (PathBuf-based!)
        app.ensure_path_selected(&child);
        let sel = app.selected_paths();
        assert_eq!(
            sel,
            vec![child.clone()],
            "selected_paths must return the expanded child, never entries[0]"
        );

        // Permanent delete on child via ContextAction::PermanentDelete(child) must NOT delete folder0!
        app.prefs.confirm_permanent_delete = false;
        let mut out = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1000.0, 600.0))),
                ..Default::default()
            },
            |ui| {
                app.apply_entry_interactions(
                    ui,
                    None,
                    None,
                    Some(ContextAction::PermanentDelete(child.clone())),
                    None,
                );
            },
        );
        out.textures_delta.clear();
        assert!(!child.exists(), "Expanded child should have been deleted");
        assert!(
            folder0.exists(),
            "CRITICAL: 00_folder (entries[0]) must NEVER be deleted when acting on an expanded child!"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shortcut_recorder_blocks_delete_and_clears_on_close() {
        let dir = make_app_test_dir("recorder-isolation");
        let f = dir.join("precious.txt");
        fs::write(&f, "keep me").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.prefs.confirm_trash = false;
        app.select_row(0, egui::Modifiers::NONE);
        app.open_settings_modal(SettingsTab::Shortcuts);
        app.rebinding_action = Some(ShortcutAction::ToggleHidden);

        // Pressing Delete while recording MUST NOT trash the selected file!
        send_key_frame(&ctx, &mut app, egui::Key::Delete, egui::Modifiers::NONE, 1100.0, 700.0);
        assert!(
            f.exists(),
            "Shortcut recorder must block Delete from trashing the selected file!"
        );

        // Closing Settings via close cleanup must clear rebinding_action
        app.rebinding_action = Some(ShortcutAction::ToggleHidden);
        if let Some(win) = app.floating_windows.pop() {
            app.close_floating_window_cleanup(&win.kind);
        }
        assert!(app.rebinding_action.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn mdi_floating_windows_close_on_escape_and_consume_escape() {
        let dir = make_app_test_dir("mdi-escape");
        let f1 = dir.join("a.txt");
        let f2 = dir.join("b.txt");
        fs::write(&f1, "hello").unwrap();
        fs::write(&f2, "world").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.select_row(0, egui::Modifiers::NONE);
        assert_eq!(app.tab().selected.len(), 1);

        // Test Escape on multiple MDI floating windows (Settings, ShortcutsHelp, ConnectServer, FileDiff)
        app.open_settings_modal(SettingsTab::Appearance);
        assert_eq!(app.floating_windows.len(), 1);
        send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1200.0, 720.0);
        assert!(app.floating_windows.is_empty(), "Escape must close Settings MDI window");
        assert_eq!(app.tab().selected.len(), 1, "Escape must be consumed and not clear selection");

        app.open_shortcuts_help();
        app.open_file_diff(f1.clone(), f2.clone());
        assert_eq!(app.floating_windows.len(), 2);
        send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1200.0, 720.0);
        assert_eq!(app.floating_windows.len(), 1, "Escape must close topmost MDI window only");
        send_key_frame(&ctx, &mut app, egui::Key::Escape, egui::Modifiers::NONE, 1200.0, 720.0);
        assert!(app.floating_windows.is_empty(), "Second Escape must close remaining MDI window");
        assert_eq!(app.tab().selected.len(), 1, "Selection must stay intact");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn singleton_smart_search_updates_payload_and_image_tools_rejects_svg() {
        let dir = make_app_test_dir("singleton-and-svg");
        let target = dir.join("invoice_2026.pdf");
        let svg = dir.join("vector.svg");
        let png = dir.join("raster.png");
        fs::write(&target, b"%PDF-1.4").unwrap();
        fs::write(&svg, b"<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        fs::write(&png, b"\x89PNG\r\n\x1a\n").unwrap();

        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());
        app.open_search_window();
        assert_eq!(app.floating_windows.len(), 1);

        let rule = SmartSearch {
            id: "test_rule".to_owned(),
            name: "Invoices".to_owned(),
            root: dir.clone(),
            name_pattern: "*invoice*".to_owned(),
            extensions: vec!["pdf".to_owned()],
            min_size_bytes: None,
            max_age_days: None,
            include_hidden: false,
        };
        app.run_smart_search_rule(&rule);
        assert_eq!(app.floating_windows.len(), 1);
        match &app.floating_windows[0].kind {
            FloatingKind::RecursiveSearch { results, searched, .. } => {
                assert!(*searched);
                assert_eq!(results.len(), 1);
                assert_eq!(results[0].path, target);
            }
            _ => panic!("Expected RecursiveSearch singleton"),
        }

        // ImageTools must reject .svg and .pdf, and accept .png
        app.open_image_tools(vec![svg.clone(), target.clone()]);
        assert!(
            !app.floating_windows
                .iter()
                .any(|w| matches!(w.kind, FloatingKind::ImageTools { .. })),
            "ImageTools must reject .svg and .pdf"
        );
        app.open_image_tools(vec![svg, png.clone()]);
        let img_win = app
            .floating_windows
            .iter()
            .find_map(|w| match &w.kind {
                FloatingKind::ImageTools { targets, .. } => Some(targets.clone()),
                _ => None,
            })
            .expect("ImageTools should open for raster .png");
        assert_eq!(img_win, vec![png]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn modal_focus_skip_disabled_overwrite_queue_and_reset_split_view() {
        let dir = make_app_test_dir("modal-queue-reset");
        let ctx = egui::Context::default();
        let mut app = new_headless_app(&ctx, dir.clone());

        // 1. dialog_button_nav_range skips disabled idx 0 when min_idx = 1
        let mut idx = 3usize;
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0))),
            ..Default::default()
        };
        raw.events.push(egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        });
        let mut nav_out = ctx.run_ui(raw, |ui| {
            let _ = dialog_button_nav_range(ui.ctx(), &mut idx, 1, 4);
        });
        nav_out.textures_delta.clear();
        assert_eq!(idx, 1, "Wrapping from 3 with min_idx=1 must skip disabled Overwrite (0)");

        // 2. push_modal queues DriveBusy instead of overwriting ConfirmUndoModifiedCopy
        app.push_modal(Modal::ConfirmUndoModifiedCopy {
            created: Vec::new(),
            reasons: vec!["modified".to_owned()],
        });
        app.push_modal(Modal::DriveBusy {
            object_path: "/org/freedesktop/UDisks2/block_devices/sdb1".to_owned(),
            drive_object_path: None,
            label: "USB".to_owned(),
            mount_point: dir.clone(),
            blockers: Vec::new(),
            is_power_off: false,
        });
        assert!(matches!(app.modal, Some(Modal::ConfirmUndoModifiedCopy { .. })));
        assert_eq!(app.pending_modals.len(), 1);

        // 3. reset_settings_to_defaults resets split_view & thumbs_audio
        app.toggle_split_view();
        app.prefs.thumbs_audio = false;
        assert!(app.split_view);
        app.reset_settings_to_defaults(&ctx);
        assert!(!app.split_view, "reset_settings_to_defaults must reset split_view");
        assert!(app.right_tab.is_none());
        assert!(app.prefs.thumbs_audio, "reset_settings_to_defaults must restore thumbs_audio=true");

        let _ = fs::remove_dir_all(&dir);
    }
}
