use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::fs_ops;

#[derive(Clone, Debug)]
pub struct DriveEntry {
    pub object_path: Option<String>,
    pub label: String,
    pub device: String,
    pub fs_type: String,
    pub size: u64,
    pub mount_point: Option<PathBuf>,
    pub removable: bool,
    pub is_root: bool,
}

pub enum DriveCommand {
    Refresh,
    Mount { object_path: String },
    Unmount { object_path: String },
}

pub enum DriveEvent {
    Updated(Vec<DriveEntry>),
    Mounted { mount_point: PathBuf, label: String },
    Unmounted { label: String },
    Error(String),
}

pub struct DriveWorker {
    tx: Sender<DriveCommand>,
    rx: Receiver<DriveEvent>,
}

impl DriveWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<DriveCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<DriveEvent>();

        thread::Builder::new()
            .name("rust-fm-drives".to_owned())
            .spawn(move || {
                let client = pollster::block_on(udisks2::Client::new()).ok();

                // Initial drive scan.
                let initial = scan_drives(client.as_ref());
                let _ = ev_tx.send(DriveEvent::Updated(initial));
                repaint_ctx.request_repaint();

                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        DriveCommand::Refresh => {
                            let list = scan_drives(client.as_ref());
                            let _ = ev_tx.send(DriveEvent::Updated(list));
                        }
                        DriveCommand::Mount { object_path } => {
                            if let Some(c) = client.as_ref() {
                                match pollster::block_on(mount_object(c, &object_path)) {
                                    Ok((mp, label)) => {
                                        let list = scan_drives(Some(c));
                                        let _ = ev_tx.send(DriveEvent::Updated(list));
                                        let _ = ev_tx.send(DriveEvent::Mounted {
                                            mount_point: mp,
                                            label,
                                        });
                                    }
                                    Err(err) => {
                                        let _ = ev_tx.send(DriveEvent::Error(err));
                                    }
                                }
                            } else {
                                let _ = ev_tx.send(DriveEvent::Error(
                                    "UDisks2 service unavailable".to_owned(),
                                ));
                            }
                        }
                        DriveCommand::Unmount { object_path } => {
                            if let Some(c) = client.as_ref() {
                                match pollster::block_on(unmount_object(c, &object_path)) {
                                    Ok(label) => {
                                        let list = scan_drives(Some(c));
                                        let _ = ev_tx.send(DriveEvent::Updated(list));
                                        let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                    }
                                    Err(err) => {
                                        let _ = ev_tx.send(DriveEvent::Error(err));
                                    }
                                }
                            } else {
                                let _ = ev_tx.send(DriveEvent::Error(
                                    "UDisks2 service unavailable".to_owned(),
                                ));
                            }
                        }
                    }
                    repaint_ctx.request_repaint();
                }
            })
            .expect("failed to spawn drive worker thread");

        Self {
            tx: cmd_tx,
            rx: ev_rx,
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(DriveCommand::Refresh);
    }

    pub fn mount(&self, object_path: String) {
        let _ = self.tx.send(DriveCommand::Mount { object_path });
    }

    pub fn unmount(&self, object_path: String) {
        let _ = self.tx.send(DriveCommand::Unmount { object_path });
    }

    pub fn drain(&self) -> Vec<DriveEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }
}

fn scan_drives(client: Option<&udisks2::Client>) -> Vec<DriveEntry> {
    if let Some(c) = client
        && let Ok(list) = pollster::block_on(enumerate_udisks(c))
        && !list.is_empty()
    {
        return list;
    }

    // Fallback to /proc/mounts when UDisks2 is unavailable.
    fs_ops::detect_mounts()
        .into_iter()
        .map(|(label, path)| {
            let is_root = path.as_os_str() == "/";
            DriveEntry {
                object_path: None,
                label,
                device: String::new(),
                fs_type: String::new(),
                size: 0,
                mount_point: Some(path),
                removable: false,
                is_root,
            }
        })
        .collect()
}

