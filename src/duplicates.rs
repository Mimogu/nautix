use std::collections::HashMap;
#[cfg(any(unix, windows))]
use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::fs_ops;

const PARTIAL_CHUNK_BYTES: usize = 4096;
const MAX_VISITED_ENTRIES: usize = 500_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateGroup {
    pub size: u64,
    pub sha256: String,
    pub paths: Vec<PathBuf>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DuplicateScanResult {
    pub root: PathBuf,
    pub scanned_files: usize,
    pub groups: Vec<DuplicateGroup>,
    pub reclaimable_bytes: u64,
    pub cancelled: bool,
}

struct ScanJob {
    generation: u64,
    root: PathBuf,
    include_hidden: bool,
    cancel: Arc<AtomicBool>,
}

struct LazyDupState {
    req_tx: Sender<ScanJob>,
    handle: thread::JoinHandle<()>,
}

pub struct DuplicateWorker {
    repaint_ctx: egui::Context,
    res_tx: Sender<(u64, DuplicateScanResult)>,
    res_rx: Receiver<(u64, DuplicateScanResult)>,
    latest_gen: Arc<AtomicU64>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    state: Mutex<Option<LazyDupState>>,
}

impl Drop for DuplicateWorker {
    fn drop(&mut self) {
        self.cancel();
        if let Ok(mut guard) = self.state.lock()
            && let Some(st) = guard.take()
        {
            drop(st.req_tx);
            let _ = st.handle.join();
        }
    }
}

impl DuplicateWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (res_tx, res_rx) = mpsc::channel::<(u64, DuplicateScanResult)>();
        Self {
            repaint_ctx,
            res_tx,
            res_rx,
            latest_gen: Arc::new(AtomicU64::new(0)),
            active_cancel: Arc::new(Mutex::new(None)),
            state: Mutex::new(None),
        }
    }

    pub fn scan(&self, root: PathBuf, include_hidden: bool) {
        let generation = self.latest_gen.fetch_add(1, Ordering::SeqCst) + 1;
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if state.is_none() {
            let (req_tx, req_rx) = mpsc::channel::<ScanJob>();
            let res_tx = self.res_tx.clone();
            let worker_gen = Arc::clone(&self.latest_gen);
            let repaint_ctx = self.repaint_ctx.clone();
            if let Ok(handle) = thread::Builder::new()
                .name("nautix-duplicates".to_owned())
                .spawn(move || {
                    while let Ok(mut job) = req_rx.recv() {
                        while let Ok(newer) = req_rx.try_recv() {
                            job = newer;
                        }
                        if worker_gen.load(Ordering::SeqCst) != job.generation {
                            continue;
                        }
                        let result =
                            scan_duplicates_sync(&job.root, job.include_hidden, &job.cancel);
                        // Discard stale results if a newer scan superseded this generation.
                        if worker_gen.load(Ordering::SeqCst) != job.generation {
                            continue;
                        }
                        if res_tx.send((job.generation, result)).is_err() {
                            break;
                        }
                        repaint_ctx.request_repaint();
                    }
                })
            {
                *state = Some(LazyDupState { req_tx, handle });
            }
        }
        if let Some(st) = state.as_ref() {
            let _ = st.req_tx.send(ScanJob {
                generation,
                root,
                include_hidden,
                cancel,
            });
        }
    }

    pub fn cancel(&self) {
        if let Ok(guard) = self.active_cancel.lock()
            && let Some(flag) = guard.as_ref()
        {
            flag.store(true, Ordering::Relaxed);
        }
    }

    pub fn poll(&self) -> Option<DuplicateScanResult> {
        let current = self.latest_gen.load(Ordering::SeqCst);
        let mut latest = None;
        while let Ok((generation, res)) = self.res_rx.try_recv() {
            if generation == current {
                latest = Some(res);
            }
        }
        latest
    }
}

fn is_pseudo_fs_path(path: &Path) -> bool {
    path == Path::new("/proc")
        || path.starts_with("/proc/")
        || path == Path::new("/sys")
        || path.starts_with("/sys/")
        || path == Path::new("/dev")
        || path.starts_with("/dev/")
}

