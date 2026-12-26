use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::SystemTime;

use crate::fs_ops;

const CHUNK_SIZE: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    Copy,
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    Overwrite,
    Skip,
    AutoRename,
    Cancel,
}

#[derive(Clone, Debug)]
pub struct ConflictResolution {
    pub action: ConflictAction,
    pub apply_to_all: bool,
}

#[derive(Clone, Debug)]
pub struct ConflictPrompt {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_size: u64,
    pub dst_size: u64,
    pub src_modified: Option<SystemTime>,
    pub dst_modified: Option<SystemTime>,
    pub src_is_dir: bool,
    pub dst_is_dir: bool,
}

#[derive(Clone, Debug)]
pub struct TransferProgress {
    pub op: TransferOp,
    pub current_name: String,
    pub items_done: usize,
    pub items_total: usize,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

#[derive(Debug)]
pub enum TransferEvent {
    Progress(TransferProgress),
    Conflict(ConflictPrompt),
    Finished {
        op: TransferOp,
        ok_count: usize,
        skipped: usize,
        cancelled: bool,
        moved_pairs: Vec<(PathBuf, PathBuf)>,
        last_error: Option<String>,
        target_dir: PathBuf,
    },
}

pub struct ActiveTransfer {
    pub progress: TransferProgress,
    pub pending_conflict: Option<ConflictPrompt>,
    cancel_flag: Arc<AtomicBool>,
    resolve_tx: Sender<ConflictResolution>,
    event_rx: Receiver<TransferEvent>,
}

impl ActiveTransfer {
    pub fn spawn(
        op: TransferOp,
        sources: Vec<PathBuf>,
        target_dir: PathBuf,
        repaint_ctx: egui::Context,
    ) -> Self {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = mpsc::channel::<TransferEvent>();
        let (resolve_tx, resolve_rx) = mpsc::channel::<ConflictResolution>();

        let initial_progress = TransferProgress {
            op,
            current_name: "Scanning...".to_owned(),
            items_done: 0,
            items_total: sources.len(),
            bytes_done: 0,
            bytes_total: 0,
        };

        let cancel_worker = Arc::clone(&cancel_flag);
        thread::Builder::new()
            .name("rust-fm-transfer".to_owned())
            .spawn(move || {
                run_transfer(
                    op,
                    sources,
                    target_dir,
                    cancel_worker,
                    event_tx,
                    resolve_rx,
                    repaint_ctx,
                );
            })
            .expect("failed to spawn transfer worker");

        Self {
            progress: initial_progress,
            pending_conflict: None,
            cancel_flag,
            resolve_tx,
            event_rx,
        }
    }

    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::Relaxed);
        let _ = self.resolve_tx.send(ConflictResolution {
            action: ConflictAction::Cancel,
            apply_to_all: false,
        });
    }

    pub fn resolve_conflict(&mut self, action: ConflictAction, apply_to_all: bool) {
        self.pending_conflict = None;
        if action == ConflictAction::Cancel {
            self.cancel_flag.store(true, Ordering::Relaxed);
        }
        let _ = self.resolve_tx.send(ConflictResolution {
            action,
            apply_to_all,
        });
    }

    /// Drains pending worker events. Returns `Some(Finished)` when the transfer completes.
    pub fn poll(&mut self) -> Option<TransferEvent> {
        let mut finished = None;
        while let Ok(ev) = self.event_rx.try_recv() {
            match ev {
                TransferEvent::Progress(p) => {
                    self.progress = p;
                }
                TransferEvent::Conflict(c) => {
                    self.pending_conflict = Some(c);
                }
                fin @ TransferEvent::Finished { .. } => {
                    self.pending_conflict = None;
                    finished = Some(fin);
                }
            }
        }
        finished
    }
}