async fn enumerate_udisks(client: &udisks2::Client) -> Result<Vec<DriveEntry>, String> {
    let objects = client
        .object_manager()
        .get_managed_objects()
        .await
        .map_err(|e| format!("UDisks2 query failed: {e}"))?;

    let mut drives = Vec::new();
    let mut has_root = false;

    for (obj_path, interfaces) in objects {
        if !interfaces.contains_key("org.freedesktop.UDisks2.Filesystem")
            || !interfaces.contains_key("org.freedesktop.UDisks2.Block")
        {
            continue;
        }

        let Ok(object) = client.object(obj_path.clone());
        let Ok(block) = object.block().await else {
            continue;
        };
        let Ok(fs_proxy) = object.filesystem().await else {
            continue;
        };

        let hint_ignore = block.hint_ignore().await.unwrap_or(false);
        if hint_ignore {
            continue;
        }

        let mount_points = fs_proxy.mount_points().await.unwrap_or_default();
        let mount_point = mount_points.into_iter().next().and_then(cbytes_to_path);

        let is_root = mount_point
            .as_ref()
            .is_some_and(|p| p.as_os_str() == "/");
        if is_root {
            has_root = true;
        }

        // Skip internal system partitions like /boot/efi unless they are root or user-mounted.
        if let Some(mp) = &mount_point {
            let s = mp.to_string_lossy();
            if s.starts_with("/boot") || s.starts_with("/efi") || s.starts_with("/var/") {
                continue;
            }
        }

        let size = block.size().await.unwrap_or(0);
        let id_label = block.id_label().await.unwrap_or_default();
        let hint_name = block.hint_name().await.unwrap_or_default();
        let fs_type = block.id_type().await.unwrap_or_default();
        let device = block
            .device()
            .await
            .ok()
            .and_then(cbytes_to_string)
            .unwrap_or_default();

        let removable = match client.drive_for_block(&block).await {
            Ok(drive) => drive.removable().await.unwrap_or(false),
            Err(_) => false,
        };

        let label = if is_root {
            "Root (/)".to_owned()
        } else if !hint_name.is_empty() {
            hint_name
        } else if !id_label.is_empty() {
            id_label
        } else if let Some(mp) = &mount_point
            && let Some(name) = mp.file_name()
        {
            name.to_string_lossy().into_owned()
        } else if size > 0 {
            format!("{} Volume", fs_ops::format_size(size))
        } else {
            device.clone()
        };

        drives.push(DriveEntry {
            object_path: Some(obj_path.as_str().to_owned()),
            label,
            device,
            fs_type,
            size,
            mount_point,
            removable,
            is_root,
        });
    }

    if !has_root {
        drives.insert(
            0,
            DriveEntry {
                object_path: None,
                label: "Root (/)".to_owned(),
                device: String::new(),
                fs_type: String::new(),
                size: 0,
                mount_point: Some(PathBuf::from("/")),
                removable: false,
                is_root: true,
            },
        );
    }

    // Sort: Root first, then mounted removable/user drives, then unmounted drives.
    drives.sort_by(|a, b| {
        b.is_root
            .cmp(&a.is_root)
            .then_with(|| b.mount_point.is_some().cmp(&a.mount_point.is_some()))
            .then_with(|| b.removable.cmp(&a.removable))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });

    Ok(drives)
}

async fn mount_object(
    client: &udisks2::Client,
    object_path: &str,
) -> Result<(PathBuf, String), String> {
    let obj = client
        .object(object_path.to_owned())
        .map_err(|e| format!("Invalid drive path: {e}"))?;
    let fs_proxy = obj
        .filesystem()
        .await
        .map_err(|e| format!("No filesystem interface: {e}"))?;
    let label = match obj.block().await {
        Ok(b) => b
            .id_label()
            .await
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| object_path.to_owned()),
        Err(_) => object_path.to_owned(),
    };

    let mount_str = fs_proxy
        .mount(udisks2::standard_options(false))
        .await
        .map_err(|e| format!("Mount failed: {e}"))?;
    Ok((PathBuf::from(mount_str), label))
}

async fn unmount_object(client: &udisks2::Client, object_path: &str) -> Result<String, String> {
    let obj = client
        .object(object_path.to_owned())
        .map_err(|e| format!("Invalid drive path: {e}"))?;
    let fs_proxy = obj
        .filesystem()
        .await
        .map_err(|e| format!("No filesystem interface: {e}"))?;
    let label = match obj.block().await {
        Ok(b) => b
            .id_label()
            .await
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Volume".to_owned()),
        Err(_) => "Volume".to_owned(),
    };

    fs_proxy
        .unmount(udisks2::standard_options(false))
        .await
        .map_err(|e| format!("Unmount failed: {e}"))?;
    Ok(label)
}

fn cbytes_to_string(mut bytes: Vec<u8>) -> Option<String> {
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

fn cbytes_to_path(bytes: Vec<u8>) -> Option<PathBuf> {
    cbytes_to_string(bytes).map(PathBuf::from)
}