#[cfg(unix)]
fn file_id(_path: &Path, meta: &fs::Metadata) -> Option<(u64, u64)> {
    Some((meta.dev(), meta.ino()))
}

#[cfg(windows)]
fn file_id(path: &Path, _meta: &fs::Metadata) -> Option<(u64, u64)> {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    const FILE_READ_ATTRIBUTES: u32 = 0x0080;
    const FILE_SHARE_ALL: u32 = 0x0001 | 0x0002 | 0x0004;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;

    #[repr(C)]
    struct ByHandleFileInformation {
        _file_attributes: u32,
        _creation_time: [u32; 2],
        _last_access_time: [u32; 2],
        _last_write_time: [u32; 2],
        volume_serial_number: u32,
        _file_size_high: u32,
        _file_size_low: u32,
        _number_of_links: u32,
        file_index_high: u32,
        file_index_low: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetFileInformationByHandle(
            h_file: *mut std::ffi::c_void,
            lp_file_information: *mut ByHandleFileInformation,
        ) -> i32;
    }

    let file = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .share_mode(FILE_SHARE_ALL)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;

    let mut info = std::mem::MaybeUninit::<ByHandleFileInformation>::zeroed();
    // SAFETY: `file` holds a valid open Win32 handle and `info` points to aligned writable storage.
    let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) };
    if ok == 0 {
        return None;
    }
    // SAFETY: `GetFileInformationByHandle` succeeded and initialized `info`.
    let info = unsafe { info.assume_init() };
    let file_index = (u64::from(info.file_index_high) << 32) | u64::from(info.file_index_low);
    Some((u64::from(info.volume_serial_number), file_index))
}

/// 3-stage duplicate file finder:
/// 1. Group regular non-empty files by exact byte size (skipping symlinks and GVFS/pseudo-FS).
/// 2. For size buckets with >= 2 files, compute a fast first-4KiB + last-4KiB fingerprint.
/// 3. Confirm exact duplicates using cancellable full SHA-256 (`checksum::sha256_file_with_cancel`).
pub fn scan_duplicates_sync(
    root: &Path,
    include_hidden: bool,
    cancel: &AtomicBool,
) -> DuplicateScanResult {
    scan_duplicates_sync_with_cap(root, include_hidden, cancel, MAX_VISITED_ENTRIES)
}

