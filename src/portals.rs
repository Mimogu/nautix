#[cfg(unix)]
use std::ffi::CString;
use std::fs;
#[cfg(unix)]
use std::fs::File;
use std::io;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use ashpd::desktop::open_uri::OpenFileRequest;

use crate::fs_ops;

const MAX_CONCURRENT_PORTAL_OPENS: usize = 8;
const MAX_CONCURRENT_ASK_OPENS: usize = 4;
#[cfg(unix)]
const PORTAL_OPEN_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(unix)]
const PORTAL_ASK_TIMEOUT: Duration = Duration::from_secs(300);

pub enum PortalCommand {
    OpenFile { path: PathBuf, ask: bool },
}

pub struct PortalStatus {
    pub message: String,
}

/// Runs XDG Desktop Portal calls (`org.freedesktop.portal.OpenURI`, etc.)
/// on a background thread so D-Bus round-trips never block the UI thread.
pub struct PortalWorker {
    repaint_ctx: egui::Context,
    res_tx: Sender<PortalStatus>,
    tx: std::sync::OnceLock<Sender<PortalCommand>>,
    rx: Receiver<PortalStatus>,
}

struct ActiveSlotGuard(Arc<AtomicUsize>);

impl Drop for ActiveSlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

impl PortalWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (res_tx, res_rx) = mpsc::channel::<PortalStatus>();
        Self {
            repaint_ctx,
            res_tx,
            tx: std::sync::OnceLock::new(),
            rx: res_rx,
        }
    }

    fn ensure_tx(&self) -> &Sender<PortalCommand> {
        self.tx.get_or_init(|| {
            let (cmd_tx, cmd_rx) = mpsc::channel::<PortalCommand>();
            let res_tx = self.res_tx.clone();
            let repaint_ctx = self.repaint_ctx.clone();
            let active_opens = Arc::new(AtomicUsize::new(0));
            let active_ask_opens = Arc::new(AtomicUsize::new(0));

            let _ = thread::Builder::new()
                .name("nautix-portals".to_owned())
                .spawn(move || {
                    while let Ok(cmd) = cmd_rx.recv() {
                        let is_ask = matches!(&cmd, PortalCommand::OpenFile { ask: true, .. });
                        let (counter, cap) = if is_ask {
                            (&active_ask_opens, MAX_CONCURRENT_ASK_OPENS)
                        } else {
                            (&active_opens, MAX_CONCURRENT_PORTAL_OPENS)
                        };
                        // Enforce separate concurrency caps so stalled interactive "Open With"
                        // choosers can never starve normal file opens or leak unbounded threads/fds.
                        let prev = counter.fetch_add(1, Ordering::AcqRel);
                        if prev >= cap {
                            counter.fetch_sub(1, Ordering::AcqRel);
                            let _ = res_tx.send(PortalStatus {
                                message: "Too many pending open requests; please wait a moment"
                                    .to_owned(),
                            });
                            repaint_ctx.request_repaint();
                            continue;
                        }

                        let guard = ActiveSlotGuard(Arc::clone(counter));
                        let open_tx = res_tx.clone();
                        let open_ctx = repaint_ctx.clone();
                        if thread::Builder::new()
                            .name("nautix-open".to_owned())
                            .spawn(move || {
                                let _slot = guard;
                                let message = match cmd {
                                    PortalCommand::OpenFile { path, ask } => {
                                        open_file_via_portal(&path, ask)
                                    }
                                };
                                let _ = open_tx.send(PortalStatus { message });
                                open_ctx.request_repaint();
                            })
                            .is_err()
                        {
                            let _ = res_tx.send(PortalStatus {
                                message: "Failed to start open worker thread".to_owned(),
                            });
                            repaint_ctx.request_repaint();
                        }
                    }
                });
            cmd_tx
        })
    }

    pub fn open_file(&self, path: PathBuf, ask: bool) {
        let _ = self.ensure_tx().send(PortalCommand::OpenFile { path, ask });
    }

    /// Drain all queued portal statuses without dropping earlier errors.
    pub fn poll_all(&self) -> Vec<PortalStatus> {
        let mut out = Vec::new();
        while let Ok(s) = self.rx.try_recv() {
            out.push(s);
        }
        out
    }

    /// Poll pending statuses while preserving all messages from the current batch
    /// (joining multiple messages rather than silently discarding earlier errors).
    pub fn poll(&self) -> Option<PortalStatus> {
        let all = self.poll_all();
        merge_portal_statuses(all)
    }
}