fn scan_total_bytes(sources: &[PathBuf]) -> u64 {
    let mut total = 0u64;
    let mut stack: Vec<PathBuf> = sources.to_vec();
    let mut visited = 0usize;
    while let Some(p) = stack.pop() {
        visited += 1;
        if visited > 50_000 {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if let Ok(rd) = fs::read_dir(&p) {
                for entry in rd.flatten() {
                    stack.push(entry.path());
                }
            }
        } else {
            total = total.saturating_add(meta.len());
        }
    }
    total
}

fn run_transfer(
    op: TransferOp,
    sources: Vec<PathBuf>,
    target_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    event_tx: Sender<TransferEvent>,
    resolve_rx: Receiver<ConflictResolution>,
    repaint_ctx: egui::Context,
) {
    let bytes_total = scan_total_bytes(&sources);
    let items_total = sources.len();
    let mut bytes_done = 0u64;
    let mut ok_count = 0usize;
    let mut skipped = 0usize;
    let mut last_error: Option<String> = None;
    let mut moved_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut sticky_policy: Option<ConflictAction> = None;

    let emit_progress = |name: &str, done_items: usize, done_bytes: u64| {
        let _ = event_tx.send(TransferEvent::Progress(TransferProgress {
            op,
            current_name: name.to_owned(),
            items_done: done_items,
            items_total,
            bytes_done: done_bytes,
            bytes_total,
        }));
        repaint_ctx.request_repaint();
    };

    for (idx, src) in sources.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if src == &target_dir {
            skipped += 1;
            continue;
        }
        if op == TransferOp::Move && src.parent() == Some(target_dir.as_path()) {
            skipped += 1;
            continue;
        }
        let Some(file_name) = src.file_name().map(|n| n.to_string_lossy().into_owned()) else {
            continue;
        };

        emit_progress(&file_name, idx, bytes_done);

        let mut dst = target_dir.join(&file_name);

        // Guard against copying/moving a directory into itself BEFORE any conflict deletion!
        // (Same-folder Copy of a folder onto itself auto-renames to a sibling copy instead.)
        if !(op == TransferOp::Copy && src == &dst)
            && fs::symlink_metadata(src).is_ok_and(|m| m.is_dir())
            && is_same_or_descendant(src, &dst)
        {
            let verb = if op == TransferOp::Copy { "copy" } else { "move" };
            last_error = Some(format!("{file_name}: Cannot {verb} a folder into itself"));
            continue;
        }

        let dst_exists = dst.exists() || fs::symlink_metadata(&dst).is_ok();

        if dst_exists {
            // Same-folder copy always auto-renames cleanly without nagging.
            if op == TransferOp::Copy && src == &dst {
                dst = fs_ops::unique_destination(&target_dir, &file_name);
            } else {
                let action = if let Some(policy) = sticky_policy {
                    policy
                } else {
                    let src_meta = fs::symlink_metadata(src).ok();
                    let dst_meta = fs::symlink_metadata(&dst).ok();
                    let prompt = ConflictPrompt {
                        src: src.clone(),
                        dst: dst.clone(),
                        src_size: src_meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        dst_size: dst_meta.as_ref().map(|m| m.len()).unwrap_or(0),
                        src_modified: src_meta.as_ref().and_then(|m| m.modified().ok()),
                        dst_modified: dst_meta.as_ref().and_then(|m| m.modified().ok()),
                        src_is_dir: src_meta.as_ref().is_some_and(|m| m.is_dir()),
                        dst_is_dir: dst_meta.as_ref().is_some_and(|m| m.is_dir()),
                    };
                    let _ = event_tx.send(TransferEvent::Conflict(prompt));
                    repaint_ctx.request_repaint();

                    match resolve_rx.recv() {
                        Ok(res) => {
                            if res.apply_to_all && res.action != ConflictAction::Cancel {
                                sticky_policy = Some(res.action);
                            }
                            res.action
                        }
                        Err(_) => ConflictAction::Cancel,
                    }
                };

                match action {
                    ConflictAction::Cancel => {
                        cancel.store(true, Ordering::Relaxed);
                        break;
                    }
                    ConflictAction::Skip => {
                        skipped += 1;
                        continue;
                    }
                    ConflictAction::AutoRename => {
                        dst = fs_ops::unique_destination(&target_dir, &file_name);
                    }
                    ConflictAction::Overwrite => {
                        if let Err(e) = fs_ops::delete_permanently(&dst) {
                            last_error = Some(format!("Cannot overwrite {file_name}: {e}"));
                            continue;
                        }
                    }
                }
            }
        }

        let res = match op {
            TransferOp::Copy => copy_chunked_recursive(
                src,
                &dst,
                &cancel,
                &mut bytes_done,
                &mut |name, done_b| emit_progress(name, idx, done_b),
            ),
            TransferOp::Move => move_chunked(
                src,
                &dst,
                &cancel,
                &mut bytes_done,
                &mut |name, done_b| emit_progress(name, idx, done_b),
            ),
        };

        match res {
            Ok(()) => {
                ok_count += 1;
                if op == TransferOp::Move {
                    moved_pairs.push((src.clone(), dst));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
                break;
            }
            Err(e) => {
                last_error = Some(format!("{file_name}: {e}"));
            }
        }

        emit_progress(&file_name, idx + 1, bytes_done);
    }

    let _ = event_tx.send(TransferEvent::Finished {
        op,
        ok_count,
        skipped,
        cancelled: cancel.load(Ordering::Relaxed),
        moved_pairs,
        last_error,
        target_dir,
    });
    repaint_ctx.request_repaint();
}

