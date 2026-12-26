use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use eframe::egui;
use std::time::SystemTime;

use crate::drives::{DriveEntry, DriveEvent, DriveWorker};
use crate::fs_ops::{
    self, FileEntry, FmPrefs, FolderStats, SortColumn, SortOrder, format_modified,
    format_permissions, format_size,
};
use crate::portals::PortalWorker;
use crate::preview::{PreviewData, PreviewWorker};
use crate::theme::{self, ThemeId};
use crate::thumbs::{ThumbResult, ThumbnailWorker, is_thumbnailable_image};
use crate::watcher::FolderWatcher;

const MAX_CACHED_THUMBS: usize = 400;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClipboardMode {
    Copy,
    Cut,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
}

struct Clipboard {
    mode: ClipboardMode,
    paths: Vec<PathBuf>,
}

#[derive(Clone)]
struct DragPayload {
    paths: Vec<PathBuf>,
}

/// A cached thumbnail paired with the source file's modification time so
/// externally edited images are re-requested when they change on disk.
struct CachedThumb {
    modified: Option<SystemTime>,
    state: ThumbState,
}

enum ThumbState {
    Loading,
    Ready(egui::TextureHandle),
    Failed,
}

#[derive(Clone)]
enum UndoAction {
    Rename { from: PathBuf, to: PathBuf },
    Moved { pairs: Vec<(PathBuf, PathBuf)> },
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
    ConfirmPermanentDelete {
        targets: Vec<PathBuf>,
    },
    Properties {
        entry: FileEntry,
        stats: Option<FolderStats>,
        symlink_target: Option<PathBuf>,
    },
    RecursiveSearch {
        query: String,
        results: Vec<FileEntry>,
        searched: bool,
        focus_next: bool,
    },
    ShortcutsHelp,
}

struct TabState {
    id: u64,
    current_dir: PathBuf,
    path_input: String,
    editing_path: bool,
    focus_path_next: bool,

    history_back: Vec<PathBuf>,
    history_forward: Vec<PathBuf>,

    entries: Vec<FileEntry>,
    selected: HashSet<PathBuf>,
    last_selected_idx: Option<usize>,

    filter: String,
}

impl TabState {
    fn new(id: u64, dir: PathBuf) -> Self {
        Self {
            id,
            path_input: dir.display().to_string(),
            current_dir: dir,
            editing_path: false,
            focus_path_next: false,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            entries: Vec::new(),
            selected: HashSet::new(),
            last_selected_idx: None,
            filter: String::new(),
        }
    }

    fn title(&self) -> String {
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
    tabs: Vec<TabState>,
    active_tab: usize,
    next_tab_id: u64,
    closed_tabs: Vec<PathBuf>,

    theme: ThemeId,
    view_mode: ViewMode,
    thumb_size: f32,
    show_hidden: bool,
    show_preview: bool,
    show_sidebar: bool,
    sort_col: SortColumn,
    sort_order: SortOrder,
    focus_filter_next: bool,

    clipboard: Option<Clipboard>,
    undo_stack: Vec<UndoAction>,
    modal: Option<Modal>,
    status_msg: String,

    places: Vec<(String, PathBuf)>,
    bookmarks: Vec<PathBuf>,
    drives: Vec<DriveEntry>,
    drive_worker: DriveWorker,

    watcher: FolderWatcher,
    portal_worker: PortalWorker,

    preview_worker: PreviewWorker,
    preview_gen: u64,
    preview_path: Option<PathBuf>,
    preview_modified: Option<SystemTime>,
    preview_data: PreviewData,
    preview_texture: Option<egui::TextureHandle>,

    thumb_worker: ThumbnailWorker,
    thumbs: HashMap<PathBuf, CachedThumb>,
    last_grid_cols: usize,
    scroll_to_selection: bool,
    prev_title: Option<String>,
    prefs_path: Option<PathBuf>,
}

impl RustFmApp {
    pub fn new(cc: &eframe::CreationContext<'_>, start_dir: PathBuf) -> Self {
        let prefs_path = FmPrefs::default_path();
        let prefs = prefs_path
            .as_deref()
            .map(FmPrefs::load_from)
            .unwrap_or_default();
        let theme_id = ThemeId::from_key(&prefs.theme);
        theme::apply_theme(&cc.egui_ctx, theme_id);

        let places = build_places();
        let ctx = cc.egui_ctx.clone();
        let preview_worker = PreviewWorker::spawn(ctx.clone());
        let thumb_worker = ThumbnailWorker::spawn(ctx.clone());
        let drive_worker = DriveWorker::spawn(ctx.clone());
        let portal_worker = PortalWorker::spawn(ctx.clone());
        let watcher = FolderWatcher::new(ctx);

        let initial_tab = TabState::new(1, start_dir);

        let mut app = Self {
            tabs: vec![initial_tab],
            active_tab: 0,
            next_tab_id: 2,
            closed_tabs: Vec::new(),
            theme: theme_id,
            view_mode: if prefs.grid_mode {
                ViewMode::Grid
            } else {
                ViewMode::List
            },
            thumb_size: prefs.thumb_size.clamp(72.0, 220.0),
            show_hidden: prefs.show_hidden,
            show_preview: prefs.show_preview,
            show_sidebar: prefs.show_sidebar,
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            focus_filter_next: false,
            clipboard: None,
            undo_stack: Vec::new(),
            modal: None,
            status_msg: String::new(),
            places,
            bookmarks: prefs.bookmarks,
            drives: Vec::new(),
            drive_worker,
            watcher,
            portal_worker,
            preview_worker,
            preview_gen: 0,
            preview_path: None,
            preview_modified: None,
            preview_data: PreviewData::Empty,
            preview_texture: None,
            thumb_worker,
            thumbs: HashMap::new(),
            last_grid_cols: 1,
            scroll_to_selection: false,
            prev_title: None,
            prefs_path,
        };

        app.reload_entries();
        app.sync_watcher();
        app
    }

    fn save_prefs(&self) {
        if let Some(path) = &self.prefs_path {
            let prefs = FmPrefs {
                theme: self.theme.key().to_owned(),
                show_hidden: self.show_hidden,
                show_preview: self.show_preview,
                show_sidebar: self.show_sidebar,
                grid_mode: self.view_mode == ViewMode::Grid,
                thumb_size: self.thumb_size,
                bookmarks: self.bookmarks.clone(),
            };
            let _ = prefs.save_to(path);
        }
    }

    fn set_theme(&mut self, ctx: &egui::Context, next: ThemeId) {
        self.theme = next;
        theme::apply_theme(ctx, next);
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
        self.modal = Some(Modal::Properties {
            entry,
            stats,
            symlink_target,
        });
    }