fn merge_portal_statuses(statuses: Vec<PortalStatus>) -> Option<PortalStatus> {
    if statuses.is_empty() {
        return None;
    }
    if statuses.len() == 1 {
        return statuses.into_iter().next();
    }
    let mut unique = Vec::with_capacity(statuses.len());
    for s in statuses {
        if !s.message.is_empty() && !unique.contains(&s.message) {
            unique.push(s.message);
        }
    }
    if unique.is_empty() {
        None
    } else {
        Some(PortalStatus {
            message: unique.join(" | "),
        })
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq, Eq)]
enum PortalOpenOutcome {
    Opened,
    Cancelled,
    Failed(String),
}

#[cfg(unix)]
fn classify_portal_error(err: &ashpd::Error, stage: &str) -> PortalOpenOutcome {
    match err {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
            PortalOpenOutcome::Cancelled
        }
        _ => PortalOpenOutcome::Failed(format!("{stage}: {err}")),
    }
}

#[cfg(unix)]
fn format_open_outcome(name: &str, outcome: PortalOpenOutcome) -> String {
    match outcome {
        PortalOpenOutcome::Opened => format!("Opened {name} via Open With portal"),
        PortalOpenOutcome::Cancelled => "Open With cancelled".to_owned(),
        PortalOpenOutcome::Failed(portal_err) => portal_err,
    }
}

#[cfg(unix)]
fn open_file_with_strategy<D, P>(
    name: &str,
    ask: bool,
    direct_open: D,
    portal_open: P,
) -> String
where
    D: FnOnce() -> Result<(), String>,
    P: FnOnce() -> PortalOpenOutcome,
{
    if !ask {
        // Native Linux file managers launch directly via `gio open` / `xdg-open`
        // so Flatpak `--file-forwarding`, mounted USBs (`/run/media/...`), and
        // filenames with spaces work without triggering portal parent-window failures.
        match direct_open() {
            Ok(()) => return format!("Opened {name}"),
            Err(direct_err) => {
                let outcome = portal_open();
                return match outcome {
                    PortalOpenOutcome::Opened => format!("Opened {name}"),
                    PortalOpenOutcome::Cancelled => "Open cancelled".to_owned(),
                    PortalOpenOutcome::Failed(portal_err) => {
                        format!("{direct_err}; portal fallback failed: {portal_err}")
                    }
                };
            }
        }
    }

    let outcome = portal_open();
    format_open_outcome(name, outcome)
}

#[cfg(unix)]
fn run_portal_open_request(file: File, ask: bool) -> PortalOpenOutcome {
    let call = move || {
        pollster::block_on(async {
            let request = match OpenFileRequest::default().ask(ask).send_file(&file).await {
                Ok(req) => req,
                Err(e) => return classify_portal_error(&e, "Portal OpenURI failed"),
            };
            match request.response() {
                Ok(()) => PortalOpenOutcome::Opened,
                Err(e) => classify_portal_error(&e, "Portal OpenURI response error"),
            }
        })
    };

    // Bound wait time for both interactive (5 min) and fallback (15 s) D-Bus portal calls
    // so a stalled portal daemon can never permanently exhaust concurrency slots.
    let timeout = if ask {
        PORTAL_ASK_TIMEOUT
    } else {
        PORTAL_OPEN_TIMEOUT
    };
    let (tx, rx) = mpsc::channel();
    if thread::Builder::new()
        .name("nautix-portal-open-req".to_owned())
        .spawn(move || {
            let _ = tx.send(call());
        })
        .is_err()
    {
        return PortalOpenOutcome::Failed("Failed to start portal request thread".to_owned());
    }

    match rx.recv_timeout(timeout) {
        Ok(outcome) => outcome,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            PortalOpenOutcome::Failed("Portal OpenURI timed out".to_owned())
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            PortalOpenOutcome::Failed("Portal OpenURI request aborted".to_owned())
        }
    }
}

#[cfg(unix)]
fn verify_regular_opened_file(name: &str, file: &File) -> Result<(), PortalOpenOutcome> {
    match file.metadata() {
        Ok(fd_meta) if fd_meta.is_file() => Ok(()),
        Ok(_) => Err(PortalOpenOutcome::Failed(format!(
            "Cannot open {name}: not a regular file"
        ))),
        Err(e) => Err(PortalOpenOutcome::Failed(format!(
            "Cannot verify {name}: {e}"
        ))),
    }
}

