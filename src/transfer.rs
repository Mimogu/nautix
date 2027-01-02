use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::fs_ops;

const CHUNK_SIZE: usize = 256 * 1024;
const PROGRESS_EMIT_INTERVAL: Duration = Duration::from_millis(40);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferOp {
    Copy,
    Move,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictAction {
    Overwrite,
    Merge,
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
    pub can_overwrite: bool,
    pub can_merge: bool,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergedDir {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub src_removed: bool,
}

#[derive(Debug)]
pub enum TransferEvent {
    Finished {
        op: TransferOp,
        ok_count: usize,
        skipped: usize,
        cancelled: bool,
        completed_pairs: Vec<(PathBuf, PathBuf)>,
        replacements: Vec<(PathBuf, PathBuf)>,
        merged_dirs: Vec<MergedDir>,
        errors: Vec<String>,
        target_dir: PathBuf,
    },
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PartialTransferItem {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub completed_children: Vec<PathBuf>,
    pub cancelled_child: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UnremovedMoveSource {
    pub src: PathBuf,
    pub dst: PathBuf,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TransferReport {
    pub completed_items: usize,
    pub skipped_items: usize,
    pub partial_items: Vec<PartialTransferItem>,
    pub cancelled_remaining: Vec<PathBuf>,
    pub unremoved_move_sources: Vec<UnremovedMoveSource>,
}

impl TransferReport {
    /// Returns a human-readable summary when a transfer had partial folder copies,
    /// unstarted cancelled items, or cross-device moves whose source could not be removed.
    pub fn status_detail(&self) -> Option<String> {
        let mut parts: Vec<String> = Vec::new();
        if !self.partial_items.is_empty() {
            let details: Vec<String> = self
                .partial_items
                .iter()
                .map(|p| {
                    let src_name = p
                        .src
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.src.display().to_string());
                    let dst_name = p
                        .dst
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| p.dst.display().to_string());
                    match &p.cancelled_child {
                        Some(child) => {
                            let child_name = child
                                .file_name()
                                .map(|n| n.to_string_lossy().into_owned())
                                .unwrap_or_else(|| child.display().to_string());
                            format!(
                                "{src_name} -> {dst_name} ({} child item(s) copied, stopped at {child_name})",
                                p.completed_children.len()
                            )
                        }
                        None => format!(
                            "{src_name} -> {dst_name} ({} child item(s) copied)",
                            p.completed_children.len()
                        ),
                    }
                })
                .collect();
            parts.push(format!("partial: {}", details.join("; ")));
        }
        if !self.cancelled_remaining.is_empty() {
            parts.push(format!(
                "{} remaining item(s) not started (completed {}, skipped {})",
                self.cancelled_remaining.len(),
                self.completed_items,
                self.skipped_items
            ));
        }
        if !self.unremoved_move_sources.is_empty() {
            let details: Vec<String> = self
                .unremoved_move_sources
                .iter()
                .map(|u| {
                    format!(
                        "{} -> {} (source kept: {})",
                        u.src.display(),
                        u.dst.display(),
                        u.error
                    )
                })
                .collect();
            parts.push(format!(
                "copied without removing source: {}",
                details.join("; ")
            ));
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join(" | "))
        }
    }
}

enum WorkerEvent {
    Progress(TransferProgress),
    Conflict(ConflictPrompt),
    Finished {
        event: TransferEvent,
        report: TransferReport,
    },
}

pub struct ActiveTransfer {
    pub progress: TransferProgress,
    pub pending_conflict: Option<ConflictPrompt>,
    cancel_flag: Arc<AtomicBool>,
    resolve_tx: Sender<ConflictResolution>,
    event_rx: Receiver<WorkerEvent>,
    report: Option<TransferReport>,
}

impl ActiveTransfer {
    pub fn spawn(
        op: TransferOp,
        sources: Vec<PathBuf>,
        target_dir: PathBuf,
        repaint_ctx: egui::Context,
    ) -> Self {
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = mpsc::channel::<WorkerEvent>();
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
            .name("nautix-transfer".to_owned())
            .spawn(move || {
                run_transfer_with_hooks(
                    op,
                    sources,
                    target_dir,
                    cancel_worker,
                    event_tx,
                    resolve_rx,
                    repaint_ctx,
                    TransferHooks::real(),
                );
            })
            .expect("failed to spawn transfer worker");

        Self {
            progress: initial_progress,
            pending_conflict: None,
            cancel_flag,
            resolve_tx,
            event_rx,
            report: None,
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
                WorkerEvent::Progress(p) => {
                    self.progress = p;
                }
                WorkerEvent::Conflict(c) => {
                    self.pending_conflict = Some(c);
                }
                WorkerEvent::Finished { event, report } => {
                    self.pending_conflict = None;
                    self.report = Some(report);
                    finished = Some(event);
                }
            }
        }
        finished
    }

    /// Returns and consumes the structured [`TransferReport`] captured when `poll()`
    /// returned `Some(TransferEvent::Finished { .. })`.
    pub fn take_report(&mut self) -> Option<TransferReport> {
        self.report.take()
    }
}

impl Drop for ActiveTransfer {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn scan_source_bytes(
    src: &Path,
    cancel: &AtomicBool,
    seen_hardlinks: &mut HashSet<(u64, u64)>,
) -> u64 {
    if cancel.load(Ordering::Relaxed) {
        return 0;
    }
    let Ok(root_meta) = fs::symlink_metadata(src) else {
        return 0;
    };
    if fs_ops::is_symlink_or_junction(&root_meta) {
        return 0;
    }
    if !root_meta.is_dir() {
        #[cfg(unix)]
        if root_meta.nlink() > 1 && !seen_hardlinks.insert((root_meta.dev(), root_meta.ino())) {
            return 0;
        }
        #[cfg(not(unix))]
        let _ = &seen_hardlinks;
        return root_meta.len();
    }
    if fs_ops::is_gvfs_path(src) {
        return 0;
    }

    let mut total = 0u64;
    let mut visited_dirs: HashSet<(u64, u64)> = HashSet::new();
    if let Some(root_key) = fs_ops::dir_cycle_key(src, &root_meta) {
        visited_dirs.insert(root_key);
    }
    let mut stack = vec![src.to_path_buf()];
    let mut checked = 0usize;

    while let Some(dir) = stack.pop() {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        if fs_ops::is_gvfs_path(&dir) {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in rd.flatten() {
            checked += 1;
            if (checked & 1023) == 0 && cancel.load(Ordering::Relaxed) {
                return total;
            }
            let p = entry.path();
            if fs_ops::is_gvfs_path(&p) {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if fs_ops::is_symlink_or_junction(&meta) {
                continue;
            }
            if meta.is_dir() {
                if fs_ops::dir_cycle_key(&p, &meta).is_none_or(|k| visited_dirs.insert(k)) {
                    stack.push(p);
                }
            } else {
                #[cfg(unix)]
                if meta.nlink() > 1 && !seen_hardlinks.insert((meta.dev(), meta.ino())) {
                    continue;
                }
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn scan_sources_bytes(sources: &[PathBuf], cancel: &AtomicBool) -> (Vec<u64>, u64) {
    let mut seen_hardlinks: HashSet<(u64, u64)> = HashSet::new();
    let mut per_source = Vec::with_capacity(sources.len());
    let mut total = 0u64;
    for src in sources {
        if cancel.load(Ordering::Relaxed) {
            per_source.push(0);
            continue;
        }
        let sz = scan_source_bytes(src, cancel, &mut seen_hardlinks);
        per_source.push(sz);
        total = total.saturating_add(sz);
    }
    (per_source, total)
}

fn remove_move_source(path: &Path) -> io::Result<()> {
    match fs_ops::delete_permanently(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            if fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                fs_ops::make_dir_tree_writable(path);
                fs_ops::delete_permanently(path)
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

#[derive(Clone, Copy)]
struct TransferHooks {
    rename_no_replace: fn(&Path, &Path) -> io::Result<()>,
    remove_source: fn(&Path) -> io::Result<()>,
    on_progress: fn(&str, &AtomicBool),
}

fn noop_progress(_name: &str, _cancel: &AtomicBool) {}

impl TransferHooks {
    fn real() -> Self {
        Self {
            rename_no_replace: fs_ops::rename_no_replace,
            remove_source: remove_move_source,
            on_progress: noop_progress,
        }
    }
}

#[derive(Default)]
struct PartialDirState {
    created_root: bool,
    completed_children: Vec<PathBuf>,
    cancelled_child: Option<PathBuf>,
}

impl PartialDirState {
    fn has_partial_output(&self) -> bool {
        self.created_root || !self.completed_children.is_empty()
    }
}

enum MoveOutcome {
    Completed,
    CopiedSourceNotRemoved(io::Error),
}

#[derive(Default)]
struct ConflictPolicies {
    sticky_policy: Option<ConflictAction>,
    sticky_dir_merge: bool,
}

#[derive(Default)]
struct MergeDirResult {
    had_child_skip: bool,
    had_child_error: bool,
    had_child_success: bool,
    src_removed: bool,
}

#[allow(clippy::too_many_arguments)]
fn resolve_conflict_action(
    src: &Path,
    dst: &Path,
    src_meta: Option<&fs::Metadata>,
    dst_meta: &fs::Metadata,
    can_overwrite: bool,
    can_merge: bool,
    policies: &mut ConflictPolicies,
    event_tx: &Sender<WorkerEvent>,
    resolve_rx: &Receiver<ConflictResolution>,
    repaint_ctx: &egui::Context,
) -> ConflictAction {
    if can_merge && policies.sticky_dir_merge {
        return ConflictAction::Merge;
    }
    if let Some(policy) = policies.sticky_policy {
        return policy;
    }
    let prompt = ConflictPrompt {
        src: src.to_path_buf(),
        dst: dst.to_path_buf(),
        src_size: src_meta.map(|m| m.len()).unwrap_or(0),
        dst_size: dst_meta.len(),
        src_modified: src_meta.and_then(|m| m.modified().ok()),
        dst_modified: dst_meta.modified().ok(),
        src_is_dir: src_meta.is_some_and(|m| m.is_dir()),
        dst_is_dir: dst_meta.is_dir(),
        can_overwrite,
        can_merge,
    };
    let _ = event_tx.send(WorkerEvent::Conflict(prompt));
    repaint_ctx.request_repaint();

    match resolve_rx.recv() {
        Ok(res) => {
            if res.apply_to_all {
                if res.action == ConflictAction::Merge {
                    policies.sticky_dir_merge = true;
                } else if res.action != ConflictAction::Cancel {
                    policies.sticky_policy = Some(res.action);
                    policies.sticky_dir_merge = false;
                }
            }
            res.action
        }
        Err(_) => ConflictAction::Cancel,
    }
}

fn can_merge_metadata(
    src: &Path,
    src_meta: &fs::Metadata,
    dst: &Path,
    dst_meta: &fs::Metadata,
) -> bool {
    let distinct = {
        #[cfg(unix)]
        {
            (src_meta.dev(), src_meta.ino()) != (dst_meta.dev(), dst_meta.ino())
        }
        #[cfg(not(unix))]
        {
            fs::canonicalize(src).ok() != fs::canonicalize(dst).ok()
        }
    };
    src_meta.is_dir()
        && !src_meta.file_type().is_symlink()
        && dst_meta.is_dir()
        && !dst_meta.file_type().is_symlink()
        && distinct
        && !fs_ops::is_same_or_descendant(src, dst)
}

fn is_strict_descendant(ancestor: &Path, candidate: &Path) -> bool {
    let Ok(canon_anc) = fs::canonicalize(ancestor) else {
        return false;
    };
    let Ok(canon_cand) = fs::canonicalize(candidate) else {
        return false;
    };
    canon_cand != canon_anc && canon_cand.starts_with(&canon_anc)
}

/// Removes an empty directory without ever recursively deleting contents (`SAFE-04`).
/// Temporarily grants owner write/search bits when `PermissionDenied`, then restores
/// original parent permissions (and path permissions if removal still fails).
fn remove_empty_dir(path: &Path) -> io::Result<()> {
    match fs::remove_dir(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
            if fs::symlink_metadata(path)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let orig_path_mode = fs::symlink_metadata(path)
                        .ok()
                        .map(|m| m.permissions().mode() & 0o7777);
                    let orig_parent_mode = path.parent().and_then(|p| {
                        fs::symlink_metadata(p)
                            .ok()
                            .map(|m| (p, m.permissions().mode() & 0o7777))
                    });
                    if let Some(pm) = orig_path_mode
                        && (pm & 0o700) != 0o700
                    {
                        let _ = fs::set_permissions(path, fs::Permissions::from_mode(pm | 0o700));
                    }
                    let mut parent_changed = None;
                    if let Some((parent, pmode)) = orig_parent_mode
                        && (pmode & 0o200) == 0
                        && fs::set_permissions(parent, fs::Permissions::from_mode(pmode | 0o700))
                            .is_ok()
                    {
                        parent_changed = Some((parent, pmode));
                    }
                    let rm_res = fs::remove_dir(path);
                    if let Some((parent, pmode)) = parent_changed {
                        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(pmode));
                    }
                    if rm_res.is_err()
                        && let Some(pm) = orig_path_mode
                    {
                        let _ = fs::set_permissions(path, fs::Permissions::from_mode(pm));
                    }
                    rm_res
                }
                #[cfg(not(unix))]
                {
                    fs::remove_dir(path)
                }
            } else {
                Err(err)
            }
        }
        Err(err) => Err(err),
    }
}

fn allocate_merge_stage_path(dst: &Path) -> PathBuf {
    static STAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    for _ in 0..128 {
        let seq = STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
        let cand = dst.join(format!(".nautix-merge-src-{}-{seq}", std::process::id()));
        if fs::symlink_metadata(&cand).is_err() {
            return cand;
        }
    }
    dst.join(format!(
        ".nautix-merge-src-{}-fallback",
        std::process::id()
    ))
}

fn restore_unmerged_stage(
    staged: &Path,
    orig_src: &Path,
    dst: &Path,
    hooks: TransferHooks,
    errors: &mut Vec<String>,
) {
    if remove_empty_dir(staged).is_ok() {
        return;
    }
    if (hooks.rename_no_replace)(staged, orig_src).is_ok() {
        return;
    }
    let orig_name_os = orig_src
        .file_name()
        .unwrap_or_else(|| std::ffi::OsStr::new("folder"));
    let mut unmerged_name = orig_name_os.to_os_string();
    unmerged_name.push(" (unmerged)");
    let visible = fs_ops::unique_destination_os(dst, &unmerged_name);
    match (hooks.rename_no_replace)(staged, &visible) {
        Ok(()) => {
            errors.push(format!(
                "Could not restore unmerged folder to {}; preserved at {}",
                orig_src.display(),
                visible.display()
            ));
        }
        Err(e) => {
            errors.push(format!(
                "Could not restore unmerged folder to {} ({e}); staged contents remain at {}",
                orig_src.display(),
                staged.display()
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn merge_dir_recursive(
    op: TransferOp,
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    policies: &mut ConflictPolicies,
    replacements: &mut Vec<(PathBuf, PathBuf)>,
    skipped: &mut usize,
    errors: &mut Vec<String>,
    partial: &mut PartialDirState,
    unremoved_move_sources: &mut Vec<UnremovedMoveSource>,
    event_tx: &Sender<WorkerEvent>,
    resolve_rx: &Receiver<ConflictResolution>,
    repaint_ctx: &egui::Context,
    on_progress: &mut impl FnMut(&str, u64),
    hooks: TransferHooks,
) -> io::Result<MergeDirResult> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    if fs_ops::is_same_or_descendant(src, dst) {
        let verb = if op == TransferOp::Copy { "copy" } else { "move" };
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Cannot {verb} a folder into itself"),
        ));
    }

    // Handle self-nested unwrap (`foo/foo` moved into `foo`, i.e., `src` is a strict descendant
    // of `dst`): atomically stage `src` to a sibling temp name inside `dst` first so `dst/foo`
    // is freed even when `src` contains a child named `foo` (`foo/foo/foo`).
    let src_inside_dst = is_strict_descendant(dst, src);
    let mut staged_from: Option<(PathBuf, PathBuf)> = None;
    let effective_src: PathBuf = if op == TransferOp::Move && src_inside_dst {
        let staged = allocate_merge_stage_path(dst);
        (hooks.rename_no_replace)(src, &staged)?;
        staged_from = Some((staged.clone(), src.to_path_buf()));
        staged
    } else {
        src.to_path_buf()
    };

    // Snapshot children upfront so Copy of a nested folder (`foo/foo` -> `foo`) never recurses
    // into entries newly created inside `dst`.
    let entries_res = (|| -> io::Result<Vec<fs::DirEntry>> {
        let mut entries: Vec<_> = fs::read_dir(&effective_src)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        Ok(entries)
    })();

    let entries = match entries_res {
        Ok(e) => e,
        Err(err) => {
            if let Some((ref staged, ref orig)) = staged_from {
                restore_unmerged_stage(staged, orig, dst, hooks, errors);
            }
            return Err(err);
        }
    };

    let mut result = MergeDirResult::default();

    for entry in entries {
        let child_src = entry.path();
        let child_name_os = entry.file_name();
        let child_name = child_name_os.to_string_lossy().into_owned();
        let logical_child_src = match &staged_from {
            Some((_, orig)) => orig.join(&child_name_os),
            None => child_src.clone(),
        };
        let mut child_dst = dst.join(&child_name_os);

        if cancel.load(Ordering::Relaxed) {
            if partial.cancelled_child.is_none() {
                partial.cancelled_child = Some(child_dst);
            }
            if let Some((ref staged, ref orig)) = staged_from {
                restore_unmerged_stage(staged, orig, dst, hooks, errors);
            }
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }

        if fs::symlink_metadata(&child_src).is_ok_and(|m| m.is_dir())
            && fs_ops::is_same_or_descendant(&child_src, &child_dst)
        {
            let verb = if op == TransferOp::Copy { "copy" } else { "move" };
            errors.push(format!("{child_name}: Cannot {verb} a folder into itself"));
            result.had_child_error = true;
            continue;
        }

        let mut child_replacement: Option<fs::Metadata> = None;
        let mut merge_child = false;

        if let Ok(dst_meta) = fs::symlink_metadata(&child_dst) {
            let src_meta = fs::symlink_metadata(&child_src).ok();
            let can_overwrite = dst_meta.is_file()
                && src_meta
                    .as_ref()
                    .is_some_and(|m| can_overwrite_pair(op, &child_src, m, &child_dst, &dst_meta));
            let can_merge = src_meta
                .as_ref()
                .is_some_and(|m| can_merge_metadata(&child_src, m, &child_dst, &dst_meta));

            let action = resolve_conflict_action(
                &logical_child_src,
                &child_dst,
                src_meta.as_ref(),
                &dst_meta,
                can_overwrite,
                can_merge,
                policies,
                event_tx,
                resolve_rx,
                repaint_ctx,
            );

            match action {
                ConflictAction::Cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    if partial.cancelled_child.is_none() {
                        partial.cancelled_child = Some(child_dst);
                    }
                    if let Some((ref staged, ref orig)) = staged_from {
                        restore_unmerged_stage(staged, orig, dst, hooks, errors);
                    }
                    return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
                }
                ConflictAction::Skip => {
                    *skipped += 1;
                    result.had_child_skip = true;
                    continue;
                }
                ConflictAction::AutoRename => {
                    child_dst = fs_ops::unique_destination_os(dst, &child_name_os);
                }
                ConflictAction::Overwrite => {
                    if !can_overwrite {
                        errors.push(format!(
                            "Cannot overwrite {child_name}; use Auto-Rename or Merge"
                        ));
                        result.had_child_error = true;
                        continue;
                    }
                    child_replacement = Some(dst_meta);
                }
                ConflictAction::Merge => {
                    if !can_merge {
                        errors.push(format!(
                            "Cannot merge {child_name}; use Overwrite or Auto-Rename"
                        ));
                        result.had_child_error = true;
                        continue;
                    }
                    merge_child = true;
                }
            }
        }

        if merge_child {
            match merge_dir_recursive(
                op,
                &child_src,
                &child_dst,
                cancel,
                bytes_done,
                policies,
                replacements,
                skipped,
                errors,
                partial,
                unremoved_move_sources,
                event_tx,
                resolve_rx,
                repaint_ctx,
                on_progress,
                hooks,
            ) {
                Ok(sub_res) => {
                    result.had_child_skip |= sub_res.had_child_skip;
                    result.had_child_error |= sub_res.had_child_error;
                    result.had_child_success |= sub_res.had_child_success;
                    if !sub_res.had_child_error {
                        partial.completed_children.push(child_dst);
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        && cancel.load(Ordering::Relaxed) =>
                {
                    if let Some((ref staged, ref orig)) = staged_from {
                        restore_unmerged_stage(staged, orig, dst, hooks, errors);
                    }
                    return Err(e);
                }
                Err(e) => {
                    errors.push(format!("{child_name}: {e}"));
                    result.had_child_error = true;
                }
            }
            continue;
        }

        let child_res: io::Result<MoveOutcome> = match (op, child_replacement.as_ref()) {
            (TransferOp::Copy, Some(old)) => copy_file_chunked(
                &child_src,
                &child_dst,
                Some(old),
                cancel,
                bytes_done,
                on_progress,
            )
            .map(|()| MoveOutcome::Completed),
            (TransferOp::Copy, None) => copy_chunked_recursive(
                &child_src,
                &child_dst,
                cancel,
                bytes_done,
                partial,
                on_progress,
            )
            .map(|()| MoveOutcome::Completed),
            (TransferOp::Move, old) => move_chunked_with(
                &child_src,
                &child_dst,
                old,
                0,
                cancel,
                bytes_done,
                partial,
                on_progress,
                hooks,
            ),
        };

        match child_res {
            Ok(MoveOutcome::Completed) => {
                result.had_child_success = true;
                if child_replacement.is_some() {
                    replacements.push((logical_child_src, child_dst.clone()));
                }
                partial.completed_children.push(child_dst);
            }
            Ok(MoveOutcome::CopiedSourceNotRemoved(rm_err)) => {
                let err_str = rm_err.to_string();
                errors.push(format!(
                    "{child_name}: Copied to {}, but original source could not be removed ({err_str}); kept both copies",
                    child_dst.display()
                ));
                unremoved_move_sources.push(UnremovedMoveSource {
                    src: logical_child_src,
                    dst: child_dst,
                    error: err_str,
                });
                result.had_child_error = true;
            }
            Err(e)
                if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) =>
            {
                if partial.cancelled_child.is_none() {
                    partial.cancelled_child = Some(child_dst);
                }
                if let Some((ref staged, ref orig)) = staged_from {
                    restore_unmerged_stage(staged, orig, dst, hooks, errors);
                }
                return Err(e);
            }
            Err(e) => {
                errors.push(format!("{child_name}: {e}"));
                result.had_child_error = true;
            }
        }
    }

    if op == TransferOp::Move {
        if !result.had_child_skip && !result.had_child_error {
            if let Err(err) = remove_empty_dir(&effective_src) {
                if let Some((ref staged, ref orig)) = staged_from {
                    restore_unmerged_stage(staged, orig, dst, hooks, errors);
                }
                return Err(err);
            }
            result.src_removed = true;
        } else if let Some((ref staged, ref orig)) = staged_from {
            restore_unmerged_stage(staged, orig, dst, hooks, errors);
        }
    }

    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn run_transfer_with_hooks(
    op: TransferOp,
    sources: Vec<PathBuf>,
    target_dir: PathBuf,
    cancel: Arc<AtomicBool>,
    event_tx: Sender<WorkerEvent>,
    resolve_rx: Receiver<ConflictResolution>,
    repaint_ctx: egui::Context,
    hooks: TransferHooks,
) {
    let (per_source_bytes, bytes_total) = scan_sources_bytes(&sources, &cancel);
    let items_total = sources.len();
    let mut bytes_done = 0u64;
    let mut ok_count = 0usize;
    let mut skipped = 0usize;
    let mut errors: Vec<String> = Vec::new();
    let mut completed_pairs: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut replacements = Vec::new();
    let mut merged_dirs: Vec<MergedDir> = Vec::new();
    let mut partial_items: Vec<PartialTransferItem> = Vec::new();
    let mut cancelled_remaining: Vec<PathBuf> = Vec::new();
    let mut unremoved_move_sources: Vec<UnremovedMoveSource> = Vec::new();
    let mut policies = ConflictPolicies::default();
    let mut last_progress_emit: Option<Instant> = None;

    let mut emit_progress = |name: &str, done_items: usize, done_bytes: u64, force: bool| {
        let should_send = force
            || last_progress_emit.is_none_or(|t| t.elapsed() >= PROGRESS_EMIT_INTERVAL);
        if should_send {
            last_progress_emit = Some(Instant::now());
            let _ = event_tx.send(WorkerEvent::Progress(TransferProgress {
                op,
                current_name: name.to_owned(),
                items_done: done_items,
                items_total,
                bytes_done: done_bytes,
                bytes_total,
            }));
            repaint_ctx.request_repaint();
        }
        (hooks.on_progress)(name, &cancel);
    };

    for (idx, src) in sources.iter().enumerate() {
        if cancel.load(Ordering::Relaxed) {
            cancelled_remaining.extend(sources[idx..].iter().cloned());
            break;
        }
        let Some(name) = src.file_name() else {
            continue;
        };
        let file_name = name.to_string_lossy();

        let is_same_dir = same_directory(src, &target_dir);
        if op == TransferOp::Move && is_same_dir {
            skipped += 1;
            continue;
        }

        emit_progress(&file_name, idx, bytes_done, true);

        // Same-folder copy always receives a distinct sibling name before conflict handling.
        let mut dst = if op == TransferOp::Copy && is_same_dir {
            fs_ops::unique_destination_os(&target_dir, name)
        } else {
            target_dir.join(name)
        };
        let mut replacement = None;
        let mut merge_dir = false;

        // Guard against copying/moving a directory into itself, a descendant, or a symlink
        // alias to self/descendant BEFORE any conflict prompting or replacement!
        if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir())
            && fs_ops::is_same_or_descendant(src, &dst)
        {
            let verb = if op == TransferOp::Copy { "copy" } else { "move" };
            errors.push(format!("{file_name}: Cannot {verb} a folder into itself"));
            continue;
        }

        if let Ok(dst_meta) = fs::symlink_metadata(&dst) {
            let src_meta = fs::symlink_metadata(src).ok();
            let can_overwrite = dst_meta.is_file()
                && src_meta
                    .as_ref()
                    .is_some_and(|m| can_overwrite_pair(op, src, m, &dst, &dst_meta));
            let can_merge = src_meta
                .as_ref()
                .is_some_and(|m| can_merge_metadata(src, m, &dst, &dst_meta));

            let action = resolve_conflict_action(
                src,
                &dst,
                src_meta.as_ref(),
                &dst_meta,
                can_overwrite,
                can_merge,
                &mut policies,
                &event_tx,
                &resolve_rx,
                &repaint_ctx,
            );

            match action {
                ConflictAction::Cancel => {
                    cancel.store(true, Ordering::Relaxed);
                    cancelled_remaining.extend(sources[idx..].iter().cloned());
                    break;
                }
                ConflictAction::Skip => {
                    skipped += 1;
                    continue;
                }
                ConflictAction::AutoRename => {
                    dst = fs_ops::unique_destination_os(&target_dir, name);
                }
                ConflictAction::Overwrite => {
                    if !can_overwrite {
                        errors.push(format!("Cannot overwrite {file_name}; use Auto-Rename"));
                        continue;
                    }
                    replacement = Some(dst_meta);
                }
                ConflictAction::Merge => {
                    if !can_merge {
                        errors.push(format!(
                            "Cannot merge {file_name}; use Overwrite or Auto-Rename"
                        ));
                        continue;
                    }
                    merge_dir = true;
                }
            }
        }

        let mut partial_state = PartialDirState::default();
        let src_prescanned_bytes = per_source_bytes.get(idx).copied().unwrap_or(0);
        let mut progress = |name: &str, done| emit_progress(name, idx, done, false);

        if merge_dir {
            let merge_res = merge_dir_recursive(
                op,
                src,
                &dst,
                &cancel,
                &mut bytes_done,
                &mut policies,
                &mut replacements,
                &mut skipped,
                &mut errors,
                &mut partial_state,
                &mut unremoved_move_sources,
                &event_tx,
                &resolve_rx,
                &repaint_ctx,
                &mut progress,
                hooks,
            );
            match merge_res {
                Ok(res) => {
                    if !res.had_child_error && (res.had_child_success || !res.had_child_skip) {
                        ok_count += 1;
                    }
                    if res.had_child_success || res.src_removed {
                        merged_dirs.push(MergedDir {
                            src: src.clone(),
                            dst,
                            src_removed: res.src_removed,
                        });
                    }
                }
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        && cancel.load(Ordering::Relaxed) =>
                {
                    if partial_state.has_partial_output() {
                        partial_items.push(PartialTransferItem {
                            src: src.clone(),
                            dst,
                            completed_children: partial_state.completed_children,
                            cancelled_child: partial_state.cancelled_child,
                        });
                    } else {
                        cancelled_remaining.push(src.clone());
                    }
                    cancelled_remaining.extend(sources[idx + 1..].iter().cloned());
                    break;
                }
                Err(e) => {
                    errors.push(format!("{file_name}: {e}"));
                }
            }
            emit_progress(&file_name, idx + 1, bytes_done, true);
            continue;
        }

        let res: io::Result<MoveOutcome> = match (op, replacement.as_ref()) {
            (TransferOp::Copy, Some(old)) => copy_file_chunked(
                src,
                &dst,
                Some(old),
                &cancel,
                &mut bytes_done,
                &mut progress,
            )
            .map(|()| MoveOutcome::Completed),
            (TransferOp::Copy, None) => copy_chunked_recursive(
                src,
                &dst,
                &cancel,
                &mut bytes_done,
                &mut partial_state,
                &mut progress,
            )
            .map(|()| MoveOutcome::Completed),
            (TransferOp::Move, old) => move_chunked_with(
                src,
                &dst,
                old,
                src_prescanned_bytes,
                &cancel,
                &mut bytes_done,
                &mut partial_state,
                &mut progress,
                hooks,
            ),
        };

        match res {
            Ok(MoveOutcome::Completed) => {
                ok_count += 1;
                if replacement.is_some() {
                    replacements.push((src.clone(), dst));
                } else {
                    completed_pairs.push((src.clone(), dst));
                }
            }
            Ok(MoveOutcome::CopiedSourceNotRemoved(rm_err)) => {
                let err_str = rm_err.to_string();
                errors.push(format!(
                    "{file_name}: Copied to {}, but original source could not be removed ({err_str}); kept both copies",
                    dst.display()
                ));
                unremoved_move_sources.push(UnremovedMoveSource {
                    src: src.clone(),
                    dst,
                    error: err_str,
                });
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted && cancel.load(Ordering::Relaxed) => {
                if partial_state.has_partial_output() {
                    partial_items.push(PartialTransferItem {
                        src: src.clone(),
                        dst,
                        completed_children: partial_state.completed_children,
                        cancelled_child: partial_state.cancelled_child,
                    });
                } else {
                    cancelled_remaining.push(src.clone());
                }
                cancelled_remaining.extend(sources[idx + 1..].iter().cloned());
                break;
            }
            Err(e) => {
                let msg = format!("{file_name}: {e}");
                errors.push(msg);
            }
        }

        emit_progress(&file_name, idx + 1, bytes_done, true);
    }

    let report = TransferReport {
        completed_items: ok_count,
        skipped_items: skipped,
        partial_items,
        cancelled_remaining,
        unremoved_move_sources,
    };
    let event = TransferEvent::Finished {
        op,
        ok_count,
        skipped,
        cancelled: cancel.load(Ordering::Relaxed),
        completed_pairs,
        replacements,
        merged_dirs,
        errors,
        target_dir,
    };
    let _ = event_tx.send(WorkerEvent::Finished { event, report });
    repaint_ctx.request_repaint();
}

fn can_overwrite_metadata(
    op: TransferOp,
    src_is_file: bool,
    src_dev: u64,
    src_ino: u64,
    dst_is_file: bool,
    dst_dev: u64,
    dst_ino: u64,
) -> bool {
    dst_is_file
        && src_is_file
        && (src_dev, src_ino) != (dst_dev, dst_ino)
        && (op != TransferOp::Move || src_dev == dst_dev)
}

fn same_directory(src: &Path, target_dir: &Path) -> bool {
    let Some(parent) = src.parent() else {
        return false;
    };
    if parent == target_dir {
        return true;
    }
    match (fs::canonicalize(parent), fs::canonicalize(target_dir)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn can_overwrite_pair(
    op: TransferOp,
    src: &Path,
    src_meta: &fs::Metadata,
    dst: &Path,
    dst_meta: &fs::Metadata,
) -> bool {
    #[cfg(unix)]
    {
        let _ = (src, dst);
        let (sd, si) = meta_dev_ino(src_meta);
        let (dd, di) = meta_dev_ino(dst_meta);
        can_overwrite_metadata(op, src_meta.is_file(), sd, si, dst_meta.is_file(), dd, di)
    }
    #[cfg(not(unix))]
    {
        let (Some((sd, si)), Some((dd, di))) = (path_dev_ino(src), path_dev_ino(dst)) else {
            return false;
        };
        can_overwrite_metadata(op, src_meta.is_file(), sd, si, dst_meta.is_file(), dd, di)
    }
}

#[cfg(unix)]
fn meta_dev_ino(m: &fs::Metadata) -> (u64, u64) {
    (m.dev(), m.ino())
}

fn path_dev_ino(path: &Path) -> Option<(u64, u64)> {
    fs_ops::file_id_for_path(path, false)
}

fn file_dev_ino(file: &File) -> Option<(u64, u64)> {
    fs_ops::file_id_for_file(file)
}

// Exchange changes ctime, so only check it before the swap.
fn same_version(a: &fs::Metadata, b: &fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        let stamp = |m: &fs::Metadata| (m.dev(), m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        stamp(a) == stamp(b)
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

fn check_unchanged(path: &Path, expected: &fs::Metadata) -> io::Result<()> {
    let current = fs::symlink_metadata(path)?;
    #[cfg(unix)]
    let ctime_changed =
        (current.ctime(), current.ctime_nsec()) != (expected.ctime(), expected.ctime_nsec());
    #[cfg(not(unix))]
    let ctime_changed = false;
    if !same_version(&current, expected) || ctime_changed {
        return Err(io::Error::other(format!("{} changed; retry the transfer", path.display())));
    }
    Ok(())
}

fn replace_file_with_ids(
    incoming: &Path,
    new: &fs::Metadata,
    incoming_id: Option<(u64, u64)>,
    dst: &Path,
    old: &fs::Metadata,
    dst_id: Option<(u64, u64)>,
    cancel: &AtomicBool,
) -> io::Result<()> {
    #[cfg(not(windows))]
    let _ = (incoming_id, dst_id);
    // Hold `O_NOFOLLOW` / `FILE_FLAG_OPEN_REPARSE_POINT` handles on both endpoints to verify
    // they still refer to the approved files right before the exchange.
    let incoming_fd = fs_ops::open_nosymlink(incoming)?;
    let dst_fd = match fs_ops::open_nosymlink(dst) {
        Ok(fd) => fd,
        Err(err) => {
            fs_ops::close_fd(incoming_fd);
            return Err(err);
        }
    };
    let result = (|| {
        if !fs_ops::fd_matches_expected(incoming_fd, new)? {
            return Err(io::Error::other("Incoming file changed before overwrite"));
        }
        if !fs_ops::fd_matches_expected(dst_fd, old)? {
            return Err(io::Error::other("Destination changed; retry the transfer"));
        }
        #[cfg(windows)]
        {
            if let Some(id) = incoming_id
                && !fs_ops::fd_matches_file_id(incoming_fd, id)?
            {
                return Err(io::Error::other("Incoming file identity changed before overwrite"));
            }
            if let Some(id) = dst_id
                && !fs_ops::fd_matches_file_id(dst_fd, id)?
            {
                return Err(io::Error::other("Destination identity changed; retry the transfer"));
            }
        }

        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }

        // Atomically swap the two paths. `renameat2(RENAME_EXCHANGE)` is atomic:
        // no other process can interleave between removing and inserting entries.
        fs_ops::rename_exchange(incoming, dst)?;

        // Post-exchange, verify the paths hold the expected inodes/file IDs.
        let current_incoming = fs::symlink_metadata(incoming)?;
        let current_dst = fs::symlink_metadata(dst)?;
        #[cfg(windows)]
        let ids_swapped = (incoming_id.is_none() || path_dev_ino(dst) == incoming_id)
            && (dst_id.is_none() || path_dev_ino(incoming) == dst_id);
        #[cfg(not(windows))]
        let ids_swapped = true;
        if !same_version(&current_incoming, old) || !same_version(&current_dst, new) || !ids_swapped {
            // Roll back: swap again to restore both endpoints.
            let _ = fs_ops::rename_exchange(incoming, dst);
            return Err(io::Error::other("File changed; overwrite rolled back"));
        }

        Ok(())
    })();
    fs_ops::close_fd(incoming_fd);
    fs_ops::close_fd(dst_fd);
    if result.is_ok() {
        let _ = fs::remove_file(incoming);
        fs_ops::sync_parent_dir(dst)?;
    }
    result
}

#[derive(Clone, Copy)]
struct CopyFileOps {
    set_permissions: fn(&File, fs::Permissions) -> io::Result<()>,
    set_modified: fn(&File, SystemTime) -> io::Result<()>,
    sync_all: fn(&File) -> io::Result<()>,
    close_file: fn(File) -> io::Result<()>,
    post_close_len: fn(&Path) -> io::Result<u64>,
}

#[cfg(unix)]
fn close_file_checked(file: File) -> io::Result<()> {
    use std::os::fd::IntoRawFd;
    let fd = file.into_raw_fd();
    // SAFETY: `fd` is uniquely owned after `into_raw_fd()` and closed exactly once.
    // On Linux, never retry `close(2)` after error (including EINTR) as the fd is already released.
    if unsafe { libc::close(fd) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(unix))]
fn close_file_checked(file: File) -> io::Result<()> {
    drop(file);
    Ok(())
}

impl CopyFileOps {
    fn real() -> Self {
        Self {
            set_permissions: File::set_permissions,
            set_modified: File::set_modified,
            sync_all: File::sync_all,
            close_file: close_file_checked,
            post_close_len: |path| fs::symlink_metadata(path).map(|m| m.len()),
        }
    }
}

fn verify_copied_output_len(
    dst: &Path,
    bytes_written: u64,
    expected_len: u64,
    reported_len: Option<u64>,
) -> io::Result<()> {
    if bytes_written != expected_len {
        return Err(io::Error::other("Source size changed during copy"));
    }
    match reported_len {
        Some(len) if len == expected_len => Ok(()),
        // On uncached GVFS/FUSE/MTP sequential write streams only, stat can report 0
        // immediately after a clean close even when all expected bytes were written.
        // Never tolerate 0 on local filesystems or failed stat (`None`) anywhere.
        Some(0) if fs_ops::is_gvfs_path(dst) => Ok(()),
        None => Err(io::Error::other("Could not verify copied file size after close")),
        Some(_) => Err(io::Error::other("Copied file size did not match source")),
    }
}

fn copy_file_chunked(
    src: &Path,
    dst: &Path,
    old: Option<&fs::Metadata>,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<()> {
    copy_file_chunked_with(
        src,
        dst,
        old,
        cancel,
        bytes_done,
        on_progress,
        CopyFileOps::real(),
    )
}

fn copy_file_chunked_with(
    src: &Path,
    dst: &Path,
    old: Option<&fs::Metadata>,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
    ops: CopyFileOps,
) -> io::Result<()> {
    let mut reader = File::open(src)?;
    let meta = reader.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::other("Expected a regular file"));
    }
    let old_id = old.and_then(|_| path_dev_ino(dst));
    // Only publish a replacement after every write has succeeded. Exclusive creation
    // also protects an unoccupied destination that appeared after conflict checking.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let output = if old.is_some() {
        dst.with_file_name(format!(
            ".nautix-{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ))
    } else {
        dst.to_owned()
    };
    let mut open_opts = File::options();
    open_opts.write(true).create_new(true);
    #[cfg(unix)]
    open_opts.mode(0o600);
    let mut writer = open_opts.open(&output)?;
    let owned_id = file_dev_ino(&writer);
    let write_res = (|| -> io::Result<u64> {
        let bytes_written =
            stream_contents(src, &mut reader, &mut writer, cancel, bytes_done, on_progress)?;
        if bytes_written != meta.len() || reader.metadata()?.len() != meta.len() {
            return Err(io::Error::other("Source size changed during copy"));
        }
        if let Ok(mtime) = meta.modified()
            && let Err(err) = (ops.set_modified)(&writer, mtime)
            && !fs_ops::is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        writer.flush()?;
        if let Err(err) = (ops.sync_all)(&writer)
            && !fs_ops::is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        if let Err(err) = (ops.set_permissions)(&writer, meta.permissions())
            && !fs_ops::is_nonfatal_fs_attr_error(&err)
        {
            return Err(err);
        }
        Ok(bytes_written)
    })();
    // Explicitly check `close(2)` rather than silently dropping `writer` so delayed
    // FUSE/MTP/SMB/NFS flush errors (`EIO`/`ENOSPC`) abort and trigger cleanup before
    // any overwrite swap or cross-device source deletion.
    let close_res = (ops.close_file)(writer);

    let result = (|| -> io::Result<()> {
        let bytes_written = write_res?;
        close_res?;
        let reported_len = (ops.post_close_len)(&output).ok();
        verify_copied_output_len(dst, bytes_written, meta.len(), reported_len)?;
        if let Some(old) = old {
            check_unchanged(src, &meta)?;
            let output_meta = fs::symlink_metadata(&output)?;
            replace_file_with_ids(&output, &output_meta, owned_id, dst, old, old_id, cancel)?;
            // `replace_file_with_ids` exchanged output with dst; output now holds the old content,
            // so remove it to complete the replacement.
            let _ = fs::remove_file(&output);
        } else {
            fs_ops::sync_parent_dir(dst)?;
        }
        Ok(())
    })();
    if result.is_err()
        && let Some(owned) = owned_id
        && path_dev_ino(&output) == Some(owned)
    {
        let _ = fs::remove_file(&output);
    }
    result
}

fn stream_contents(
    src: &Path,
    reader: &mut File,
    writer: &mut File,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<u64> {
    let name = src
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();

    let mut written_this_file = 0u64;
    let mut buf = vec![0u8; CHUNK_SIZE];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
        }
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        written_this_file = written_this_file.saturating_add(n as u64);
        *bytes_done = bytes_done.saturating_add(n as u64);
        on_progress(&name, *bytes_done);
    }
    Ok(written_this_file)
}

fn copy_chunked_recursive(
    src: &Path,
    dst: &Path,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    partial: &mut PartialDirState,
    on_progress: &mut impl FnMut(&str, u64),
) -> io::Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    let meta = fs::symlink_metadata(src)?;
    if meta.file_type().is_symlink() {
        let link_target = fs::read_link(src)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(link_target, dst)?;
        #[cfg(windows)]
        {
            if fs::metadata(src).is_ok_and(|m| m.is_dir()) {
                std::os::windows::fs::symlink_dir(&link_target, dst)?;
            } else {
                std::os::windows::fs::symlink_file(&link_target, dst)?;
            }
        }
        return Ok(());
    }
    if meta.is_dir() {
        if fs_ops::is_same_or_descendant(src, dst) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Cannot copy a folder into itself",
            ));
        }
        fs::create_dir(dst)?;
        partial.created_root = true;
        let mut entries: Vec<_> = fs::read_dir(src)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let child_dst = dst.join(entry.file_name());
            if cancel.load(Ordering::Relaxed) {
                if partial.cancelled_child.is_none() {
                    partial.cancelled_child = Some(child_dst);
                }
                return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
            }
            match copy_chunked_recursive(
                &entry.path(),
                &child_dst,
                cancel,
                bytes_done,
                partial,
                on_progress,
            ) {
                Ok(()) => partial.completed_children.push(child_dst),
                Err(e)
                    if e.kind() == io::ErrorKind::Interrupted
                        && cancel.load(Ordering::Relaxed) =>
                {
                    if partial.cancelled_child.is_none() {
                        partial.cancelled_child = Some(child_dst);
                    }
                    return Err(e);
                }
                Err(e) => return Err(e),
            }
        }
        if let Ok(mtime) = meta.modified() {
            let _ = fs_ops::set_path_mtime(dst, mtime);
        }
        let _ = fs::set_permissions(dst, meta.permissions());
        Ok(())
    } else if meta.is_file() {
        copy_file_chunked(src, dst, None, cancel, bytes_done, on_progress)
    } else {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("Cannot copy special file: {}", src.display()),
        ))
    }
}

#[allow(clippy::too_many_arguments)]
fn move_chunked_with(
    src: &Path,
    dst: &Path,
    old: Option<&fs::Metadata>,
    src_prescanned_bytes: u64,
    cancel: &AtomicBool,
    bytes_done: &mut u64,
    partial: &mut PartialDirState,
    on_progress: &mut impl FnMut(&str, u64),
    hooks: TransferHooks,
) -> io::Result<MoveOutcome> {
    if src == dst {
        return Ok(MoveOutcome::Completed);
    }
    if fs::symlink_metadata(src).is_ok_and(|m| m.is_dir()) && fs_ops::is_same_or_descendant(src, dst) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot move a folder into itself",
        ));
    }
    let moved = if let Some(old) = old {
        let src_id = path_dev_ino(src);
        let dst_id = path_dev_ino(dst);
        let new = fs::symlink_metadata(src)?;
        if !new.is_file() {
            return Err(io::Error::other("Move source changed; retry the transfer"));
        }
        replace_file_with_ids(src, &new, src_id, dst, old, dst_id, cancel)
    } else {
        (hooks.rename_no_replace)(src, dst).and_then(|()| {
            fs_ops::sync_parent_dir(dst)?;
            if src.parent() != dst.parent() {
                let _ = fs_ops::sync_parent_dir(src);
            }
            Ok(())
        })
    };
    match moved {
        Ok(()) => {
            if src_prescanned_bytes > 0 {
                *bytes_done = bytes_done.saturating_add(src_prescanned_bytes);
            } else if let Ok(meta) = fs::symlink_metadata(dst)
                && meta.is_file()
            {
                *bytes_done = bytes_done.saturating_add(meta.len());
            }
            Ok(MoveOutcome::Completed)
        }
        Err(e) if is_cross_device_err(&e) && old.is_none() => {
            copy_chunked_recursive(src, dst, cancel, bytes_done, partial, on_progress)?;
            match (hooks.remove_source)(src) {
                Ok(()) => Ok(MoveOutcome::Completed),
                Err(rm_err) => Ok(MoveOutcome::CopiedSourceNotRemoved(rm_err)),
            }
        }
        Err(e) if is_cross_device_err(&e) => Err(io::Error::other(
            "Cannot overwrite across drives during a move; use Auto-Rename",
        )),
        Err(e) => Err(e),
    }
}

fn is_cross_device_err(e: &io::Error) -> bool {
    #[cfg(unix)]
    {
        e.raw_os_error() == Some(libc::EXDEV)
    }
    #[cfg(windows)]
    {
        e.raw_os_error() == Some(17) // ERROR_NOT_SAME_DEVICE
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = e;
        false
    }
}

#[cfg(all(test, unix))]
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
        let p = std::env::temp_dir()
            .join(format!("nautix-transfer-test-{label}-{nanos}-{n}"));
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn move_chunked(
        src: &Path,
        dst: &Path,
        old: Option<&fs::Metadata>,
        cancel: &AtomicBool,
        bytes_done: &mut u64,
        on_progress: &mut impl FnMut(&str, u64),
    ) -> io::Result<()> {
        let mut partial = PartialDirState::default();
        move_chunked_with(
            src,
            dst,
            old,
            0,
            cancel,
            bytes_done,
            &mut partial,
            on_progress,
            TransferHooks::real(),
        )
        .map(|_| ())
    }

    #[test]
    fn cross_device_move_disables_can_overwrite() {
        // Cross-device Move must NOT offer Overwrite (atomic exchange only works on same device).
        assert!(!can_overwrite_metadata(
            TransferOp::Move,
            true,
            1,
            100,
            true,
            2,
            200,
        ));
        // Same-device Move between distinct regular files allows Overwrite.
        assert!(can_overwrite_metadata(
            TransferOp::Move,
            true,
            1,
            100,
            true,
            1,
            200,
        ));
        // Cross-device Copy allows Overwrite (copies to sibling temp file on destination FS first).
        assert!(can_overwrite_metadata(
            TransferOp::Copy,
            true,
            1,
            100,
            true,
            2,
            200,
        ));
        // Same inode is never overwritable.
        assert!(!can_overwrite_metadata(
            TransferOp::Copy,
            true,
            1,
            100,
            true,
            1,
            100,
        ));
    }

    #[test]
    fn overwrite_rejects_same_size_destination_edits() {
        let base = temp_dir("edited-destination");
        let src = base.join("src");
        let dst = base.join("dst");
        fs::write(&src, b"new").unwrap();
        for op in [TransferOp::Copy, TransferOp::Move] {
            fs::write(&dst, b"old").unwrap();
            File::options().write(true).open(&dst).unwrap().set_modified(UNIX_EPOCH).unwrap();
            let old = fs::metadata(&dst).unwrap();
            fs::write(&dst, b"abc").unwrap();
            let cancel = AtomicBool::new(false);
            let result = match op {
                TransferOp::Copy => copy_file_chunked(&src, &dst, Some(&old), &cancel, &mut 0, &mut |_, _| {}),
                TransferOp::Move => move_chunked(&src, &dst, Some(&old), &cancel, &mut 0, &mut |_, _| {}),
            };
            assert_eq!(fs::read(&dst).unwrap(), b"abc");
            assert_eq!(fs::read(&src).unwrap(), b"new");
            assert!(result.is_err());
        }
        let approved = fs::metadata(&dst).unwrap();
        move_chunked(&src, &dst, Some(&approved), &AtomicBool::new(false), &mut 0, &mut |_, _| {}).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), b"new");
        assert!(!src.exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn overwrite_preserves_destination_on_source_edit_or_cancel() {
        let base = temp_dir("interrupted");
        let src = base.join("src");
        let dst = base.join("dst");
        for edit in [true, false] {
            fs::write(&src, b"new").unwrap();
            File::options().write(true).open(&src).unwrap().set_modified(UNIX_EPOCH).unwrap();
            fs::write(&dst, b"old").unwrap();
            let old = fs::metadata(&dst).unwrap();
            let cancel = AtomicBool::new(false);
            let result = copy_file_chunked(&src, &dst, Some(&old), &cancel, &mut 0, &mut |_, _| {
                if edit {
                    fs::write(&src, b"abc").unwrap();
                } else {
                    cancel.store(true, Ordering::Relaxed);
                }
            });
            assert_eq!(fs::read(&dst).unwrap(), b"old");
            assert!(result.is_err());
            assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
        }
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn failed_overwrite_preserves_old_file() {
        for op in [TransferOp::Copy, TransferOp::Move] {
            let base = temp_dir("failed-overwrite");
            let src = base.join("notes");
            let target = base.join("out");
            fs::create_dir(&target).unwrap();
            let dst = target.join("notes");
            fs::write(&src, b"new").unwrap();
            fs::write(&dst, b"old").unwrap();
            let mut job = ActiveTransfer::spawn(op, vec![src.clone()], target, egui::Context::default());
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                assert!(Instant::now() < deadline);
                if let Some(TransferEvent::Finished { errors, ok_count, .. }) = job.poll() {
                    assert_eq!(ok_count, 0);
                    assert!(!errors.is_empty());
                    break;
                }
                if job.pending_conflict.is_some() {
                    fs::rename(&src, base.join("relocated")).unwrap();
                    job.resolve_conflict(ConflictAction::Overwrite, false);
                }
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(fs::read(&dst).ok().as_deref(), Some(&b"old"[..]));
            assert_eq!(fs::read(base.join("relocated")).unwrap(), b"new");
            fs::remove_dir_all(base).unwrap();
        }
    }

    #[test]
    fn overwrite_all_cannot_erase_a_directory() {
        let base = temp_dir("mixed-conflicts");
        let out = base.join("out");
        fs::create_dir_all(out.join("folder")).unwrap();
        fs::write(out.join("folder/keep"), b"safe").unwrap();
        fs::create_dir(base.join("folder")).unwrap();
        fs::write(out.join("file"), b"old").unwrap();
        fs::write(base.join("file"), b"new").unwrap();
        let (tx, rx) = mpsc::channel();
        let (answers, decisions) = mpsc::channel();
        answers.send(ConflictResolution { action: ConflictAction::Overwrite, apply_to_all: true }).unwrap();
        drop(answers);
        run_transfer_with_hooks(
            TransferOp::Copy,
            vec![base.join("file"), base.join("folder")],
            out.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
            decisions,
            egui::Context::default(),
            TransferHooks::real(),
        );
        assert_eq!(fs::read(out.join("file")).unwrap(), b"new");
        assert_eq!(fs::read(out.join("folder/keep")).unwrap(), b"safe");
        assert!(matches!(
            rx.iter().last(),
            Some(WorkerEvent::Finished {
                event: TransferEvent::Finished {
                    ok_count: 1,
                    errors,
                    ..
                },
                ..
            }) if !errors.is_empty()
        ));
        fs::remove_dir_all(base).unwrap();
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
            if let Some(TransferEvent::Finished { errors, .. }) = xfer3.poll() {
                saw_err = !errors.is_empty();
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
        let report4 = xfer4.take_report().expect("report captured on finish");
        assert_eq!(report4.completed_items, 1);
        assert!(report4.status_detail().is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe07_mid_folder_cancellation_preserves_preexisting_and_reports_partial() {
        let base = temp_dir("safe07-mid-folder-cancel");
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        fs::create_dir_all(src_dir.join("folder_a")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        // Pre-existing files in target that must survive untouched
        fs::write(dst_dir.join("preexisting.txt"), b"keep-me").unwrap();
        fs::write(dst_dir.join("skip_me.txt"), b"original-skip-bytes").unwrap();

        let skip_src = src_dir.join("skip_me.txt");
        let done_src = src_dir.join("done_first.txt");
        let folder_src = src_dir.join("folder_a");
        let tail_src = src_dir.join("unstarted_tail.txt");
        fs::write(&skip_src, b"incoming-skip").unwrap();
        fs::write(&done_src, b"done-bytes").unwrap();
        fs::write(folder_src.join("01_first.txt"), b"child-one-bytes").unwrap();
        // > 256KB so stream_contents performs >= 2 reads and honors cancel mid-file deterministically
        fs::write(folder_src.join("02_cancel_here.bin"), vec![0xABu8; CHUNK_SIZE * 2]).unwrap();
        fs::write(folder_src.join("03_unstarted.txt"), b"never-copied").unwrap();
        fs::write(&tail_src, b"tail-bytes").unwrap();

        fn cancel_on_target(name: &str, cancel: &AtomicBool) {
            if name == "02_cancel_here.bin" {
                cancel.store(true, Ordering::Relaxed);
            }
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel();
        let (resolve_tx, resolve_rx) = mpsc::channel();

        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Copy,
                vec![skip_src, done_src, folder_src, tail_src],
                dst_dir,
                cancel,
                tx,
                resolve_rx,
                egui::Context::default(),
                TransferHooks {
                    on_progress: cancel_on_target,
                    ..TransferHooks::real()
                },
            );
        });

        let mut finished = None;
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(_) => {
                    resolve_tx
                        .send(ConflictResolution {
                            action: ConflictAction::Skip,
                            apply_to_all: false,
                        })
                        .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished { event, report } => {
                    finished = Some((event, report));
                    break;
                }
            }
        }
        worker.join().unwrap();

        let (
            TransferEvent::Finished {
                ok_count,
                skipped,
                cancelled,
                completed_pairs,
                errors,
                target_dir,
                ..
            },
            report,
        ) = finished.expect("finished event");

        assert!(cancelled);
        assert!(errors.is_empty(), "cancellation is not an error: {errors:?}");
        assert_eq!(ok_count, 1);
        assert_eq!(skipped, 1);
        assert_eq!(completed_pairs.len(), 1);
        assert_eq!(completed_pairs[0].1, target_dir.join("done_first.txt"));

        assert_eq!(report.completed_items, 1);
        assert_eq!(report.skipped_items, 1);
        assert_eq!(report.partial_items.len(), 1);
        let partial = &report.partial_items[0];
        assert_eq!(partial.dst, target_dir.join("folder_a"));
        assert_eq!(
            partial.completed_children,
            vec![target_dir.join("folder_a/01_first.txt")]
        );
        assert_eq!(
            partial.cancelled_child,
            Some(target_dir.join("folder_a/02_cancel_here.bin"))
        );
        assert_eq!(report.cancelled_remaining, vec![src_dir.join("unstarted_tail.txt")]);
        assert!(report.status_detail().is_some());

        // Pre-existing files preserved, completed child intact, interrupted child cleaned up
        assert_eq!(fs::read(target_dir.join("preexisting.txt")).unwrap(), b"keep-me");
        assert_eq!(
            fs::read(target_dir.join("skip_me.txt")).unwrap(),
            b"original-skip-bytes"
        );
        assert_eq!(fs::read(target_dir.join("done_first.txt")).unwrap(), b"done-bytes");
        assert_eq!(
            fs::read(target_dir.join("folder_a/01_first.txt")).unwrap(),
            b"child-one-bytes"
        );
        assert!(
            !target_dir.join("folder_a/02_cancel_here.bin").exists(),
            "partially written cancelled file must be removed"
        );
        assert!(!target_dir.join("folder_a/03_unstarted.txt").exists());
        assert!(!target_dir.join("unstarted_tail.txt").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe08_cross_device_move_source_removal_failure_preserves_intact_copy() {
        fn exdev_rename(_src: &Path, _dst: &Path) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        }
        fn fail_remove(_src: &Path) -> io::Result<()> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "simulated source removal failure",
            ))
        }
        fn panic_remove(_src: &Path) -> io::Result<()> {
            panic!("remove_source must never be called when copy fails or is cancelled");
        }

        let base = temp_dir("safe08-exdev");
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        fs::create_dir_all(src_dir.join("dir_item")).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();

        let src_file = src_dir.join("doc.txt");
        let src_folder = src_dir.join("dir_item");
        fs::write(&src_file, b"file-payload").unwrap();
        fs::write(src_folder.join("nested.txt"), b"nested-payload").unwrap();

        let (tx, rx) = mpsc::channel();
        let (_resolve_tx, resolve_rx) = mpsc::channel();
        run_transfer_with_hooks(
            TransferOp::Move,
            vec![src_file.clone(), src_folder.clone()],
            dst_dir.clone(),
            Arc::new(AtomicBool::new(false)),
            tx,
            resolve_rx,
            egui::Context::default(),
            TransferHooks {
                rename_no_replace: exdev_rename,
                remove_source: fail_remove,
                ..TransferHooks::real()
            },
        );

        let Some(WorkerEvent::Finished {
            event:
                TransferEvent::Finished {
                    ok_count,
                    completed_pairs,
                    errors,
                    ..
                },
            report,
        }) = rx.iter().last()
        else {
            panic!("expected Finished event");
        };

        // Must NOT be reported as a completed move!
        assert_eq!(ok_count, 0);
        assert!(completed_pairs.is_empty());
        assert_eq!(errors.len(), 2);
        assert!(
            errors
                .iter()
                .all(|e| e.contains("original source could not be removed"))
        );
        assert_eq!(report.unremoved_move_sources.len(), 2);
        assert_eq!(report.unremoved_move_sources[0].src, src_file);
        assert_eq!(report.unremoved_move_sources[0].dst, dst_dir.join("doc.txt"));
        assert_eq!(report.unremoved_move_sources[1].src, src_folder);
        assert_eq!(report.unremoved_move_sources[1].dst, dst_dir.join("dir_item"));
        assert!(
            report
                .status_detail()
                .is_some_and(|s| s.contains("copied without removing source"))
        );

        // Both original and copied data remain intact; never delete the only intact copy
        assert_eq!(fs::read(&src_file).unwrap(), b"file-payload");
        assert_eq!(fs::read(dst_dir.join("doc.txt")).unwrap(), b"file-payload");
        assert_eq!(fs::read(src_folder.join("nested.txt")).unwrap(), b"nested-payload");
        assert_eq!(
            fs::read(dst_dir.join("dir_item/nested.txt")).unwrap(),
            b"nested-payload"
        );

        // If cross-device copy is cancelled before finishing, source removal must NEVER run
        let dst_dir2 = base.join("dst2");
        fs::create_dir_all(&dst_dir2).unwrap();
        let cancel = Arc::new(AtomicBool::new(true));
        let (tx2, rx2) = mpsc::channel();
        let (_rtx2, rrx2) = mpsc::channel();
        run_transfer_with_hooks(
            TransferOp::Move,
            vec![src_file.clone()],
            dst_dir2,
            cancel,
            tx2,
            rrx2,
            egui::Context::default(),
            TransferHooks {
                rename_no_replace: exdev_rename,
                remove_source: panic_remove,
                ..TransferHooks::real()
            },
        );
        let Some(WorkerEvent::Finished {
            event: TransferEvent::Finished { cancelled, ok_count, .. },
            ..
        }) = rx2.iter().last()
        else {
            panic!("expected Finished event");
        };
        assert!(cancelled);
        assert_eq!(ok_count, 0);
        assert_eq!(fs::read(&src_file).unwrap(), b"file-payload");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn safe09_self_descendant_aliases_refused_before_conflict_and_same_dir_copy_uses_sibling() {
        let base = temp_dir("safe09-aliases");
        let root_dir = base.join("root");
        let folder = root_dir.join("folder");
        let sub = folder.join("sub");
        let outside = base.join("outside");
        let outside_escape = base.join("escape_target");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::create_dir_all(&outside_escape).unwrap();
        fs::write(folder.join("inside.txt"), b"inside").unwrap();
        fs::write(outside_escape.join("precious.txt"), b"keep-escape").unwrap();

        // Symlink aliases:
        // 1. alias_self -> folder
        // 2. alias_sub -> folder/sub
        // 3. folder/sub/folder -> outside_escape (exists inside descendant, points outside!)
        // 4. outside/folder -> folder/sub (dst itself is a symlink to descendant!)
        // 5. alias_root -> root (alias to folder's parent)
        let alias_self = base.join("alias_self");
        let alias_sub = base.join("alias_sub");
        let alias_root = base.join("alias_root");
        std::os::unix::fs::symlink(&folder, &alias_self).unwrap();
        std::os::unix::fs::symlink(&sub, &alias_sub).unwrap();
        std::os::unix::fs::symlink(&outside_escape, sub.join("folder")).unwrap();
        std::os::unix::fs::symlink(&sub, outside.join("folder")).unwrap();
        std::os::unix::fs::symlink(&root_dir, &alias_root).unwrap();

        // All 4 self/descendant cases must fail BEFORE conflict handling (no Conflict event!)
        for op in [TransferOp::Copy, TransferOp::Move] {
            for target in [folder.clone(), alias_self.clone(), alias_sub.clone(), outside.clone()] {
                let (tx, rx) = mpsc::channel();
                let (_rtx, rrx) = mpsc::channel();
                run_transfer_with_hooks(
                    op,
                    vec![folder.clone()],
                    target.clone(),
                    Arc::new(AtomicBool::new(false)),
                    tx,
                    rrx,
                    egui::Context::default(),
                    TransferHooks::real(),
                );
                let events: Vec<_> = rx.iter().collect();
                assert!(
                    !events.iter().any(|e| matches!(e, WorkerEvent::Conflict(_))),
                    "must refuse {op:?} into {} before conflict prompt",
                    target.display()
                );
                assert!(matches!(
                    events.last(),
                    Some(WorkerEvent::Finished {
                        event: TransferEvent::Finished {
                            ok_count: 0,
                            errors,
                            ..
                        },
                        ..
                    }) if !errors.is_empty()
                ));
            }
        }
        assert_eq!(
            fs::read(outside_escape.join("precious.txt")).unwrap(),
            b"keep-escape"
        );

        // Same-directory Copy (direct parent AND symlink alias to parent) uses distinct sibling names
        // with NO conflict prompt.
        let file = root_dir.join("note.txt");
        fs::write(&file, b"note-bytes").unwrap();
        for target in [root_dir.clone(), alias_root.clone()] {
            let (tx, rx) = mpsc::channel();
            let (_rtx, rrx) = mpsc::channel();
            run_transfer_with_hooks(
                TransferOp::Copy,
                vec![folder.clone(), file.clone()],
                target.clone(),
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
            let events: Vec<_> = rx.iter().collect();
            assert!(
                !events.iter().any(|e| matches!(e, WorkerEvent::Conflict(_))),
                "same-dir copy into {} must not prompt conflict",
                target.display()
            );
            assert!(matches!(
                events.last(),
                Some(WorkerEvent::Finished {
                    event: TransferEvent::Finished {
                        ok_count: 2,
                        errors,
                        ..
                    },
                    ..
                }) if errors.is_empty()
            ));
        }
        assert_eq!(
            fs::read(root_dir.join("folder (copy)/inside.txt")).unwrap(),
            b"inside"
        );
        assert_eq!(
            fs::read(root_dir.join("folder (copy 2)/inside.txt")).unwrap(),
            b"inside"
        );
        assert_eq!(
            fs::read(root_dir.join("note (copy).txt")).unwrap(),
            b"note-bytes"
        );
        assert_eq!(
            fs::read(root_dir.join("note (copy 2).txt")).unwrap(),
            b"note-bytes"
        );

        // Same-directory Move via symlink alias to parent skips cleanly as a no-op
        let (tx, rx) = mpsc::channel();
        let (_rtx, rrx) = mpsc::channel();
        run_transfer_with_hooks(
            TransferOp::Move,
            vec![file.clone()],
            alias_root,
            Arc::new(AtomicBool::new(false)),
            tx,
            rrx,
            egui::Context::default(),
            TransferHooks::real(),
        );
        assert!(matches!(
            rx.iter().last(),
            Some(WorkerEvent::Finished {
                event: TransferEvent::Finished {
                    ok_count: 0,
                    skipped: 1,
                    errors,
                    ..
                },
                ..
            }) if errors.is_empty()
        ));
        assert_eq!(fs::read(&file).unwrap(), b"note-bytes");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_file_chunked_tolerates_fuse_attr_errors_and_uncached_zero_len() {
        let base = temp_dir("fuse-copy-resilience");
        let src = base.join("photo.jpg");
        let payload = b"jpeg-stream-payload-1234567890";
        fs::write(&src, payload).unwrap();

        fn perm_eopnotsupp(_f: &File, _p: fs::Permissions) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        }
        fn perm_enosys(_f: &File, _p: fs::Permissions) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::ENOSYS))
        }
        fn perm_eperm(_f: &File, _p: fs::Permissions) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EPERM))
        }
        fn perm_einval(_f: &File, _p: fs::Permissions) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
        fn sync_einval(_f: &File) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EINVAL))
        }
        fn sync_eopnotsupp(_f: &File) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        }
        fn zero_post_len(_p: &Path) -> io::Result<u64> {
            Ok(0)
        }
        fn truncated_post_len(_p: &Path) -> io::Result<u64> {
            Ok(3)
        }
        fn fatal_perm_eio(_f: &File, _p: fs::Permissions) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EIO))
        }
        fn fatal_sync_enospc(_f: &File) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }
        fn stat_fails_eio(_p: &Path) -> io::Result<u64> {
            Err(io::Error::from_raw_os_error(libc::EIO))
        }
        fn close_fails_enospc(f: File) -> io::Result<()> {
            let _ = close_file_checked(f);
            Err(io::Error::from_raw_os_error(libc::ENOSPC))
        }

        // Direct unit tests for verify_copied_output_len GVFS vs local gating.
        let local_dst = Path::new("/tmp/local-dest.jpg");
        let gvfs_dst = Path::new("/run/user/1000/gvfs/mtp:host=phone/DCIM/photo.jpg");
        let expected = payload.len() as u64;

        // Local paths: reject Some(0) (for non-empty) and reject None.
        assert!(verify_copied_output_len(local_dst, expected, expected, Some(expected)).is_ok());
        assert!(verify_copied_output_len(local_dst, 0, 0, Some(0)).is_ok());
        assert!(verify_copied_output_len(local_dst, expected, expected, Some(0)).is_err());
        assert!(verify_copied_output_len(local_dst, expected, expected, None).is_err());
        assert!(verify_copied_output_len(local_dst, expected, expected, Some(3)).is_err());

        // GVFS paths: tolerate Some(0) ONLY when bytes_written == expected_len; still reject None & mismatches.
        assert!(verify_copied_output_len(gvfs_dst, expected, expected, Some(0)).is_ok());
        assert!(verify_copied_output_len(gvfs_dst, expected - 1, expected, Some(0)).is_err());
        assert!(verify_copied_output_len(gvfs_dst, expected, expected, None).is_err());
        assert!(verify_copied_output_len(gvfs_dst, expected, expected, Some(3)).is_err());

        // Non-fatal set_permissions errors must succeed on any target when real length matches.
        for (idx, set_perm_fn) in [
            perm_eopnotsupp as fn(&File, fs::Permissions) -> io::Result<()>,
            perm_enosys,
            perm_eperm,
            perm_einval,
        ]
        .into_iter()
        .enumerate()
        {
            let dst = base.join(format!("out-{idx}.jpg"));
            let cancel = AtomicBool::new(false);
            let mut done = 0u64;
            copy_file_chunked_with(
                &src,
                &dst,
                None,
                &cancel,
                &mut done,
                &mut |_, _| {},
                CopyFileOps {
                    set_permissions: set_perm_fn,
                    sync_all: sync_einval,
                    ..CopyFileOps::real()
                },
            )
            .expect("non-fatal chmod error must not abort copy");
            assert_eq!(done, expected);
            assert_eq!(fs::read(&dst).unwrap(), payload);
        }

        // Local path MUST reject post_close_len == 0 AND failed stat (None) and clean up partial output!
        let local_zero_dst = base.join("local-zero.jpg");
        assert!(
            copy_file_chunked_with(
                &src,
                &local_zero_dst,
                None,
                &AtomicBool::new(false),
                &mut 0,
                &mut |_, _| {},
                CopyFileOps {
                    post_close_len: zero_post_len,
                    ..CopyFileOps::real()
                },
            )
            .is_err(),
            "local copy must reject 0-byte post-close stat for non-empty file"
        );
        assert!(
            !local_zero_dst.exists(),
            "local 0-byte truncation must clean up partial destination"
        );

        let local_stat_err_dst = base.join("local-stat-err.jpg");
        assert!(
            copy_file_chunked_with(
                &src,
                &local_stat_err_dst,
                None,
                &AtomicBool::new(false),
                &mut 0,
                &mut |_, _| {},
                CopyFileOps {
                    post_close_len: stat_fails_eio,
                    ..CopyFileOps::real()
                },
            )
            .is_err(),
            "failed post-close stat (None) must abort copy"
        );
        assert!(!local_stat_err_dst.exists());

        // Delayed close(2) error (ENOSPC/EIO on FUSE/NFS/SMB release) must abort and clean up!
        let close_err_dst = base.join("close-fail.jpg");
        let close_err = copy_file_chunked_with(
            &src,
            &close_err_dst,
            None,
            &AtomicBool::new(false),
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                close_file: close_fails_enospc,
                ..CopyFileOps::real()
            },
        )
        .unwrap_err();
        assert_eq!(close_err.raw_os_error(), Some(libc::ENOSPC));
        assert!(
            !close_err_dst.exists(),
            "delayed close(2) error must clean up partial destination"
        );

        // Delayed close(2) error on overwrite must preserve the original destination!
        let close_overwrite_dst = base.join("close-overwrite.jpg");
        fs::write(&close_overwrite_dst, b"keep-me-safe").unwrap();
        let old_close_meta = fs::metadata(&close_overwrite_dst).unwrap();
        let close_ow_err = copy_file_chunked_with(
            &src,
            &close_overwrite_dst,
            Some(&old_close_meta),
            &AtomicBool::new(false),
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                close_file: close_fails_enospc,
                ..CopyFileOps::real()
            },
        )
        .unwrap_err();
        assert_eq!(close_ow_err.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(fs::read(&close_overwrite_dst).unwrap(), b"keep-me-safe");

        // When XDG_RUNTIME_DIR is a writable isolated temp dir, verify a GVFS destination
        // tolerates post_close_len == 0 after a clean close, while still rejecting stat failure (None).
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let gvfs_dir = rt
                .join("gvfs")
                .join(format!("nautix-xfer-gvfs-{}", std::process::id()));
            if fs::create_dir_all(&gvfs_dir).is_ok() {
                let gvfs_file = gvfs_dir.join("streamed.jpg");
                assert!(fs_ops::is_gvfs_path(&gvfs_file));
                copy_file_chunked_with(
                    &src,
                    &gvfs_file,
                    None,
                    &AtomicBool::new(false),
                    &mut 0,
                    &mut |_, _| {},
                    CopyFileOps {
                        set_permissions: perm_eopnotsupp,
                        sync_all: sync_eopnotsupp,
                        post_close_len: zero_post_len,
                        ..CopyFileOps::real()
                    },
                )
                .expect("GVFS path should tolerate uncached 0-byte post-close stat");
                assert_eq!(fs::read(&gvfs_file).unwrap(), payload);

                let gvfs_stat_err = gvfs_dir.join("stat-err.jpg");
                assert!(
                    copy_file_chunked_with(
                        &src,
                        &gvfs_stat_err,
                        None,
                        &AtomicBool::new(false),
                        &mut 0,
                        &mut |_, _| {},
                        CopyFileOps {
                            post_close_len: stat_fails_eio,
                            ..CopyFileOps::real()
                        },
                    )
                    .is_err(),
                    "GVFS path must still reject failed post-close stat (None)"
                );
                assert!(!gvfs_stat_err.exists());
                let _ = fs::remove_dir_all(&gvfs_dir);
            }
        }

        // Overwrite path tolerates non-fatal sync_all and set_permissions errors.
        let overwrite_dst = base.join("existing.jpg");
        fs::write(&overwrite_dst, b"old-bytes").unwrap();
        let old_meta = fs::metadata(&overwrite_dst).unwrap();
        copy_file_chunked_with(
            &src,
            &overwrite_dst,
            Some(&old_meta),
            &AtomicBool::new(false),
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                set_permissions: perm_eopnotsupp,
                sync_all: sync_eopnotsupp,
                ..CopyFileOps::real()
            },
        )
        .expect("overwrite should tolerate non-fatal sync_all/set_permissions errors");
        assert_eq!(fs::read(&overwrite_dst).unwrap(), payload);

        // Fatal I/O errors (EIO on chmod, ENOSPC on sync_all, or nonzero size mismatch)
        // must still fail AND clean up the partial destination file.
        let bad_perm_dst = base.join("fatal-perm.jpg");
        let err = copy_file_chunked_with(
            &src,
            &bad_perm_dst,
            None,
            &AtomicBool::new(false),
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                set_permissions: fatal_perm_eio,
                ..CopyFileOps::real()
            },
        )
        .unwrap_err();
        assert_eq!(err.raw_os_error(), Some(libc::EIO));
        assert!(!bad_perm_dst.exists(), "partial file must be cleaned up on EIO");

        let bad_len_dst = base.join("bad-len.jpg");
        assert!(
            copy_file_chunked_with(
                &src,
                &bad_len_dst,
                None,
                &AtomicBool::new(false),
                &mut 0,
                &mut |_, _| {},
                CopyFileOps {
                    post_close_len: truncated_post_len,
                    ..CopyFileOps::real()
                },
            )
            .is_err()
        );
        assert!(
            !bad_len_dst.exists(),
            "partial file must be cleaned up on non-zero length mismatch"
        );

        let sync_fail_dst = base.join("sync-fail.jpg");
        fs::write(&sync_fail_dst, b"keep-old").unwrap();
        let old_sync_meta = fs::metadata(&sync_fail_dst).unwrap();
        let sync_err = copy_file_chunked_with(
            &src,
            &sync_fail_dst,
            Some(&old_sync_meta),
            &AtomicBool::new(false),
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                sync_all: fatal_sync_enospc,
                ..CopyFileOps::real()
            },
        )
        .unwrap_err();
        assert_eq!(sync_err.raw_os_error(), Some(libc::ENOSPC));
        assert_eq!(fs::read(&sync_fail_dst).unwrap(), b"keep-old");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn copy_preserves_mtime_and_tolerates_nonfatal_mtime_errors() {
        let base = temp_dir("mtime-preserve");
        let src_dir = base.join("src_dir");
        fs::create_dir(&src_dir).unwrap();
        let src_file = src_dir.join("old.txt");
        fs::write(&src_file, b"ancient-data").unwrap();
        let past = UNIX_EPOCH + Duration::from_secs(1_580_000_000);
        fs_ops::set_path_mtime(&src_file, past).unwrap();
        fs_ops::set_path_mtime(&src_dir, past).unwrap();

        let dst_dir = base.join("dst_dir");
        let cancel = AtomicBool::new(false);
        let mut bytes_done = 0u64;
        let mut partial = PartialDirState::default();
        copy_chunked_recursive(
            &src_dir,
            &dst_dir,
            &cancel,
            &mut bytes_done,
            &mut partial,
            &mut |_, _| {},
        )
        .unwrap();

        assert_eq!(
            fs::metadata(dst_dir.join("old.txt"))
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_580_000_000
        );
        assert_eq!(
            fs::metadata(&dst_dir)
                .unwrap()
                .modified()
                .unwrap()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            1_580_000_000
        );

        // Non-fatal EOPNOTSUPP on set_modified (e.g. FAT/FUSE) must not fail copy.
        fn mtime_eopnotsupp(_f: &File, _t: SystemTime) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP))
        }
        let dst_fat = base.join("fat.txt");
        copy_file_chunked_with(
            &src_file,
            &dst_fat,
            None,
            &cancel,
            &mut 0,
            &mut |_, _| {},
            CopyFileOps {
                set_modified: mtime_eopnotsupp,
                ..CopyFileOps::real()
            },
        )
        .expect("non-fatal set_modified error must not abort copy");
        assert_eq!(fs::read(&dst_fat).unwrap(), b"ancient-data");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn scan_total_bytes_dedups_hardlinks_honors_cancel_and_skips_gvfs() {
        let base = temp_dir("scan-dedup");
        let f1 = base.join("a.bin");
        fs::write(&f1, vec![1u8; 4096]).unwrap();
        let hl = base.join("a_hardlink.bin");
        fs::hard_link(&f1, &hl).unwrap();
        let f2 = base.join("b.bin");
        fs::write(&f2, vec![2u8; 1024]).unwrap();

        let cancel = AtomicBool::new(false);
        assert_eq!(scan_sources_bytes(std::slice::from_ref(&base), &cancel).1, 4096 + 1024);

        // Pre-set cancel returns 0 immediately.
        let cancelled = AtomicBool::new(true);
        assert_eq!(scan_sources_bytes(std::slice::from_ref(&base), &cancelled).1, 0);

        // GVFS mount paths return 0 without walking.
        assert_eq!(
            scan_sources_bytes(
                &[PathBuf::from("/run/user/1000/gvfs/mtp:host=phone/DCIM")],
                &cancel
            )
            .1,
            0
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cross_device_move_removes_readonly_0555_source_dir_and_drop_cancels() {
        fn exdev_rename(_src: &Path, _dst: &Path) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        }

        let base = temp_dir("exdev-ro555");
        let src = base.join("ro_folder");
        let dst_parent = base.join("target");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst_parent).unwrap();
        fs::write(src.join("file.txt"), b"hello-ro").unwrap();

        if unsafe { libc::geteuid() } != 0 {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o555)).unwrap();

            let (tx, rx) = mpsc::channel();
            let (_rtx, rrx) = mpsc::channel();
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![src.clone()],
                dst_parent.clone(),
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks {
                    rename_no_replace: exdev_rename,
                    ..TransferHooks::real()
                },
            );
            let Some(WorkerEvent::Finished {
                event: TransferEvent::Finished { ok_count, errors, .. },
                ..
            }) = rx.iter().last()
            else {
                panic!("expected Finished event");
            };
            assert_eq!(ok_count, 1, "errors: {errors:?}");
            assert!(errors.is_empty());
            assert!(!src.exists(), "0o555 source dir must be removed after EXDEV move");
            assert_eq!(
                fs::read(dst_parent.join("ro_folder/file.txt")).unwrap(),
                b"hello-ro"
            );
            fs_ops::make_dir_tree_writable(&dst_parent.join("ro_folder"));
        }

        // Dropping ActiveTransfer sets cancel_flag = true.
        let (event_tx, event_rx) = mpsc::channel();
        let (resolve_tx, _resolve_rx) = mpsc::channel();
        let cancel_flag = Arc::new(AtomicBool::new(false));
        let xfer = ActiveTransfer {
            progress: TransferProgress {
                op: TransferOp::Copy,
                current_name: String::new(),
                items_done: 0,
                items_total: 0,
                bytes_done: 0,
                bytes_total: 0,
            },
            pending_conflict: None,
            cancel_flag: Arc::clone(&cancel_flag),
            resolve_tx,
            event_rx,
            report: None,
        };
        drop(event_tx);
        drop(xfer);
        assert!(cancel_flag.load(Ordering::Relaxed));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_copy_and_move_combine_disjoint_files_prompt_on_file_conflict_and_preserve_safe04() {
        let base = temp_dir("merge-basic");

        // 1. Copy + Merge (apply_to_all = true auto-merges subdirs, still prompts on colliding file!)
        let src_root = base.join("src_copy");
        let dst_root = base.join("dst_copy");
        fs::create_dir_all(src_root.join("project/sub")).unwrap();
        fs::create_dir_all(dst_root.join("project/sub")).unwrap();
        fs::write(src_root.join("project/new.txt"), b"from-src").unwrap();
        fs::write(src_root.join("project/sub/extra.txt"), b"extra-src").unwrap();
        fs::write(src_root.join("project/sub/shared.txt"), b"src-shared").unwrap();
        fs::write(dst_root.join("project/existing.txt"), b"keep-dst").unwrap();
        fs::write(dst_root.join("project/sub/shared.txt"), b"dst-shared").unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let src_proj = src_root.join("project");
        let dst_root_clone = dst_root.clone();
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Copy,
                vec![src_proj],
                dst_root_clone,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });

        let mut saw_dir_prompt = false;
        let mut saw_file_prompt = false;
        let mut finished = None;
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    if prompt.src_is_dir && prompt.dst_is_dir {
                        // SAFE-04: directories can NEVER be destructively overwritten, only merged!
                        assert!(!prompt.can_overwrite, "SAFE-04: dir must not allow Overwrite");
                        assert!(prompt.can_merge, "dir-vs-dir must allow Merge");
                        saw_dir_prompt = true;
                        rtx.send(ConflictResolution {
                            action: ConflictAction::Merge,
                            apply_to_all: true,
                        })
                        .unwrap();
                    } else {
                        // Subdir `sub` auto-merged under MergeAll; colliding file still prompts!
                        assert!(prompt.can_overwrite);
                        assert!(!prompt.can_merge);
                        assert_eq!(prompt.dst.file_name().unwrap(), "shared.txt");
                        saw_file_prompt = true;
                        rtx.send(ConflictResolution {
                            action: ConflictAction::Overwrite,
                            apply_to_all: false,
                        })
                        .unwrap();
                    }
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished { event, .. } => {
                    finished = Some(event);
                    break;
                }
            }
        }
        worker.join().unwrap();
        assert!(saw_dir_prompt);
        assert!(saw_file_prompt);
        assert!(matches!(
            finished,
            Some(TransferEvent::Finished { ok_count: 1, errors, .. }) if errors.is_empty()
        ));
        assert_eq!(fs::read(dst_root.join("project/existing.txt")).unwrap(), b"keep-dst");
        assert_eq!(fs::read(dst_root.join("project/new.txt")).unwrap(), b"from-src");
        assert_eq!(fs::read(dst_root.join("project/sub/extra.txt")).unwrap(), b"extra-src");
        assert_eq!(fs::read(dst_root.join("project/sub/shared.txt")).unwrap(), b"src-shared");
        // Copy leaves source intact.
        assert!(src_root.join("project/new.txt").is_file());

        // 2. Move + Merge removes emptied src dir after all children move cleanly.
        let mv_src = base.join("src_mv");
        let mv_dst = base.join("dst_mv");
        fs::create_dir_all(mv_src.join("album/sub")).unwrap();
        fs::create_dir_all(mv_dst.join("album")).unwrap();
        fs::write(mv_src.join("album/a.txt"), b"alpha").unwrap();
        fs::write(mv_src.join("album/sub/b.txt"), b"beta").unwrap();
        fs::write(mv_dst.join("album/keep.txt"), b"keep").unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let mv_album = mv_src.join("album");
        let mv_dst_clone = mv_dst.clone();
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![mv_album],
                mv_dst_clone,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    assert!(!prompt.can_overwrite);
                    assert!(prompt.can_merge);
                    rtx.send(ConflictResolution {
                        action: ConflictAction::Merge,
                        apply_to_all: false,
                    })
                    .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished {
                    event: TransferEvent::Finished { ok_count, errors, .. },
                    ..
                } => {
                    assert_eq!(ok_count, 1);
                    assert!(errors.is_empty(), "unexpected errors: {errors:?}");
                    break;
                }
            }
        }
        worker.join().unwrap();
        assert!(!mv_src.join("album").exists(), "emptied move source dir must be removed");
        assert_eq!(fs::read(mv_dst.join("album/keep.txt")).unwrap(), b"keep");
        assert_eq!(fs::read(mv_dst.join("album/a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(mv_dst.join("album/sub/b.txt")).unwrap(), b"beta");

        // 3. Move + Merge with a Skipped child MUST preserve the skipped child in src (zero data loss!).
        let sk_src = base.join("src_skip");
        let sk_dst = base.join("dst_skip");
        fs::create_dir_all(sk_src.join("docs")).unwrap();
        fs::create_dir_all(sk_dst.join("docs")).unwrap();
        fs::write(sk_src.join("docs/unique.txt"), b"moved").unwrap();
        fs::write(sk_src.join("docs/clash.txt"), b"src-clash").unwrap();
        fs::write(sk_dst.join("docs/clash.txt"), b"dst-clash").unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let sk_docs = sk_src.join("docs");
        let sk_dst_clone = sk_dst.clone();
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![sk_docs],
                sk_dst_clone,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    let act = if prompt.can_merge {
                        ConflictAction::Merge
                    } else {
                        ConflictAction::Skip
                    };
                    rtx.send(ConflictResolution {
                        action: act,
                        apply_to_all: false,
                    })
                    .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished {
                    event: TransferEvent::Finished { ok_count, skipped, errors, .. },
                    ..
                } => {
                    assert_eq!(ok_count, 1);
                    assert_eq!(skipped, 1);
                    assert!(errors.is_empty());
                    break;
                }
            }
        }
        worker.join().unwrap();
        assert_eq!(fs::read(sk_dst.join("docs/unique.txt")).unwrap(), b"moved");
        assert_eq!(fs::read(sk_dst.join("docs/clash.txt")).unwrap(), b"dst-clash");
        assert_eq!(
            fs::read(sk_src.join("docs/clash.txt")).unwrap(),
            b"src-clash",
            "skipped child must remain intact in source folder"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_unwraps_self_nested_foo_foo_move_and_copy_without_data_loss() {
        let base = temp_dir("foo-foo-unwrap");

        // Exact user repro: `/tmp/.../foo/foo/{a.txt, sub/b.txt, foo/nested.txt}` cut & moved
        // into `/tmp/.../` (`dst = /tmp/.../foo`) with ConflictAction::Merge!
        let outer_foo = base.join("foo");
        let inner_foo = outer_foo.join("foo");
        fs::create_dir_all(inner_foo.join("sub")).unwrap();
        fs::create_dir_all(inner_foo.join("foo")).unwrap();
        fs::write(outer_foo.join("preexisting.txt"), b"outer-keep").unwrap();
        fs::write(inner_foo.join("a.txt"), b"alpha").unwrap();
        fs::write(inner_foo.join("sub/b.txt"), b"beta").unwrap();
        fs::write(inner_foo.join("foo/nested.txt"), b"deep-nested").unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let inner_clone = inner_foo.clone();
        let base_clone = base.clone();
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![inner_clone],
                base_clone,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });

        let mut prompts = 0usize;
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    prompts += 1;
                    assert!(!prompt.can_overwrite);
                    assert!(prompt.can_merge);
                    assert_eq!(prompt.src, inner_foo);
                    assert_eq!(prompt.dst, outer_foo);
                    rtx.send(ConflictResolution {
                        action: ConflictAction::Merge,
                        apply_to_all: false,
                    })
                    .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished {
                    event: TransferEvent::Finished { ok_count, errors, .. },
                    ..
                } => {
                    assert_eq!(ok_count, 1, "errors: {errors:?}");
                    assert!(errors.is_empty(), "errors: {errors:?}");
                    break;
                }
            }
        }
        worker.join().unwrap();
        assert_eq!(prompts, 1);

        assert_eq!(fs::read(outer_foo.join("preexisting.txt")).unwrap(), b"outer-keep");
        assert_eq!(fs::read(outer_foo.join("a.txt")).unwrap(), b"alpha");
        assert_eq!(fs::read(outer_foo.join("sub/b.txt")).unwrap(), b"beta");
        assert_eq!(
            fs::read(outer_foo.join("foo/nested.txt")).unwrap(),
            b"deep-nested",
            "inner foo/foo/foo/nested.txt must unwrap cleanly into foo/foo/nested.txt"
        );
        // No leftover hidden staging dir inside outer_foo!
        let leftover_staging: Vec<_> = fs::read_dir(&outer_foo)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with(".nautix-merge-src-"))
            .collect();
        assert!(
            leftover_staging.is_empty(),
            "staging dir must be removed cleanly: {leftover_staging:?}"
        );

        // Reverse direction (`dst.starts_with(src)`: moving `foo` into `foo/foo`) must STILL be refused!
        let (tx2, rx2) = mpsc::channel();
        let (_rtx2, rrx2) = mpsc::channel();
        run_transfer_with_hooks(
            TransferOp::Move,
            vec![outer_foo.clone()],
            outer_foo.join("foo"),
            Arc::new(AtomicBool::new(false)),
            tx2,
            rrx2,
            egui::Context::default(),
            TransferHooks::real(),
        );
        let events2: Vec<_> = rx2.iter().collect();
        assert!(
            !events2.iter().any(|e| matches!(e, WorkerEvent::Conflict(_))),
            "dst inside src must fail BEFORE prompting conflict"
        );
        assert!(matches!(
            events2.last(),
            Some(WorkerEvent::Finished {
                event: TransferEvent::Finished { ok_count: 0, errors, .. },
                ..
            }) if errors.iter().any(|e| e.contains("Cannot move a folder into itself"))
        ));

        // Copy + Merge of `bar/bar` into `bar` completes cleanly without infinite recursion!
        let bar_outer = base.join("bar");
        let bar_inner = bar_outer.join("bar");
        fs::create_dir_all(&bar_inner).unwrap();
        fs::write(bar_inner.join("item.txt"), b"bar-item").unwrap();

        let (tx3, rx3) = mpsc::channel();
        let (rtx3, rrx3) = mpsc::channel();
        let bar_inner_clone = bar_inner.clone();
        let base_clone2 = base.clone();
        let worker3 = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Copy,
                vec![bar_inner_clone],
                base_clone2,
                Arc::new(AtomicBool::new(false)),
                tx3,
                rrx3,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });
        while let Ok(ev) = rx3.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    assert!(prompt.can_merge);
                    rtx3.send(ConflictResolution {
                        action: ConflictAction::Merge,
                        apply_to_all: false,
                    })
                    .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished {
                    event: TransferEvent::Finished { ok_count, errors, .. },
                    ..
                } => {
                    assert_eq!(ok_count, 1);
                    assert!(errors.is_empty(), "errors: {errors:?}");
                    break;
                }
            }
        }
        worker3.join().unwrap();
        assert_eq!(fs::read(bar_outer.join("item.txt")).unwrap(), b"bar-item");
        assert_eq!(fs::read(bar_inner.join("item.txt")).unwrap(), b"bar-item");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sticky_policy_clears_sticky_dir_merge() {
        let base = temp_dir("sticky-clear");
        let src_dir = base.join("src");
        let dst_dir = base.join("dst");
        fs::create_dir(&src_dir).unwrap();
        fs::create_dir(&dst_dir).unwrap();
        let src_meta = fs::metadata(&src_dir).unwrap();
        let dst_meta = fs::metadata(&dst_dir).unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let mut policies = ConflictPolicies {
            sticky_policy: None,
            sticky_dir_merge: true,
        };
        // First confirm sticky_dir_merge returns Merge when no override occurred.
        let a1 = resolve_conflict_action(
            &src_dir,
            &dst_dir,
            Some(&src_meta),
            &dst_meta,
            false,
            true,
            &mut policies,
            &tx,
            &rrx,
            &egui::Context::default(),
        );
        assert_eq!(a1, ConflictAction::Merge);

        // Now reset to prompt once with apply_to_all Skip -> must clear sticky_dir_merge.
        policies.sticky_dir_merge = false;
        rtx.send(ConflictResolution {
            action: ConflictAction::Merge,
            apply_to_all: true,
        })
        .unwrap();
        let _ = resolve_conflict_action(
            &src_dir,
            &dst_dir,
            Some(&src_meta),
            &dst_meta,
            false,
            true,
            &mut policies,
            &tx,
            &rrx,
            &egui::Context::default(),
        );
        assert!(policies.sticky_dir_merge);
        // Applying a non-Merge policy to all (e.g. via a file conflict prompt) clears sticky_dir_merge.
        rtx.send(ConflictResolution {
            action: ConflictAction::Skip,
            apply_to_all: true,
        })
        .unwrap();
        let a2 = resolve_conflict_action(
            &src_dir,
            &dst_dir,
            Some(&src_meta),
            &dst_meta,
            true,
            false,
            &mut policies,
            &tx,
            &rrx,
            &egui::Context::default(),
        );
        assert_eq!(a2, ConflictAction::Skip);
        assert!(!policies.sticky_dir_merge);
        assert_eq!(policies.sticky_policy, Some(ConflictAction::Skip));
        drop(rx);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn remove_empty_dir_restores_parent_and_path_permissions() {
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let base = temp_dir("rm-empty-perms");
        let ro_parent = base.join("ro_parent");
        let empty_child = ro_parent.join("empty");
        fs::create_dir_all(&empty_child).unwrap();
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();

        remove_empty_dir(&empty_child).unwrap();
        assert!(!empty_child.exists());
        assert_eq!(
            fs::symlink_metadata(&ro_parent).unwrap().permissions().mode() & 0o777,
            0o555,
            "parent permissions must be restored after remove_empty_dir succeeds"
        );

        let nonempty_child = ro_parent.join("nonempty");
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755)).unwrap();
        fs::create_dir(&nonempty_child).unwrap();
        fs::write(nonempty_child.join("keep.txt"), b"x").unwrap();
        fs::set_permissions(&nonempty_child, fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o555)).unwrap();

        assert!(remove_empty_dir(&nonempty_child).is_err());
        assert_eq!(
            fs::symlink_metadata(&ro_parent).unwrap().permissions().mode() & 0o777,
            0o555,
            "parent permissions must be restored after remove_empty_dir fails"
        );
        assert_eq!(
            fs::symlink_metadata(&nonempty_child).unwrap().permissions().mode() & 0o777,
            0o555,
            "child permissions must be restored after remove_empty_dir fails"
        );

        fs::set_permissions(&ro_parent, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(&nonempty_child, fs::Permissions::from_mode(0o755)).unwrap();
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_self_nested_conflict_prompt_shows_logical_src_path() {
        let base = temp_dir("merge-logical-prompt");
        let outer = base.join("foo");
        let inner = outer.join("foo");
        fs::create_dir_all(&inner).unwrap();
        fs::write(outer.join("dup.txt"), b"outer").unwrap();
        fs::write(inner.join("dup.txt"), b"inner").unwrap();

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let inner_clone = inner.clone();
        let base_clone = base.clone();
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![inner_clone],
                base_clone,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks::real(),
            );
        });

        let mut saw_child_prompt = false;
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(prompt) => {
                    let s = prompt.src.to_string_lossy();
                    assert!(
                        !s.contains(".nautix-merge-src-"),
                        "conflict prompt leaked internal staging path: {s}"
                    );
                    if prompt.dst == outer.join("dup.txt") {
                        assert_eq!(prompt.src, inner.join("dup.txt"));
                        saw_child_prompt = true;
                        rtx.send(ConflictResolution {
                            action: ConflictAction::Skip,
                            apply_to_all: false,
                        })
                        .unwrap();
                    } else {
                        rtx.send(ConflictResolution {
                            action: ConflictAction::Merge,
                            apply_to_all: false,
                        })
                        .unwrap();
                    }
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished { .. } => break,
            }
        }
        worker.join().unwrap();
        assert!(saw_child_prompt, "expected child conflict prompt");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn merge_exdev_unremoved_child_source_recorded_in_report() {
        let base = temp_dir("merge-unremoved");
        let src_dir = base.join("src/proj");
        let dst_dir = base.join("dst/proj");
        fs::create_dir_all(&src_dir).unwrap();
        fs::create_dir_all(&dst_dir).unwrap();
        let child_src = src_dir.join("file.txt");
        fs::write(&child_src, b"payload").unwrap();

        fn exdev_rename(_src: &Path, _dst: &Path) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EXDEV))
        }
        fn fail_remove(_path: &Path) -> io::Result<()> {
            Err(io::Error::from_raw_os_error(libc::EACCES))
        }

        let (tx, rx) = mpsc::channel();
        let (rtx, rrx) = mpsc::channel();
        let src_clone = src_dir.clone();
        let target = base.join("dst");
        let worker = thread::spawn(move || {
            run_transfer_with_hooks(
                TransferOp::Move,
                vec![src_clone],
                target,
                Arc::new(AtomicBool::new(false)),
                tx,
                rrx,
                egui::Context::default(),
                TransferHooks {
                    rename_no_replace: exdev_rename,
                    remove_source: fail_remove,
                    on_progress: noop_progress,
                },
            );
        });

        let mut report_out = None;
        while let Ok(ev) = rx.recv() {
            match ev {
                WorkerEvent::Conflict(_) => {
                    rtx.send(ConflictResolution {
                        action: ConflictAction::Merge,
                        apply_to_all: false,
                    })
                    .unwrap();
                }
                WorkerEvent::Progress(_) => {}
                WorkerEvent::Finished { report, .. } => {
                    report_out = Some(report);
                    break;
                }
            }
        }
        worker.join().unwrap();
        let report = report_out.expect("expected transfer report");
        assert_eq!(report.unremoved_move_sources.len(), 1);
        assert_eq!(report.unremoved_move_sources[0].src, child_src);
        assert_eq!(report.unremoved_move_sources[0].dst, dst_dir.join("file.txt"));
        assert!(child_src.exists());
        assert_eq!(fs::read(dst_dir.join("file.txt")).unwrap(), b"payload");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn can_merge_metadata_and_same_version_edge_guards() {
        let base = temp_dir("merge-samever");
        let d1 = base.join("d1");
        let d2 = base.join("d2");
        let child = d1.join("child");
        let f1 = base.join("f1.txt");
        let f2 = base.join("f2.txt");
        let sym1 = base.join("sym_d1");
        let sym2 = base.join("sym_d2");
        fs::create_dir_all(&child).unwrap();
        fs::create_dir_all(&d2).unwrap();
        fs::write(&f1, b"abc").unwrap();
        fs::write(&f2, b"abc").unwrap();
        std::os::unix::fs::symlink(&d1, &sym1).unwrap();
        std::os::unix::fs::symlink(&d2, &sym2).unwrap();

        let md1 = fs::symlink_metadata(&d1).unwrap();
        let md2 = fs::symlink_metadata(&d2).unwrap();
        let mchild = fs::symlink_metadata(&child).unwrap();
        let mf1 = fs::symlink_metadata(&f1).unwrap();
        let mf2 = fs::symlink_metadata(&f2).unwrap();
        let ms1 = fs::symlink_metadata(&sym1).unwrap();
        let ms2 = fs::symlink_metadata(&sym2).unwrap();

        assert!(can_merge_metadata(&d1, &md1, &d2, &md2));
        assert!(!can_merge_metadata(&d1, &md1, &d1, &md1));
        assert!(!can_merge_metadata(&d1, &md1, &child, &mchild));
        assert!(!can_merge_metadata(&sym1, &ms1, &d2, &md2));
        assert!(!can_merge_metadata(&d1, &md1, &sym2, &ms2));
        assert!(!can_merge_metadata(&f1, &mf1, &d2, &md2));
        assert!(!can_merge_metadata(&d1, &md1, &f2, &mf2));

        assert!(same_version(&mf1, &mf1));
        assert!(!same_version(&mf1, &mf2));

        let _ = fs::remove_dir_all(&base);
    }
}