fn scan_duplicates_sync_with_cap(
    root: &Path,
    include_hidden: bool,
    cancel: &AtomicBool,
    max_visited_entries: usize,
) -> DuplicateScanResult {
    if fs_ops::is_gvfs_path(root) || is_pseudo_fs_path(root) {
        return DuplicateScanResult {
            root: root.to_path_buf(),
            scanned_files: 0,
            groups: Vec::new(),
            reclaimable_bytes: 0,
            cancelled: false,
        };
    }

    let mut size_buckets: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    #[cfg(any(unix, windows))]
    let mut seen_file_ids: HashSet<(u64, u64)> = HashSet::new();
    #[cfg(any(unix, windows))]
    let mut seen_dir_ids: HashSet<(u64, u64)> = HashSet::new();
    let mut scanned_files = 0usize;
    let mut visited = 0usize;

    #[cfg(any(unix, windows))]
    if let Ok(root_meta) = fs::metadata(root)
        && let Some(id) = file_id(root, &root_meta)
    {
        seen_dir_ids.insert(id);
    }

    // Stage 1: walk directory tree and group by byte size.
    let mut stack = vec![root.to_path_buf()];
    'walk: while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return DuplicateScanResult {
                root: root.to_path_buf(),
                scanned_files,
                groups: Vec::new(),
                reclaimable_bytes: 0,
                cancelled: true,
            };
        }
        if visited >= max_visited_entries {
            break 'walk;
        }
        if fs_ops::is_gvfs_path(&dir) || is_pseudo_fs_path(&dir) {
            continue;
        }

        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) {
                return DuplicateScanResult {
                    root: root.to_path_buf(),
                    scanned_files,
                    groups: Vec::new(),
                    reclaimable_bytes: 0,
                    cancelled: true,
                };
            }
            if visited >= max_visited_entries {
                break 'walk;
            }
            visited += 1;
            let path = entry.path();
            #[cfg(unix)]
            let (is_git, is_hidden) = {
                let Some(name_bytes) = path.file_name().map(|n| n.as_bytes()) else {
                    continue;
                };
                (name_bytes == b".git", name_bytes.starts_with(b"."))
            };
            #[cfg(not(unix))]
            let (is_git, is_hidden) = {
                let Some(name) = path.file_name().map(|n| n.to_string_lossy()) else {
                    continue;
                };
                (name == ".git", name.starts_with('.'))
            };
            if is_git {
                continue;
            }
            if !include_hidden && is_hidden {
                continue;
            }
            if fs_ops::is_gvfs_path(&path) || is_pseudo_fs_path(&path) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                #[cfg(any(unix, windows))]
                {
                    if let Some(id) = file_id(&path, &meta) {
                        if seen_dir_ids.insert(id) {
                            stack.push(path);
                        }
                    } else {
                        stack.push(path);
                    }
                }
                #[cfg(not(any(unix, windows)))]
                {
                    stack.push(path);
                }
            } else if meta.is_file() {
                let len = meta.len();
                if len == 0 {
                    continue;
                }
                // Hardlinks share the same (dev/volume, ino/file_index) and reclaim 0 bytes.
                #[cfg(any(unix, windows))]
                if let Some(id) = file_id(&path, &meta)
                    && !seen_file_ids.insert(id)
                {
                    continue;
                }
                scanned_files += 1;
                size_buckets.entry(len).or_default().push(path);
            }
        }
    }

    // Stage 2 & Stage 3: partial fingerprint -> full SHA-256.
    let mut groups: Vec<DuplicateGroup> = Vec::new();
    for (size, paths) in size_buckets {
        if paths.len() < 2 {
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return DuplicateScanResult {
                root: root.to_path_buf(),
                scanned_files,
                groups: Vec::new(),
                reclaimable_bytes: 0,
                cancelled: true,
            };
        }

        let mut partial_buckets: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for p in paths {
            if cancel.load(Ordering::Relaxed) {
                return DuplicateScanResult {
                    root: root.to_path_buf(),
                    scanned_files,
                    groups: Vec::new(),
                    reclaimable_bytes: 0,
                    cancelled: true,
                };
            }
            if let Some(fp) = partial_fingerprint(&p, size) {
                partial_buckets.entry(fp).or_default().push(p);
            }
        }

        for (_, candidates) in partial_buckets {
            if candidates.len() < 2 {
                continue;
            }
            let mut full_buckets: HashMap<String, Vec<PathBuf>> = HashMap::new();
            for p in candidates {
                if cancel.load(Ordering::Relaxed) {
                    return DuplicateScanResult {
                        root: root.to_path_buf(),
                        scanned_files,
                        groups: Vec::new(),
                        reclaimable_bytes: 0,
                        cancelled: true,
                    };
                }
                match crate::checksum::sha256_file_with_cancel(&p, cancel) {
                    Ok(hash) => {
                        full_buckets.entry(hash).or_default().push(p);
                    }
                    Err(_) if cancel.load(Ordering::Relaxed) => {
                        return DuplicateScanResult {
                            root: root.to_path_buf(),
                            scanned_files,
                            groups: Vec::new(),
                            reclaimable_bytes: 0,
                            cancelled: true,
                        };
                    }
                    Err(_) => {}
                }
            }
            for (sha256, mut dup_paths) in full_buckets {
                if dup_paths.len() < 2 {
                    continue;
                }
                dup_paths.sort();
                groups.push(DuplicateGroup {
                    size,
                    sha256,
                    paths: dup_paths,
                });
            }
        }
    }

    groups.sort_by(|a, b| {
        let a_reclaim = a.size.saturating_mul((a.paths.len() as u64).saturating_sub(1));
        let b_reclaim = b.size.saturating_mul((b.paths.len() as u64).saturating_sub(1));
        b_reclaim
            .cmp(&a_reclaim)
            .then_with(|| b.size.cmp(&a.size))
            .then_with(|| a.paths.first().cmp(&b.paths.first()))
    });

    let reclaimable_bytes = groups
        .iter()
        .map(|g| g.size.saturating_mul((g.paths.len() as u64).saturating_sub(1)))
        .sum();

    DuplicateScanResult {
        root: root.to_path_buf(),
        scanned_files,
        groups,
        reclaimable_bytes,
        cancelled: false,
    }
}

