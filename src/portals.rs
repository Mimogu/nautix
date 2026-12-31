use std::fs::{self, File};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use ashpd::desktop::open_uri::OpenFileRequest;

use crate::fs_ops;

pub enum PortalCommand {
    OpenFile { path: PathBuf, ask: bool },
}

pub struct PortalStatus {
    pub message: String,
}

/// Runs XDG Desktop Portal calls (`org.freedesktop.portal.OpenURI`, etc.)
/// on a background thread so D-Bus round-trips never block the UI thread.
pub struct PortalWorker {
    tx: Sender<PortalCommand>,
    rx: Receiver<PortalStatus>,
}

impl PortalWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PortalCommand>();
        let (res_tx, res_rx) = mpsc::channel::<PortalStatus>();

        thread::Builder::new()
            .name("rust-fm-portals".to_owned())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    let res_tx = res_tx.clone();
                    let repaint_ctx = repaint_ctx.clone();
                    // Run each open request on its own lightweight worker thread so an open
                    // "Open With" chooser dialog never blocks subsequent double-clicks.
                    let _ = thread::Builder::new()
                        .name("rust-fm-open".to_owned())
                        .spawn(move || {
                            let message = match cmd {
                                PortalCommand::OpenFile { path, ask } => {
                                    open_file_via_portal(&path, ask)
                                }
                            };
                            let _ = res_tx.send(PortalStatus { message });
                            repaint_ctx.request_repaint();
                        });
                }
            })
            .expect("failed to spawn portal worker thread");

        Self {
            tx: cmd_tx,
            rx: res_rx,
        }
    }

    pub fn open_file(&self, path: PathBuf, ask: bool) {
        let _ = self.tx.send(PortalCommand::OpenFile { path, ask });
    }

    pub fn poll(&self) -> Option<PortalStatus> {
        let mut latest = None;
        while let Ok(s) = self.rx.try_recv() {
            latest = Some(s);
        }
        latest
    }
}

#[derive(Debug, PartialEq, Eq)]
enum PortalOpenOutcome {
    Opened,
    Cancelled,
    Failed(String),
}

fn classify_portal_error(err: &ashpd::Error, stage: &str) -> PortalOpenOutcome {
    match err {
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled) => {
            PortalOpenOutcome::Cancelled
        }
        _ => PortalOpenOutcome::Failed(format!("{stage}: {err}")),
    }
}

fn format_open_outcome<F>(name: &str, ask: bool, outcome: PortalOpenOutcome, fallback: F) -> String
where
    F: FnOnce() -> Result<(), String>,
{
    match outcome {
        PortalOpenOutcome::Opened => {
            if ask {
                format!("Opened {name} via Open With portal")
            } else {
                format!("Opened {name}")
            }
        }
        PortalOpenOutcome::Cancelled => {
            if ask {
                "Open With cancelled".to_owned()
            } else {
                "Open cancelled".to_owned()
            }
        }
        PortalOpenOutcome::Failed(portal_err) => {
            if ask {
                portal_err
            } else {
                // Fall back to xdg-open if the OpenURI portal is unavailable or declines.
                match fallback() {
                    Ok(()) => format!("Opened {name}"),
                    Err(e) => format!("{portal_err}; fallback failed: {e}"),
                }
            }
        }
    }
}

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
    format_open_outcome(name, true, outcome, direct_open)
}

fn open_file_via_portal(path: &Path, ask: bool) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    let meta = match fs::metadata(path) {
        Ok(m) => m,
        Err(_) => return format!("Cannot open {name}: file does not exist"),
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
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
        {
            Err(e) => PortalOpenOutcome::Failed(format!("Cannot open {name}: {e}")),
            Ok(file) => pollster::block_on(async {
                let request = match OpenFileRequest::default().ask(ask).send_file(&file).await {
                    Ok(req) => req,
                    Err(e) => return classify_portal_error(&e, "Portal OpenURI failed"),
                };
                match request.response() {
                    Ok(()) => PortalOpenOutcome::Opened,
                    Err(e) => classify_portal_error(&e, "Portal OpenURI response error"),
                }
            }),
        },
    )
}

