use std::cmp::Ordering;
use std::collections::{HashMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;

use crate::content_search::{self, ContentMatch};
use crate::fs_ops::{self, FileEntry, SortColumn, SortOptions, SortOrder};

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

struct DirQueueState {
    pending: HashMap<(u8, u64), DirLoadRequest>,
    order: VecDeque<(u8, u64)>,
    latest_gen: HashMap<(u8, u64), u64>,
    shutdown: bool,
}

/// Non-blocking background directory loader that deduplicates queued requests per
/// `(pane_key, tab_id)` so rapid folder navigation skips stale intermediate reads.
pub struct DirLoaderWorker {
    queue: Arc<(Mutex<DirQueueState>, Condvar)>,
    rx: Receiver<DirLoadResult>,
}

impl DirLoaderWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let queue = Arc::new((
            Mutex::new(DirQueueState {
                pending: HashMap::new(),
                order: VecDeque::new(),
                latest_gen: HashMap::new(),
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let (tx, rx): (Sender<DirLoadResult>, Receiver<DirLoadResult>) = mpsc::channel();
        let worker_queue = Arc::clone(&queue);

        let _ = thread::Builder::new()
            .name("rust-fm-dir-loader".to_string())
            .spawn(move || {
                dir_loader_loop(worker_queue, tx, repaint_ctx);
            });

        Self { queue, rx }
    }

    pub fn request(&self, req: DirLoadRequest) {
        let (lock, cvar) = &*self.queue;
        let Ok(mut state) = lock.lock() else {
            return;
        };

        let key = (req.pane_key, req.tab_id);
        if let Some(&prev_gen) = state.latest_gen.get(&key)
            && req.generation < prev_gen
        {
            return;
        }
        state.latest_gen.insert(key, req.generation);

        if !state.pending.contains_key(&key) {
            state.order.push_back(key);
        }
        state.pending.insert(key, req);
        cvar.notify_one();
    }

    pub fn drain(&self) -> Vec<DirLoadResult> {
        let mut results = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            results.push(res);
        }
        results
    }
}

impl Drop for DirLoaderWorker {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.queue;
        if let Ok(mut state) = lock.lock() {
            state.shutdown = true;
            cvar.notify_all();
        }
    }
}

fn dir_loader_loop(
    queue: Arc<(Mutex<DirQueueState>, Condvar)>,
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

        let is_stale = lock
            .lock()
            .ok()
            .and_then(|s| s.latest_gen.get(&(req.pane_key, req.tab_id)).copied())
            .is_some_and(|latest| latest > req.generation);

        if is_stale {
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
}

struct SearchJob {
    generation: u64,
    root: PathBuf,
    query: String,
    mode: SearchMode,
    include_hidden: bool,
    max_results: usize,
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
        let worker_queue = Arc::clone(&queue);

        let _ = thread::Builder::new()
            .name("rust-fm-search".to_string())
            .spawn(move || {
                search_worker_loop(worker_queue, tx, repaint_ctx);
            });

        Self { queue, rx }
    }

    pub fn search(
        &self,
        generation: u64,
        root: PathBuf,
        query: String,
        mode: SearchMode,
        include_hidden: bool,
        max_results: usize,
    ) {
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

        let output = match job.mode {
            SearchMode::Filename => {
                let matches = fs_ops::search_recursive(
                    &job.root,
                    &job.query,
                    job.include_hidden,
                    job.max_results,
                );
                SearchOutput::Filenames(matches)
            }
            SearchMode::Content => {
                let matches = content_search::search_file_contents(
                    &job.root,
                    &job.query,
                    job.include_hidden,
                    job.max_results,
                );
                SearchOutput::Contents(matches)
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
    if limit == 0 {
        return Vec::new();
    }

    let Ok(read_dir) = fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut dirs = Vec::new();
    for entry in read_dir.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }

        let path = entry.path();
        let is_dir = match entry.file_type() {
            Ok(ft) if ft.is_dir() => true,
            Ok(ft) if ft.is_symlink() => fs::metadata(&path).is_ok_and(|m| m.is_dir()),
            _ => false,
        };

        if is_dir {
            dirs.push((name, path));
        }
    }

    dirs.sort_by(|(a, _), (b, _)| natural_cmp_ci(a, b).then_with(|| a.cmp(b)));
    dirs.truncate(limit);
    dirs
}

fn natural_cmp_ci(a: &str, b: &str) -> Ordering {
    let mut ia = a.chars().peekable();
    let mut ib = b.chars().peekable();

    loop {
        match (ia.peek(), ib.peek()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(&ca), Some(&cb)) => {
                if ca.is_ascii_digit() && cb.is_ascii_digit() {
                    let mut na = String::new();
                    while let Some(&c) = ia.peek() {
                        if c.is_ascii_digit() {
                            na.push(c);
                            ia.next();
                        } else {
                            break;
                        }
                    }
                    let mut nb = String::new();
                    while let Some(&c) = ib.peek() {
                        if c.is_ascii_digit() {
                            nb.push(c);
                            ib.next();
                        } else {
                            break;
                        }
                    }
                    let ta = na.trim_start_matches('0');
                    let tb = nb.trim_start_matches('0');
                    let ord = ta
                        .len()
                        .cmp(&tb.len())
                        .then_with(|| ta.cmp(tb))
                        .then_with(|| na.len().cmp(&nb.len()));
                    if ord != Ordering::Equal {
                        return ord;
                    }
                } else {
                    let la = ca.to_ascii_lowercase();
                    let lb = cb.to_ascii_lowercase();
                    ia.next();
                    ib.next();
                    let ord = la.cmp(&lb);
                    if ord != Ordering::Equal {
                        return ord;
                    }
                }
            }
        }
    }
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
        let dir = std::env::temp_dir().join(format!("rust_fm_{prefix}_{nanos}"));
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
        fs::write(sub.join("alpha_notes.txt"), "hello rust-fm async search\nsecond line\n").unwrap();
        fs::write(dir.join("beta.rs"), "fn main() { /* needle_token */ }\n").unwrap();

        let worker = SearchWorker::spawn(egui::Context::default());

        // 1. Filename search
        worker.search(1, dir.clone(), "alpha".into(), SearchMode::Filename, false, 50);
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
        worker.search(
            2,
            dir.clone(),
            "needle_token".into(),
            SearchMode::Content,
            false,
            50,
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
}
