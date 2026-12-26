use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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
    pub drive_object_path: Option<String>,
    pub label: String,
    pub device: String,
    pub fs_type: String,
    pub size: u64,
    pub mount_point: Option<PathBuf>,
    pub disk_space: Option<fs_ops::DiskSpace>,
    pub removable: bool,
    pub can_power_off: bool,
    pub read_only: bool,
    pub is_root: bool,
}

pub enum DriveCommand {
    Refresh,
    Mount {
        object_path: String,
    },
    Unmount {
        object_path: String,
    },
    PowerOff {
        fs_object_path: String,
        drive_object_path: String,
    },
}

pub enum DriveEvent {
    Updated(Vec<DriveEntry>),
    Mounted { mount_point: PathBuf, label: String },
    Unmounted { label: String },
    PoweredOff { label: String },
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
                                DriveCommand::PowerOff {
                                    fs_object_path,
                                    drive_object_path,
                                } => {
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(power_off_object(
                                            u,
                                            &fs_object_path,
                                            &drive_object_path,
                                        )) {
                                            Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ =
                                                    ev_tx.send(DriveEvent::PoweredOff { label });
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

    pub fn power_off(&self, fs_object_path: String, drive_object_path: String) {
        let _ = self.tx.send(DriveCommand::PowerOff {
            fs_object_path,
            drive_object_path,
        });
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
    let mut drives: Vec<DriveEntry> = fs_ops::detect_mounts()
        .into_iter()
        .map(|(label, path)| {
            let is_root = path.as_os_str() == "/";
            let disk_space = fs_ops::disk_space_for_path(&path);
            DriveEntry {
                object_path: None,
                drive_object_path: None,
                label,
                device: String::new(),
                fs_type: String::new(),
                size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
                mount_point: Some(path),
                disk_space,
                removable: false,
                can_power_off: false,
                read_only: false,
                is_root,
            }
        })
        .collect();
    sort_drives(&mut drives);
    drives
}

fn should_skip_device(device: &str, size: u64) -> bool {
    device.starts_with("/dev/zram") || (device.starts_with("/dev/loop") && size == 0)
}

fn should_skip_partition(
    device: &str,
    size: u64,
    fs_type: &str,
    mount_point: Option<&Path>,
) -> bool {
    if should_skip_device(device, size) {
        return true;
    }
    if fs_type.eq_ignore_ascii_case("swap") {
        return true;
    }
    if let Some(mp) = mount_point {
        let s = mp.to_string_lossy();
        if s.starts_with("/boot") || s.starts_with("/efi") || s.starts_with("/var/") {
            return true;
        }
    }
    false
}

fn sort_drives(drives: &mut [DriveEntry]) {
    // Root (/) always first, followed by removable drives (mounted first), then internal partitions.
    drives.sort_by(|a, b| {
        b.is_root
            .cmp(&a.is_root)
            .then_with(|| b.removable.cmp(&a.removable))
            .then_with(|| b.mount_point.is_some().cmp(&a.mount_point.is_some()))
            .then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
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
    let mut drive_info_cache: HashMap<String, (bool, bool)> = HashMap::new();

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
        let fs_type = block.id_type().await.unwrap_or_default();

        let mount_points = fs_proxy.mount_points().await.unwrap_or_default();
        let mount_point = mount_points.into_iter().next().and_then(cbytes_to_path);

        if should_skip_partition(&device, size, &fs_type, mount_point.as_deref()) {
            continue;
        }

        let is_root = mount_point
            .as_ref()
            .is_some_and(|p| p.as_os_str() == "/");
        if is_root {
            has_root = true;
        }

        let id_label = block.id_label().await.unwrap_or_default();
        let hint_name = block.hint_name().await.unwrap_or_default();
        let read_only = block.read_only().await.unwrap_or(false);

        let (drive_object_path, removable, can_power_off) = match block.drive().await {
            Ok(drive_path) if drive_path.as_str() != "/" => {
                let key = drive_path.as_str().to_owned();
                let (is_rem, can_po) = if let Some(&cached) = drive_info_cache.get(&key) {
                    cached
                } else {
                    let info = match udisks2::drive::DriveProxy::builder(conn)
                        .path(drive_path)
                        .build()
                        .await
                    {
                        Ok(drive) => {
                            let rem = drive.removable().await.unwrap_or(false);
                            let po = drive.can_power_off().await.unwrap_or(false);
                            (rem, po)
                        }
                        Err(_) => (false, false),
                    };
                    drive_info_cache.insert(key.clone(), info);
                    info
                };
                (Some(key), is_rem, can_po)
            }
            _ => (None, false, false),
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
            drive_object_path,
            label,
            device,
            fs_type,
            size,
            mount_point,
            disk_space,
            removable,
            can_power_off,
            read_only,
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
                drive_object_path: None,
                label: "Root (/)".to_owned(),
                device: String::new(),
                fs_type: String::new(),
                size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
                mount_point: Some(root_path),
                disk_space,
                removable: false,
                can_power_off: false,
                read_only: false,
                is_root: true,
            },
        );
    }

    sort_drives(&mut drives);
    Ok(drives)
}

/// Translates raw UDisks2 D-Bus / `udisksctl` error strings into clear user-facing messages.
pub fn translate_drive_error(raw: &str, action: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("already mounted") || lower.contains("alreadymounted") {
        return "Drive is already mounted.".to_owned();
    }
    if lower.contains("devicebusy")
        || lower.contains("device is busy")
        || lower.contains("target is busy")
        || lower.contains("is busy")
    {
        return "Drive is busy — close open files or terminals using it and try again.".to_owned();
    }
    if lower.contains("notauthorized") || lower.contains("not authorized") {
        return format!("Not authorized to {action} this drive (authentication required or canceled).");
    }
    if lower.contains("notmounted") || lower.contains("not mounted") {
        return "Drive is not currently mounted.".to_owned();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        format!("{action} failed.")
    } else {
        format!("{action} failed: {trimmed}")
    }
}

/// Parses the mount point printed by `udisksctl mount -b <device>`
/// (e.g. `Mounted /dev/sdb1 at /run/media/user/Ventoy.`).
pub fn parse_udisksctl_mount_output(stdout: &str) -> Option<PathBuf> {
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some((_, rest)) = trimmed.split_once(" at ") {
            let path = rest.trim().strip_suffix('.').unwrap_or(rest.trim()).trim();
            if !path.is_empty() {
                return Some(PathBuf::from(path));
            }
        }
    }
    None
}

fn udisksctl_mount(device: &str) -> Result<Option<PathBuf>, String> {
    let output = Command::new("udisksctl")
        .args(["mount", "-b", device, "--no-user-interaction"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run udisksctl: {e}"))?;

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.success() {
        Ok(parse_udisksctl_mount_output(&stdout))
    } else {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Err(detail.to_owned())
    }
}

fn udisksctl_unmount(device: &str) -> Result<(), String> {
    let output = Command::new("udisksctl")
        .args(["unmount", "-b", device, "--no-user-interaction"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run udisksctl: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Err(detail.to_owned())
    }
}

fn udisksctl_power_off(device: &str) -> Result<(), String> {
    let output = Command::new("udisksctl")
        .args(["power-off", "-b", device, "--no-user-interaction"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run udisksctl: {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        Err(detail.to_owned())
    }
}

async fn resolve_block_label_and_device(
    conn: &udisks2::zbus::Connection,
    obj_path: &udisks2::zbus::ObjectPath<'_>,
    fallback_label: &str,
) -> (String, String) {
    match udisks2::block::BlockProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
    {
        Ok(b) => {
            let hint = b.hint_name().await.ok().filter(|s| !s.is_empty());
            let label = match hint {
                Some(h) => h,
                None => b
                    .id_label()
                    .await
                    .ok()
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| fallback_label.to_owned()),
            };
            let device = b
                .device()
                .await
                .ok()
                .and_then(cbytes_to_string)
                .unwrap_or_default();
            (label, device)
        }
        Err(_) => (fallback_label.to_owned(), String::new()),
    }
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
    let (label, device) = resolve_block_label_and_device(conn, &obj_path, object_path).await;

    // If already mounted, return the existing mount point cleanly instead of failing.
    if let Some(existing_mp) = fs_proxy
        .mount_points()
        .await
        .unwrap_or_default()
        .into_iter()
        .next()
        .and_then(cbytes_to_path)
    {
        return Ok((existing_mp, label));
    }

    match fs_proxy.mount(udisks2::standard_options(false)).await {
        Ok(mount_str) => Ok((PathBuf::from(mount_str), label)),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            let lower = raw.to_ascii_lowercase();
            if (lower.contains("alreadymounted") || lower.contains("already mounted"))
                && let Some(existing_mp) = fs_proxy
                    .mount_points()
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .next()
                    .and_then(cbytes_to_path)
            {
                return Ok((existing_mp, label));
            }

            if !device.is_empty() {
                match udisksctl_mount(&device) {
                    Ok(Some(mp)) => return Ok((mp, label)),
                    Ok(None) => {
                        if let Some(mp) = fs_proxy
                            .mount_points()
                            .await
                            .unwrap_or_default()
                            .into_iter()
                            .next()
                            .and_then(cbytes_to_path)
                        {
                            return Ok((mp, label));
                        }
                    }
                    Err(cli_err) => {
                        let cli_lower = cli_err.to_ascii_lowercase();
                        if (cli_lower.contains("alreadymounted")
                            || cli_lower.contains("already mounted"))
                            && let Some(mp) = fs_proxy
                                .mount_points()
                                .await
                                .unwrap_or_default()
                                .into_iter()
                                .next()
                                .and_then(cbytes_to_path)
                        {
                            return Ok((mp, label));
                        }
                        return Err(translate_drive_error(&cli_err, "mount"));
                    }
                }
            }
            Err(translate_drive_error(&raw, "mount"))
        }
    }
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
    let (label, device) = resolve_block_label_and_device(conn, &obj_path, "Volume").await;

    // If already unmounted, treat as success.
    if fs_proxy.mount_points().await.unwrap_or_default().is_empty() {
        return Ok(label);
    }

    match fs_proxy.unmount(udisks2::standard_options(false)).await {
        Ok(()) => Ok(label),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            let lower = raw.to_ascii_lowercase();
            if lower.contains("notmounted") || lower.contains("not mounted") {
                return Ok(label);
            }
            if !device.is_empty() {
                match udisksctl_unmount(&device) {
                    Ok(()) => return Ok(label),
                    Err(cli_err) => {
                        let cli_lower = cli_err.to_ascii_lowercase();
                        if cli_lower.contains("notmounted") || cli_lower.contains("not mounted") {
                            return Ok(label);
                        }
                        return Err(translate_drive_error(&cli_err, "unmount"));
                    }
                }
            }
            Err(translate_drive_error(&raw, "unmount"))
        }
    }
}

async fn power_off_object(
    udisks: &UDisksHandle,
    fs_object_path: &str,
    drive_object_path: &str,
) -> Result<String, String> {
    let conn = &udisks.conn;
    let mut label = "Drive".to_owned();
    let mut device = String::new();

    // First unmount the filesystem if present and mounted.
    if !fs_object_path.is_empty()
        && let Ok(fs_obj) = udisks2::zbus::ObjectPath::try_from(fs_object_path)
    {
        let (lbl, dev) = resolve_block_label_and_device(conn, &fs_obj, "Drive").await;
        label = lbl;
        device = dev;
        unmount_object(udisks, fs_object_path).await?;
    }

    let drive_obj = udisks2::zbus::ObjectPath::try_from(drive_object_path)
        .map_err(|e| format!("Invalid drive object path: {e}"))?;
    let drive_proxy = udisks2::drive::DriveProxy::builder(conn)
        .path(drive_obj)
        .build()
        .await
        .map_err(|e| format!("No drive interface: {e}"))?;

    match drive_proxy.power_off(udisks2::standard_options(false)).await {
        Ok(()) => Ok(label),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            if !device.is_empty() {
                match udisksctl_power_off(&device) {
                    Ok(()) => return Ok(label),
                    Err(cli_err) => {
                        return Err(translate_drive_error(&cli_err, "safely remove"));
                    }
                }
            }
            Err(translate_drive_error(&raw, "safely remove"))
        }
    }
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

    fn sample_drive(
        label: &str,
        is_root: bool,
        removable: bool,
        mounted: bool,
    ) -> DriveEntry {
        DriveEntry {
            object_path: Some(format!("/org/freedesktop/UDisks2/block_devices/{label}")),
            drive_object_path: removable
                .then(|| format!("/org/freedesktop/UDisks2/drives/{label}")),
            label: label.to_owned(),
            device: format!("/dev/{label}"),
            fs_type: "ext4".to_owned(),
            size: 1_000_000,
            mount_point: mounted.then(|| PathBuf::from(format!("/run/media/u/{label}"))),
            disk_space: None,
            removable,
            can_power_off: removable,
            read_only: false,
            is_root,
        }
    }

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

    #[test]
    fn filters_hidden_and_system_partitions_cleanly() {
        assert!(should_skip_partition("/dev/zram0", 1024, "swap", None));
        assert!(should_skip_partition("/dev/loop0", 0, "squashfs", None));
        assert!(should_skip_partition("/dev/nvme0n1p3", 8_000_000_000, "swap", None));
        assert!(should_skip_partition(
            "/dev/nvme0n1p1",
            512_000_000,
            "vfat",
            Some(Path::new("/boot/efi"))
        ));
        assert!(should_skip_partition(
            "/dev/nvme0n1p1",
            512_000_000,
            "vfat",
            Some(Path::new("/efi"))
        ));
        // Real user and removable partitions must remain visible.
        assert!(!should_skip_partition(
            "/dev/nvme0n1p2",
            500_000_000_000,
            "ext4",
            Some(Path::new("/"))
        ));
        assert!(!should_skip_partition(
            "/dev/sdb1",
            64_000_000_000,
            "exfat",
            Some(Path::new("/run/media/user/Ventoy"))
        ));
        assert!(!should_skip_partition(
            "/dev/sdb2",
            32_000_000,
            "vfat",
            None
        ));
    }

    #[test]
    fn translates_dbus_and_udisksctl_errors_to_friendly_messages() {
        let busy = translate_drive_error(
            "org.freedesktop.UDisks2.Error.DeviceBusy: Error unmounting: target is busy",
            "unmount",
        );
        assert!(busy.to_lowercase().contains("busy"));

        let unauth = translate_drive_error(
            "org.freedesktop.UDisks2.Error.NotAuthorizedDismissed: Authentication dialog was dismissed",
            "mount",
        );
        assert!(unauth.to_lowercase().contains("not authorized"));

        let already = translate_drive_error(
            "org.freedesktop.UDisks2.Error.AlreadyMounted: Device /dev/sdb1 is already mounted",
            "mount",
        );
        assert!(already.to_lowercase().contains("already mounted"));

        let not_mounted = translate_drive_error(
            "org.freedesktop.UDisks2.Error.NotMounted: Device is not mounted",
            "unmount",
        );
        assert!(not_mounted.to_lowercase().contains("not currently mounted"));
    }

    #[test]
    fn parses_udisksctl_mount_output_with_and_without_spaces() {
        assert_eq!(
            parse_udisksctl_mount_output("Mounted /dev/sdb1 at /run/media/mimogu/Ventoy.\n"),
            Some(PathBuf::from("/run/media/mimogu/Ventoy"))
        );
        assert_eq!(
            parse_udisksctl_mount_output("Mounted /dev/sdc1 at /run/media/user/My USB Drive."),
            Some(PathBuf::from("/run/media/user/My USB Drive"))
        );
        assert_eq!(parse_udisksctl_mount_output("Error mounting /dev/sdb1"), None);
    }

    #[test]
    fn sorts_root_first_then_removable_then_internal() {
        let mut drives = vec![
            sample_drive("DataInternal", false, false, true),
            sample_drive("BackupUnmounted", false, false, false),
            sample_drive("USB_Unmounted", false, true, false),
            sample_drive("Root (/)", true, false, true),
            sample_drive("Ventoy", false, true, true),
        ];
        sort_drives(&mut drives);
        let labels: Vec<&str> = drives.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "Root (/)",
                "Ventoy",
                "USB_Unmounted",
                "DataInternal",
                "BackupUnmounted",
            ]
        );
    }
}
