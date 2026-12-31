use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

use crate::fs_ops;

const PARTIAL_CHUNK_BYTES: usize = 4096;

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
    root: PathBuf,
    include_hidden: bool,
    cancel: Arc<AtomicBool>,
}

pub struct DuplicateWorker {
    req_tx: Option<Sender<ScanJob>>,
    res_rx: Receiver<DuplicateScanResult>,
    active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for DuplicateWorker {
    fn drop(&mut self) {
        self.cancel();
        self.req_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl DuplicateWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<ScanJob>();
        let (res_tx, res_rx) = mpsc::channel::<DuplicateScanResult>();
        let active_cancel: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::new(Mutex::new(None));

        let handle = thread::Builder::new()
            .name("rust-fm-duplicates".to_owned())
            .spawn(move || {
                while let Ok(mut job) = req_rx.recv() {
                    while let Ok(newer) = req_rx.try_recv() {
                        job = newer;
                    }
                    let result =
                        scan_duplicates_sync(&job.root, job.include_hidden, &job.cancel);
                    if res_tx.send(result).is_err() {
                        break;
                    }
                    repaint_ctx.request_repaint();
                }
            })
            .expect("failed to spawn duplicate finder worker");

        Self {
            req_tx: Some(req_tx),
            res_rx,
            active_cancel,
            handle: Some(handle),
        }
    }

    pub fn scan(&self, root: PathBuf, include_hidden: bool) {
        self.cancel();
        let cancel = Arc::new(AtomicBool::new(false));
        if let Ok(mut guard) = self.active_cancel.lock() {
            *guard = Some(Arc::clone(&cancel));
        }
        if let Some(tx) = &self.req_tx {
            let _ = tx.send(ScanJob {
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
        let mut latest = None;
        while let Ok(res) = self.res_rx.try_recv() {
            latest = Some(res);
        }
        latest
    }
}

/// 3-stage duplicate file finder:
/// 1. Group regular non-empty files by exact byte size (skipping symlinks).
/// 2. For size buckets with >= 2 files, compute a fast first-4KiB + last-4KiB fingerprint.
/// 3. Confirm exact duplicates using full SHA-256 (`fs_ops::sha256_file`).
pub fn scan_duplicates_sync(
    root: &Path,
    include_hidden: bool,
    cancel: &AtomicBool,
) -> DuplicateScanResult {
    let mut size_buckets: HashMap<u64, Vec<PathBuf>> = HashMap::new();
    let mut seen_file_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut seen_dir_inodes: HashSet<(u64, u64)> = HashSet::new();
    let mut scanned_files = 0usize;

    if let Ok(root_meta) = fs::metadata(root) {
        seen_dir_inodes.insert((root_meta.dev(), root_meta.ino()));
    }

    // Stage 1: walk directory tree and group by byte size.
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            return DuplicateScanResult {
                root: root.to_path_buf(),
                scanned_files,
                groups: Vec::new(),
                reclaimable_bytes: 0,
                cancelled: true,
            };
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
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if name == ".git" {
                continue;
            }
            if !include_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                if seen_dir_inodes.insert((meta.dev(), meta.ino())) {
                    stack.push(path);
                }
            } else if meta.is_file() {
                let len = meta.len();
                if len == 0 {
                    continue;
                }
                // Hardlinks share the same (dev, ino) and reclaim 0 bytes; never report as duplicates.
                if !seen_file_inodes.insert((meta.dev(), meta.ino())) {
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
                if let Ok(hash) = fs_ops::sha256_file(&p) {
                    full_buckets.entry(hash).or_default().push(p);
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

fn partial_fingerprint(path: &Path, size: u64) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let mut buf = Vec::with_capacity(PARTIAL_CHUNK_BYTES * 2);

    let mut head = [0u8; PARTIAL_CHUNK_BYTES];
    let head_read = file.read(&mut head).ok()?;
    buf.extend_from_slice(&head[..head_read]);

    if size > PARTIAL_CHUNK_BYTES as u64 {
        let tail_start = size.saturating_sub(PARTIAL_CHUNK_BYTES as u64);
        if file.seek(SeekFrom::Start(tail_start)).is_ok() {
            let mut tail = [0u8; PARTIAL_CHUNK_BYTES];
            if let Ok(tail_read) = file.read(&mut tail) {
                buf.extend_from_slice(&tail[..tail_read]);
            }
        }
    }

    Some(fs_ops::sha256_bytes(&buf))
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
            "rust-fm-dup-test-{tag}-{}-{nanos}",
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
}
