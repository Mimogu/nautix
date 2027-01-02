use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, SystemTime};

use crate::content_search::{self, ContentMatch};
use crate::fs_ops::{self, FileEntry, SortColumn, SortOptions, SortOrder};
use crate::icons::{self, FileCategory};
use crate::metadata::MetadataStore;
use crate::tags::TagStore;

#[derive(Clone, Debug)]
pub struct DirLoadRequest {
    pub generation: u64,
    pub pane_key: u8,
    pub tab_id: u64,
    pub dir: PathBuf,
    pub show_hidden: bool,
    pub filter: String,
    pub sort_col: SortColumn,
    pub sort_order: SortOrder,
    pub sort_opts: SortOptions,
}

#[derive(Clone, Debug)]
pub struct DirLoadResult {
    pub generation: u64,
    pub pane_key: u8,
    pub tab_id: u64,
    pub dir: PathBuf,
    pub entries: Result<Vec<FileEntry>, String>,
}

const MAX_LATEST_GEN_ENTRIES: usize = 256;
const PRUNE_LATEST_GEN_TARGET: usize = 128;

struct DirLaneQueue {
    pending: HashMap<(u8, u64), DirLoadRequest>,
    order: VecDeque<(u8, u64)>,
    shutdown: bool,
}

/// Non-blocking background directory loader that deduplicates queued requests per
/// `(pane_key, tab_id)` so rapid folder navigation skips stale intermediate reads.
///
/// Uses two dedicated worker lanes (local + GVFS/FUSE) sharing a bounded `latest_gen` map
/// so slow MTP/SFTP/SMB reads never head-of-line block local directory navigation.
pub struct DirLoaderWorker {
    local_queue: Arc<(Mutex<DirLaneQueue>, Condvar)>,
    gvfs_queue: Arc<(Mutex<DirLaneQueue>, Condvar)>,
    latest_gen: Arc<Mutex<HashMap<(u8, u64), u64>>>,
    tx: Sender<DirLoadResult>,
    repaint_ctx: egui::Context,
    gvfs_started: std::sync::atomic::AtomicBool,
    rx: Receiver<DirLoadResult>,
}