fn is_same_or_descendant(src: &Path, dst: &Path) -> bool {
    let Ok(canon_src) = fs::canonicalize(src) else {
        return false;
    };
    for ancestor in dst.ancestors() {
        if let Ok(canon_anc) = fs::canonicalize(ancestor) {
            return canon_anc.starts_with(&canon_src);
        }
    }
    false
}

fn copy_file_chunked(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<()> {
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(writer);
            let _ = fs::remove_file(dst);
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        *bytes_done = bytes_done.saturating_add(n as u64);
        on_progress(&name, *bytes_done);
    }
    if let Ok(meta) = fs::metadata(src) {
        let _ = fs::set_permissions(dst, meta.permissions());
    }
    Ok(())
}

fn copy_chunked_recursive(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(src)?;
        std::os::unix::fs::symlink(link_target, dst)?;
        return Ok(());
    }
    if meta.is_dir() {
        if is_same_or_descendant(src, dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot copy a folder into itself",
            ));
        }
        fs::create_dir_all(dst)?;
        for entry in fs::read_dir(src)? {
            let entry = entry?;
            let child_dst = dst.join(entry.file_name());
            copy_chunked_recursive(&entry.path(), &child_dst, cancel, bytes_done, on_progress)?;
        }
        let _ = fs::set_permissions(dst, meta.permissions());
        Ok(())
    } else if meta.is_file() {
        copy_file_chunked(src, dst, cancel, bytes_done, on_progress)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Cannot copy special file: {}", src.display()),
        ))
    }
}