#[cfg(unix)]
fn open_file_via_portal(path: &Path, ask: bool) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return format!("Cannot open {name}: file does not exist");
        }
        Err(e) => return format!("Cannot open {name}: {e}"),
    };
    if !meta.is_file() {
        return format!("Cannot open {name}: not a regular file");
    }

    open_file_with_strategy(
        &name,
        ask,
        || fs_ops::open_with_default_app(path),
        || match fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)
        {
            Err(e) => PortalOpenOutcome::Failed(format!("Cannot open {name}: {e}")),
            Ok(file) => {
                if let Err(outcome) = verify_regular_opened_file(&name, &file) {
                    return outcome;
                }
                run_portal_open_request(file, ask)
            }
        },
    )
}

#[cfg(not(unix))]
fn open_file_via_portal(path: &Path, _ask: bool) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    match fs::metadata(path) {
        Ok(m) if m.is_file() => {}
        Ok(_) => return format!("Cannot open {name}: not a regular file"),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return format!("Cannot open {name}: file does not exist");
        }
        Err(e) => return format!("Cannot open {name}: {e}"),
    }
    match fs_ops::open_with_default_app(path) {
        Ok(()) => format!("Opened {name}"),
        Err(e) => e,
    }
}

/// Open `path` with `O_PATH | O_NOFOLLOW | O_CLOEXEC` so symlinks are never followed
/// (and broken symlinks or `000`-mode files/dirs can still be passed to `TrashFile`).
#[cfg(unix)]
fn open_path_nofollow(path: &Path) -> io::Result<File> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL byte"))?;
    let fd = unsafe {
        libc::open(
            c_path.as_ptr(),
            libc::O_PATH | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `fd` is a valid, freshly opened file descriptor owned exclusively here.
    Ok(unsafe { File::from_raw_fd(fd) })
}

/// Inspect and open `path` safely for `org.freedesktop.portal.Trash` without following symlinks.
#[cfg(unix)]
fn open_for_portal_trash(path: &Path) -> Result<File, String> {
    let meta =
        fs::symlink_metadata(path).map_err(|e| format!("Cannot inspect for portal trash: {e}"))?;
    let ft = meta.file_type();
    if !ft.is_file() && !ft.is_dir() && !ft.is_symlink() {
        return Err("Cannot trash non-regular file via portal".to_owned());
    }

    let file =
        open_path_nofollow(path).map_err(|e| format!("Cannot open for portal trash: {e}"))?;

    // Re-check via fstat on the opened O_PATH descriptor to defend against TOCTOU swaps.
    let fd_meta = file
        .metadata()
        .map_err(|e| format!("Cannot verify opened path for portal trash: {e}"))?;
    let fd_ft = fd_meta.file_type();
    if !fd_ft.is_file() && !fd_ft.is_dir() && !fd_ft.is_symlink() {
        return Err("Cannot trash non-regular file via portal".to_owned());
    }

    Ok(file)
}

/// Fallback to `org.freedesktop.portal.Trash` if direct Freedesktop trash fails.
#[cfg(unix)]
pub fn trash_via_portal(path: &Path) -> Result<(), String> {
    let file = open_for_portal_trash(path)?;
    pollster::block_on(ashpd::desktop::trash::trash_file(&file))
        .map_err(|e| format!("Portal trash failed: {e}"))
}

#[cfg(not(unix))]
pub fn trash_via_portal(path: &Path) -> Result<(), String> {
    trash::delete(path).map_err(|e| format!("Trash failed: {e}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ashpd::desktop::ResponseError;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-portal-{tag}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn classify_detects_user_cancellation() {
        let err = ashpd::Error::Response(ResponseError::Cancelled);
        assert_eq!(
            classify_portal_error(&err, "Portal OpenURI response error"),
            PortalOpenOutcome::Cancelled
        );
    }

    #[test]
    fn classify_preserves_non_cancel_errors() {
        let err = ashpd::Error::Response(ResponseError::Other);
        let outcome = classify_portal_error(&err, "Portal OpenURI response error");
        match outcome {
            PortalOpenOutcome::Failed(msg) => {
                assert!(msg.starts_with("Portal OpenURI response error: "));
            }
            other => panic!("expected Failed outcome, got {other:?}"),
        }
    }

    #[test]
    fn format_outcome_handles_opened_cancelled_and_failed() {
        assert_eq!(
            format_open_outcome("report.pdf", PortalOpenOutcome::Opened),
            "Opened report.pdf via Open With portal"
        );
        assert_eq!(
            format_open_outcome("report.pdf", PortalOpenOutcome::Cancelled),
            "Open With cancelled"
        );
        assert_eq!(
            format_open_outcome(
                "notes.txt",
                PortalOpenOutcome::Failed("Portal OpenURI failed: unavailable".to_owned()),
            ),
            "Portal OpenURI failed: unavailable"
        );
    }

    #[test]
    fn open_file_checks_path_existence_and_surfaces_real_io_errors() {
        let missing = PathBuf::from("/var/tmp/pip-scratch/opencode/nautix-definitely-missing-file");
        let msg = open_file_via_portal(&missing, false);
        assert_eq!(
            msg,
            "Cannot open nautix-definitely-missing-file: file does not exist"
        );

        // A symlink loop triggers ELOOP, which must NOT be misreported as "file does not exist".
        let dir = unique_temp_dir("eloop");
        let a = dir.join("a");
        let b = dir.join("b");
        std::os::unix::fs::symlink(&b, &a).unwrap();
        std::os::unix::fs::symlink(&a, &b).unwrap();
        let loop_msg = open_file_via_portal(&a, false);
        assert!(
            loop_msg.starts_with("Cannot open a: ") && !loop_msg.contains("file does not exist"),
            "expected real ELOOP error, got: {loop_msg}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn direct_open_runs_first_for_normal_open_and_falls_back_to_portal_on_error() {
        let mut portal_called = false;
        let msg = open_file_with_strategy(
            "Sample Report.pdf",
            false,
            || Ok(()),
            || {
                portal_called = true;
                PortalOpenOutcome::Opened
            },
        );
        assert_eq!(msg, "Opened Sample Report.pdf");
        assert!(!portal_called);

        let mut portal_called = false;
        let msg = open_file_with_strategy(
            "Sample Report.pdf",
            false,
            || Err("gio open failed".to_owned()),
            || {
                portal_called = true;
                PortalOpenOutcome::Opened
            },
        );
        assert_eq!(msg, "Opened Sample Report.pdf");
        assert!(portal_called);

        let msg = open_file_with_strategy(
            "Sample Report.pdf",
            false,
            || Err("gio open failed".to_owned()),
            || PortalOpenOutcome::Failed("portal unavailable".to_owned()),
        );
        assert_eq!(
            msg,
            "gio open failed; portal fallback failed: portal unavailable"
        );

        let mut direct_called = false;
        let msg = open_file_with_strategy(
            "Sample Report.pdf",
            true,
            || {
                direct_called = true;
                Ok(())
            },
            || PortalOpenOutcome::Opened,
        );
        assert_eq!(msg, "Opened Sample Report.pdf via Open With portal");
        assert!(!direct_called);
    }

    #[test]
    fn open_for_portal_trash_uses_nofollow_for_symlinks_broken_links_and_mode_000() {
        let dir = unique_temp_dir("nofollow");
        let target = dir.join("precious.txt");
        fs::write(&target, b"do not trash target").unwrap();
        let link = dir.join("link-to-precious");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let target_meta = fs::symlink_metadata(&target).unwrap();
        let link_meta = fs::symlink_metadata(&link).unwrap();

        // Opening the symlink must yield an O_PATH fd referring to the SYMLINK, never the target!
        let link_fd = open_for_portal_trash(&link).expect("symlink should open via O_PATH|O_NOFOLLOW");
        let fd_meta = link_fd.metadata().unwrap();
        assert!(
            fd_meta.file_type().is_symlink(),
            "portal trash fd must refer to symlink itself, not followed target"
        );
        assert_eq!(fd_meta.ino(), link_meta.ino());
        assert_ne!(fd_meta.ino(), target_meta.ino());

        // Broken symlink must also open cleanly without ENOENT.
        let broken = dir.join("broken-link");
        std::os::unix::fs::symlink(dir.join("nonexistent-target"), &broken).unwrap();
        let broken_fd = open_for_portal_trash(&broken).expect("broken symlink should open");
        assert!(broken_fd.metadata().unwrap().file_type().is_symlink());

        // Mode 000 unreadable file must also open via O_PATH without EACCES.
        let unreadable = dir.join("mode000.txt");
        fs::write(&unreadable, b"secret").unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        let unreadable_fd = open_for_portal_trash(&unreadable).expect("000 file should open via O_PATH");
        assert!(unreadable_fd.metadata().unwrap().is_file());
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o644)).unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_portal_statuses_preserves_earlier_errors() {
        let merged = merge_portal_statuses(vec![
            PortalStatus {
                message: "Cannot open bad.txt: Permission denied".to_owned(),
            },
            PortalStatus {
                message: "Opened ok.txt".to_owned(),
            },
        ])
        .expect("should merge statuses");
        assert!(merged.message.contains("Permission denied"));
        assert!(merged.message.contains("Opened ok.txt"));
    }

    #[test]
    fn portal_open_and_trash_reject_fifo_without_blocking() {
        let dir = unique_temp_dir("fifo");
        let fifo = dir.join("pipe.fifo");
        if std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .is_ok_and(|s| s.success())
        {
            let msg = open_file_via_portal(&fifo, true);
            assert!(msg.contains("not a regular file"), "unexpected message: {msg}");

            let trash_err = trash_via_portal(&fifo).unwrap_err();
            assert!(
                trash_err.contains("non-regular"),
                "unexpected trash error: {trash_err}"
            );

            // Post-open fd verification must also reject a FIFO opened directly (TOCTOU guard).
            let fifo_fd = fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
                .open(&fifo)
                .unwrap();
            let err = verify_regular_opened_file("pipe.fifo", &fifo_fd).unwrap_err();
            assert_eq!(
                err,
                PortalOpenOutcome::Failed("Cannot open pipe.fifo: not a regular file".to_owned())
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_timeout_and_separate_slot_caps_are_configured() {
        assert!(PORTAL_ASK_TIMEOUT > PORTAL_OPEN_TIMEOUT);
        const {
            assert!(MAX_CONCURRENT_ASK_OPENS > 0);
            assert!(MAX_CONCURRENT_PORTAL_OPENS > 0);
        }
        let dir = unique_temp_dir("regcheck");
        let reg = dir.join("ok.txt");
        fs::write(&reg, b"data").unwrap();
        let f = fs::File::open(&reg).unwrap();
        assert!(verify_regular_opened_file("ok.txt", &f).is_ok());
        assert!(verify_regular_opened_file("dir", &fs::File::open(&dir).unwrap()).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn merge_statuses_worker_roundtrip_and_edge_cases() {
        assert!(merge_portal_statuses(vec![]).is_none());
        let single = merge_portal_statuses(vec![PortalStatus {
            message: "only one".to_owned(),
        }])
        .unwrap();
        assert_eq!(single.message, "only one");
        assert!(merge_portal_statuses(vec![
            PortalStatus {
                message: String::new(),
            },
            PortalStatus {
                message: String::new(),
            },
        ])
        .is_none());
        let dedup = merge_portal_statuses(vec![
            PortalStatus {
                message: "dup".to_owned(),
            },
            PortalStatus {
                message: "dup".to_owned(),
            },
            PortalStatus {
                message: "other".to_owned(),
            },
        ])
        .unwrap();
        assert_eq!(dedup.message, "dup | other");

        // Fallback cancellation & ask cancellation paths.
        assert_eq!(
            open_file_with_strategy(
                "doc.pdf",
                false,
                || Err("no direct".to_owned()),
                || PortalOpenOutcome::Cancelled
            ),
            "Open cancelled"
        );
        assert_eq!(
            open_file_with_strategy("doc.pdf", true, || Ok(()), || PortalOpenOutcome::Cancelled),
            "Open With cancelled"
        );

        // Directory and NUL-byte paths fail cleanly without touching D-Bus.
        let dir = unique_temp_dir("dir-open");
        assert!(open_file_via_portal(&dir, false).contains("not a regular file"));
        assert!(open_path_nofollow(Path::new("bad\0path")).is_err());
        assert!(open_for_portal_trash(&dir.join("missing")).is_err());

        // PortalWorker end-to-end round-trip on missing file (no D-Bus traffic).
        let worker = PortalWorker::spawn(egui::Context::default());
        worker.open_file(dir.join("does-not-exist"), false);
        let mut got = None;
        for _ in 0..100 {
            if let Some(st) = worker.poll() {
                got = Some(st);
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert!(
            got.expect("worker should report missing file").message.contains("does not exist")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