impl DirLoaderWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let local_queue = Arc::new((
            Mutex::new(DirLaneQueue {
                pending: HashMap::new(),
                order: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let gvfs_queue = Arc::new((
            Mutex::new(DirLaneQueue {
                pending: HashMap::new(),
                order: VecDeque::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let latest_gen = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx): (Sender<DirLoadResult>, Receiver<DirLoadResult>) = mpsc::channel();

        let local_q = Arc::clone(&local_queue);
        let local_gen = Arc::clone(&latest_gen);
        let local_tx = tx.clone();
        let local_ctx = repaint_ctx.clone();
        let _ = thread::Builder::new()
            .name("nautix-dir-loader-local".to_string())
            .spawn(move || {
                dir_loader_loop(local_q, local_gen, local_tx, local_ctx);
            });

        Self {
            local_queue,
            gvfs_queue,
            latest_gen,
            tx,
            repaint_ctx,
            gvfs_started: std::sync::atomic::AtomicBool::new(false),
            rx,
        }
    }

    fn ensure_gvfs_worker(&self) {
        if !self
            .gvfs_started
            .swap(true, std::sync::atomic::Ordering::AcqRel)
        {
            let gvfs_q = Arc::clone(&self.gvfs_queue);
            let gvfs_gen = Arc::clone(&self.latest_gen);
            let tx = self.tx.clone();
            let repaint_ctx = self.repaint_ctx.clone();
            let _ = thread::Builder::new()
                .name("nautix-dir-loader-gvfs".to_string())
                .spawn(move || {
                    dir_loader_loop(gvfs_q, gvfs_gen, tx, repaint_ctx);
                });
        }
    }

    pub fn request(&self, req: DirLoadRequest) {
        let key = (req.pane_key, req.tab_id);
        {
            let Ok(mut gens) = self.latest_gen.lock() else {
                return;
            };
            if let Some(&prev_gen) = gens.get(&key)
                && req.generation < prev_gen
            {
                return;
            }
            gens.insert(key, req.generation);
            if gens.len() > MAX_LATEST_GEN_ENTRIES {
                prune_latest_gen(&mut gens, key);
            }
        }

        let is_gvfs = fs_ops::is_gvfs_path(&req.dir);
        if is_gvfs {
            self.ensure_gvfs_worker();
        }
        let (target_lane, other_lane) = if is_gvfs {
            (&self.gvfs_queue, &self.local_queue)
        } else {
            (&self.local_queue, &self.gvfs_queue)
        };

        // Drop any stale queued request for the same tab sitting in the opposite lane.
        if let Ok(mut other) = other_lane.0.lock() {
            other.pending.remove(&key);
        }

        let (lock, cvar) = &**target_lane;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if !state.pending.contains_key(&key) {
            state.order.push_back(key);
        }
        state.pending.insert(key, req);
        cvar.notify_one();
    }

    /// Evicts a closed tab from `latest_gen` and any pending queued loads.
    pub fn cancel_tab(&self, pane_key: u8, tab_id: u64) {
        let key = (pane_key, tab_id);
        if let Ok(mut gens) = self.latest_gen.lock() {
            gens.remove(&key);
        }
        if let Ok(mut state) = self.local_queue.0.lock() {
            state.pending.remove(&key);
        }
        if let Ok(mut state) = self.gvfs_queue.0.lock() {
            state.pending.remove(&key);
        }
    }

    #[cfg(test)]
    fn tracked_gen_count(&self) -> usize {
        self.latest_gen.lock().map(|g| g.len()).unwrap_or(0)
    }

    pub fn drain(&self) -> Vec<DirLoadResult> {
        let mut results = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            results.push(res);
        }
        results
    }
}

fn prune_latest_gen(gens: &mut HashMap<(u8, u64), u64>, keep_key: (u8, u64)) {
    let mut entries: Vec<((u8, u64), u64)> = gens.iter().map(|(&k, &v)| (k, v)).collect();
    entries.sort_by_key(|a| std::cmp::Reverse(a.1));
    let keep_val = gens.get(&keep_key).copied();
    gens.clear();
    for (k, v) in entries.into_iter().take(PRUNE_LATEST_GEN_TARGET) {
        gens.insert(k, v);
    }
    if let Some(v) = keep_val {
        gens.insert(keep_key, v);
    }
}

impl Drop for DirLoaderWorker {
    fn drop(&mut self) {
        for lane in [&self.local_queue, &self.gvfs_queue] {
            let (lock, cvar) = &**lane;
            if let Ok(mut state) = lock.lock() {
                state.shutdown = true;
                cvar.notify_all();
            }
        }
    }
}

fn dir_loader_loop(
    queue: Arc<(Mutex<DirLaneQueue>, Condvar)>,
    latest_gen: Arc<Mutex<HashMap<(u8, u64), u64>>>,
    tx: Sender<DirLoadResult>,
    repaint_ctx: egui::Context,
) {
    let (lock, cvar) = &*queue;
    loop {
        let req = {
            let Ok(mut state) = lock.lock() else {
                return;
            };
            while state.order.is_empty() && !state.shutdown {
                let Ok(guard) = cvar.wait(state) else {
                    return;
                };
                state = guard;
            }
            if state.shutdown {
                return;
            }
            let Some(key) = state.order.pop_front() else {
                continue;
            };
            match state.pending.remove(&key) {
                Some(r) => r,
                None => continue,
            }
        };

        let entries = fs_ops::read_directory_with_options(
            &req.dir,
            req.show_hidden,
            &req.filter,
            req.sort_col,
            req.sort_order,
            req.sort_opts,
        );

        let is_stale_or_cancelled = latest_gen
            .lock()
            .ok()
            .map(|g| match g.get(&(req.pane_key, req.tab_id)).copied() {
                Some(latest) => latest > req.generation,
                None => true,
            })
            .unwrap_or(false);

        if is_stale_or_cancelled {
            continue;
        }

        let res = DirLoadResult {
            generation: req.generation,
            pane_key: req.pane_key,
            tab_id: req.tab_id,
            dir: req.dir,
            entries,
        };

        if tx.send(res).is_err() {
            return;
        }
        repaint_ctx.request_repaint();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SearchScope {
    #[default]
    CurrentFolder,
    Everywhere,
}

impl SearchScope {
    pub fn label(self) -> &'static str {
        match self {
            Self::CurrentFolder => "From Here",
            Self::Everywhere => "Your Files ($HOME)",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SearchFileCategory {
    #[default]
    Any,
    Folders,
    Images,
    Videos,
    Audio,
    Documents,
    Pdf,
    Archives,
    Code,
    Executables,
}

impl SearchFileCategory {
    pub const ALL: [Self; 10] = [
        Self::Any,
        Self::Folders,
        Self::Images,
        Self::Videos,
        Self::Audio,
        Self::Documents,
        Self::Pdf,
        Self::Archives,
        Self::Code,
        Self::Executables,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Any => "Any Type",
            Self::Folders => "Folders",
            Self::Images => "Images",
            Self::Videos => "Videos",
            Self::Audio => "Audio",
            Self::Documents => "Documents",
            Self::Pdf => "PDF",
            Self::Archives => "Archives",
            Self::Code => "Code",
            Self::Executables => "Executables",
        }
    }

    pub fn matches_entry(self, entry: &FileEntry) -> bool {
        if self == Self::Any {
            return true;
        }
        let (cat, _, _) = icons::classify_file(&entry.path, entry.is_dir, entry.mode, false);
        match self {
            Self::Any => true,
            Self::Folders => cat == FileCategory::Folder,
            Self::Images => cat == FileCategory::Image,
            Self::Videos => cat == FileCategory::Video,
            Self::Audio => cat == FileCategory::Audio,
            Self::Documents => cat == FileCategory::Document,
            Self::Pdf => cat == FileCategory::Pdf,
            Self::Archives => cat == FileCategory::Archive,
            Self::Code => cat == FileCategory::Code,
            Self::Executables => cat == FileCategory::Executable,
        }
    }
}

/// Dolphin-style faceted search filters (scope, file category, size bounds, max age,
/// minimum Baloo rating `0..=10`, and tag name).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SearchFacets {
    pub scope: SearchScope,
    pub category: SearchFileCategory,
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
    pub max_age_days: Option<u32>,
    /// Minimum KDE Baloo rating (`0..=10`, where 2=1★ .. 10=5★).
    pub min_rating: Option<u8>,
    pub tag: Option<String>,
}

impl SearchFacets {
    pub fn is_default(&self) -> bool {
        self.category == SearchFileCategory::Any
            && self.min_size_bytes.is_none()
            && self.max_size_bytes.is_none()
            && self.max_age_days.is_none()
            && self.min_rating.is_none_or(|r| r == 0)
            && self.tag.as_deref().is_none_or(|t| t.trim().is_empty())
    }

    pub fn resolve_root(&self, current_dir: &Path) -> PathBuf {
        match self.scope {
            SearchScope::CurrentFolder => current_dir.to_path_buf(),
            SearchScope::Everywhere => dirs::home_dir().unwrap_or_else(|| current_dir.to_path_buf()),
        }
    }

    pub fn matches_entry(
        &self,
        entry: &FileEntry,
        now: SystemTime,
        metadata_store: Option<&MetadataStore>,
        tag_store: Option<&TagStore>,
    ) -> bool {
        if !self.category.matches_entry(entry) {
            return false;
        }
        if let Some(min_sz) = self.min_size_bytes
            && (entry.is_dir || entry.size < min_sz)
        {
            return false;
        }
        if let Some(max_sz) = self.max_size_bytes
            && (entry.is_dir || entry.size > max_sz)
        {
            return false;
        }
        if let Some(max_days) = self.max_age_days {
            let max_age = Duration::from_secs(u64::from(max_days).saturating_mul(86_400));
            let Some(mtime) = entry.modified else {
                return false;
            };
            let age = now.duration_since(mtime).unwrap_or(Duration::ZERO);
            if age > max_age {
                return false;
            }
        }
        if let Some(min_r) = self.min_rating
            && min_r > 0
        {
            let rating = metadata_store
                .map(|m| m.get_rating(&entry.path))
                .unwrap_or_else(|| MetadataStore::default().get_rating(&entry.path));
            if rating < min_r {
                return false;
            }
        }
        if let Some(ref tag_name) = self.tag {
            let trimmed = tag_name.trim();
            if !trimmed.is_empty() {
                let Some(tags) = tag_store else {
                    return false;
                };
                if !tags.has_tag(&entry.path, trimmed) {
                    return false;
                }
            }
        }
        true
    }
}

/// Bounded recursive filename + facet search inside `root`, returning `(matches, truncated)`.
/// Allows empty `query` when at least one facet filter is active.
pub(crate) fn search_recursive_faceted_with_truncated(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    facets: &SearchFacets,
    metadata_store: Option<&MetadataStore>,
    tag_store: Option<&TagStore>,
) -> (Vec<FileEntry>, bool) {
    let q = query.trim().to_lowercase();
    if (q.is_empty() && facets.is_default()) || max_results == 0 || fs_ops::is_pseudo_fs_path(root)
    {
        return (Vec::new(), false);
    }

    let root_is_gvfs = fs_ops::is_gvfs_path(root);
    let now = SystemTime::now();
    let mut results = Vec::new();
    let mut truncated = false;
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Ok(root_meta) = fs::symlink_metadata(root)
        && let Some(key) = fs_ops::dir_cycle_key(root, &root_meta)
    {
        visited_dirs.insert(key);
    }
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    const MAX_VISITED: usize = 25_000;

    while let Some(dir) = stack.pop() {
        if results.len() >= max_results || visited >= MAX_VISITED {
            truncated = true;
            break;
        }
        if fs_ops::is_pseudo_fs_path(&dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            visited += 1;
            if visited > MAX_VISITED || results.len() >= max_results {
                truncated = true;
                break;
            }
            let path = entry.path();
            if (!root_is_gvfs && fs_ops::is_gvfs_path(&path)) || fs_ops::is_pseudo_fs_path(&path) {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !include_hidden && fs_ops::is_hidden_entry(&name, None) {
                continue;
            }
            let sym_meta = fs::symlink_metadata(&path).ok();
            #[cfg(windows)]
            if !include_hidden && fs_ops::is_hidden_entry(&name, sym_meta.as_ref()) {
                continue;
            }
            let is_symlink = sym_meta
                .as_ref()
                .is_some_and(|m| m.file_type().is_symlink());
            let is_link_or_junction = sym_meta
                .as_ref()
                .is_some_and(fs_ops::is_symlink_or_junction);
            let meta = if is_symlink {
                fs::metadata(&path).ok().or(sym_meta)
            } else {
                sym_meta
            };
            let (is_dir, size, modified, mode) = match meta.as_ref() {
                Some(m) => {
                    #[cfg(unix)]
                    let mode = m.permissions().mode();
                    #[cfg(not(unix))]
                    let mode = if m.permissions().readonly() { 0o444 } else { 0o644 };
                    (
                        m.is_dir(),
                        if m.is_dir() { 0 } else { m.len() },
                        m.modified().ok(),
                        mode,
                    )
                }
                None => (false, 0, None, 0),
            };
            if is_dir
                && !is_link_or_junction
                && meta
                    .as_ref()
                    .and_then(|m| fs_ops::dir_cycle_key(&path, m))
                    .is_none_or(|k| visited_dirs.insert(k))
            {
                stack.push(path.clone());
            }
            if !q.is_empty() && !name.to_lowercase().contains(&q) {
                continue;
            }
            let candidate = FileEntry {
                path,
                name,
                is_dir,
                is_symlink,
                size,
                modified,
                mode,
            };
            if facets.matches_entry(&candidate, now, metadata_store, tag_store) {
                results.push(candidate);
            }
        }
    }
    (results, truncated)
}

/// Bounded recursive filename + facet search inside `root`.
/// Allows empty `query` when at least one facet filter is active.
#[cfg(test)]
pub fn search_recursive_faceted(
    root: &Path,
    query: &str,
    include_hidden: bool,
    max_results: usize,
    facets: &SearchFacets,
    metadata_store: Option<&MetadataStore>,
    tag_store: Option<&TagStore>,
) -> Vec<FileEntry> {
    search_recursive_faceted_with_truncated(
        root,
        query,
        include_hidden,
        max_results,
        facets,
        metadata_store,
        tag_store,
    )
    .0
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SearchMode {
    Filename,
    Content,
}

#[derive(Clone, Debug)]
pub enum SearchOutput {
    Filenames(Vec<FileEntry>),
    Contents(Vec<ContentMatch>),
}

#[derive(Clone, Debug)]
pub struct SearchResult {
    pub generation: u64,
    pub query: String,
    pub output: SearchOutput,
    pub truncated: bool,
}

struct SearchJob {
    generation: u64,
    root: PathBuf,
    query: String,
    mode: SearchMode,
    include_hidden: bool,
    max_results: usize,
    facets: SearchFacets,
    metadata_store: Option<MetadataStore>,
    tag_store: Option<TagStore>,
}

struct SearchQueueState {
    latest: Option<SearchJob>,
    latest_gen: u64,
    shutdown: bool,
}

/// Non-blocking background search worker supporting both recursive filename search
/// and file-content search with generation tracking.
pub struct SearchWorker {
    queue: Arc<(Mutex<SearchQueueState>, Condvar)>,
    tx: Sender<SearchResult>,
    repaint_ctx: egui::Context,
    started: std::sync::atomic::AtomicBool,
    rx: Receiver<SearchResult>,
}

impl SearchWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let queue = Arc::new((
            Mutex::new(SearchQueueState {
                latest: None,
                latest_gen: 0,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx): (Sender<SearchResult>, Receiver<SearchResult>) = mpsc::channel();
        Self {
            queue,
            tx,
            repaint_ctx,
            started: std::sync::atomic::AtomicBool::new(false),
            rx,
        }
    }

    fn ensure_started(&self) {
        if !self.started.swap(true, std::sync::atomic::Ordering::AcqRel) {
            let worker_queue = Arc::clone(&self.queue);
            let tx = self.tx.clone();
            let repaint_ctx = self.repaint_ctx.clone();
            let _ = thread::Builder::new()
                .name("nautix-search".to_string())
                .spawn(move || {
                    search_worker_loop(worker_queue, tx, repaint_ctx);
                });
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search_faceted(
        &self,
        generation: u64,
        root: PathBuf,
        query: String,
        mode: SearchMode,
        include_hidden: bool,
        max_results: usize,
        facets: SearchFacets,
        metadata_store: Option<MetadataStore>,
        tag_store: Option<TagStore>,
    ) {
        self.ensure_started();
        let (lock, cvar) = &*self.queue;
        let Ok(mut state) = lock.lock() else {
            return;
        };
        if generation < state.latest_gen {
            return;
        }
        state.latest_gen = generation;
        state.latest = Some(SearchJob {
            generation,
            root,
            query,
            mode,
            include_hidden,
            max_results,
            facets,
            metadata_store,
            tag_store,
        });
        cvar.notify_one();
    }

    /// Returns the newest completed search result if any arrived since the last poll.
    pub fn poll(&self) -> Option<SearchResult> {
        let mut latest = None;
        while let Ok(res) = self.rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

impl Drop for SearchWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            cvar.notify_all();
        }
    }
}

fn search_worker_loop(
    queue: Arc<(Mutex<SearchQueueState>, Condvar)>,
    tx: Sender<SearchResult>,
    repaint_ctx: egui::Context,
) {
    let (lock, cvar) = &*queue;
    loop {
        let job = {
            let Ok(mut state) = lock.lock() else {
                return;
            };
            while state.latest.is_none() && !state.shutdown {
                let Ok(guard) = cvar.wait(state) else {
                    return;
                };
                state = guard;
            }
            if state.shutdown {
                return;
            }
            match state.latest.take() {
                Some(j) => j,
                None => continue,
            }
        };

        let (output, truncated) = match job.mode {
            SearchMode::Filename => {
                let effective_root = job.facets.resolve_root(&job.root);
                let (matches, trunc) = if job.facets.is_default() {
                    fs_ops::search_recursive_with_truncated(
                        &effective_root,
                        &job.query,
                        job.include_hidden,
                        job.max_results,
                    )
                } else {
                    search_recursive_faceted_with_truncated(
                        &effective_root,
                        &job.query,
                        job.include_hidden,
                        job.max_results,
                        &job.facets,
                        job.metadata_store.as_ref(),
                        job.tag_store.as_ref(),
                    )
                };
                (SearchOutput::Filenames(matches), trunc)
            }
            SearchMode::Content => {
                let effective_root = job.facets.resolve_root(&job.root);
                let matches = content_search::search_file_contents(
                    &effective_root,
                    &job.query,
                    job.include_hidden,
                    job.max_results,
                );
                let trunc = matches.len() >= job.max_results;
                (SearchOutput::Contents(matches), trunc)
            }
        };

        let is_stale = lock
            .lock()
            .ok()
            .is_some_and(|s| s.latest_gen > job.generation);
        if is_stale {
            continue;
        }

        let res = SearchResult {
            generation: job.generation,
            query: job.query,
            output,
            truncated,
        };

        if tx.send(res).is_err() {
            return;
        }
        repaint_ctx.request_repaint();
    }
}

/// Fast, naturally sorted list of subdirectories under `parent` (capped at `limit`)
/// for breadcrumb sibling-folder dropdown menus.
pub fn list_sibling_subdirs(parent: &Path, show_hidden: bool, limit: usize) -> Vec<(String, PathBuf)> {
    if limit == 0 || fs_ops::is_gvfs_path(parent) {
        return Vec::new();
    }

    let Ok(read_dir) = fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut dirs = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && fs_ops::is_hidden_entry(&name, None) {
            continue;
        }
        #[cfg(windows)]
        if !show_hidden && fs_ops::is_hidden_entry(&name, entry.metadata().ok().as_ref()) {
            continue;
        }

        let path = entry.path();
        if fs_ops::is_gvfs_path(&path) {
            continue;
        }
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_dir()),
            _ => false,
        };

        if is_dir {
            dirs.push((name, path));
        }
    }

    dirs.sort_by(|(a, _), (b, _)| fs_ops::compare_natural_ci(a, b));
    dirs.truncate(limit);
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(prefix: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("nautix_{prefix}_{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn dir_loader_async_loads_2000_files() {
        let dir = unique_temp_dir("dir_loader_2000");
        for i in 0..2000 {
            let p = dir.join(format!("file_{i:04}.txt"));
            fs::File::create(&p).unwrap();
        }

        let worker = DirLoaderWorker::spawn(egui::Context::default());
        worker.request(DirLoadRequest {
            generation: 1,
            pane_key: 0,
            tab_id: 42,
            dir: dir.clone(),
            show_hidden: false,
            filter: String::new(),
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            sort_opts: SortOptions::default(),
        });

        let deadline = Instant::now() + Duration::from_secs(10);
        let mut received = None;
        while Instant::now() < deadline {
            let mut batch = worker.drain();
            if let Some(res) = batch.pop() {
                received = Some(res);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        let res = received.expect("DirLoaderWorker should return result within timeout");
        assert_eq!(res.generation, 1);
        assert_eq!(res.pane_key, 0);
        assert_eq!(res.tab_id, 42);
        assert_eq!(res.dir, dir);
        let entries = res.entries.expect("directory read should succeed");
        assert_eq!(entries.len(), 2000);
        assert_eq!(entries[0].name, "file_0000.txt");
        assert_eq!(entries[1999].name, "file_1999.txt");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_loader_supersedes_stale_requests_for_same_tab() {
        let dir_a = unique_temp_dir("dir_loader_stale_a");
        let dir_b = unique_temp_dir("dir_loader_stale_b");
        for i in 0..300 {
            fs::File::create(dir_a.join(format!("a_{i:03}.txt"))).unwrap();
        }
        fs::File::create(dir_b.join("final_winner.txt")).unwrap();

        let worker = DirLoaderWorker::spawn(egui::Context::default());

        // Rapidly queue generations 1..=25 for the same (pane_key, tab_id).
        for gen_id in 1..=24 {
            worker.request(DirLoadRequest {
                generation: gen_id,
                pane_key: 1,
                tab_id: 7,
                dir: dir_a.clone(),
                show_hidden: false,
                filter: String::new(),
                sort_col: SortColumn::Name,
                sort_order: SortOrder::Asc,
                sort_opts: SortOptions::default(),
            });
        }
        worker.request(DirLoadRequest {
            generation: 25,
            pane_key: 1,
            tab_id: 7,
            dir: dir_b.clone(),
            show_hidden: false,
            filter: String::new(),
            sort_col: SortColumn::Name,
            sort_order: SortOrder::Asc,
            sort_opts: SortOptions::default(),
        });

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut all_results = Vec::new();
        while Instant::now() < deadline {
            all_results.extend(worker.drain());
            if all_results.iter().any(|r| r.generation == 25) {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }

        // Far fewer than 25 results should be delivered due to deduplication, and gen 25 must arrive last.
        assert!(all_results.len() < 25);
        let last = all_results.last().expect("final generation should arrive");
        assert_eq!(last.generation, 25);
        assert_eq!(last.dir, dir_b);
        let entries = last.entries.as_ref().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].name, "final_winner.txt");

        let _ = fs::remove_dir_all(&dir_a);
        let _ = fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn search_worker_runs_filename_and_content_searches() {
        let dir = unique_temp_dir("search_worker");
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("alpha_notes.txt"), "hello nautix async search\nsecond line\n").unwrap();
        fs::write(dir.join("beta.rs"), "fn main() { /* needle_token */ }\n").unwrap();

        let worker = SearchWorker::spawn(egui::Context::default());

        // 1. Filename search
        worker.search_faceted(
            1,
            dir.clone(),
            "alpha".into(),
            SearchMode::Filename,
            false,
            50,
            SearchFacets::default(),
            None,
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut res1 = None;
        while Instant::now() < deadline {
            if let Some(r) = worker.poll() {
                res1 = Some(r);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let res1 = res1.expect("filename search should complete");
        assert_eq!(res1.generation, 1);
        match res1.output {
            SearchOutput::Filenames(files) => {
                assert_eq!(files.len(), 1);
                assert_eq!(files[0].name, "alpha_notes.txt");
            }
            _ => panic!("expected Filenames output"),
        }

        // 2. Content search
        worker.search_faceted(
            2,
            dir.clone(),
            "needle_token".into(),
            SearchMode::Content,
            false,
            50,
            SearchFacets::default(),
            None,
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut res2 = None;
        while Instant::now() < deadline {
            if let Some(r) = worker.poll() {
                res2 = Some(r);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let res2 = res2.expect("content search should complete");
        assert_eq!(res2.generation, 2);
        match res2.output {
            SearchOutput::Contents(matches) => {
                assert_eq!(matches.len(), 1);
                assert_eq!(matches[0].line_number, 1);
                assert!(matches[0].snippet.contains("needle_token"));
            }
            _ => panic!("expected Contents output"),
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_sibling_subdirs_filters_hidden_sorts_naturally_and_caps_limit() {
        let dir = unique_temp_dir("sibling_subdirs");
        for name in [".hidden_dir", "dir10", "dir2", "Alpha", "beta", "dir1"] {
            fs::create_dir_all(dir.join(name)).unwrap();
        }
        // Regular file should never be included.
        fs::write(dir.join("not_a_dir.txt"), "hi").unwrap();

        let visible = list_sibling_subdirs(&dir, false, 80);
        let names: Vec<&str> = visible.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(names, vec!["Alpha", "beta", "dir1", "dir2", "dir10"]);

        let with_hidden = list_sibling_subdirs(&dir, true, 80);
        assert!(with_hidden.iter().any(|(n, _)| n == ".hidden_dir"));
        assert_eq!(with_hidden.len(), 6);

        let capped = list_sibling_subdirs(&dir, false, 3);
        let capped_names: Vec<&str> = capped.iter().map(|(n, _)| n.as_str()).collect();
        assert_eq!(capped_names, vec!["Alpha", "beta", "dir1"]);

        assert!(list_sibling_subdirs(&dir, false, 0).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dir_loader_cancel_tab_evicts_and_bounds_latest_gen() {
        let dir = unique_temp_dir("evict");
        let worker = DirLoaderWorker::spawn(egui::Context::default());
        for tab_id in 1..=300u64 {
            worker.request(DirLoadRequest {
                generation: tab_id,
                pane_key: 0,
                tab_id,
                dir: dir.clone(),
                show_hidden: false,
                filter: String::new(),
                sort_col: SortColumn::Name,
                sort_order: SortOrder::Asc,
                sort_opts: SortOptions::default(),
            });
        }
        assert!(
            worker.tracked_gen_count() <= MAX_LATEST_GEN_ENTRIES,
            "latest_gen must stay bounded"
        );
        worker.cancel_tab(0, 300);
        assert!(!worker.latest_gen.lock().unwrap().contains_key(&(0, 300)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn faceted_search_filters_by_category_size_rating_and_tag() {
        let dir = unique_temp_dir("faceted");
        let img = dir.join("vacation.png");
        let tiny_img = dir.join("icon.png");
        let doc = dir.join("report.md");
        fs::write(&img, vec![0u8; 4096]).unwrap();
        fs::write(&tiny_img, vec![0u8; 16]).unwrap();
        fs::write(&doc, b"# Notes").unwrap();

        let mut meta = MetadataStore::default();
        meta.set_sidecar_rating(&img, 8);
        meta.set_sidecar_rating(&tiny_img, 4);

        let mut tags = TagStore::default();
        tags.toggle_tag(&img, "Favorites", crate::tags::TagColor::Blue);

        // Filter: Images >= 1024 bytes, >= 4 stars (8), tagged "Favorites", empty query
        let facets = SearchFacets {
            scope: SearchScope::CurrentFolder,
            category: SearchFileCategory::Images,
            min_size_bytes: Some(1024),
            max_size_bytes: Some(10_000),
            max_age_days: Some(2),
            min_rating: Some(crate::metadata::stars_to_baloo(4)),
            tag: Some("Favorites".to_owned()),
        };

        let hits = search_recursive_faceted(&dir, "", false, 50, &facets, Some(&meta), Some(&tags));
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, img);

        // Changing tag to missing tag yields 0 results
        let mut miss_facets = facets.clone();
        miss_facets.tag = Some("NonExistent".to_owned());
        let miss = search_recursive_faceted(&dir, "", false, 50, &miss_facets, Some(&meta), Some(&tags));
        assert!(miss.is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_sibling_subdirs_and_search_skip_gvfs_and_symlink_cycles() {
        assert!(list_sibling_subdirs(Path::new("/run/user/1000/gvfs/mtp:host=x"), false, 10).is_empty());
        let dir = unique_temp_dir("cycle_guard");
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("target_item.txt"), b"found").unwrap();
        #[cfg(unix)]
        let _ = std::os::unix::fs::symlink(&dir, sub.join("loop_back"));
        let hits = search_recursive_faceted(
            &dir,
            "target_item",
            false,
            20,
            &SearchFacets::default(),
            None,
            None,
        );
        assert_eq!(hits.len(), 1);
        let fs_hits = fs_ops::search_recursive(&dir, "target_item", false, 20);
        assert_eq!(fs_hits.len(), 1);
        assert!(fs_ops::search_recursive(Path::new("/run/user/1000/gvfs/sftp:host=x"), "a", false, 10).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_faceted_and_worker_report_truncation_and_skip_pseudo_fs() {
        #[cfg(unix)]
        {
            let (proc_hits, proc_trunc) = search_recursive_faceted_with_truncated(
                Path::new("/proc"),
                "stat",
                false,
                10,
                &SearchFacets::default(),
                None,
                None,
            );
            assert!(proc_hits.is_empty());
            assert!(!proc_trunc);
        }

        let dir = unique_temp_dir("faceted_trunc");
        for i in 0..4 {
            fs::write(dir.join(format!("item_{i}.txt")), b"data").unwrap();
        }
        let (capped, truncated) = search_recursive_faceted_with_truncated(
            &dir,
            "item_",
            false,
            2,
            &SearchFacets::default(),
            None,
            None,
        );
        assert_eq!(capped.len(), 2);
        assert!(truncated, "exceeding max_results must report truncated=true");

        let worker = SearchWorker::spawn(egui::Context::default());
        worker.search_faceted(
            1,
            dir.clone(),
            "item_".to_owned(),
            SearchMode::Filename,
            false,
            2,
            SearchFacets::default(),
            None,
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut res = None;
        while Instant::now() < deadline {
            if let Some(r) = worker.poll() {
                res = Some(r);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let res = res.expect("search worker did not return result");
        assert!(res.truncated, "SearchResult.truncated must be true when capped");

        let _ = fs::remove_dir_all(&dir);
    }
}
