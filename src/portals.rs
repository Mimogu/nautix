use std::fs::File;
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
                    let message = match cmd {
                        PortalCommand::OpenFile { path, ask } => open_file_via_portal(&path, ask),
                    };
                    let _ = res_tx.send(PortalStatus { message });
                    repaint_ctx.request_repaint();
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

fn open_file_via_portal(path: &Path, ask: bool) -> String {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());

    let portal_result = File::open(path)
        .map_err(|e| format!("Cannot open {name}: {e}"))
        .and_then(|file| {
            pollster::block_on(async {
                OpenFileRequest::default()
                    .ask(ask)
                    .send_file(&file)
                    .await
                    .map_err(|e| format!("Portal OpenURI failed: {e}"))?
                    .response()
                    .map_err(|e| format!("Portal OpenURI response error: {e}"))
            })
        });

    match portal_result {
        Ok(()) => {
            if ask {
                format!("Opened {name} via Open With portal")
            } else {
                format!("Opened {name}")
            }
        }
        Err(portal_err) => {
            if ask {
                portal_err
            } else {
                // Fall back to xdg-open if the OpenURI portal is unavailable or declines.
                match fs_ops::open_with_default_app(path) {
                    Ok(()) => format!("Opened {name}"),
                    Err(e) => format!("{portal_err}; fallback failed: {e}"),
                }
            }
        }
    }
}

/// Fallback to `org.freedesktop.portal.Trash` if direct Freedesktop trash fails.
pub fn trash_via_portal(path: &Path) -> Result<(), String> {
    let file = File::open(path).map_err(|e| format!("Cannot open for portal trash: {e}"))?;
    pollster::block_on(ashpd::desktop::trash::trash_file(&file))
        .map_err(|e| format!("Portal trash failed: {e}"))
}