fn move_chunked(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<()> {
    if src == dst {
        return Ok(());
    }
    if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && is_same_or_descendant(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot move a folder into itself",
        ));
    }
    match fs::rename(src, dst) {
        Ok(()) => {
            if let Ok(meta) = fs::symlink_metadata(dst) {
                if meta.is_file() {
                    *bytes_done = bytes_done.saturating_add(meta.len());
                } else if meta.is_dir() {
                    *bytes_done =
                        bytes_done.saturating_add(scan_total_bytes(&[dst.to_path_buf()]));
                }
            }
            Ok(())
        }
        Err(e) if e.raw_os_error() == Some(18) => {
            copy_chunked_recursive(src, dst, cancel, bytes_done, on_progress)?;
            fs_ops::delete_permanently(src)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let p = PathBuf::from("/var/tmp/pip-scratch/opencode")
            .join(format!("rust-fm-transfer-test-{label}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn async_transfer_handles_conflict_auto_rename_and_overwrite() {
        let base = temp_dir("conflict");
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("notes.txt");
        let dst_file = dst_dir.join("notes.txt");
        fs::write(&src_file, "new content").unwrap();
        fs::write(&dst_file, "old content").unwrap();

        // Test AutoRename
        let mut xfer = ActiveTransfer::spawn(
            TransferOp::Copy,
            vec![src_file.clone()],
            dst_dir.clone(),
            egui::Context::default(),
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut resolved = false;
        let mut finished_ok = false;
        while Instant::now() < deadline {
            if let Some(TransferEvent::Finished { ok_count, .. }) = xfer.poll() {
                assert_eq!(ok_count, 1);
                finished_ok = true;
                break;
            }
            if xfer.pending_conflict.is_some() && !resolved {
                xfer.resolve_conflict(ConflictAction::AutoRename, false);
                resolved = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(resolved, "conflict prompt should have fired");
        assert!(finished_ok, "transfer should have finished");
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "old content");
        assert_eq!(
            fs::read_to_string(dst_dir.join("notes (copy).txt")).unwrap(),
            "new content"
        );

        // Test Overwrite
        let mut xfer2 = ActiveTransfer::spawn(
            TransferOp::Copy,
            vec![src_file.clone()],
            dst_dir.clone(),
            egui::Context::default(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut resolved2 = false;
        let mut finished2 = false;
        while Instant::now() < deadline {
            if let Some(TransferEvent::Finished { ok_count, .. }) = xfer2.poll() {
                assert_eq!(ok_count, 1);
                finished2 = true;
                break;
            }
            if xfer2.pending_conflict.is_some() && !resolved2 {
                xfer2.resolve_conflict(ConflictAction::Overwrite, true);
                resolved2 = true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(resolved2);
        assert!(finished2);
        assert_eq!(fs::read_to_string(&dst_file).unwrap(), "new content");

        // Guard: copying a folder into its own descendant must NOT delete an existing subfolder
        let parent_dir = base.join("folder");
        let sub_dir = parent_dir.join("sub");
        let existing_inner = sub_dir.join("folder");
        fs::create_dir_all(&existing_inner).unwrap();
        fs::write(existing_inner.join("keep.txt"), "safe").unwrap();

        let mut xfer3 = ActiveTransfer::spawn(
            TransferOp::Copy,
            vec![parent_dir.clone()],
            sub_dir.clone(),
            egui::Context::default(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut saw_err = false;
        while Instant::now() < deadline {
            if let Some(TransferEvent::Finished { last_error, .. }) = xfer3.poll() {
                saw_err = last_error.is_some();
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(saw_err, "self-descendant copy must fail");
        assert_eq!(
            fs::read_to_string(existing_inner.join("keep.txt")).unwrap(),
            "safe",
            "existing subfolder must NOT have been deleted"
        );

        // Directory same-FS move updates bytes_done to bytes_total
        let mv_src = base.join("mv_dir");
        let mv_dst_parent = base.join("mv_dst");
        fs::create_dir_all(&mv_src).unwrap();
        fs::create_dir_all(&mv_dst_parent).unwrap();
        fs::write(mv_src.join("big.bin"), vec![42u8; 4096]).unwrap();
        let mut xfer4 = ActiveTransfer::spawn(
            TransferOp::Move,
            vec![mv_src.clone()],
            mv_dst_parent.clone(),
            egui::Context::default(),
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Some(TransferEvent::Finished { ok_count, .. }) = xfer4.poll() {
                assert_eq!(ok_count, 1);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(xfer4.progress.bytes_total, 4096);
        assert_eq!(xfer4.progress.bytes_done, 4096);

        let _ = fs::remove_dir_all(&base);
    }
}
