#[cfg(unix)]
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use notify_debouncer_mini::notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{DebounceEventResult, Debouncer, new_debouncer};

#[cfg(unix)]
fn dir_identity(dir: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(dir).ok()?;
    Some((meta.dev(), meta.ino()))
}

#[cfg(not(unix))]
fn dir_identity(dir: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(dir).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    Some((meta.len(), mtime))
}

/// Watches the currently active directory using OS kernel events (inotify on Linux)
/// with a 200 ms debounce window and wakes egui automatically when changes occur.
pub struct FolderWatcher {
    debouncer: Option<Debouncer<RecommendedWatcher>>,
    watched_dir: Option<PathBuf>,
    watched_id: Option<(u64, u64)>,
    rx: Receiver<()>,
}

impl FolderWatcher {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        let debouncer = new_debouncer(
            Duration::from_millis(200),
            move |_res: DebounceEventResult| {
                // Signal on both normal events and watcher errors (e.g. IN_Q_OVERFLOW)
                // so the active directory reloads cleanly instead of silently going stale.
                let _ = tx.send(());
                repaint_ctx.request_repaint();
            },
        )
        .ok();

        Self {
            debouncer,
            watched_dir: None,
            watched_id: None,
            rx,
        }
    }

    /// Clears any active directory watch and drains queued stale events.
    pub fn clear_watch(&mut self) {
        if let Some(debouncer) = self.debouncer.as_mut()
            && let Some(prev) = self.watched_dir.take()
        {
            let _ = debouncer.watcher().unwatch(&prev);
        } else {
            self.watched_dir = None;
        }
        self.watched_id = None;
        // Drain any stale change events queued for the previous watched directory.
        while self.rx.try_recv().is_ok() {}
    }

    /// Switches the watch target to `dir` (non-recursive), re-watching if the
    /// directory at the same path was deleted and recreated (different `(dev, ino)`).
    /// Skips registering inotify watches on GVFS FUSE paths (clearing any prior watch)
    /// so FUSE mount inodes are never pinned.
    pub fn watch_dir(&mut self, dir: &Path) {
        if crate::fs_ops::is_gvfs_path(dir) {
            self.clear_watch();
            return;
        }

        let current_id = dir_identity(dir);
        if self.watched_dir.as_deref() == Some(dir)
            && current_id.is_some()
            && self.watched_id == current_id
        {
            return;
        }
        let Some(debouncer) = self.debouncer.as_mut() else {
            return;
        };

        if let Some(prev) = self.watched_dir.take() {
            self.watched_id = None;
            let _ = debouncer.watcher().unwatch(&prev);
        }

        if debouncer
            .watcher()
            .watch(dir, RecursiveMode::NonRecursive)
            .is_ok()
        {
            self.watched_dir = Some(dir.to_path_buf());
            self.watched_id = dir_identity(dir);
        }

        // Drain any stale change events queued for the previous watched directory.
        while self.rx.try_recv().is_ok() {}
    }

    /// Returns `true` if any filesystem change event arrived since the last poll.
    pub fn poll_changed(&self) -> bool {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        changed
    }

    pub fn is_active(&self) -> bool {
        self.debouncer.is_some() && self.watched_dir.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn unique_test_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-watcher-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create test dir");
        dir
    }

    fn wait_for_change(watcher: &FolderWatcher, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if watcher.poll_changed() {
                return true;
            }
            thread::sleep(Duration::from_millis(20));
        }
        watcher.poll_changed()
    }

    #[test]
    fn watcher_detects_new_file_within_600ms() {
        let dir = unique_test_dir("create");
        let mut watcher = FolderWatcher::new(egui::Context::default());
        watcher.watch_dir(&dir);
        assert!(watcher.is_active(), "watcher should be active");
        let _ = watcher.poll_changed();

        std::fs::write(dir.join("hello.txt"), b"hello").expect("failed to write test file");

        let detected = wait_for_change(&watcher, Duration::from_millis(600));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(detected, "FolderWatcher did not detect new file within 600ms");
    }

    #[test]
    fn watcher_self_heals_when_directory_is_recreated_at_same_path() {
        let dir = unique_test_dir("recreate");
        let mut watcher = FolderWatcher::new(egui::Context::default());
        watcher.watch_dir(&dir);
        let original_id = watcher.watched_id;
        assert!(original_id.is_some());

        std::fs::remove_dir_all(&dir).expect("failed to remove test dir");
        std::fs::create_dir_all(&dir).expect("failed to recreate test dir");

        // Re-invoking watch_dir on the same path must re-register the recreated inode.
        watcher.watch_dir(&dir);
        assert!(watcher.is_active(), "watcher should remain active after recreate");
        let _ = watcher.poll_changed();

        std::fs::write(dir.join("after_recreate.txt"), b"ok")
            .expect("failed to write file after recreate");

        let detected = wait_for_change(&watcher, Duration::from_millis(600));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            detected,
            "FolderWatcher did not detect file written after directory recreation"
        );
    }

    #[test]
    fn watch_dir_drains_stale_events_from_previous_directory() {
        let dir_a = unique_test_dir("drain-a");
        let dir_b = unique_test_dir("drain-b");
        let mut watcher = FolderWatcher::new(egui::Context::default());
        watcher.watch_dir(&dir_a);
        let _ = watcher.poll_changed();

        // Trigger an event in dir_a and wait until it is queued (without polling yet).
        std::fs::write(dir_a.join("event.txt"), b"1").unwrap();
        thread::sleep(Duration::from_millis(350));

        // Switching to dir_b must drain the stale event from dir_a.
        watcher.watch_dir(&dir_b);
        assert!(
            !watcher.poll_changed(),
            "stale event from previous directory must be drained on watch_dir"
        );

        let _ = std::fs::remove_dir_all(&dir_a);
        let _ = std::fs::remove_dir_all(&dir_b);
    }

    #[test]
    fn watcher_skips_gvfs_paths_and_clears_previous_watch() {
        let local_dir = unique_test_dir("gvfs-local");
        let mut watcher = FolderWatcher::new(egui::Context::default());
        watcher.watch_dir(&local_dir);
        assert!(watcher.is_active(), "local directory should be watched");
        let _ = watcher.poll_changed();

        // Switching to a GVFS FUSE path must clear the prior watch and NOT register inotify.
        watcher.watch_dir(Path::new("/run/user/1000/gvfs/mtp:host=SAMSUNG/DCIM"));
        assert!(
            !watcher.is_active(),
            "GVFS path must not register an inotify watch"
        );
        assert!(watcher.watched_dir.is_none());

        // Writing to the previously watched local dir must not emit watcher events anymore.
        std::fs::write(local_dir.join("ignored.txt"), b"x").unwrap();
        thread::sleep(Duration::from_millis(300));
        assert!(!watcher.poll_changed());

        // Even if a real directory exists under $XDG_RUNTIME_DIR/gvfs/..., it must still be skipped.
        if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_dir())
        {
            let real_gvfs = rt
                .join("gvfs")
                .join(format!("nautix-watcher-gvfs-{}", std::process::id()));
            if std::fs::create_dir_all(&real_gvfs).is_ok() {
                watcher.watch_dir(&real_gvfs);
                assert!(
                    !watcher.is_active(),
                    "real dir under $XDG_RUNTIME_DIR/gvfs must not register inotify"
                );
                let _ = std::fs::remove_dir_all(&real_gvfs);
            }
        }

        // Navigating back to a local dir resumes watching cleanly.
        watcher.watch_dir(&local_dir);
        assert!(watcher.is_active());
        let _ = watcher.poll_changed();
        std::fs::write(local_dir.join("resumed.txt"), b"ok").unwrap();
        let detected = wait_for_change(&watcher, Duration::from_millis(600));
        let _ = std::fs::remove_dir_all(&local_dir);
        assert!(detected, "watcher should detect changes after leaving GVFS");
    }
}
