use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

use notify_debouncer_mini::notify::{RecommendedWatcher, RecursiveMode};
use notify_debouncer_mini::{DebounceEventResult, Debouncer, new_debouncer};

/// Watches the currently active directory using OS kernel events (inotify on Linux)
/// with a 200 ms debounce window and wakes egui automatically when changes occur.
pub struct FolderWatcher {
    debouncer: Option<Debouncer<RecommendedWatcher>>,
    watched_dir: Option<PathBuf>,
    rx: Receiver<()>,
}

impl FolderWatcher {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        let (tx, rx) = mpsc::channel::<()>();
        let debouncer = new_debouncer(
            Duration::from_millis(200),
            move |res: DebounceEventResult| {
                if res.is_ok() {
                    let _ = tx.send(());
                    repaint_ctx.request_repaint();
                }
            },
        )
        .ok();

        Self {
            debouncer,
            watched_dir: None,
            rx,
        }
    }

    /// Switches the watch target to `dir` (non-recursive).
    pub fn watch_dir(&mut self, dir: &Path) {
        if self.watched_dir.as_deref() == Some(dir) {
            return;
        }
        let Some(debouncer) = self.debouncer.as_mut() else {
            return;
        };

        if let Some(prev) = self.watched_dir.take() {
            let _ = debouncer.watcher().unwatch(&prev);
        }

        if debouncer
            .watcher()
            .watch(dir, RecursiveMode::NonRecursive)
            .is_ok()
        {
            self.watched_dir = Some(dir.to_path_buf());
        }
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
