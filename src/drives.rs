use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use crate::fs_ops;

const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_secs(2);

struct UDisksHandle {
    conn: udisks2::zbus::Connection,
    client: udisks2::Client,
}

async fn connect_udisks() -> Option<UDisksHandle> {
    let conn = udisks2::zbus::Connection::system().await.ok()?;
    let client = udisks2::Client::new_for_connection(conn.clone()).await.ok()?;
    Some(UDisksHandle { conn, client })
}

#[derive(Clone, Debug)]
pub struct DriveEntry {
    pub object_path: Option<String>,
    pub label: String,
    pub device: String,
    pub fs_type: String,
    pub size: u64,
    pub mount_point: Option<PathBuf>,
    pub disk_space: Option<fs_ops::DiskSpace>,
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
                let udisks = pollster::block_on(connect_udisks());

                // Initial drive scan.
                let mut last_fp = storage_fingerprint();
                let initial = scan_drives(udisks.as_ref());
                let _ = ev_tx.send(DriveEvent::Updated(initial));
                repaint_ctx.request_repaint();

                loop {
                    match cmd_rx.recv_timeout(HOTPLUG_POLL_INTERVAL) {
                        Ok(cmd) => {
                            match cmd {
                                DriveCommand::Refresh => {
                                    last_fp = storage_fingerprint();
                                    let list = scan_drives(udisks.as_ref());
                                    let _ = ev_tx.send(DriveEvent::Updated(list));
                                }
                                DriveCommand::Mount { object_path } => {
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(mount_object(u, &object_path)) {
                                            Ok((mp, label)) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(unmount_object(u, &object_path)) {
                                            Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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
                        Err(RecvTimeoutError::Timeout) => {
                            let fp = storage_fingerprint();
                            if fp != last_fp {
                                last_fp = fp;
                                let list = scan_drives(udisks.as_ref());
                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                repaint_ctx.request_repaint();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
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

fn scan_drives(udisks: Option<&UDisksHandle>) -> Vec<DriveEntry> {
    if let Some(u) = udisks
        && let Ok(list) = pollster::block_on(enumerate_udisks(u))
        && !list.is_empty()
    {
        return list;
    }

    // Fallback to /proc/mounts when UDisks2 is unavailable.
    fs_ops::detect_mounts()
        .into_iter()
        .map(|(label, path)| {
            let is_root = path.as_os_str() == "/";
            let disk_space = fs_ops::disk_space_for_path(&path);
            DriveEntry {
                object_path: None,
                label,
                device: String::new(),
                fs_type: String::new(),
                size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
                mount_point: Some(path),
                disk_space,
                removable: false,
                is_root,
            }
        })
        .collect()
}

fn should_skip_device(device: &str, size: u64) -> bool {
    device.starts_with("/dev/zram") || (device.starts_with("/dev/loop") && size == 0)
}

async fn enumerate_udisks(udisks: &UDisksHandle) -> Result<Vec<DriveEntry>, String> {
    let conn = &udisks.conn;
    let objects = udisks
        .client
        .object_manager()
        .get_managed_objects()
        .await
        .map_err(|e| format!("UDisks2 query failed: {e}"))?;

    let mut drives = Vec::new();
    let mut has_root = false;
    let mut removable_cache: HashMap<String, bool> = HashMap::new();

    for (obj_path, interfaces) in objects {
        if !interfaces.contains_key("org.freedesktop.UDisks2.Filesystem")
            || !interfaces.contains_key("org.freedesktop.UDisks2.Block")
        {
            continue;
        }

        let Ok(block) = udisks2::block::BlockProxy::builder(conn)
            .path(obj_path.clone())
            .build()
            .await
        else {
            continue;
        };

        let Ok(fs_proxy) = udisks2::filesystem::FilesystemProxy::builder(conn)
            .path(obj_path.clone())
            .build()
            .await
        else {
            continue;
        };

        let hint_ignore = block.hint_ignore().await.unwrap_or(false);
        if hint_ignore {
            continue;
        }

        let size = block.size().await.unwrap_or(0);
        let device = block
            .device()
            .await
            .ok()
            .and_then(cbytes_to_string)
            .unwrap_or_default();
        if should_skip_device(&device, size) {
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

        let id_label = block.id_label().await.unwrap_or_default();
        let hint_name = block.hint_name().await.unwrap_or_default();
        let fs_type = block.id_type().await.unwrap_or_default();

        let removable = match block.drive().await {
            Ok(drive_path) if drive_path.as_str() != "/" => {
                let key = drive_path.as_str().to_owned();
                if let Some(&cached) = removable_cache.get(&key) {
                    cached
                } else {
                    let is_rem = match udisks2::drive::DriveProxy::builder(conn)
                        .path(drive_path)
                        .build()
                        .await
                    {
                        Ok(drive) => drive.removable().await.unwrap_or(false),
                        Err(_) => false,
                    };
                    removable_cache.insert(key, is_rem);
                    is_rem
                }
            }
            _ => false,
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

        let disk_space = mount_point
            .as_deref()
            .and_then(fs_ops::disk_space_for_path);

        drives.push(DriveEntry {
            object_path: Some(obj_path.as_str().to_owned()),
            label,
            device,
            fs_type,
            size,
            mount_point,
            disk_space,
            removable,
            is_root,
        });
    }

    if !has_root {
        let root_path = PathBuf::from("/");
        let disk_space = fs_ops::disk_space_for_path(&root_path);
        drives.insert(
            0,
            DriveEntry {
                object_path: None,
                label: "Root (/)".to_owned(),
                device: String::new(),
                fs_type: String::new(),
                size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
                mount_point: Some(root_path),
                disk_space,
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
    udisks: &UDisksHandle,
    object_path: &str,
) -> Result<(PathBuf, String), String> {
    let conn = &udisks.conn;
    let obj_path = udisks2::zbus::ObjectPath::try_from(object_path)
        .map_err(|e| format!("Invalid drive path: {e}"))?;
    let fs_proxy = udisks2::filesystem::FilesystemProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
        .map_err(|e| format!("No filesystem interface: {e}"))?;
    let label = match udisks2::block::BlockProxy::builder(conn)
        .path(obj_path)
        .build()
        .await
    {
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

async fn unmount_object(udisks: &UDisksHandle, object_path: &str) -> Result<String, String> {
    let conn = &udisks.conn;
    let obj_path = udisks2::zbus::ObjectPath::try_from(object_path)
        .map_err(|e| format!("Invalid drive path: {e}"))?;
    let fs_proxy = udisks2::filesystem::FilesystemProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
        .map_err(|e| format!("No filesystem interface: {e}"))?;
    let label = match udisks2::block::BlockProxy::builder(conn)
        .path(obj_path)
        .build()
        .await
    {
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

fn storage_fingerprint() -> u64 {
    let mounts = std::fs::read("/proc/mounts").unwrap_or_default();
    let partitions = std::fs::read("/proc/partitions").unwrap_or_default();
    storage_fingerprint_from_bytes(&mounts, &partitions)
}

fn storage_fingerprint_from_bytes(mounts: &[u8], partitions: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    let mut hash = OFFSET_BASIS;
    for slice in [mounts, partitions] {
        for &b in &(slice.len() as u64).to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        for &b in slice {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
    }
    hash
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cbytes_to_string_strips_trailing_nuls() {
        assert_eq!(
            cbytes_to_string(b"/dev/sda1\0\0".to_vec()),
            Some("/dev/sda1".to_owned())
        );
        assert_eq!(cbytes_to_string(b"plain".to_vec()), Some("plain".to_owned()));
        assert_eq!(cbytes_to_string(vec![]), None);
        assert_eq!(cbytes_to_string(vec![0, 0, 0]), None);
    }

    #[test]
    fn cbytes_to_path_converts_valid_bytes_and_rejects_empty() {
        assert_eq!(
            cbytes_to_path(b"/run/media/user/USB\0".to_vec()),
            Some(PathBuf::from("/run/media/user/USB"))
        );
        assert_eq!(cbytes_to_path(vec![0]), None);
        assert_eq!(cbytes_to_path(vec![]), None);
    }

    #[test]
    fn fingerprint_is_stable_and_detects_changes() {
        let mounts_a = b"/dev/sda2 / ext4 rw,relatime 0 0\n";
        let parts_a = b"major minor #blocks name\n 8 0 488386584 sda\n";

        let fp1 = storage_fingerprint_from_bytes(mounts_a, parts_a);
        let fp2 = storage_fingerprint_from_bytes(mounts_a, parts_a);
        assert_eq!(fp1, fp2, "identical inputs must yield identical fingerprints");

        let mounts_b = b"/dev/sda2 / ext4 rw,relatime 0 0\n/dev/sdb1 /run/media/usb vfat rw 0 0\n";
        let fp_mounts_changed = storage_fingerprint_from_bytes(mounts_b, parts_a);
        assert_ne!(
            fp1, fp_mounts_changed,
            "mount table change must alter fingerprint"
        );

        let parts_b = b"major minor #blocks name\n 8 0 488386584 sda\n 8 16 15633408 sdb\n";
        let fp_parts_changed = storage_fingerprint_from_bytes(mounts_a, parts_b);
        assert_ne!(
            fp1, fp_parts_changed,
            "partition table change must alter fingerprint"
        );

        // Domain separation: moving bytes across the mounts/partitions boundary must differ.
        assert_ne!(
            storage_fingerprint_from_bytes(b"ab", b"c"),
            storage_fingerprint_from_bytes(b"a", b"bc")
        );
    }

    #[test]
    fn should_skip_zram_and_empty_loop_devices() {
        assert!(should_skip_device("/dev/zram0", 4_096_000_000));
        assert!(should_skip_device("/dev/zram1", 0));
        assert!(should_skip_device("/dev/loop0", 0));
        assert!(!should_skip_device("/dev/loop0", 104_857_600));
        assert!(!should_skip_device("/dev/sda1", 500_000_000_000));
        assert!(!should_skip_device("/dev/nvme0n1p1", 0));
    }
}