    fn open_terminal_here(&mut self) {
        let dir = self.tab().current_dir.clone();
        match fs_ops::open_terminal_in(&dir) {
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
            UndoAction::Moved { pairs } => {
                let mut restored = 0usize;
                let mut last_err = None;
                for (orig, moved_to) in pairs.into_iter().rev() {
                    match fs_ops::move_item(&moved_to, &orig) {
                        Ok(()) => restored += 1,
                        Err(e) => last_err = Some(e.to_string()),
                    }
                }
                self.reload_entries();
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
        &self.tabs[self.active_tab]
    }

    fn tab_mut(&mut self) -> &mut TabState {
        &mut self.tabs[self.active_tab]
    }

    fn sync_watcher(&mut self) {
        let dir = self.tab().current_dir.clone();
        self.watcher.watch_dir(&dir);
    }

    fn open_new_tab(&mut self, dir: PathBuf) {
        let id = self.next_tab_id;
        self.next_tab_id += 1;
        let tab = TabState::new(id, dir);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.clear_preview();
        self.reload_entries();
        self.sync_watcher();
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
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
    }

    fn switch_tab(&mut self, idx: usize) {
        if idx >= self.tabs.len() || idx == self.active_tab {
            return;
        }
        self.active_tab = idx;
        self.reload_entries();
        self.sync_watcher();
        self.sync_preview_to_selection();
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

    fn navigate_to(&mut self, target: PathBuf, push_history: bool) {
        let canonical = fs::canonicalize(&target).unwrap_or(target);
        if !canonical.is_dir() {
            self.status_msg = format!("Not a directory: {}", canonical.display());
            return;
        }
        {
            let tab = self.tab_mut();
            if push_history && canonical != tab.current_dir {
                tab.history_back.push(tab.current_dir.clone());
                tab.history_forward.clear();
            }
            tab.current_dir = canonical;
            tab.path_input = tab.current_dir.display().to_string();
            tab.editing_path = false;
            tab.selected.clear();
            tab.last_selected_idx = None;
        }
        self.clear_preview();
        self.reload_entries();
        self.sync_watcher();
    }

    fn go_back(&mut self) {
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
        if let Some(parent) = self.tab().current_dir.parent().map(PathBuf::from) {
            self.navigate_to(parent, true);
        }
    }

    fn reload_entries(&mut self) {
        let dir = self.tab().current_dir.clone();
        let filter = self.tab().filter.clone();
        match fs_ops::read_directory(&dir, self.show_hidden, &filter, self.sort_col, self.sort_order) {
            Ok(entries) => {
                let valid_paths: HashSet<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
                let tab = self.tab_mut();
                tab.entries = entries;
                tab.selected.retain(|p| valid_paths.contains(p));
                if let Some(idx) = tab.last_selected_idx
                    && idx >= tab.entries.len()
                {
                    tab.last_selected_idx = None;
                }
            }
            Err(err) => {
                self.tab_mut().entries.clear();
                self.status_msg = err;
            }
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
        if !self.show_preview {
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
        self.preview_worker.request(self.preview_gen, path);
    }

    fn poll_background_workers(&mut self, ctx: &egui::Context) {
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
                        ThumbState::Ready(_) => 1,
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
                            ThumbState::Ready(_) => 1,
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
                            state: ThumbState::Ready(tex),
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
                    self.status_msg = format!("Mounted {label} at {}", mount_point.display());
                    mounted_target = Some(mount_point);
                }
                DriveEvent::Unmounted { label } => {
                    self.status_msg = format!("Unmounted {label}");
                }
                DriveEvent::Error(err) => {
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
        let mut ok_count = 0usize;
        let mut last_err: Option<String> = None;
        let mut moved_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();

        for src in paths {
            if src == target_dir {
                continue;
            }
            if !is_copy && src.parent() == Some(target_dir) {
                continue;
            }
            let Some(file_name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let dst = fs_ops::unique_destination(target_dir, &file_name);
            let res = if is_copy {
                fs_ops::copy_recursive(src, &dst)
            } else {
                fs_ops::move_item(src, &dst)
            };
            match res {
                Ok(()) => {
                    if !is_copy {
                        moved_pairs.push((src.clone(), dst));
                    }
                    ok_count += 1;
                }
                Err(e) => last_err = Some(format!("{file_name}: {e}")),
            }
        }
        if !moved_pairs.is_empty() {
            self.undo_stack.push(UndoAction::Moved { pairs: moved_pairs });
            if self.undo_stack.len() > 25 {
                self.undo_stack.remove(0);
            }
        }

        if ok_count > 0 || last_err.is_some() {
            self.reload_entries();
            let verb = if is_copy { "Copied" } else { "Moved" };
            let target_name = target_dir
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| target_dir.display().to_string());
            self.status_msg = match last_err {
                Some(err) => format!("{verb} {ok_count} item(s) to {target_name}; error: {err}"),
                None => format!("{verb} {ok_count} item(s) to {target_name}"),
            };
        }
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
        if !entry.is_dir {
            self.portal_worker.open_file(entry.path.clone(), true);
            self.status_msg = format!("Opening app chooser for {}...", entry.name);
        }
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
        let Some(clip) = self.clipboard.as_ref() else {
            return;
        };
        let mode = clip.mode;
        let paths = clip.paths.clone();
        let target_dir = self.tab().current_dir.clone();
        let mut ok_count = 0usize;
        let mut last_err: Option<String> = None;

        for src in &paths {
            let Some(file_name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
                continue;
            };
            let dst = if mode == ClipboardMode::Cut && src.parent() == Some(target_dir.as_path()) {
                continue;
            } else {
                fs_ops::unique_destination(&target_dir, &file_name)
            };

            let res = match mode {
                ClipboardMode::Copy => fs_ops::copy_recursive(src, &dst),
                ClipboardMode::Cut => fs_ops::move_item(src, &dst),
            };
            match res {
                Ok(()) => ok_count += 1,
                Err(e) => last_err = Some(format!("{file_name}: {e}")),
            }
        }

        if mode == ClipboardMode::Cut && last_err.is_none() {
            self.clipboard = None;
        }

        self.reload_entries();
        if let Some(err) = last_err {
            self.status_msg = format!("Pasted {ok_count} item(s); error: {err}");
        } else {
            self.status_msg = format!("Pasted {ok_count} item(s)");
        }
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
        self.reload_entries();
        self.status_msg = match last_err {
            Some(err) => format!("Moved {trashed} to Trash; error: {err}"),
            None => format!("Moved {trashed} item(s) to Trash"),
        };
    }

    fn start_rename_selected(&mut self) {
        if let Some(entry) = self.primary_selected_entry().cloned() {
            self.modal = Some(Modal::Rename {
                target: entry.path,
                new_name: entry.name,
            });
        }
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
        if mouse_back && self.modal.is_none() {
            self.go_back();
        }
        if mouse_fwd && self.modal.is_none() {
            self.go_forward();
        }
        if ctrl_scroll != 0.0 && self.modal.is_none() && self.view_mode == ViewMode::Grid {
            let delta = if ctrl_scroll > 0.0 { 12.0 } else { -12.0 };
            self.thumb_size = (self.thumb_size + delta).clamp(72.0, 220.0);
            self.save_prefs();
        }

        if self.modal.is_some() || ctx.egui_wants_keyboard_input() {
            return;
        }

        let mut actions = ShortcutActions::default();
        ctx.input(|i| {
            let ctrl = i.modifiers.ctrl;
            let shift = i.modifiers.shift;
            let alt = i.modifiers.alt;
            actions.shift_held = shift;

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
            if ctrl && !shift && i.key_pressed(egui::Key::Num1) {
                actions.view_mode = Some(ViewMode::List);
            }
            if ctrl && !shift && i.key_pressed(egui::Key::Num2) {
                actions.view_mode = Some(ViewMode::Grid);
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
            if ctrl && shift && i.key_pressed(egui::Key::M) {
                actions.cycle_theme = true;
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
            if (alt && i.key_pressed(egui::Key::ArrowUp))
                || (!ctrl && !alt && i.key_pressed(egui::Key::Backspace))
            {
                actions.up = true;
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
            self.view_mode = vm;
            self.save_prefs();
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
            self.modal = Some(Modal::RecursiveSearch {
                query: String::new(),
                results: Vec::new(),
                searched: false,
                focus_next: true,
            });
        }
        if actions.toggle_hidden {
            self.show_hidden = !self.show_hidden;
            self.reload_entries();
            self.save_prefs();
        }
        if actions.new_folder {
            self.modal = Some(Modal::NewFolder {
                name: String::new(),
            });
        }
        if actions.new_file {
            self.modal = Some(Modal::NewFile {
                name: String::new(),
            });
        }
        if actions.copy {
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
            }
        }
        if actions.cut {
            self.copy_selected(ClipboardMode::Cut);
        }
        if actions.paste {
            self.paste_clipboard();
        }
        if actions.select_all {
            let tab = self.tab_mut();
            tab.selected = tab.entries.iter().map(|e| e.path.clone()).collect();
        }
        if actions.invert_selection {
            self.invert_selection();
        }
        if actions.duplicate {
            self.duplicate_selected();
        }
        if actions.bookmark {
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
        if actions.open_terminal {
            self.open_terminal_here();
        }
        if actions.shortcuts_help {
            self.modal = Some(Modal::ShortcutsHelp);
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
            self.reload_entries();
            self.drive_worker.refresh();
            self.status_msg = "Refreshed".to_owned();
        }
        if actions.rename {
            self.start_rename_selected();
        }
        if let Some(permanent) = actions.delete {
            let targets = self.selected_paths();
            if !targets.is_empty() {
                if permanent {
                    self.modal = Some(Modal::ConfirmPermanentDelete { targets });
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
        if actions.escape {
            if !self.tab().filter.is_empty() {
                self.tab_mut().filter.clear();
                self.reload_entries();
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
        let grid_step = if self.view_mode == ViewMode::Grid {
            self.last_grid_cols.max(1)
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
        if actions.arrow_left && !self.tab().entries.is_empty() && self.view_mode == ViewMode::Grid
        {
            let prev = self
                .tab()
                .last_selected_idx
                .map(|idx| idx.saturating_sub(1))
                .unwrap_or(0);
            self.select_row(prev, sel_mods);
            self.scroll_to_selection = true;
        }
        if actions.arrow_right && !self.tab().entries.is_empty() && self.view_mode == ViewMode::Grid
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
        let mut add_tab = false;
        let tab_count = self.tabs.len();

        let pal = theme::palette(self.theme);
        ui.horizontal(|ui| {
            for (idx, tab) in self.tabs.iter().enumerate() {
                let is_active = idx == self.active_tab;
                let fill = if is_active {
                    pal.bg_elevated
                } else {
                    pal.bg_surface
                };
                let stroke = if is_active {
                    egui::Stroke::new(1.0, pal.accent)
                } else {
                    egui::Stroke::new(1.0, pal.border)
                };
                egui::Frame::new()
                    .fill(fill)
                    .stroke(stroke)
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 4))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let title = tab.title();
                            let label_resp = ui
                                .add(
                                    egui::Label::new(
                                        egui::RichText::new(title).strong().color(if is_active {
                                            pal.text_primary
                                        } else {
                                            pal.text_muted
                                        }),
                                    )
                                    .sense(egui::Sense::click()),
                                )
                                .on_hover_text(tab.current_dir.display().to_string());

                            if label_resp.clicked() {
                                switch_to = Some(idx);
                            }
                            if label_resp.middle_clicked() && tab_count > 1 {
                                close_idx = Some(idx);
                            }

                            if tab_count > 1
                                && ui
                                    .add(egui::Button::new("×").frame(false))
                                    .on_hover_text("Close tab (Ctrl+W)")
                                    .clicked()
                            {
                                close_idx = Some(idx);
                            }
                        });
                    });
            }

            if ui
                .small_button("+")
                .on_hover_text("New tab (Ctrl+T)")
                .clicked()
            {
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

        if let Some(idx) = close_idx {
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
            let can_back = !self.tab().history_back.is_empty();
            let can_forward = !self.tab().history_forward.is_empty();

            if ui
                .toggle_value(&mut self.show_sidebar, "Side")
                .on_hover_text("Toggle sidebar (Ctrl+B / F9)")
                .clicked()
            {
                self.save_prefs();
            }
            if ui
                .add_enabled(can_back, egui::Button::new("←"))
                .on_hover_text("Back (Alt+Left / Mouse Back)")
                .clicked()
            {
                self.go_back();
            }
            if ui
                .add_enabled(can_forward, egui::Button::new("→"))
                .on_hover_text("Forward (Alt+Right / Mouse Forward)")
                .clicked()
            {
                self.go_forward();
            }
            if ui
                .button("↑")
                .on_hover_text("Parent folder (Backspace / Alt+Up)")
                .clicked()
            {
                self.go_up();
            }
            if ui
                .button("↻")
                .on_hover_text("Refresh (F5 / Ctrl+R)")
                .clicked()
            {
                self.reload_entries();
                self.drive_worker.refresh();
            }

            ui.separator();

            let avail_mid = (ui.available_width() - 165.0).max(120.0);
            if self.tab().editing_path {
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
                egui::Frame::new()
                    .fill(pal.bg_surface)
                    .stroke(egui::Stroke::new(1.0, pal.border))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(6, 2))
                    .show(ui, |ui| {
                        ui.set_max_width(avail_mid);
                        egui::ScrollArea::horizontal()
                            .id_salt(("breadcrumbs", self.tab().id))
                            .scroll_bar_visibility(
                                egui::scroll_area::ScrollBarVisibility::AlwaysHidden,
                            )
                            .show(ui, |ui| {
                                ui.horizontal(|ui| {
                                    ui.spacing_mut().item_spacing.x = 2.0;
                                    for (i, comp) in current_dir.components().enumerate() {
                                        accum.push(comp.as_os_str());
                                        let label = if i == 0 {
                                            "/".to_owned()
                                        } else {
                                            comp.as_os_str().to_string_lossy().into_owned()
                                        };
                                        if i > 0 {
                                            ui.label(
                                                egui::RichText::new("›").color(pal.text_muted),
                                            );
                                        }
                                        let resp = ui.selectable_label(false, label).on_hover_text(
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
                                    if ui
                                        .add(egui::Button::new("✎").frame(false))
                                        .on_hover_text("Edit path (Ctrl+L / Alt+D / F6)")
                                        .clicked()
                                    {
                                        let tab = self.tab_mut();
                                        tab.editing_path = true;
                                        tab.focus_path_next = true;
                                    }
                                });
                            });
                    });
                if let Some(p) = target_crumb {
                    self.navigate_to(p, true);
                }
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let is_bookmarked = self.bookmarks.contains(&self.tab().current_dir);
                if ui
                    .selectable_label(is_bookmarked, if is_bookmarked { "★" } else { "☆" })
                    .on_hover_text("Bookmark current folder (Ctrl+D)")
                    .clicked()
                {
                    self.toggle_bookmark_current();
                }

                let filter_changed = {
                    let focus_now = self.focus_filter_next;
                    self.focus_filter_next = false;
                    let tab = self.tab_mut();
                    let prev_filter = tab.filter.clone();
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.filter)
                            .desired_width(115.0)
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

        ui.add_space(3.0);

        // Row 2: Action bar (wraps cleanly on narrow windows — never overlaps!)
        ui.horizontal_wrapped(|ui| {
            if ui
                .button("+ Dir")
                .on_hover_text("New folder (Ctrl+N / Ctrl+Shift+N)")
                .clicked()
            {
                self.modal = Some(Modal::NewFolder {
                    name: String::new(),
                });
            }
            if ui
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

            ui.separator();

            let prev_mode = self.view_mode;
            ui.selectable_value(&mut self.view_mode, ViewMode::List, "List")
                .on_hover_text("Detailed List View (Ctrl+1)");
            ui.selectable_value(&mut self.view_mode, ViewMode::Grid, "Grid")
                .on_hover_text("Thumbnail Grid View (Ctrl+2, Ctrl+Scroll to zoom)");
            if self.view_mode != prev_mode {
                self.save_prefs();
            }

            ui.separator();

            let prev_hidden = self.show_hidden;
            ui.toggle_value(&mut self.show_hidden, "Hidden")
                .on_hover_text("Show hidden dotfiles (Ctrl+H)");
            if self.show_hidden != prev_hidden {
                self.reload_entries();
                self.save_prefs();
            }

            let prev_preview = self.show_preview;
            let preview_toggled_on = ui
                .toggle_value(&mut self.show_preview, "Preview")
                .on_hover_text("Toggle preview pane (Ctrl+P / F11)")
                .clicked()
                && self.show_preview;
            if self.show_preview != prev_preview {
                self.save_prefs();
            }
            if preview_toggled_on {
                self.sync_preview_to_selection();
            }

            ui.separator();

            if ui
                .button("Find")
                .on_hover_text("Recursive search across subfolders (Ctrl+Shift+F)")
                .clicked()
            {
                self.modal = Some(Modal::RecursiveSearch {
                    query: String::new(),
                    results: Vec::new(),
                    searched: false,
                    focus_next: true,
                });
            }
            if ui
                .button(">_")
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
            if ui
                .button("?")
                .on_hover_text("Keyboard & Mouse Shortcuts (F1)")
                .clicked()
            {
                self.modal = Some(Modal::ShortcutsHelp);
            }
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
        let mut remove_bookmark_idx: Option<usize> = None;
        let mut mount_obj: Option<String> = None;
        let mut unmount_obj: Option<(String, Option<PathBuf>)> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut refresh_drives = false;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);
        let current_dir = self.tab().current_dir.clone();
        let pal = theme::palette(self.theme);

        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.label(egui::RichText::new("PLACES").size(11.0).strong().color(pal.text_muted));
            ui.add_space(4.0);
            for (label, path) in &self.places {
                let is_active = current_dir == *path;
                let resp = ui
                    .selectable_label(is_active, label)
                    .on_hover_text(format!("{} (Middle-click for new tab)", path.display()));
                if resp.dnd_hover_payload::<DragPayload>().is_some() {
                    ui.painter().rect_stroke(
                        resp.rect.expand(2.0),
                        4.0,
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

            if !self.bookmarks.is_empty() {
                ui.add_space(12.0);
                ui.label(
                    egui::RichText::new("BOOKMARKS")
                        .size(11.0)
                        .strong()
                        .color(pal.text_muted),
                );
                ui.add_space(4.0);
                for (b_idx, bm_path) in self.bookmarks.iter().enumerate() {
                    let label = bm_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| bm_path.display().to_string());
                    let is_active = current_dir == *bm_path;
                    ui.horizontal(|ui| {
                        let resp = ui
                            .selectable_label(is_active, format!("★ {label}"))
                            .on_hover_text(format!(
                                "{} (Middle-click for new tab)",
                                bm_path.display()
                            ));
                        if resp.dnd_hover_payload::<DragPayload>().is_some() {
                            ui.painter().rect_stroke(
                                resp.rect.expand(2.0),
                                4.0,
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
                            if ui
                                .add(egui::Button::new("×").frame(false))
                                .on_hover_text("Remove bookmark")
                                .clicked()
                            {
                                remove_bookmark_idx = Some(b_idx);
                            }
                        });
                    });
                }
            }

            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new("DRIVES").size(11.0).strong().color(pal.text_muted));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui
                        .small_button("↻")
                        .on_hover_text("Refresh drives")
                        .clicked()
                    {
                        refresh_drives = true;
                    }
                });
            });
            ui.add_space(4.0);

            for drive in &self.drives {
                let is_mounted = drive.mount_point.is_some();
                let is_active = drive
                    .mount_point
                    .as_ref()
                    .is_some_and(|mp| current_dir == *mp);

                let hover_info = {
                    let mut parts = Vec::new();
                    if !drive.device.is_empty() {
                        parts.push(drive.device.clone());
                    }
                    if !drive.fs_type.is_empty() {
                        parts.push(drive.fs_type.clone());
                    }
                    if drive.size > 0 {
                        parts.push(format_size(drive.size));
                    }
                    if let Some(mp) = &drive.mount_point {
                        parts.push(format!("Mounted: {}", mp.display()));
                    } else {
                        parts.push("Not mounted (click to mount)".to_owned());
                    }
                    parts.join(" | ")
                };

                ui.horizontal(|ui| {
                    let prefix = if drive.is_root {
                        ""
                    } else if is_mounted {
                        "● "
                    } else {
                        "○ "
                    };
                    let display = format!("{prefix}{}", drive.label);
                    let resp = ui
                        .selectable_label(is_active, display)
                        .on_hover_text(hover_info);

                    if let Some(mp) = &drive.mount_point {
                        if resp.dnd_hover_payload::<DragPayload>().is_some() {
                            ui.painter().rect_stroke(
                                resp.rect.expand(2.0),
                                3.0,
                                egui::Stroke::new(1.5, ui.visuals().selection.stroke.color),
                                egui::StrokeKind::Outside,
                            );
                        }
                        if let Some(payload) = resp.dnd_release_payload::<DragPayload>() {
                            drop_transfer = Some((payload.paths.clone(), mp.clone(), ctrl_held));
                        }
                    }

                    if resp.clicked() {
                        if let Some(mp) = &drive.mount_point {
                            nav_target = Some(mp.clone());
                        } else if let Some(obj) = &drive.object_path {
                            mount_obj = Some(obj.clone());
                        }
                    }

                    if !drive.is_root
                        && is_mounted
                        && let Some(obj) = &drive.object_path
                    {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("⏏")
                                .on_hover_text("Unmount drive")
                                .clicked()
                            {
                                unmount_obj = Some((obj.clone(), drive.mount_point.clone()));
                            }
                        });
                    }
                });
            }
        });

        if refresh_drives {
            self.drive_worker.refresh();
        }
        if let Some(obj) = mount_obj {
            self.status_msg = "Mounting drive...".to_owned();
            self.drive_worker.mount(obj);
        }
        if let Some((obj, mp)) = unmount_obj {
            if let Some(mp_path) = mp
                && self.tab().current_dir.starts_with(&mp_path)
            {
                let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
                self.navigate_to(home, true);
            }
            self.status_msg = "Unmounting drive...".to_owned();
            self.drive_worker.unmount(obj);
        }
        if let Some((paths, dst, is_copy)) = drop_transfer {
            self.transfer_paths(&paths, &dst, is_copy);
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

    fn render_file_list(&mut self, ui: &mut egui::Ui) {
        // Column headers
        let sort_col = self.sort_col;
        let sort_order = self.sort_order;
        ui.horizontal(|ui| {
            let col_btn = |ui: &mut egui::Ui, label: &str, col: SortColumn, width: f32| -> bool {
                let indicator = if sort_col == col {
                    if sort_order == SortOrder::Asc {
                        " ^"
                    } else {
                        " v"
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
            let perms_w = 88.0;
            let mod_w = 128.0;
            let size_w = 84.0;
            let name_w = (avail - perms_w - mod_w - size_w - 32.0).max(160.0);

            if col_btn(ui, "Name", SortColumn::Name, name_w) {
                self.toggle_sort(SortColumn::Name);
            }
            if col_btn(ui, "Size", SortColumn::Size, size_w) {
                self.toggle_sort(SortColumn::Size);
            }
            if col_btn(ui, "Modified", SortColumn::Modified, mod_w) {
                self.toggle_sort(SortColumn::Modified);
            }
            ui.add_sized([perms_w, 20.0], egui::Label::new("Perms"));
        });
        ui.separator();

        let pal = theme::palette(self.theme);
        let row_height = 28.0;
        let total_rows = self.tab().entries.len();

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let avail = ui.available_width();
        let perms_w = 88.0;
        let mod_w = 128.0;
        let size_w = 84.0;
        let name_w = (avail - perms_w - mod_w - size_w - 32.0).max(160.0);

        let row_step = row_height + ui.spacing().item_spacing.y;

        egui::ScrollArea::vertical()
            .id_salt(("file_list", self.tab().id))
            .auto_shrink([false, false])
            .show_rows(ui, row_height, total_rows, |ui, row_range| {
                if self.scroll_to_selection {
                    if let Some(sel_idx) = self.tabs[self.active_tab].last_selected_idx {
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
                    let entry = &self.tabs[self.active_tab].entries[idx];
                    let is_selected = self.tabs[self.active_tab].selected.contains(&entry.path);

                    let link_suffix = if entry.is_symlink { " →" } else { "" };
                    let display_name = format!("{}{link_suffix}", entry.name);
                    let size_str = if entry.is_dir {
                        "-".to_owned()
                    } else {
                        format_size(entry.size)
                    };
                    let mod_str = format_modified(entry.modified);
                    let perm_str = format_permissions(entry.mode, entry.is_dir, entry.is_symlink);

                    let (rect, resp) = ui.allocate_exact_size(
                        egui::vec2(ui.available_width(), row_height),
                        egui::Sense::click_and_drag(),
                    );

                    // Drag source
                    if resp.drag_started() {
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
                            .rect_filled(rect, 5.0, pal.accent_soft);
                    } else if resp.hovered() {
                        ui.painter().rect_filled(
                            rect,
                            5.0,
                            pal.bg_elevated,
                        );
                    }
                    if is_drop_hover {
                        ui.painter().rect_stroke(
                            rect,
                            5.0,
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

                    let font = egui::FontId::proportional(13.5);
                    let mono = egui::FontId::monospace(12.0);
                    let y = rect.center().y;
                    let mut x = rect.left() + 8.0;

                    let icon_rect = egui::Rect::from_center_size(
                        egui::pos2(x + 8.0, y),
                        egui::vec2(16.0, 16.0),
                    );
                    if entry.is_dir {
                        theme::paint_folder_icon(ui.painter(), icon_rect, pal.folder_color);
                    } else {
                        theme::paint_file_icon(ui.painter(), icon_rect, pal.text_muted);
                    }
                    x += 22.0;

                    ui.painter()
                        .with_clip_rect(egui::Rect::from_min_max(
                            egui::pos2(x, rect.top()),
                            egui::pos2(x + (name_w - 28.0).max(60.0), rect.bottom()),
                        ))
                        .text(
                            egui::pos2(x, y),
                            egui::Align2::LEFT_CENTER,
                            display_name,
                            font,
                            text_color,
                        );
                    x = rect.left() + 6.0 + name_w;

                    ui.painter().text(
                        egui::pos2(x + size_w - 8.0, y),
                        egui::Align2::RIGHT_CENTER,
                        size_str,
                        mono.clone(),
                        pal.text_muted,
                    );
                    x += size_w + 8.0;

                    ui.painter().text(
                        egui::pos2(x, y),
                        egui::Align2::LEFT_CENTER,
                        mod_str,
                        mono.clone(),
                        pal.text_muted,
                    );
                    x += mod_w + 6.0;

                    ui.painter().text(
                        egui::pos2(x, y),
                        egui::Align2::LEFT_CENTER,
                        perm_str,
                        mono,
                        pal.text_muted,
                    );

                    if resp.clicked() {
                        let mods = ui.input(|i| i.modifiers);
                        clicked_row = Some((idx, mods));
                    }
                    if resp.double_clicked() {
                        open_row = Some(entry.clone());
                    }
                    if resp.middle_clicked() && entry.is_dir {
                        middle_open_dir = Some(entry.path.clone());
                    }

                    let has_clip = self.clipboard.is_some();
                    resp.context_menu(|ui| {
                        render_entry_context_menu(ui, entry, idx, has_clip, &mut ctx_action);
                    });
                }
            });

        if let Some(dir) = middle_open_dir {
            self.open_new_tab(dir);
        }
        self.apply_entry_interactions(ui, clicked_row, open_row, ctx_action, drop_transfer);
    }

    fn render_thumbnail_grid(&mut self, ui: &mut egui::Ui) {
        let tile_w = self.thumb_size.clamp(72.0, 220.0);
        let tile_h = (tile_w * 1.12).round();
        let spacing = 10.0;
        let avail_w = ui.available_width().max(tile_w);
        let cols = ((avail_w + spacing) / (tile_w + spacing)).floor().max(1.0) as usize;

        let total_entries = self.tab().entries.len();
        let total_rows = total_entries.div_ceil(cols);
        self.last_grid_cols = cols;

        let mut clicked_row: Option<(usize, egui::Modifiers)> = None;
        let mut open_row: Option<FileEntry> = None;
        let mut middle_open_dir: Option<PathBuf> = None;
        let mut ctx_action: Option<ContextAction> = None;
        let mut drop_transfer: Option<(Vec<PathBuf>, PathBuf, bool)> = None;
        let mut thumb_requests: Vec<(PathBuf, Option<std::time::SystemTime>)> = Vec::new();
        let ctrl_held = ui.input(|i| i.modifiers.ctrl);

        let prev_spacing_y = ui.spacing().item_spacing.y;
        ui.spacing_mut().item_spacing.y = spacing;
        let grid_row_step = tile_h + spacing;

        egui::ScrollArea::vertical()
            .id_salt(("thumb_grid", self.tab().id))
            .auto_shrink([false, false])
            .show_rows(ui, tile_h, total_rows, |ui, row_range| {
                if self.scroll_to_selection {
                    if let Some(sel_idx) = self.tabs[self.active_tab].last_selected_idx {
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
                for grid_row in row_range {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = spacing;
                        let start = grid_row * cols;
                        let end = (start + cols).min(total_entries);
                        for idx in start..end {
                            let entry = &self.tabs[self.active_tab].entries[idx];
                            let is_selected =
                                self.tabs[self.active_tab].selected.contains(&entry.path);

                            let (rect, resp) = ui.allocate_exact_size(
                                egui::vec2(tile_w, tile_h),
                                egui::Sense::click_and_drag(),
                            );

                            if resp.drag_started() {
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

                            // Tile background
                            let bg = if is_selected {
                                ui.visuals().selection.bg_fill
                            } else if resp.hovered() {
                                ui.visuals().widgets.hovered.weak_bg_fill
                            } else {
                                ui.visuals().faint_bg_color
                            };
                            ui.painter().rect_filled(rect, 6.0, bg);
                            if is_drop_hover {
                                ui.painter().rect_stroke(
                                    rect,
                                    6.0,
                                    egui::Stroke::new(2.0, egui::Color32::from_rgb(120, 200, 255)),
                                    egui::StrokeKind::Inside,
                                );
                            }

                            // Thumbnail area (top 86 px)
                            let thumb_box = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 8.0, rect.top() + 8.0),
                                egui::pos2(rect.right() - 8.0, rect.top() + 90.0),
                            );

                            if !entry.is_dir && is_thumbnailable_image(&entry.path) {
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
                                        state: ThumbState::Ready(tex),
                                        ..
                                    }) => {
                                        let tex_size = tex.resolution_vec2();
                                        let scale = (thumb_box.width() / tex_size.x)
                                            .min(thumb_box.height() / tex_size.y)
                                            .min(1.0);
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
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Loading,
                                        ..
                                    }) => {
                                        ui.painter().text(
                                            thumb_box.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "...",
                                            egui::FontId::proportional(14.0),
                                            ui.visuals().weak_text_color(),
                                        );
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Failed,
                                        ..
                                    }) => {
                                        paint_badge(
                                            ui,
                                            thumb_box,
                                            "IMG",
                                            egui::Color32::from_rgb(160, 140, 220),
                                        );
                                    }
                                    None => {
                                        thumb_requests.push((entry.path.clone(), entry.modified));
                                        ui.painter().text(
                                            thumb_box.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "...",
                                            egui::FontId::proportional(14.0),
                                            ui.visuals().weak_text_color(),
                                        );
                                    }
                                }
                            } else if entry.is_dir {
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
                                        state: ThumbState::Ready(tex),
                                        ..
                                    }) => {
                                        let tex_size = tex.resolution_vec2();
                                        let scale = (thumb_box.width() / tex_size.x)
                                            .min(thumb_box.height() / tex_size.y)
                                            .min(1.0);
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
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Loading,
                                        ..
                                    }) => {
                                        ui.painter().text(
                                            thumb_box.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "...",
                                            egui::FontId::proportional(14.0),
                                            ui.visuals().weak_text_color(),
                                        );
                                    }
                                    Some(CachedThumb {
                                        state: ThumbState::Failed,
                                        ..
                                    }) => {
                                        paint_badge(
                                            ui,
                                            thumb_box,
                                            "DIR",
                                            egui::Color32::from_rgb(80, 140, 220),
                                        );
                                    }
                                    None => {
                                        thumb_requests.push((entry.path.clone(), entry.modified));
                                        ui.painter().text(
                                            thumb_box.center(),
                                            egui::Align2::CENTER_CENTER,
                                            "...",
                                            egui::FontId::proportional(14.0),
                                            ui.visuals().weak_text_color(),
                                        );
                                    }
                                }
                            } else {
                                let ext = entry
                                    .path
                                    .extension()
                                    .and_then(|e| e.to_str())
                                    .map(|e| e.to_ascii_uppercase())
                                    .filter(|e| e.len() <= 5)
                                    .unwrap_or_else(|| "FILE".to_owned());
                                paint_badge(
                                    ui,
                                    thumb_box,
                                    &ext,
                                    egui::Color32::from_rgb(100, 110, 125),
                                );
                            }

                            // Filename label (bottom area)
                            let label_rect = egui::Rect::from_min_max(
                                egui::pos2(rect.left() + 4.0, rect.top() + 94.0),
                                egui::pos2(rect.right() - 4.0, rect.bottom() - 4.0),
                            );
                            let label_text = truncate_chars(&entry.name, 15);
                            let text_color = if is_selected {
                                ui.visuals().selection.stroke.color
                            } else if entry.is_dir {
                                egui::Color32::from_rgb(130, 185, 255)
                            } else {
                                ui.visuals().text_color()
                            };
                            ui.painter().with_clip_rect(label_rect).text(
                                label_rect.center(),
                                egui::Align2::CENTER_CENTER,
                                label_text,
                                egui::FontId::proportional(12.5),
                                text_color,
                            );

                            if resp.clicked() {
                                let mods = ui.input(|i| i.modifiers);
                                clicked_row = Some((idx, mods));
                            }
                            if resp.double_clicked() {
                                open_row = Some(entry.clone());
                            }
                            if resp.middle_clicked() && entry.is_dir {
                                middle_open_dir = Some(entry.path.clone());
                            }

                            let has_clip = self.clipboard.is_some();
                            resp.context_menu(|ui| {
                                render_entry_context_menu(ui, entry, idx, has_clip, &mut ctx_action);
                            });
                        }
                    });
                }
            });
        ui.spacing_mut().item_spacing.y = prev_spacing_y;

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
                ContextAction::Duplicate(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    self.duplicate_selected();
                }
                ContextAction::Rename(e) => {
                    self.modal = Some(Modal::Rename {
                        target: e.path,
                        new_name: e.name,
                    });
                }
                ContextAction::CopyPath(p) => {
                    ui.ctx().copy_text(p.display().to_string());
                    self.status_msg = "Copied path to clipboard".to_owned();
                }
                ContextAction::Compress(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    let base = self.tab().current_dir.clone();
                    let targets = self.selected_paths();
                    match fs_ops::compress_to_tar_gz(&base, &targets) {
                        Ok(arc) => {
                            self.reload_entries();
                            self.status_msg = format!(
                                "Created {}",
                                arc.file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default()
                            );
                        }
                        Err(e) => self.status_msg = format!("Compress failed: {e}"),
                    }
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
                    self.trash_selected();
                }
                ContextAction::PermanentDelete(idx) => {
                    let path = self.tab().entries[idx].path.clone();
                    if !self.tab().selected.contains(&path) {
                        self.select_row(idx, egui::Modifiers::NONE);
                    }
                    let targets = self.selected_paths();
                    if !targets.is_empty() {
                        self.modal = Some(Modal::ConfirmPermanentDelete { targets });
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
        fs_ops::sort_entries(&mut self.tab_mut().entries, sort_col, sort_order);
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
                    ui.label(format_size(entry.size));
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
                ui.label(format_modified(entry.modified));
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
                    ui.weak("Showing first 64 KiB:");
                }
                egui::ScrollArea::both()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new(content).monospace().size(12.0),
                            )
                            .selectable(true),
                        );
                    });
            }
            PreviewData::Image { width, height, .. } => {
                ui.weak(format!("{width} x {height} px"));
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

    fn render_status_bar(&self, ui: &mut egui::Ui) {
        let tab = self.tab();
        ui.horizontal(|ui| {
            let selected_size: u64 = tab
                .entries
                .iter()
                .filter(|e| !e.is_dir && tab.selected.contains(&e.path))
                .map(|e| e.size)
                .sum();
            ui.label(format!("{} items", tab.entries.len()));
            if !tab.selected.is_empty() {
                ui.separator();
                ui.label(format!(
                    "{} selected ({})",
                    tab.selected.len(),
                    format_size(selected_size)
                ));
            }
            if let Some(clip) = &self.clipboard {
                ui.separator();
                let verb = if clip.mode == ClipboardMode::Copy {
                    "Copy"
                } else {
                    "Cut"
                };
                ui.label(format!("Clipboard: {verb} {} item(s)", clip.paths.len()));
            }
            if self.watcher.is_active() {
                ui.separator();
                ui.colored_label(egui::Color32::from_rgb(110, 210, 140), "Live");
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.weak(&self.status_msg);
            });
        });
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
                                    action = Some(ModalAction::Rename {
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
                Modal::Properties {
                    entry,
                    stats,
                    symlink_target,
                } => {
                    egui::Window::new("Properties")
                        .collapsible(false)
                        .resizable(false)
                        .default_width(420.0)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.strong(&entry.name);
                            ui.separator();
                            egui::Grid::new("props_grid")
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

                                    ui.weak("Size:");
                                    if let Some(st) = stats {
                                        ui.label(format!(
                                            "{} ({} files, {} folders)",
                                            format_size(st.total_bytes),
                                            st.files,
                                            st.dirs
                                        ));
                                    } else {
                                        ui.label(format!(
                                            "{} ({} bytes)",
                                            format_size(entry.size),
                                            entry.size
                                        ));
                                    }
                                    ui.end_row();

                                    ui.weak("Modified:");
                                    ui.label(format_modified(entry.modified));
                                    ui.end_row();

                                    ui.weak("Permissions:");
                                    ui.monospace(format!(
                                        "{} (0o{:o})",
                                        format_permissions(
                                            entry.mode,
                                            entry.is_dir,
                                            entry.is_symlink
                                        ),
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
                                    action = Some(ModalAction::RefreshAfterProps);
                                }
                            }

                            ui.add_space(8.0);
                            ui.horizontal(|ui| {
                                if ui.button("Copy Path").clicked() {
                                    ctx.copy_text(entry.path.display().to_string());
                                }
                                if ui.button("Close").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::RecursiveSearch {
                    query,
                    results,
                    searched,
                    focus_next,
                } => {
                    let root = self.tabs[self.active_tab].current_dir.clone();
                    let show_hidden = self.show_hidden;
                    egui::Window::new(format!("Recursive Search — {}", root.display()))
                        .collapsible(false)
                        .resizable(true)
                        .default_size([560.0, 400.0])
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            ui.horizontal(|ui| {
                                let resp = ui.add(
                                    egui::TextEdit::singleline(query)
                                        .desired_width(380.0)
                                        .hint_text("Search files & folders in subfolders..."),
                                );
                                if *focus_next {
                                    resp.request_focus();
                                    *focus_next = false;
                                }
                                let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                                if (ui.button("Search").clicked() || enter) && !query.trim().is_empty() {
                                    *results = fs_ops::search_recursive(&root, query, show_hidden, 300);
                                    *searched = true;
                                }
                            });
                            ui.separator();
                            if *searched {
                                ui.weak(format!("{} match(es)", results.len()));
                            }
                            egui::ScrollArea::vertical()
                                .max_height(280.0)
                                .show(ui, |ui| {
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
                                            action = Some(ModalAction::JumpToSearchHit(item.path.clone()));
                                            close_modal = true;
                                        }
                                    }
                                });
                            ui.horizontal(|ui| {
                                if ui.button("Close").clicked()
                                    || ui.input(|i| i.key_pressed(egui::Key::Escape))
                                {
                                    close_modal = true;
                                }
                            });
                        });
                }
                Modal::ShortcutsHelp => {
                    egui::Window::new("Keyboard & Mouse Shortcuts")
                        .collapsible(false)
                        .resizable(false)
                        .default_width(540.0)
                        .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                        .show(ctx, |ui| {
                            egui::ScrollArea::vertical().max_height(400.0).show(ui, |ui| {
                                egui::Grid::new("shortcuts_grid")
                                    .num_columns(2)
                                    .striped(true)
                                    .spacing([18.0, 4.0])
                                    .show(ui, |ui| {
                                        for (keys, desc) in [
                                            ("Ctrl+T / Ctrl+W / Ctrl+Shift+T", "New / Close / Reopen Closed Tab"),
                                            ("Ctrl+Tab / Alt+1..9", "Cycle / Jump to Tab"),
                                            ("Alt+Left / Alt+Right / Mouse 4,5", "Back / Forward"),
                                            ("Backspace / Alt+Up / Alt+Home", "Parent folder / Home"),
                                            ("Ctrl+L / Alt+D / F6", "Edit address bar"),
                                            ("Ctrl+F or /  |  Ctrl+Shift+F", "Quick filter | Recursive search"),
                                            ("Ctrl+1 / Ctrl+2 / Ctrl+Scroll", "List / Grid / Zoom thumbnails"),
                                            ("Ctrl+H / Ctrl+B (F9) / Ctrl+P (F11)", "Hidden files / Sidebar / Preview"),
                                            ("Ctrl+N / Ctrl+Alt+N", "New Folder / New Empty File"),
                                            ("Ctrl+C / X / V / Ctrl+Shift+C", "Copy / Cut / Paste / Copy Path"),
                                            ("Ctrl+Shift+D / F2 / Ctrl+Z", "Duplicate / Rename / Undo"),
                                            ("Del / Shift+Del", "Move to Trash / Delete Forever"),
                                            ("Ctrl+A / Ctrl+I / Shift+Arrows", "Select All / Invert / Extend Selection"),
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
                            if ui.button("Close").clicked()
                                || ui.input(|i| i.key_pressed(egui::Key::Escape))
                            {
                                close_modal = true;
                            }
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
                ModalAction::Rename { target, new_name } => {
                    if let Some(parent) = target.parent() {
                        let dst = parent.join(&new_name);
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
    }
}

#[derive(Default)]
struct ShortcutActions {
    shift_held: bool,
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
    OpenInNewTab(PathBuf),
    OpenWith(FileEntry),
    Copy(usize),
    Cut(usize),
    Paste,
    Duplicate(usize),
    Rename(FileEntry),
    CopyPath(PathBuf),
    Compress(usize),
    Extract(PathBuf),
    Properties(FileEntry),
    Trash(usize),
    PermanentDelete(usize),
}

enum ModalAction {
    CreateFolder(String),
    CreateFile(String),
    Rename { target: PathBuf, new_name: String },
    PermanentDelete(Vec<PathBuf>),
    RefreshAfterProps,
    JumpToSearchHit(PathBuf),
}

fn render_entry_context_menu(
    ui: &mut egui::Ui,
    entry: &FileEntry,
    idx: usize,
    has_clipboard: bool,
    ctx_action: &mut Option<ContextAction>,
) {
    if ui.button("Open").clicked() {
        *ctx_action = Some(ContextAction::Open(entry.clone()));
        ui.close();
    }
    if entry.is_dir {
        if ui.button("Open in New Tab").clicked() {
            *ctx_action = Some(ContextAction::OpenInNewTab(entry.path.clone()));
            ui.close();
        }
    } else if ui.button("Open With...").clicked() {
        *ctx_action = Some(ContextAction::OpenWith(entry.clone()));
        ui.close();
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
    if has_clipboard && ui.button("Paste (Ctrl+V)").clicked() {
        *ctx_action = Some(ContextAction::Paste);
        ui.close();
    }
    if ui.button("Duplicate (Ctrl+Shift+D)").clicked() {
        *ctx_action = Some(ContextAction::Duplicate(idx));
        ui.close();
    }
    ui.separator();
    if ui.button("Rename (F2)").clicked() {
        *ctx_action = Some(ContextAction::Rename(entry.clone()));
        ui.close();
    }
    if ui.button("Copy Path (Ctrl+Shift+C)").clicked() {
        *ctx_action = Some(ContextAction::CopyPath(entry.path.clone()));
        ui.close();
    }
    if ui.button("Compress to .tar.gz").clicked() {
        *ctx_action = Some(ContextAction::Compress(idx));
        ui.close();
    }
    if !entry.is_dir && fs_ops::is_extractable_archive(&entry.path) && ui.button("Extract Here").clicked() {
        *ctx_action = Some(ContextAction::Extract(entry.path.clone()));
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

fn paint_badge(ui: &egui::Ui, area: egui::Rect, label: &str, color: egui::Color32) {
    let badge = egui::Rect::from_center_size(area.center(), egui::vec2(58.0, 44.0));
    ui.painter().rect_filled(badge, 6.0, color);
    ui.painter().text(
        badge.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::monospace(14.0),
        egui::Color32::WHITE,
    );
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

impl eframe::App for RustFmApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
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

        egui::Panel::top("tab_bar")
            .frame(egui::Frame::new().inner_margin(egui::Margin::symmetric(6, 4)))
            .show(ui, |ui| {
                self.render_tab_bar(ui);
            });

        egui::Panel::top("toolbar")
            .frame(egui::Frame::new().inner_margin(6))
            .show(ui, |ui| {
                self.render_toolbar(ui);
            });

        egui::Panel::bottom("status_bar")
            .frame(egui::Frame::new().inner_margin(5))
            .show(ui, |ui| {
                self.render_status_bar(ui);
            });

        if self.show_sidebar {
            egui::Panel::left("sidebar")
                .resizable(true)
                .default_size(200.0)
                .size_range(140.0..=320.0)
                .show(ui, |ui| {
                    self.render_sidebar(ui);
                });
        }

        if self.show_preview {
            egui::Panel::right("preview_pane")
                .resizable(true)
                .default_size(300.0)
                .size_range(180.0..=520.0)
                .show(ui, |ui| {
                    self.render_preview(ui);
                });
        }

        let central_resp = egui::CentralPanel::default().show(ui, |ui| match self.view_mode {
            ViewMode::List => self.render_file_list(ui),
            ViewMode::Grid => self.render_thumbnail_grid(ui),
        });
        let has_clip = self.clipboard.is_some();
        central_resp.response.context_menu(|ui| {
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
            if has_clip && ui.button("Paste (Ctrl+V)").clicked() {
                self.paste_clipboard();
                ui.close();
            }
            ui.separator();
            if ui.button("Open Terminal Here (F4)").clicked() {
                self.open_terminal_here();
                ui.close();
            }
            if ui.button("Recursive Search (Ctrl+Shift+F)").clicked() {
                self.modal = Some(Modal::RecursiveSearch {
                    query: String::new(),
                    results: Vec::new(),
                    searched: false,
                    focus_next: true,
                });
                ui.close();
            }
            ui.separator();
            if ui.button("Select All (Ctrl+A)").clicked() {
                let tab = self.tab_mut();
                tab.selected = tab.entries.iter().map(|e| e.path.clone()).collect();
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
            if ui.button("Refresh (F5)").clicked() {
                self.reload_entries();
                self.drive_worker.refresh();
                ui.close();
            }
        });

        self.render_drag_overlays(&ctx);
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