fn read_exact_or_eof<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn partial_fingerprint(path: &Path, size: u64) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(PARTIAL_CHUNK_BYTES * 2);

    let mut head = [0u8; PARTIAL_CHUNK_BYTES];
    let head_read = read_exact_or_eof(&mut file, &mut head).ok()?;
    buf.extend_from_slice(&head[..head_read]);

    if size > PARTIAL_CHUNK_BYTES as u64 {
        let tail_start = size.saturating_sub(PARTIAL_CHUNK_BYTES as u64);
        file.seek(SeekFrom::Start(tail_start)).ok()?;
        let mut tail = [0u8; PARTIAL_CHUNK_BYTES];
        let tail_read = read_exact_or_eof(&mut file, &mut tail).ok()?;
        buf.extend_from_slice(&tail[..tail_read]);
    }

    Some(crate::checksum::sha256_bytes(&buf))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-dup-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn finds_identical_files_across_subdirs_and_ignores_same_size_different_content() {
        let dir = unique_temp_dir("scan");
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();

        // 3 identical copies of a 16 KiB payload.
        let payload = vec![0x42u8; 16 * 1024];
        let a = dir.join("copy_a.bin");
        let b = sub.join("copy_b.bin");
        let c = sub.join("copy_c.bin");
        fs::write(&a, &payload).unwrap();
        fs::write(&b, &payload).unwrap();
        fs::write(&c, &payload).unwrap();

        // Same size, identical first 4 KiB and last 4 KiB, but different middle byte!
        // Stage 2 matches, Stage 3 (full SHA-256) must exclude it.
        let mut mid_diff = payload.clone();
        mid_diff[8192] = 0x99;
        fs::write(dir.join("mid_diff.bin"), &mid_diff).unwrap();

        // Same size, different start bytes (Stage 2 excludes it).
        let mut head_diff = payload.clone();
        head_diff[0] = 0x11;
        fs::write(dir.join("head_diff.bin"), &head_diff).unwrap();

        // Zero-byte files must never be flagged as duplicates.
        fs::write(dir.join("empty1.txt"), b"").unwrap();
        fs::write(dir.join("empty2.txt"), b"").unwrap();

        // Hidden duplicate should be ignored when include_hidden is false.
        fs::write(dir.join(".hidden_copy.bin"), &payload).unwrap();

        let cancel = AtomicBool::new(false);
        let res = scan_duplicates_sync(&dir, false, &cancel);
        assert!(!res.cancelled);
        assert_eq!(res.groups.len(), 1);
        assert_eq!(res.groups[0].size, 16 * 1024);
        assert_eq!(res.groups[0].paths.len(), 3);
        // 3 copies -> 2 redundant copies reclaimable.
        assert_eq!(res.reclaimable_bytes, 2 * 16 * 1024);

        // With include_hidden = true, all 4 copies are found.
        let res_hidden = scan_duplicates_sync(&dir, true, &cancel);
        assert_eq!(res_hidden.groups.len(), 1);
        assert_eq!(res_hidden.groups[0].paths.len(), 4);
        assert_eq!(res_hidden.reclaimable_bytes, 3 * 16 * 1024);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn respects_cancellation_flag() {
        let dir = unique_temp_dir("cancel");
        fs::write(dir.join("a.txt"), "hello world").unwrap();
        fs::write(dir.join("b.txt"), "hello world").unwrap();

        let cancel = AtomicBool::new(true);
        let res = scan_duplicates_sync(&dir, false, &cancel);
        assert!(res.cancelled);
        assert!(res.groups.is_empty());
        assert_eq!(res.reclaimable_bytes, 0);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn hardlinks_are_deduplicated_and_never_flagged_as_duplicates() {
        let dir = unique_temp_dir("hardlinks");
        let orig = dir.join("original.bin");
        let link = dir.join("hardlink.bin");
        fs::write(&orig, vec![0x7Au8; 4096]).unwrap();
        fs::hard_link(&orig, &link).unwrap();

        let cancel = AtomicBool::new(false);
        let res = scan_duplicates_sync(&dir, false, &cancel);
        assert!(!res.cancelled);
        assert!(
            res.groups.is_empty(),
            "hardlinked inode must not be reported as duplicate: {:?}",
            res.groups
        );
        assert_eq!(res.reclaimable_bytes, 0);
        assert_eq!(res.scanned_files, 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_exact_or_eof_handles_short_reads_and_eintr() {
        struct ShortEintrReader {
            data: Vec<u8>,
            pos: usize,
            step: usize,
        }

        impl Read for ShortEintrReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.step += 1;
                if self.step % 2 == 1 {
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "EINTR"));
                }
                if self.pos >= self.data.len() {
                    return Ok(0);
                }
                let take = (self.data.len() - self.pos).min(3).min(buf.len());
                buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
                self.pos += take;
                Ok(take)
            }
        }

        let payload: Vec<u8> = (0..17u8).collect();
        let mut r = ShortEintrReader {
            data: payload.clone(),
            pos: 0,
            step: 0,
        };
        let mut out = [0u8; 32];
        let n = read_exact_or_eof(&mut r, &mut out).unwrap();
        assert_eq!(n, payload.len());
        assert_eq!(&out[..n], payload.as_slice());
    }

    #[cfg(unix)]
    #[test]
    fn finds_non_utf8_duplicates_and_worker_discards_stale_generations() {
        use std::ffi::OsStr;

        let dir1 = unique_temp_dir("gen1");
        let dir2 = unique_temp_dir("gen2");

        let p1 = dir1.join(OsStr::from_bytes(b"dup_\xff_a.bin"));
        let p2 = dir1.join(OsStr::from_bytes(b"dup_\xfe_b.bin"));
        fs::write(&p1, vec![0x55u8; 8192]).unwrap();
        fs::write(&p2, vec![0x55u8; 8192]).unwrap();

        let cancel = AtomicBool::new(false);
        let res = scan_duplicates_sync(&dir1, false, &cancel);
        assert_eq!(res.groups.len(), 1);
        assert_eq!(res.groups[0].paths.len(), 2);

        // Worker generation filtering: rapid second scan supersedes first scan so only dir2 arrives.
        fs::write(dir2.join("x.bin"), vec![0x33u8; 4096]).unwrap();
        fs::write(dir2.join("y.bin"), vec![0x33u8; 4096]).unwrap();

        let worker = DuplicateWorker::spawn(egui::Context::default());
        worker.scan(dir1.clone(), false);
        worker.scan(dir2.clone(), false);

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut final_res = None;
        while std::time::Instant::now() < deadline {
            if let Some(r) = worker.poll() {
                final_res = Some(r);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        let got = final_res.expect("worker must deliver latest generation result");
        assert_eq!(got.root, dir2);
        assert!(!got.cancelled);
        assert_eq!(got.groups.len(), 1);

        let _ = fs::remove_dir_all(&dir1);
        let _ = fs::remove_dir_all(&dir2);
    }

    #[test]
    fn scan_respects_max_visited_entries_cap() {
        let dir = unique_temp_dir("visited-cap");
        for i in 0..10 {
            fs::write(dir.join(format!("f_{i:02}.bin")), vec![0xAAu8; 64]).unwrap();
        }
        let res = scan_duplicates_sync_with_cap(&dir, false, &AtomicBool::new(false), 3);
        assert!(!res.cancelled);
        assert_eq!(res.scanned_files, 3);
        let _ = fs::remove_dir_all(&dir);
    }
}