/// Fallback to `org.freedesktop.portal.Trash` if direct Freedesktop trash fails.
pub fn trash_via_portal(path: &Path) -> Result<(), String> {
    let meta = fs::metadata(path).map_err(|e| format!("Cannot inspect for portal trash: {e}"))?;
    if !meta.is_file() && !meta.is_dir() {
        return Err("Cannot trash non-regular file via portal".to_owned());
    }
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
        .map_err(|e| format!("Cannot open for portal trash: {e}"))?;
    pollster::block_on(ashpd::desktop::trash::trash_file(&file))
        .map_err(|e| format!("Portal trash failed: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ashpd::desktop::ResponseError;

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
    fn format_outcome_handles_opened_and_cancelled() {
        let mut fallback_called = false;
        assert_eq!(
            format_open_outcome("report.pdf", true, PortalOpenOutcome::Opened, || {
                fallback_called = true;
                Ok(())
            }),
            "Opened report.pdf via Open With portal"
        );
        assert_eq!(
            format_open_outcome("report.pdf", false, PortalOpenOutcome::Opened, || {
                fallback_called = true;
                Ok(())
            }),
            "Opened report.pdf"
        );
        assert_eq!(
            format_open_outcome("report.pdf", true, PortalOpenOutcome::Cancelled, || {
                fallback_called = true;
                Ok(())
            }),
            "Open With cancelled"
        );
        assert_eq!(
            format_open_outcome("report.pdf", false, PortalOpenOutcome::Cancelled, || {
                fallback_called = true;
                Ok(())
            }),
            "Open cancelled"
        );
        assert!(!fallback_called);
    }

    #[test]
    fn format_outcome_preserves_fallback_only_when_not_asking() {
        let mut fallback_called = false;
        let ask_err = format_open_outcome(
            "notes.txt",
            true,
            PortalOpenOutcome::Failed("Portal OpenURI failed: unavailable".to_owned()),
            || {
                fallback_called = true;
                Ok(())
            },
        );
        assert_eq!(ask_err, "Portal OpenURI failed: unavailable");
        assert!(!fallback_called);

        let fallback_ok = format_open_outcome(
            "notes.txt",
            false,
            PortalOpenOutcome::Failed("Portal OpenURI failed: unavailable".to_owned()),
            || {
                fallback_called = true;
                Ok(())
            },
        );
        assert!(fallback_called);
        assert_eq!(fallback_ok, "Opened notes.txt");

        let fallback_err = format_open_outcome(
            "notes.txt",
            false,
            PortalOpenOutcome::Failed("Portal OpenURI failed: unavailable".to_owned()),
            || Err("xdg-open not found".to_owned()),
        );
        assert_eq!(
            fallback_err,
            "Portal OpenURI failed: unavailable; fallback failed: xdg-open not found"
        );
    }

    #[test]
    fn open_file_checks_path_existence_first() {
        let missing = PathBuf::from("/var/tmp/pip-scratch/opencode/rust-fm-definitely-missing-file");
        let msg = open_file_via_portal(&missing, false);
        assert_eq!(
            msg,
            "Cannot open rust-fm-definitely-missing-file: file does not exist"
        );
    }

    #[test]
    fn direct_open_runs_first_for_normal_open_and_falls_back_to_portal_on_error() {
        // Normal open succeeds directly without touching portal
        let mut portal_called = false;
        let msg = open_file_with_strategy(
            "FATIMA KEITA.pdf",
            false,
            || Ok(()),
            || {
                portal_called = true;
                PortalOpenOutcome::Opened
            },
        );
        assert_eq!(msg, "Opened FATIMA KEITA.pdf");
        assert!(!portal_called);

        // Normal open falls back to portal when direct launcher fails
        let mut portal_called = false;
        let msg = open_file_with_strategy(
            "FATIMA KEITA.pdf",
            false,
            || Err("gio open failed".to_owned()),
            || {
                portal_called = true;
                PortalOpenOutcome::Opened
            },
        );
        assert_eq!(msg, "Opened FATIMA KEITA.pdf");
        assert!(portal_called);

        // Normal open reports both errors when direct and portal both fail
        let msg = open_file_with_strategy(
            "FATIMA KEITA.pdf",
            false,
            || Err("gio open failed".to_owned()),
            || PortalOpenOutcome::Failed("portal unavailable".to_owned()),
        );
        assert_eq!(
            msg,
            "gio open failed; portal fallback failed: portal unavailable"
        );

        // Open With (`ask = true`) invokes portal directly without running direct open
        let mut direct_called = false;
        let msg = open_file_with_strategy(
            "FATIMA KEITA.pdf",
            true,
            || {
                direct_called = true;
                Ok(())
            },
            || PortalOpenOutcome::Opened,
        );
        assert_eq!(msg, "Opened FATIMA KEITA.pdf via Open With portal");
        assert!(!direct_called);
    }

    #[test]
    fn portal_open_and_trash_reject_fifo_without_blocking() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-portal-fifo-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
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
        }

        let _ = fs::remove_dir_all(&dir);
    }
}
