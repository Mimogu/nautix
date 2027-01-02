#[cfg(unix)]
mod unix_impl {
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::OsStringExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::fs_ops;

const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_secs(2);
const SPACE_REFRESH_INTERVAL: Duration = Duration::from_secs(12);
const USB_FOLLOWUP_RESCAN_DELAY: Duration = Duration::from_millis(800);
const MAX_MOUNT_BLOCKERS: usize = 8;
const MAX_MOUNT_BLOCKERS_PER_PID: usize = 2;
const PIPE_DRAIN_TIMEOUT: Duration = Duration::from_millis(250);
const MAX_CMD_OUTPUT_BYTES: usize = 256 * 1024;
const UDISKS_CMD_TIMEOUT: Duration = Duration::from_secs(15);
const UMOUNT_CMD_TIMEOUT: Duration = Duration::from_secs(10);
const GVFS_MOUNTS_DIR: &str = "/usr/share/gvfs/mounts";

struct UDisksHandle {
    conn: udisks2::zbus::Connection,
    client: udisks2::Client,
}

async fn connect_udisks() -> Option<UDisksHandle> {
    let conn = udisks2::zbus::Connection::system().await.ok()?;
    let client = udisks2::Client::new_for_connection(conn.clone()).await.ok()?;
    Some(UDisksHandle { conn, client })
}

#[derive(Clone, Debug, Default)]
pub struct DriveEntry {
    pub object_path: Option<String>,
    pub drive_object_path: Option<String>,
    pub gvfs_uri: Option<String>,
    pub label: String,
    pub device: String,
    pub fs_type: String,
    pub mount_options: String,
    pub model: Option<String>,
    pub uuid: Option<String>,
    pub size: u64,
    pub mount_point: Option<PathBuf>,
    pub disk_space: Option<fs_ops::DiskSpace>,
    pub inodes_total: Option<u64>,
    pub inodes_free: Option<u64>,
    pub removable: bool,
    pub is_portable_device: bool,
    pub can_power_off: bool,
    pub read_only: bool,
    pub is_root: bool,
}

impl DriveEntry {
    /// Returns `true` when GVFS reports this portable device as mounted (nested `Mount(...)`),
    /// even though no FUSE directory is currently visible under `$XDG_RUNTIME_DIR/gvfs`.
    pub fn is_gvfs_mounted_without_fuse(&self) -> bool {
        self.is_portable_device
            && self.mount_point.is_none()
            && self.mount_options.split(',').any(|o| o == "no-fuse")
    }

    /// Returns `true` when the drive can be unmounted from the UI (either has a mount point
    /// or is mounted in GVFS without a visible FUSE folder).
    pub fn can_unmount(&self) -> bool {
        !self.is_root
            && self.object_path.is_some()
            && (self.mount_point.is_some() || self.is_gvfs_mounted_without_fuse())
    }

    /// Returns accurate `statvfs` disk space info (separating `free_bytes` and `reserved_bytes`
    /// from `used_bytes`) for mounted local drives, falling back to cached `disk_space`.
    pub fn disk_space_info(&self) -> Option<fs_ops::DiskSpaceInfo> {
        if let Some(mp) = self.mount_point.as_deref()
            && !self.is_portable_device
            && !fs_ops::is_gvfs_path(mp)
            && let Some(info) = fs_ops::disk_space_info_for_path(mp)
        {
            return Some(info);
        }
        self.disk_space.map(|ds| {
            fs_ops::DiskSpaceInfo::from_counts(ds.total_bytes, ds.available_bytes, ds.available_bytes)
        })
    }

    /// Refreshes `disk_space` and inode counters via a single cheap `statvfs(2)` call for
    /// mounted local (non-GVFS, non-portable) drives. Returns `true` if any value changed.
    pub fn refresh_space_from_statvfs(&mut self) -> bool {
        let Some(mp) = self.mount_point.as_deref() else {
            return false;
        };
        if self.is_portable_device || fs_ops::is_gvfs_path(mp) {
            return false;
        }
        let Some((space_info, inodes_total, inodes_free)) = fs_ops::statvfs_space_and_inodes(mp) else {
            return false;
        };
        let new_space = Some(space_info.to_disk_space());
        let new_inodes_total = (inodes_total > 0).then_some(inodes_total);
        let new_inodes_free = (inodes_total > 0).then_some(inodes_free);

        let changed = self.disk_space != new_space
            || self.inodes_total != new_inodes_total
            || self.inodes_free != new_inodes_free;
        if changed {
            self.disk_space = new_space;
            self.inodes_total = new_inodes_total;
            self.inodes_free = new_inodes_free;
            if self.size == 0 && space_info.total_bytes > 0 {
                self.size = space_info.total_bytes;
            }
        }
        changed
    }
}

/// Formats a fallback volume label honoring binary (`GiB`) vs decimal (`GB`) size format.
pub fn format_volume_size_label(size: u64, decimal: bool) -> String {
    format!("{} Volume", fs_ops::format_size_with_format(size, decimal))
}

fn refresh_drives_space(drives: &mut [DriveEntry]) -> bool {
    let mut any_changed = false;
    for drive in drives.iter_mut() {
        if drive.refresh_space_from_statvfs() {
            any_changed = true;
        }
    }
    any_changed
}

pub enum DriveCommand {
    Refresh,
    RefreshSpace,
    Mount {
        object_path: String,
    },
    Unmount {
        object_path: String,
    },
    ForceUnmount {
        object_path: String,
    },
    PowerOff {
        fs_object_path: String,
        drive_object_path: String,
    },
    ForcePowerOff {
        fs_object_path: String,
        drive_object_path: String,
    },
}

pub enum DriveEvent {
    Updated(Vec<DriveEntry>),
    Mounted {
        mount_point: PathBuf,
        label: String,
    },
    Unmounted {
        label: String,
    },
    PoweredOff {
        label: String,
    },
    Busy {
        object_path: String,
        drive_object_path: Option<String>,
        label: String,
        mount_point: PathBuf,
        blockers: Vec<String>,
        is_power_off: bool,
    },
    Error(String),
}

pub struct DriveWorker {
    tx: Sender<DriveCommand>,
    rx: Receiver<DriveEvent>,
    in_flight_objs: Arc<Mutex<HashMap<String, usize>>>,
    completed_objs: Arc<Mutex<Vec<String>>>,
}

fn inc_in_flight(map: &Arc<Mutex<HashMap<String, usize>>>, key: &str) {
    if let Ok(mut guard) = map.lock() {
        *guard.entry(key.to_owned()).or_insert(0) += 1;
    }
}

fn dec_in_flight(map: &Arc<Mutex<HashMap<String, usize>>>, key: &str) {
    if let Ok(mut guard) = map.lock()
        && let Some(cnt) = guard.get_mut(key)
    {
        if *cnt <= 1 {
            guard.remove(key);
        } else {
            *cnt -= 1;
        }
    }
}

impl DriveWorker {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<DriveCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<DriveEvent>();
        let in_flight_objs = Arc::new(Mutex::new(HashMap::new()));
        let completed_objs = Arc::new(Mutex::new(Vec::new()));
        let worker_in_flight = Arc::clone(&in_flight_objs);
        let worker_completed = Arc::clone(&completed_objs);

        let mark_done = move |obj: &str| {
            dec_in_flight(&worker_in_flight, obj);
            if let Ok(mut done) = worker_completed.lock() {
                done.push(obj.to_owned());
            }
        };

        thread::Builder::new()
            .name("nautix-drives".to_owned())
            .spawn(move || {
                let mut udisks = pollster::block_on(connect_udisks());

                // Initial drive scan.
                let (mut last_usb_fp, mut last_fp) = storage_fingerprints();
                let mut pending_usb_rescan: Option<Instant> = None;
                let mut last_space_refresh = Instant::now();
                let (initial, udisks_failed) = scan_drives_checked(udisks.as_ref());
                if udisks_failed {
                    udisks = None;
                }
                let mut last_drives = initial.clone();
                let _ = ev_tx.send(DriveEvent::Updated(initial));
                repaint_ctx.request_repaint();

                loop {
                    let wait_dur = match pending_usb_rescan {
                        Some(deadline) => deadline
                            .saturating_duration_since(Instant::now())
                            .min(HOTPLUG_POLL_INTERVAL),
                        None => HOTPLUG_POLL_INTERVAL,
                    };

                    match cmd_rx.recv_timeout(wait_dur) {
                        Ok(cmd) => {
                            match cmd {
                                DriveCommand::Refresh => {
                                    if udisks.is_none() {
                                        udisks = pollster::block_on(connect_udisks());
                                    }
                                    (last_usb_fp, last_fp) = storage_fingerprints();
                                    pending_usb_rescan = None;
                                    last_space_refresh = Instant::now();
                                    let (list, failed) = scan_drives_checked(udisks.as_ref());
                                    if failed {
                                        udisks = None;
                                    }
                                    last_drives = list.clone();
                                    let _ = ev_tx.send(DriveEvent::Updated(list));
                                }
                                DriveCommand::RefreshSpace => {
                                    let _ = refresh_drives_space(&mut last_drives);
                                    last_space_refresh = Instant::now();
                                    let _ = ev_tx.send(DriveEvent::Updated(last_drives.clone()));
                                }
                                DriveCommand::Mount { object_path } => {
                                    if is_gvfs_portable_uri(&object_path) {
                                        let cached = find_cached_drive(&last_drives, &object_path);
                                        match mount_gvfs_portable(&object_path, cached) {
                                            Ok((mp, label)) => {
                                                (last_usb_fp, last_fp) = storage_fingerprints();
                                                let (list, failed) =
                                                    scan_drives_checked(udisks.as_ref());
                                                if failed {
                                                    udisks = None;
                                                }
                                                last_drives = list.clone();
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
                                        if udisks.is_none() {
                                            udisks = pollster::block_on(connect_udisks());
                                        }
                                        if let Some(u) = udisks.as_ref() {
                                            match pollster::block_on(mount_object(u, &object_path))
                                            {
                                                Ok((mp, label)) => {
                                                    (last_usb_fp, last_fp) = storage_fingerprints();
                                                    let (list, failed) =
                                                        scan_drives_checked(Some(u));
                                                    if failed {
                                                        udisks = None;
                                                    }
                                                    last_drives = list.clone();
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
                                    mark_done(&object_path);
                                }
                                DriveCommand::Unmount { object_path } => {
                                    if is_gvfs_portable_uri(&object_path) {
                                        let cached = find_cached_drive(&last_drives, &object_path);
                                        match unmount_gvfs_portable(&object_path, false, cached) {
                                            UnmountOutcome::Ok(label) => {
                                                (last_usb_fp, last_fp) = storage_fingerprints();
                                                let (list, failed) =
                                                    scan_drives_checked(udisks.as_ref());
                                                if failed {
                                                    udisks = None;
                                                }
                                                last_drives = list.clone();
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                            }
                                            UnmountOutcome::Busy {
                                                label,
                                                mount_point,
                                                blockers,
                                                drive_object_path,
                                            } => {
                                                let _ = ev_tx.send(DriveEvent::Busy {
                                                    object_path: object_path.clone(),
                                                    drive_object_path,
                                                    label,
                                                    mount_point,
                                                    blockers,
                                                    is_power_off: false,
                                                });
                                            }
                                            UnmountOutcome::Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else {
                                        if udisks.is_none() {
                                            udisks = pollster::block_on(connect_udisks());
                                        }
                                        if let Some(u) = udisks.as_ref() {
                                            match pollster::block_on(unmount_object(
                                                u,
                                                &object_path,
                                                false,
                                            )) {
                                                UnmountOutcome::Ok(label) => {
                                                    (last_usb_fp, last_fp) = storage_fingerprints();
                                                    let (list, failed) =
                                                        scan_drives_checked(Some(u));
                                                    if failed {
                                                        udisks = None;
                                                    }
                                                    last_drives = list.clone();
                                                    let _ = ev_tx.send(DriveEvent::Updated(list));
                                                    let _ =
                                                        ev_tx.send(DriveEvent::Unmounted { label });
                                                }
                                                UnmountOutcome::Busy {
                                                    label,
                                                    mount_point,
                                                    blockers,
                                                    drive_object_path,
                                                } => {
                                                    let _ = ev_tx.send(DriveEvent::Busy {
                                                        object_path: object_path.clone(),
                                                        drive_object_path,
                                                        label,
                                                        mount_point,
                                                        blockers,
                                                        is_power_off: false,
                                                    });
                                                }
                                                UnmountOutcome::Err(err) => {
                                                    let _ = ev_tx.send(DriveEvent::Error(err));
                                                }
                                            }
                                        } else {
                                            let _ = ev_tx.send(DriveEvent::Error(
                                                "UDisks2 service unavailable".to_owned(),
                                            ));
                                        }
                                    }
                                    mark_done(&object_path);
                                }
                                DriveCommand::ForceUnmount { object_path } => {
                                    if is_gvfs_portable_uri(&object_path) {
                                        let cached = find_cached_drive(&last_drives, &object_path);
                                        match unmount_gvfs_portable(&object_path, true, cached) {
                                            UnmountOutcome::Ok(label) => {
                                                (last_usb_fp, last_fp) = storage_fingerprints();
                                                let (list, failed) =
                                                    scan_drives_checked(udisks.as_ref());
                                                if failed {
                                                    udisks = None;
                                                }
                                                last_drives = list.clone();
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                            }
                                            UnmountOutcome::Busy { label, .. } => {
                                                let _ = ev_tx.send(DriveEvent::Error(format!(
                                                    "Could not force unmount {label}: drive is still busy."
                                                )));
                                            }
                                            UnmountOutcome::Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else {
                                        if udisks.is_none() {
                                            udisks = pollster::block_on(connect_udisks());
                                        }
                                        if let Some(u) = udisks.as_ref() {
                                            match pollster::block_on(unmount_object(
                                                u,
                                                &object_path,
                                                true,
                                            )) {
                                                UnmountOutcome::Ok(label) => {
                                                    (last_usb_fp, last_fp) = storage_fingerprints();
                                                    let (list, failed) =
                                                        scan_drives_checked(Some(u));
                                                    if failed {
                                                        udisks = None;
                                                    }
                                                    last_drives = list.clone();
                                                    let _ = ev_tx.send(DriveEvent::Updated(list));
                                                    let _ =
                                                        ev_tx.send(DriveEvent::Unmounted { label });
                                                }
                                                UnmountOutcome::Busy { label, .. } => {
                                                    let _ = ev_tx.send(DriveEvent::Error(format!(
                                                        "Could not force unmount {label}: drive is still busy."
                                                    )));
                                                }
                                                UnmountOutcome::Err(err) => {
                                                    let _ = ev_tx.send(DriveEvent::Error(err));
                                                }
                                            }
                                        } else {
                                            let _ = ev_tx.send(DriveEvent::Error(
                                                "UDisks2 service unavailable".to_owned(),
                                            ));
                                        }
                                    }
                                    mark_done(&object_path);
                                }
                                DriveCommand::PowerOff {
                                    fs_object_path,
                                    drive_object_path,
                                } => {
                                    if udisks.is_none() {
                                        udisks = pollster::block_on(connect_udisks());
                                    }
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(power_off_object(
                                            u,
                                            &fs_object_path,
                                            &drive_object_path,
                                            false,
                                        )) {
                                            PowerOffOutcome::Ok(label) => {
                                                (last_usb_fp, last_fp) = storage_fingerprints();
                                                let (list, failed) = scan_drives_checked(Some(u));
                                                if failed {
                                                    udisks = None;
                                                }
                                                last_drives = list.clone();
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ =
                                                    ev_tx.send(DriveEvent::PoweredOff { label });
                                            }
                                            PowerOffOutcome::Busy {
                                                label,
                                                mount_point,
                                                blockers,
                                            } => {
                                                let _ = ev_tx.send(DriveEvent::Busy {
                                                    object_path: fs_object_path.clone(),
                                                    drive_object_path: Some(drive_object_path),
                                                    label,
                                                    mount_point,
                                                    blockers,
                                                    is_power_off: true,
                                                });
                                            }
                                            PowerOffOutcome::Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else {
                                        let _ = ev_tx.send(DriveEvent::Error(
                                            "UDisks2 service unavailable".to_owned(),
                                        ));
                                    }
                                    mark_done(&fs_object_path);
                                }
                                DriveCommand::ForcePowerOff {
                                    fs_object_path,
                                    drive_object_path,
                                } => {
                                    if udisks.is_none() {
                                        udisks = pollster::block_on(connect_udisks());
                                    }
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(power_off_object(
                                            u,
                                            &fs_object_path,
                                            &drive_object_path,
                                            true,
                                        )) {
                                            PowerOffOutcome::Ok(label) => {
                                                (last_usb_fp, last_fp) = storage_fingerprints();
                                                let (list, failed) = scan_drives_checked(Some(u));
                                                if failed {
                                                    udisks = None;
                                                }
                                                last_drives = list.clone();
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ =
                                                    ev_tx.send(DriveEvent::PoweredOff { label });
                                            }
                                            PowerOffOutcome::Busy { label, .. } => {
                                                let _ = ev_tx.send(DriveEvent::Error(format!(
                                                    "Could not force safely remove {label}: drive is still busy."
                                                )));
                                            }
                                            PowerOffOutcome::Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else {
                                        let _ = ev_tx.send(DriveEvent::Error(
                                            "UDisks2 service unavailable".to_owned(),
                                        ));
                                    }
                                    mark_done(&fs_object_path);
                                }
                            }
                            repaint_ctx.request_repaint();
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            let followup_due = pending_usb_rescan.is_some_and(|d| now >= d);
                            let (usb_fp, fp) = storage_fingerprints();
                            let usb_changed = usb_fp != last_usb_fp;
                            if usb_changed {
                                last_usb_fp = usb_fp;
                                // Schedule a delayed rescan so gvfs-mtp/gphoto2 volume monitors
                                // finish udev probing after /dev/bus/usb nodes appear.
                                pending_usb_rescan = Some(now + USB_FOLLOWUP_RESCAN_DELAY);
                            } else if followup_due {
                                pending_usb_rescan = None;
                            }

                            if fp != last_fp || usb_changed || followup_due {
                                if udisks.is_none() {
                                    udisks = pollster::block_on(connect_udisks());
                                }
                                last_fp = fp;
                                last_space_refresh = now;
                                let (list, failed) = scan_drives_checked(udisks.as_ref());
                                if failed {
                                    udisks = None;
                                }
                                last_drives = list.clone();
                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                repaint_ctx.request_repaint();
                            } else if now.saturating_duration_since(last_space_refresh)
                                >= SPACE_REFRESH_INTERVAL
                            {
                                last_space_refresh = now;
                                if refresh_drives_space(&mut last_drives) {
                                    let _ = ev_tx.send(DriveEvent::Updated(last_drives.clone()));
                                    repaint_ctx.request_repaint();
                                }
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
            in_flight_objs,
            completed_objs,
        }
    }

    fn send_tracked(&self, key: &str, cmd: DriveCommand) {
        inc_in_flight(&self.in_flight_objs, key);
        if self.tx.send(cmd).is_err() {
            dec_in_flight(&self.in_flight_objs, key);
        }
    }

    pub fn refresh(&self) {
        let _ = self.tx.send(DriveCommand::Refresh);
    }

    /// Triggers an immediate cheap `statvfs` space/inode refresh for mounted local drives
    /// without running a full UDisks2/GVFS rescan (e.g. after transfers or Empty Trash).
    pub fn refresh_space(&self) {
        let _ = self.tx.send(DriveCommand::RefreshSpace);
    }

    pub fn mount(&self, object_path: String) {
        let key = object_path.clone();
        self.send_tracked(&key, DriveCommand::Mount { object_path });
    }

    pub fn unmount(&self, object_path: String) {
        let key = object_path.clone();
        self.send_tracked(&key, DriveCommand::Unmount { object_path });
    }

    pub fn force_unmount(&self, object_path: String) {
        let key = object_path.clone();
        self.send_tracked(&key, DriveCommand::ForceUnmount { object_path });
    }

    pub fn power_off(&self, fs_object_path: String, drive_object_path: String) {
        let key = fs_object_path.clone();
        self.send_tracked(
            &key,
            DriveCommand::PowerOff {
                fs_object_path,
                drive_object_path,
            },
        );
    }

    pub fn force_power_off(&self, fs_object_path: String, drive_object_path: String) {
        let key = fs_object_path.clone();
        self.send_tracked(
            &key,
            DriveCommand::ForcePowerOff {
                fs_object_path,
                drive_object_path,
            },
        );
    }

    pub fn drain(&self) -> Vec<DriveEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            out.push(ev);
        }
        out
    }

    /// Returns object paths whose queued mount/unmount/power-off command has finished
    /// since the last call, enabling per-drive busy-state clearing without clearing
    /// unrelated in-flight drives.
    pub fn drain_completed_object_paths(&self) -> Vec<String> {
        if let Ok(mut done) = self.completed_objs.lock() {
            std::mem::take(&mut *done)
        } else {
            Vec::new()
        }
    }
}

fn find_cached_drive<'a>(drives: &'a [DriveEntry], object_path: &str) -> Option<&'a DriveEntry> {
    drives
        .iter()
        .find(|d| d.object_path.as_deref() == Some(object_path))
        .or_else(|| {
            drives
                .iter()
                .find(|d| d.gvfs_uri.as_deref() == Some(object_path))
        })
}

fn scan_drives_checked(udisks: Option<&UDisksHandle>) -> (Vec<DriveEntry>, bool) {
    let mut udisks_failed = false;
    let mut drives = if let Some(u) = udisks {
        match pollster::block_on(enumerate_udisks(u)) {
            Ok(list) if !list.is_empty() => list,
            Ok(_) => fallback_proc_mounts(),
            Err(_) => {
                udisks_failed = true;
                fallback_proc_mounts()
            }
        }
    } else {
        fallback_proc_mounts()
    };

    // Append connected portable USB devices (Android MTP phones, PTP cameras, iOS AFC) via GVFS.
    for portable in scan_gvfs_portable_devices() {
        let already_present = drives.iter().any(|d| {
            (portable.object_path.is_some() && d.object_path == portable.object_path)
                || (portable.mount_point.is_some() && d.mount_point == portable.mount_point)
        });
        if !already_present {
            drives.push(portable);
        }
    }

    sort_drives(&mut drives);
    (drives, udisks_failed)
}

fn fallback_proc_mounts() -> Vec<DriveEntry> {
    fs_ops::detect_mounts()
        .into_iter()
        .map(|(label, path)| {
            let is_root = path.as_os_str() == "/";
            let disk_space = fs_ops::disk_space_for_path(&path);
            let mut entry = DriveEntry {
                object_path: None,
                drive_object_path: None,
                gvfs_uri: None,
                label,
                device: String::new(),
                fs_type: String::new(),
                mount_options: String::new(),
                model: None,
                uuid: None,
                size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
                mount_point: Some(path),
                disk_space,
                inodes_total: None,
                inodes_free: None,
                removable: false,
                is_portable_device: false,
                can_power_off: false,
                read_only: false,
                is_root,
            };
            enrich_drive_from_mount(&mut entry);
            entry
        })
        .collect()
}

pub fn is_gvfs_portable_uri(s: &str) -> bool {
    let lower = s.trim().to_ascii_lowercase();
    lower.starts_with("mtp://")
        || lower.starts_with("gphoto2://")
        || lower.starts_with("afc://")
}

fn portable_protocol_for_uri(uri: &str) -> Option<(&'static str, &'static str)> {
    let lower = uri.trim().to_ascii_lowercase();
    if lower.starts_with("mtp://") {
        Some(("MTP", "USB Media Device (MTP)"))
    } else if lower.starts_with("gphoto2://") {
        Some(("PTP", "USB Camera / Media Device (PTP)"))
    } else if lower.starts_with("afc://") {
        Some(("AFC", "Apple Mobile Device (AFC)"))
    } else {
        None
    }
}

fn gvfs_runtime_dir_candidate() -> PathBuf {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return PathBuf::from(dir).join("gvfs");
    }
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    PathBuf::from(format!("/run/user/{uid}/gvfs"))
}

fn gvfs_runtime_dir() -> Option<PathBuf> {
    let dir = gvfs_runtime_dir_candidate();
    if dir.is_dir() { Some(dir) } else { None }
}

/// Checks environment variables that disable or break GVFS portable mounting
/// (e.g. `GIO_USE_VFS=local`, or missing both `DBUS_SESSION_BUS_ADDRESS` and `XDG_RUNTIME_DIR`).
pub fn gvfs_environment_warning() -> Option<String> {
    let gio_vfs = std::env::var("GIO_USE_VFS").ok();
    let dbus = std::env::var("DBUS_SESSION_BUS_ADDRESS").ok();
    let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
    gvfs_environment_warning_from(gio_vfs.as_deref(), dbus.as_deref(), xdg.as_deref())
}

pub fn gvfs_environment_warning_from(
    gio_use_vfs: Option<&str>,
    dbus_addr: Option<&str>,
    xdg_runtime: Option<&str>,
) -> Option<String> {
    if gio_use_vfs.is_some_and(|v| v.trim().eq_ignore_ascii_case("local")) {
        return Some(
            "GVFS is disabled (GIO_USE_VFS=local) — portable phone and network mounts are unavailable."
                .to_owned(),
        );
    }
    let dbus_missing = dbus_addr.is_none_or(|v| v.trim().is_empty());
    let xdg_missing = xdg_runtime.is_none_or(|v| v.trim().is_empty());
    if dbus_missing && xdg_missing {
        return Some(
            "Desktop session D-Bus/runtime environment is missing (DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR are unset)."
                .to_owned(),
        );
    }
    None
}

/// Checks whether the expected GVFS mount backend descriptor exists in `mounts_dir`
/// (usually `/usr/share/gvfs/mounts`). Returns the missing package hint if `mounts_dir`
/// exists on the host and the specific backend `.mount` file is absent.
pub fn check_gvfs_backend_installed_in(mounts_dir: &Path, uri: &str) -> Option<&'static str> {
    if !mounts_dir.is_dir() {
        return None;
    }
    let lower = uri.trim().to_ascii_lowercase();
    let (file_name, pkg_hint) = if lower.starts_with("mtp://") {
        ("mtp.mount", "gvfs-mtp")
    } else if lower.starts_with("gphoto2://") {
        ("gphoto2.mount", "gvfs-gphoto2")
    } else if lower.starts_with("afc://") {
        ("afc.mount", "gvfs-afc")
    } else {
        return None;
    };
    if !mounts_dir.join(file_name).is_file() {
        Some(pkg_hint)
    } else {
        None
    }
}

fn child_exited_unreaped(pid: libc::pid_t) -> std::io::Result<bool> {
    let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is zero-initialized and `pid` is our direct unreaped child.
    let rc = unsafe {
        libc::waitid(
            libc::P_PID,
            pid as libc::id_t,
            &mut info,
            libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
        )
    };
    if rc == 0 {
        // SAFETY: `si_pid()` reads the validated field populated by `waitid`.
        Ok(unsafe { info.si_pid() } != 0)
    } else {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

fn kill_unreaped_process_group(child: &mut std::process::Child) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: `child` was spawned with `process_group(0)` and has not been reaped yet,
        // so `pid` is still reserved as its PGID and cannot have been recycled.
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn set_fd_nonblocking(fd: libc::c_int) {
    // SAFETY: `fd` is a valid open pipe file descriptor owned by this function.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Drains currently available bytes from a non-blocking pipe fd into `buf` (capped at `max_bytes`).
/// Returns `true` if EOF or unrecoverable error was reached (caller should close/stop polling fd).
fn drain_nonblocking_fd(fd: libc::c_int, buf: &mut Vec<u8>, max_bytes: usize) -> bool {
    let mut chunk = [0u8; 4096];
    loop {
        // SAFETY: `fd` is a valid open non-blocking pipe fd and `chunk` is valid writable memory.
        let n = unsafe { libc::read(fd, chunk.as_mut_ptr().cast::<libc::c_void>(), chunk.len()) };
        if n > 0 {
            let count = n as usize;
            if buf.len() < max_bytes {
                let take = (max_bytes - buf.len()).min(count);
                buf.extend_from_slice(&chunk[..take]);
            }
        } else if n == 0 {
            return true;
        } else {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::EINTR) => continue,
                Some(libc::EAGAIN) => return false,
                _ => return true,
            }
        }
    }
}

/// Runs `cmd` in its own process group with a hard wall-clock timeout using `libc::poll`
/// on non-blocking stdout/stderr pipes — spawns zero helper threads and never leaks
/// blocked reader threads on timeout or detached grandchildren.
fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    use std::os::fd::AsRawFd;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn command: {e}"))?;
    let pid = child.id() as libc::pid_t;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    if let Some(ref p) = out_pipe {
        set_fd_nonblocking(p.as_raw_fd());
    }
    if let Some(ref p) = err_pipe {
        set_fd_nonblocking(p.as_raw_fd());
    }

    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let deadline = Instant::now() + timeout;

    let poll_pipes_once = |out_pipe: &mut Option<std::process::ChildStdout>,
                           err_pipe: &mut Option<std::process::ChildStderr>,
                           stdout: &mut Vec<u8>,
                           stderr: &mut Vec<u8>,
                           wait_ms: i32| {
        let mut fds = [
            libc::pollfd {
                fd: out_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: err_pipe.as_ref().map_or(-1, AsRawFd::as_raw_fd),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        if fds[0].fd < 0 && fds[1].fd < 0 {
            if wait_ms > 0 {
                thread::sleep(Duration::from_millis(wait_ms as u64));
            }
            return;
        }
        // SAFETY: `fds` is a valid 2-element `pollfd` array.
        let rc = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, wait_ms) };
        if rc <= 0 {
            return;
        }
        if fds[0].fd >= 0 && fds[0].revents != 0 {
            let eof = drain_nonblocking_fd(fds[0].fd, stdout, MAX_CMD_OUTPUT_BYTES);
            if eof || (fds[0].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                out_pipe.take();
            }
        }
        if fds[1].fd >= 0 && fds[1].revents != 0 {
            let eof = drain_nonblocking_fd(fds[1].fd, stderr, MAX_CMD_OUTPUT_BYTES);
            if eof || (fds[1].revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
                err_pipe.take();
            }
        }
    };

    loop {
        match child_exited_unreaped(pid) {
            Ok(true) => break,
            Ok(false) => {
                let now = Instant::now();
                if now >= deadline {
                    drop(out_pipe);
                    drop(err_pipe);
                    kill_unreaped_process_group(&mut child);
                    return Err("Operation timed out".to_owned());
                }
                let rem_ms = deadline
                    .saturating_duration_since(now)
                    .as_millis()
                    .min(20) as i32;
                poll_pipes_once(&mut out_pipe, &mut err_pipe, &mut stdout, &mut stderr, rem_ms);
            }
            Err(e) => {
                drop(out_pipe);
                drop(err_pipe);
                kill_unreaped_process_group(&mut child);
                return Err(format!("Failed waiting on command: {e}"));
            }
        }
    }

    // Reap only after exiting the unreaped wait loop so PID/PGID cannot be recycled early.
    let status = child
        .wait()
        .map_err(|e| format!("Failed reaping command: {e}"))?;

    // Bounded pipe drain: if a detached grandchild inherited stdout/stderr without closing
    // them, drain what is readable up to PIPE_DRAIN_TIMEOUT and close the fds cleanly.
    let drain_deadline = Instant::now() + PIPE_DRAIN_TIMEOUT;
    while out_pipe.is_some() || err_pipe.is_some() {
        if let Some(ref p) = out_pipe
            && drain_nonblocking_fd(p.as_raw_fd(), &mut stdout, MAX_CMD_OUTPUT_BYTES)
        {
            out_pipe.take();
        }
        if let Some(ref p) = err_pipe
            && drain_nonblocking_fd(p.as_raw_fd(), &mut stderr, MAX_CMD_OUTPUT_BYTES)
        {
            err_pipe.take();
        }
        if out_pipe.is_none() && err_pipe.is_none() {
            break;
        }
        let now = Instant::now();
        if now >= drain_deadline {
            break;
        }
        let rem_ms = drain_deadline
            .saturating_duration_since(now)
            .as_millis()
            .min(25) as i32;
        poll_pipes_once(&mut out_pipe, &mut err_pipe, &mut stdout, &mut stderr, rem_ms);
    }

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn uri_scheme_and_authority(uri: &str) -> Option<(String, String)> {
    let (scheme, rest) = uri.trim().split_once("://")?;
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("").trim();
    if scheme.is_empty() || auth.is_empty() {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), auth.to_owned()))
}

fn split_authority_host_port(authority: &str) -> (String, Option<String>) {
    // Bracketed host identifiers like `[usb:001,016]` contain `:` inside brackets, not a port.
    if authority.starts_with('[') {
        if let Some(end_bracket) = authority.find(']') {
            let host = &authority[..=end_bracket];
            let tail = &authority[end_bracket + 1..];
            if let Some(port) = tail.strip_prefix(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
            {
                return (host.to_owned(), Some(port.to_owned()));
            }
            return (authority.to_owned(), None);
        }
        return (authority.to_owned(), None);
    }

    if let Some((host, port)) = authority.rsplit_once(':')
        && !host.is_empty()
        && !port.is_empty()
        && port.bytes().all(|b| b.is_ascii_digit())
    {
        return (host.to_owned(), Some(port.to_owned()));
    }
    (authority.to_owned(), None)
}

fn percent_encode_uri_host(raw: &str) -> String {
    // Preserve bracketed GVFS USB/IPv6 host literals like `[usb:001,016]` verbatim so
    // fallback MTP/GPhoto2 URIs remain valid for `gio mount`.
    if raw.starts_with('[') && raw.ends_with(']') && raw.len() > 2 {
        let inner = &raw[1..raw.len() - 1];
        if inner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b',' | b'.' | b'-' | b'_'))
        {
            return raw.to_owned();
        }
    }
    let mut out = String::with_capacity(raw.len());
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parses GVFS FUSE mount directory parameters (`k=v,k2=v2`) without splitting on commas
/// inside bracketed values (such as `host=[usb:001,016]`) or unescaped value commas.
fn parse_gvfs_mount_params(params: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut cur = String::new();
    let mut bracket_depth: usize = 0;

    let push_segment = |seg: &str, out: &mut Vec<(String, String)>| {
        if seg.is_empty() {
            return;
        }
        if let Some((k, v)) = seg.split_once('=') {
            out.push((k.to_owned(), v.to_owned()));
        } else if let Some((_, last_val)) = out.last_mut() {
            // Continuation of previous value containing an unescaped comma.
            last_val.push(',');
            last_val.push_str(seg);
        }
    };

    for ch in params.chars() {
        match ch {
            '[' => {
                bracket_depth += 1;
                cur.push(ch);
            }
            ']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                cur.push(ch);
            }
            ',' if bracket_depth == 0 => {
                push_segment(&cur, &mut out);
                cur.clear();
            }
            _ => cur.push(ch),
        }
    }
    push_segment(&cur, &mut out);
    out
}

/// Extracts normalized `(bus, dev)` 3-digit USB identifiers from paths or messages like
/// `/dev/bus/usb/001/016`, `[usb:001,016]`, `%5Busb%3A001%2C016%5D`, or `'001,016'`.
pub fn parse_usb_bus_dev_from_str(input: &str) -> Option<(String, String)> {
    let decoded = crate::trash_ops::percent_decode(input);

    // 1. `/dev/bus/usb/BBB/DDD` (with optional trailing ` (deleted)` or whitespace/quotes)
    if let Some(idx) = decoded.find("/dev/bus/usb/") {
        let rest = &decoded[idx + "/dev/bus/usb/".len()..];
        let mut parts = rest.split('/');
        if let (Some(bus_raw), Some(dev_tail)) = (parts.next(), parts.next()) {
            let bus: String = bus_raw.chars().take_while(|c| c.is_ascii_digit()).collect();
            let dev: String = dev_tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let (Ok(b), Ok(d)) = (bus.parse::<u32>(), dev.parse::<u32>()) {
                return Some((format!("{b:03}"), format!("{d:03}")));
            }
        }
    }

    // 2. `[usb:BBB,DDD]`
    let lower = decoded.to_ascii_lowercase();
    if let Some(idx) = lower.find("usb:") {
        let rest = &decoded[idx + 4..];
        if let Some((bus_raw, dev_tail)) = rest.split_once(',') {
            let bus: String = bus_raw.chars().take_while(|c| c.is_ascii_digit()).collect();
            let dev: String = dev_tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if let (Ok(b), Ok(d)) = (bus.parse::<u32>(), dev.parse::<u32>()) {
                return Some((format!("{b:03}"), format!("{d:03}")));
            }
        }
    }

    // 3. Zero-padded 3-digit `BBB,DDD` token (e.g. `Unable to open MTP device '001,016'`)
    //    bounded by non-word delimiters, avoiding false positives on numbers like "1,024" or "Device_1,2".
    let is_left_delim = |b: u8| {
        b.is_ascii_whitespace() || matches!(b, b'\'' | b'"' | b'(' | b'[' | b':' | b'=')
    };
    let is_right_delim = |b: u8| {
        b.is_ascii_whitespace() || matches!(b, b'\'' | b'"' | b')' | b']' | b'.' | b':' | b';' | b'!')
    };
    let has_usb_context = lower.contains("mtp")
        || lower.contains("usb")
        || lower.contains("libmtp")
        || lower.contains("gphoto");
    let bytes = decoded.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b',' {
            let mut left = i;
            while left > 0 && bytes[left - 1].is_ascii_digit() {
                left -= 1;
            }
            let mut right = i + 1;
            while right < bytes.len() && bytes[right].is_ascii_digit() {
                right += 1;
            }
            let left_ok = left == 0 || is_left_delim(bytes[left - 1]);
            let right_ok = right == bytes.len() || is_right_delim(bytes[right]);
            if !left_ok || !right_ok {
                continue;
            }
            let bus_str = &decoded[left..i];
            let dev_str = &decoded[i + 1..right];
            let zero_padded_pair = bus_str.len() == 3
                && dev_str.len() == 3
                && (bus_str.starts_with('0') || has_usb_context);
            if zero_padded_pair
                && let (Ok(b), Ok(d)) = (bus_str.parse::<u32>(), dev_str.parse::<u32>())
                && b > 0
                && d > 0
            {
                return Some((format!("{b:03}"), format!("{d:03}")));
            }
        }
    }

    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsbDeviceHolder {
    pub pid: u32,
    pub comm: String,
    pub cmdline: String,
    pub device_path: String,
}

impl UsbDeviceHolder {
    /// Returns true for GVFS mount helpers that may briefly hold the USB fd while
    /// tearing down after a failed `gio mount` attempt (never a user app to close).
    pub fn is_transient_gvfs_daemon(&self) -> bool {
        let comm_lower = self.comm.to_ascii_lowercase();
        let cmd_lower = self.cmdline.to_ascii_lowercase();
        comm_lower.starts_with("gvfsd-mtp")
            || comm_lower.starts_with("gvfsd-gphoto2")
            || comm_lower.starts_with("gvfsd-afc")
            || comm_lower.starts_with("gvfs-mtp-volume")
            || comm_lower.starts_with("gvfs-gphoto2-vo")
            || comm_lower.starts_with("gvfs-afc-volume")
            || cmd_lower.contains("/gvfsd-mtp")
            || cmd_lower.contains("/gvfsd-gphoto2")
            || cmd_lower.contains("/gvfsd-afc")
    }

    /// Returns true for KDE's `kiod6` / `kiod5` daemon hosting `org.kde.kmtpd5`.
    pub fn is_kde_kiod(&self) -> bool {
        let comm_lower = self.comm.to_ascii_lowercase();
        let cmd_lower = self.cmdline.to_ascii_lowercase();
        comm_lower.starts_with("kiod") || cmd_lower.contains("/kiod")
    }

    /// Returns true for Wine's `winedevice.exe` (`winebus.sys`), which passively keeps
    /// `/dev/bus/usb/*` fds open for HID/gamepad enumeration without claiming MTP interface 0.
    pub fn is_passive_usb_scanner(&self) -> bool {
        let comm_lower = self.comm.to_ascii_lowercase();
        let cmd_lower = self.cmdline.to_ascii_lowercase();
        comm_lower == "winedevice.exe" || cmd_lower.contains("winedevice.exe")
    }

    pub fn display_label(&self) -> String {
        let comm_lower = self.comm.to_ascii_lowercase();
        let cmd_lower = self.cmdline.to_ascii_lowercase();
        if comm_lower.starts_with("kiod")
            || comm_lower == "kioworker"
            || cmd_lower.contains("kmtpd")
            || cmd_lower.contains("kio/mtp.so")
        {
            format!("KDE MTP / Dolphin ({}, PID {})", self.comm, self.pid)
        } else if comm_lower == "winedevice.exe" || cmd_lower.contains("winedevice.exe") {
            format!("Wine ({}, PID {})", self.comm, self.pid)
        } else if comm_lower == "adb" {
            format!("ADB (PID {})", self.pid)
        } else if comm_lower == "simple-mtpfs" || comm_lower == "jmtpfs" {
            format!("MTP FUSE mount ({}, PID {})", self.comm, self.pid)
        } else {
            format!("{} (PID {})", self.comm, self.pid)
        }
    }
}

/// Returns true if an active KDE KIO MTP worker (`kioworker ... mtp.so`) is currently running
/// (indicating Dolphin or a KDE app is actively browsing/transferring files on the phone).
fn has_active_kde_mtp_worker_in(proc_root: &Path) -> bool {
    let Ok(proc_entries) = std::fs::read_dir(proc_root) else {
        return false;
    };
    for entry in proc_entries.flatten() {
        let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name_str.parse::<u32>().is_err() {
            continue;
        }
        let pid_dir = entry.path();
        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default();
        if comm != "kioworker" && comm != "kioslave5" {
            continue;
        }
        let cmdline = std::fs::read(pid_dir.join("cmdline"))
            .ok()
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .replace('\0', " ")
                    .to_ascii_lowercase()
            })
            .unwrap_or_default();
        if cmdline.contains("mtp") {
            return true;
        }
    }
    false
}

/// Gracefully asks KDE's D-Bus-activated `org.kde.kmtpd5` daemon (`kiod6`) to quit so it
/// releases its idle exclusive `libusb_claim_interface(0)` lock on MTP devices.
/// D-Bus automatically reactivates `kiod6` on demand if Dolphin ever needs it again.
fn release_idle_kde_kmtp(busctl_bin: &OsStr) -> bool {
    let mut cmd = Command::new(busctl_bin);
    cmd.env("LC_ALL", "C").args([
        "--user",
        "call",
        "org.kde.kmtpd5",
        "/MainApplication",
        "org.qtproject.Qt.QCoreApplication",
        "quit",
    ]);
    matches!(
        run_command_with_timeout(cmd, Duration::from_secs(2)),
        Ok(out) if out.status.success()
    )
}

/// Scans `<proc_root>/<pid>/fd` for processes holding an open file descriptor to `usb_device`
/// (e.g. `/dev/bus/usb/001/016` or matching `001,016`).
pub fn find_usb_device_holders_in(
    proc_root: &Path,
    usb_device: &str,
    include_self: bool,
) -> Vec<UsbDeviceHolder> {
    let target_bus_dev = parse_usb_bus_dev_from_str(usb_device);
    let target_path = usb_device.trim();
    if target_bus_dev.is_none() && target_path.is_empty() {
        return Vec::new();
    }

    let my_pid = std::process::id();
    let Ok(proc_entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };

    let mut seen_pids = HashSet::new();
    let mut active_holders = Vec::new();
    let mut passive_holders = Vec::new();

    for entry in proc_entries.flatten() {
        if active_holders.len() >= MAX_MOUNT_BLOCKERS {
            break;
        }
        let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if !include_self && pid == my_pid {
            continue;
        }

        let pid_dir = entry.path();
        let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) else {
            continue;
        };

        let mut matched_target: Option<String> = None;
        for fd_entry in fds.flatten() {
            let Ok(link_target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            let raw = link_target.to_string_lossy();
            let clean = raw.strip_suffix(" (deleted)").unwrap_or(&raw);
            let exact_match = !target_path.is_empty() && clean == target_path;
            let bus_dev_match = target_bus_dev.is_some()
                && clean.starts_with("/dev/bus/usb/")
                && parse_usb_bus_dev_from_str(clean) == target_bus_dev;
            if exact_match || bus_dev_match {
                matched_target = Some(clean.to_owned());
                break;
            }
        }

        let Some(device_path) = matched_target else {
            continue;
        };
        if !seen_pids.insert(pid) {
            continue;
        }

        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("pid-{pid}"));
        let cmdline = std::fs::read(pid_dir.join("cmdline"))
            .ok()
            .map(|bytes| {
                String::from_utf8_lossy(&bytes)
                    .replace('\0', " ")
                    .trim()
                    .to_owned()
            })
            .unwrap_or_default();

        let holder = UsbDeviceHolder {
            pid,
            comm,
            cmdline,
            device_path,
        };
        if holder.is_transient_gvfs_daemon() {
            continue;
        }
        // Keep passive USB scanners (e.g. Wine `winedevice.exe`) in a secondary bucket
        // so they can never crowd out real active holders before `MAX_MOUNT_BLOCKERS`.
        if holder.is_passive_usb_scanner() {
            if passive_holders.len() < MAX_MOUNT_BLOCKERS {
                passive_holders.push(holder);
            }
        } else {
            active_holders.push(holder);
        }
    }

    active_holders.sort_by_key(|h| h.pid);
    passive_holders.sort_by_key(|h| h.pid);
    let mut holders = active_holders;
    for p in passive_holders {
        if holders.len() >= MAX_MOUNT_BLOCKERS {
            break;
        }
        holders.push(p);
    }
    holders
}

fn canonical_portable_uri_key(uri: &str) -> Option<(String, String, Option<String>)> {
    let (scheme, authority) = uri_scheme_and_authority(uri)?;
    let (host, port) = split_authority_host_port(&authority);
    let dec_host = crate::trash_ops::percent_decode(&host).to_ascii_lowercase();
    Some((scheme, dec_host, port))
}

/// Resolves a GVFS portable URI (e.g. `mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/`)
/// to its mounted FUSE path inside `$XDG_RUNTIME_DIR/gvfs` (e.g. `mtp:host=...`).
///
/// Prefers unambiguous `unix-device` (`/dev/bus/usb/BBB/DDD` <-> `[usb:BBB,DDD]`) matching
/// BEFORE bare host-name matching so two identical-URI phones never resolve to the same FUSE path,
/// and never blindly hijacks an unrelated mounted device of the same scheme.
fn resolve_gvfs_mount_path_for(
    uri: &str,
    mount_hint_uri: Option<&str>,
    unix_device: Option<&str>,
    gvfs_dir: Option<&Path>,
) -> Option<PathBuf> {
    resolve_gvfs_mount_path_inner(uri, mount_hint_uri, unix_device, gvfs_dir, true)
}

fn resolve_gvfs_mount_path_inner(
    uri: &str,
    mount_hint_uri: Option<&str>,
    unix_device: Option<&str>,
    gvfs_dir: Option<&Path>,
    allow_bare_host_match: bool,
) -> Option<PathBuf> {
    let dir = gvfs_dir?;
    let (scheme, authority) = uri_scheme_and_authority(uri)?;
    let (auth_host, auth_port) = split_authority_host_port(&authority);
    let auth_lower = auth_host.to_ascii_lowercase();
    let auth_decoded = crate::trash_ops::percent_decode(&auth_host).to_ascii_lowercase();

    let hint_host_port = mount_hint_uri.and_then(|h| {
        let (h_scheme, h_auth) = uri_scheme_and_authority(h)?;
        if h_scheme != scheme {
            return None;
        }
        let (hh, hp) = split_authority_host_port(&h_auth);
        Some((
            hh.to_ascii_lowercase(),
            crate::trash_ops::percent_decode(&hh).to_ascii_lowercase(),
            hp,
        ))
    });

    let target_usb_bus_dev = unix_device
        .and_then(parse_usb_bus_dev_from_str)
        .or_else(|| parse_usb_bus_dev_from_str(&auth_host))
        .or_else(|| mount_hint_uri.and_then(parse_usb_bus_dev_from_str));

    let prefix = format!("{scheme}:");
    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };

    let mut hint_match: Option<PathBuf> = None;
    let mut bare_host_match: Option<PathBuf> = None;

    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.to_ascii_lowercase().starts_with(&prefix) {
            continue;
        }

        let params = parse_gvfs_mount_params(&name[prefix.len()..]);
        let mut host_val: Option<String> = None;
        let mut port_val: Option<String> = None;
        for (k, v) in params {
            if k.eq_ignore_ascii_case("host") {
                host_val = Some(v);
            } else if k.eq_ignore_ascii_case("port") && !v.is_empty() {
                port_val = Some(v);
            }
        }

        let Some(raw_host) = host_val else {
            continue;
        };
        let path = entry.path();

        // 1. Highest priority: unambiguous USB bus/dev match (`/dev/bus/usb/BBB/DDD` <-> `[usb:BBB,DDD]`),
        //    still enforcing port parity (critical for AFC main vs `:3` volumes).
        if port_val == auth_port
            && let Some(ref want_usb) = target_usb_bus_dev
            && parse_usb_bus_dev_from_str(&raw_host).as_ref() == Some(want_usb)
        {
            return Some(path);
        }

        if !allow_bare_host_match {
            continue;
        }

        let raw_lower = raw_host.to_ascii_lowercase();
        let dec_lower = crate::trash_ops::percent_decode(&raw_host).to_ascii_lowercase();

        // 2. Host + port match against nested Mount `default_location=` URI hint.
        if hint_match.is_none()
            && let Some((ref h_raw, ref h_dec, ref h_port)) = hint_host_port
            && &port_val == h_port
            && (raw_lower == *h_raw
                || dec_lower == *h_dec
                || raw_lower == *h_dec
                || dec_lower == *h_raw)
        {
            hint_match = Some(path.clone());
        }

        // 3. Bare host + port match against primary activation_root URI.
        if bare_host_match.is_none()
            && port_val == auth_port
            && (raw_lower == auth_lower
                || dec_lower == auth_decoded
                || raw_lower == auth_decoded
                || dec_lower == auth_lower)
        {
            bare_host_match = Some(path);
        }
    }

    hint_match.or(bare_host_match)
}

/// Parses `gio mount -li` output to discover connected MTP / PTP / AFC portable devices
/// (both unmounted and mounted), including volumes nested under `Drive(...)`.
pub fn parse_gio_portable_volumes(output: &str, gvfs_dir: Option<&Path>) -> Vec<DriveEntry> {
    #[derive(Default)]
    struct RawVol {
        vol_indent: usize,
        name: String,
        kind_type: String,
        unix_device: String,
        uri: String,
        mount_uri: String,
        has_nested_mount: bool,
    }

    fn parse_mount_header(rest: &str) -> (String, Option<String>) {
        if let Some((lhs, rhs)) = rest.split_once(" -> ") {
            let candidate = rhs.trim();
            let uri = is_gvfs_portable_uri(candidate).then(|| candidate.to_owned());
            (lhs.trim().to_owned(), uri)
        } else {
            (rest.trim().to_owned(), None)
        }
    }

    fn flush_vol(v: RawVol, gvfs_dir: Option<&Path>, out: &mut Vec<DriveEntry>) {
        // Keep `activation_root` authoritative whenever present so nested `default_location`
        // (e.g. subfolder or `[usb:bus,dev]`) never clobbers the volume URI.
        let (effective_uri, mount_hint_uri) = if !v.uri.is_empty() && is_gvfs_portable_uri(&v.uri) {
            let hint = (!v.mount_uri.is_empty() && is_gvfs_portable_uri(&v.mount_uri))
                .then_some(v.mount_uri);
            (v.uri, hint)
        } else if !v.mount_uri.is_empty() && is_gvfs_portable_uri(&v.mount_uri) {
            (v.mount_uri, None)
        } else {
            return;
        };

        let Some((proto, model_hint)) = portable_protocol_for_uri(&effective_uri) else {
            return;
        };
        let label = if v.name.trim().is_empty() {
            format!("{proto} Device")
        } else {
            v.name.trim().to_owned()
        };
        let unix_dev_opt = (!v.unix_device.is_empty()).then_some(v.unix_device.as_str());
        let mount_point = resolve_gvfs_mount_path_for(
            &effective_uri,
            mount_hint_uri.as_deref(),
            unix_dev_opt,
            gvfs_dir,
        );
        let disk_space = mount_point
            .as_deref()
            .and_then(fs_ops::disk_space_for_path)
            .filter(|ds| ds.total_bytes > 0);
        let size = disk_space.map(|d| d.total_bytes).unwrap_or(0);
        let device = if !v.unix_device.is_empty() {
            v.unix_device
        } else {
            effective_uri.clone()
        };
        let mount_options = if mount_point.is_some() {
            format!("gvfs,{proto}")
        } else if v.has_nested_mount {
            format!("gvfs,{proto},no-fuse")
        } else {
            String::new()
        };

        // Avoid duplicates when both a Volume(...) and a standalone Mount(...) appear for the same device,
        // but NEVER merge two volumes that have distinct `/dev/bus/usb/...` device paths (e.g. two identical-URI phones).
        let new_key = canonical_portable_uri_key(&effective_uri);
        if let Some(existing) = out.iter_mut().find(|e| {
            let distinct_usb_devices = e.device.starts_with("/dev/bus/usb/")
                && device.starts_with("/dev/bus/usb/")
                && e.device != device;
            if distinct_usb_devices {
                return false;
            }
            let same_uri = e.gvfs_uri.as_deref() == Some(effective_uri.as_str())
                || (new_key.is_some()
                    && e.gvfs_uri
                        .as_deref()
                        .and_then(canonical_portable_uri_key)
                        == new_key);
            let same_mp = mount_point.is_some() && e.mount_point == mount_point;
            same_uri || same_mp
        }) {
            if existing.mount_point.is_none() && mount_point.is_some() {
                existing.mount_point = mount_point;
                existing.disk_space = disk_space;
                existing.size = size;
                existing.mount_options = format!("gvfs,{proto}");
            } else if existing.mount_options.is_empty() && !mount_options.is_empty() {
                existing.mount_options = mount_options;
            }
            if is_gvfs_portable_uri(&existing.device) && !is_gvfs_portable_uri(&device) {
                existing.device = device;
            }
            return;
        }

        out.push(DriveEntry {
            object_path: Some(effective_uri.clone()),
            drive_object_path: None,
            gvfs_uri: Some(effective_uri),
            label,
            device,
            fs_type: proto.to_owned(),
            mount_options,
            model: Some(model_hint.to_owned()),
            uuid: None,
            size,
            mount_point,
            disk_space,
            inodes_total: None,
            inodes_free: None,
            removable: true,
            is_portable_device: true,
            can_power_off: false,
            read_only: false,
            is_root: false,
        });
    }

    let mut out = Vec::new();
    let mut current: Option<RawVol> = None;
    let mut drive_unix_device: Option<String> = None;

    for raw_line in output.lines() {
        let indent = raw_line.len() - raw_line.trim_start().len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Top-level Drive(N): / Volume(N): / Mount(N):
        if indent == 0 {
            if let Some(v) = current.take() {
                flush_vol(v, gvfs_dir, &mut out);
            }
            drive_unix_device = None;
            if let Some((_, rest)) = trimmed.split_once("):") {
                if trimmed.starts_with("Volume(") {
                    current = Some(RawVol {
                        vol_indent: 0,
                        name: rest.trim().to_owned(),
                        ..Default::default()
                    });
                } else if trimmed.starts_with("Mount(") {
                    let (name, arrow_uri) = parse_mount_header(rest);
                    current = Some(RawVol {
                        vol_indent: 0,
                        name,
                        mount_uri: arrow_uri.unwrap_or_default(),
                        has_nested_mount: true,
                        ..Default::default()
                    });
                }
            }
            continue;
        }

        // Nested Volume(M): under Drive(N): (standard for AFC / iOS, GPhoto2 cameras, etc.)
        if trimmed.starts_with("Volume(")
            && let Some((_, rest)) = trimmed.split_once("):")
        {
            if let Some(v) = current.take() {
                flush_vol(v, gvfs_dir, &mut out);
            }
            current = Some(RawVol {
                vol_indent: indent,
                name: rest.trim().to_owned(),
                unix_device: drive_unix_device.clone().unwrap_or_default(),
                ..Default::default()
            });
            continue;
        }

        // If a nested Volume exited back out to parent Drive properties, flush it first.
        if let Some(ref vol) = current
            && indent <= vol.vol_indent
            && let Some(v) = current.take()
        {
            flush_vol(v, gvfs_dir, &mut out);
        }

        let Some(ref mut vol) = current else {
            // Capture parent Drive's `unix-device:` so nested volumes inherit it if omitted.
            if let Some(rest) = trimmed.strip_prefix("unix-device:") {
                let cleaned = rest.trim().trim_matches('\'').trim_matches('"');
                if !cleaned.is_empty() {
                    drive_unix_device = Some(cleaned.to_owned());
                }
            }
            continue;
        };

        if trimmed.starts_with("Mount(")
            && let Some((_, rest)) = trimmed.split_once("):")
        {
            vol.has_nested_mount = true;
            let (_, arrow_uri) = parse_mount_header(rest);
            if vol.mount_uri.is_empty()
                && let Some(u) = arrow_uri
            {
                vol.mount_uri = u;
            }
        } else if let Some(rest) = trimmed.strip_prefix("Type:") {
            if vol.kind_type.is_empty() {
                vol.kind_type = rest.trim().to_owned();
            }
        } else if let Some(rest) = trimmed.strip_prefix("unix-device:") {
            let cleaned = rest.trim().trim_matches('\'').trim_matches('"');
            if !cleaned.is_empty() {
                vol.unix_device = cleaned.to_owned();
            }
        } else if let Some(rest) = trimmed.strip_prefix("activation_root=") {
            let cleaned = rest.trim();
            if !cleaned.is_empty() {
                vol.uri = cleaned.to_owned();
            }
        } else if let Some(rest) = trimmed.strip_prefix("default_location=") {
            let cleaned = rest.trim();
            if !cleaned.is_empty() {
                vol.mount_uri = cleaned.to_owned();
            }
        }
    }

    if let Some(v) = current.take() {
        flush_vol(v, gvfs_dir, &mut out);
    }

    // Disambiguate colliding identical-URI volumes (e.g. two Samsung phones both reporting
    // `mtp://SAMSUNG_SAMSUNG_Android/` on distinct `/dev/bus/usb/BBB/DDD` nodes):
    // 1. Ensure each gets a distinct `object_path` (using canonical `[usb:BBB,DDD]` URI when available).
    // 2. Prevent two distinct USB devices from colliding on the same bare-host FUSE path.
    let mut uri_key_counts: HashMap<(String, String, Option<String>), usize> = HashMap::new();
    for entry in &out {
        if let Some(key) = entry.gvfs_uri.as_deref().and_then(canonical_portable_uri_key) {
            *uri_key_counts.entry(key).or_insert(0) += 1;
        }
    }
    let mut claimed_mount_points: HashSet<PathBuf> = HashSet::new();
    for entry in &mut out {
        let Some(uri_str) = entry.gvfs_uri.clone() else {
            continue;
        };
        let Some(key) = canonical_portable_uri_key(&uri_str) else {
            continue;
        };
        if uri_key_counts.get(&key).copied().unwrap_or(0) < 2 {
            if let Some(ref mp) = entry.mount_point {
                claimed_mount_points.insert(mp.clone());
            }
            continue;
        }

        let usb_opt = entry
            .device
            .starts_with("/dev/bus/usb/")
            .then_some(entry.device.as_str());
        if let Some((bus, dev)) = usb_opt.and_then(parse_usb_bus_dev_from_str) {
            let scheme = key.0.as_str();
            let distinct_obj = if scheme == "mtp" || scheme == "gphoto2" {
                format!("{scheme}://[usb:{bus},{dev}]/")
            } else {
                format!("{uri_str}#usb={bus},{dev}")
            };
            entry.object_path = Some(distinct_obj);
        }

        // Re-resolve strictly via USB bus/dev first so colliding devices never share a bare host mount.
        let strict_mp = resolve_gvfs_mount_path_inner(&uri_str, None, usb_opt, gvfs_dir, false);
        let chosen_mp = if let Some(mp) = strict_mp {
            Some(mp)
        } else {
            // Only keep a bare-host mount if not already claimed by a sibling device AND
            // this entry actually had a mount path (avoid assigning to an unmounted sibling).
            entry
                .mount_point
                .clone()
                .filter(|mp| !claimed_mount_points.contains(mp))
        };

        entry.mount_point = chosen_mp.clone();
        if let Some(ref mp) = chosen_mp {
            claimed_mount_points.insert(mp.clone());
            entry.disk_space = fs_ops::disk_space_for_path(mp).filter(|ds| ds.total_bytes > 0);
            entry.size = entry.disk_space.map(|d| d.total_bytes).unwrap_or(0);
            entry.mount_options = format!("gvfs,{}", entry.fs_type);
        } else {
            entry.disk_space = None;
            entry.size = 0;
            if entry.mount_options == format!("gvfs,{}", entry.fs_type) {
                entry.mount_options.clear();
            }
        }
    }

    // Fallback: also surface any already-mounted portable GVFS directory not reported by gio output.
    if let Some(dir) = gvfs_dir
        && let Ok(rd) = std::fs::read_dir(dir)
    {
        for entry in rd.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if !ft.is_dir() {
                continue;
            }
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let lower = name.to_ascii_lowercase();
            let proto_scheme = if lower.starts_with("mtp:") {
                Some(("mtp", "MTP", "USB Media Device (MTP)"))
            } else if lower.starts_with("gphoto2:") {
                Some(("gphoto2", "PTP", "USB Camera / Media Device (PTP)"))
            } else if lower.starts_with("afc:") {
                Some(("afc", "AFC", "Apple Mobile Device (AFC)"))
            } else {
                None
            };
            let Some((scheme, proto, model_hint)) = proto_scheme else {
                continue;
            };
            let path = entry.path();
            if out.iter().any(|d| d.mount_point.as_deref() == Some(path.as_path())) {
                continue;
            }
            let mut host = String::new();
            let mut port = String::new();
            if let Some((_, params)) = name.split_once(':') {
                for (k, v) in parse_gvfs_mount_params(params) {
                    if k.eq_ignore_ascii_case("host") {
                        host = crate::trash_ops::percent_decode(&v);
                    } else if k.eq_ignore_ascii_case("port") && !v.is_empty() {
                        port = v;
                    }
                }
            }
            let port_suffix = if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) {
                format!(":{port}")
            } else {
                String::new()
            };
            let uri = if host.is_empty() {
                format!("{scheme}://{}/", percent_encode_uri_host(&name))
            } else {
                format!("{scheme}://{}{port_suffix}/", percent_encode_uri_host(&host))
            };
            let label = if host.is_empty() {
                format!("{proto} Device")
            } else {
                host.replace('_', " ")
            };
            let disk_space = fs_ops::disk_space_for_path(&path).filter(|ds| ds.total_bytes > 0);
            let size = disk_space.map(|d| d.total_bytes).unwrap_or(0);
            out.push(DriveEntry {
                object_path: Some(uri.clone()),
                drive_object_path: None,
                gvfs_uri: Some(uri),
                label,
                device: path.display().to_string(),
                fs_type: proto.to_owned(),
                mount_options: format!("gvfs,{proto}"),
                model: Some(model_hint.to_owned()),
                uuid: None,
                size,
                mount_point: Some(path),
                disk_space,
                inodes_total: None,
                inodes_free: None,
                removable: true,
                is_portable_device: true,
                can_power_off: false,
                read_only: false,
                is_root: false,
            });
        }
    }

    out
}

fn scan_gvfs_portable_devices_with(gio_bin: &OsStr, gvfs_dir: Option<&Path>) -> Vec<DriveEntry> {
    let mut cmd = Command::new(gio_bin);
    cmd.env("LC_ALL", "C").args(["mount", "-li"]);
    let stdout = match run_command_with_timeout(cmd, Duration::from_secs(3)) {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    };
    parse_gio_portable_volumes(&stdout, gvfs_dir)
}

fn scan_gvfs_portable_devices() -> Vec<DriveEntry> {
    let gvfs_dir = gvfs_runtime_dir();
    scan_gvfs_portable_devices_with(OsStr::new("gio"), gvfs_dir.as_deref())
}

pub fn translate_portable_mount_error_with_context(
    label: &str,
    uri: &str,
    raw: &str,
    holders: &[UsbDeviceHolder],
    env_warning: Option<&str>,
    missing_backend: Option<&str>,
) -> String {
    if let Some(warning) = env_warning {
        return format!("Could not mount {label}: {warning}");
    }

    let lower = raw.to_ascii_lowercase();
    if let Some(pkg) = missing_backend {
        return format!(
            "Could not mount {label}: GVFS backend '{pkg}' is not installed (install {pkg} and restart your session)."
        );
    }
    if lower.contains("location is not mountable")
        || lower.contains("volume doesn't implement mount")
        || lower.contains("operation not supported")
        || lower.contains("no such backend")
    {
        let pkg = if uri.to_ascii_lowercase().starts_with("afc://") {
            "gvfs-afc"
        } else if uri.to_ascii_lowercase().starts_with("gphoto2://") {
            "gvfs-gphoto2"
        } else {
            "gvfs-mtp"
        };
        return format!(
            "Could not mount {label}: GVFS backend is unavailable (ensure '{pkg}' is installed and GVFS is running)."
        );
    }

    let non_gvfs: Vec<&UsbDeviceHolder> = holders
        .iter()
        .filter(|h| !h.is_transient_gvfs_daemon())
        .collect();
    let active_holders: Vec<&UsbDeviceHolder> = non_gvfs
        .iter()
        .copied()
        .filter(|h| !h.is_passive_usb_scanner())
        .collect();
    if !active_holders.is_empty() {
        let holder_list = active_holders
            .iter()
            .map(|h| h.display_label())
            .collect::<Vec<_>>()
            .join(", ");
        return format!(
            "{label} is busy — USB device is currently held by {holder_list}. Close those apps and try again."
        );
    }

    if lower.contains("busy") || lower.contains("claim") || lower.contains("in use") {
        return format!(
            "{label} is busy — close other apps accessing the device (e.g. Dolphin / KDE MTP, Wine, or adb) and try again."
        );
    }

    if lower.contains("timed out") {
        return format!(
            "Timed out mounting {label} — check the USB cable, unlock the device, and close competing apps accessing it."
        );
    }

    if lower.contains("unable to open mtp")
        || lower.contains("unable to connect to mtp")
        || lower.contains("no mtp devices found")
        || lower.contains("no storage")
        || lower.contains("not authorized")
        || lower.contains("permission")
        || lower.contains("locked")
        || lower.contains("libmtp")
        || lower.contains("cannot open")
        || lower.contains("error initializing camera")
        || lower.contains("device not found")
    {
        let uri_lower = uri.to_ascii_lowercase();
        if uri_lower.starts_with("afc://") {
            return format!(
                "Could not open {label} — unlock your Apple device and tap 'Trust This Computer'."
            );
        }
        if uri_lower.starts_with("gphoto2://") {
            return format!(
                "Could not open {label} — unlock the device and choose 'PTP / Camera' mode on the USB prompt."
            );
        }
        return format!(
            "Could not open {label} — unlock your phone and choose 'File Transfer (MTP)' on the USB prompt."
        );
    }

    let detail = raw.trim();
    if detail.is_empty() {
        format!(
            "Could not mount {label} — unlock your phone and select 'File Transfer (MTP)' on the USB prompt."
        )
    } else {
        format!(
            "Could not mount {label}: {detail} (ensure device is unlocked in File Transfer / MTP mode)"
        )
    }
}

fn strip_synthetic_usb_fragment(uri: &str) -> &str {
    if let Some((base, frag)) = uri.rsplit_once("#usb=")
        && let Some((bus, dev)) = frag.split_once(',')
        && !bus.is_empty()
        && !dev.is_empty()
        && bus.bytes().all(|b| b.is_ascii_digit())
        && dev.bytes().all(|b| b.is_ascii_digit())
    {
        return base;
    }
    uri
}

fn fallback_label_for_uri(uri: &str) -> String {
    let base = strip_synthetic_usb_fragment(uri);
    uri_scheme_and_authority(base)
        .map(|(_, a)| crate::trash_ops::percent_decode(&a).replace('_', " "))
        .unwrap_or_else(|| base.to_owned())
}

fn mount_gvfs_portable(
    uri: &str,
    cached: Option<&DriveEntry>,
) -> Result<(PathBuf, String), String> {
    let gvfs_dir_candidate = gvfs_runtime_dir_candidate();
    let gvfs_dir = gvfs_dir_candidate.is_dir().then_some(gvfs_dir_candidate.as_path());
    let env_warn = gvfs_environment_warning();
    mount_gvfs_portable_with(
        OsStr::new("gio"),
        Some(OsStr::new("busctl")),
        uri,
        cached,
        gvfs_dir,
        &gvfs_dir_candidate,
        Path::new("/proc"),
        Path::new(GVFS_MOUNTS_DIR),
        env_warn.as_deref(),
        20,
        Duration::from_millis(100),
    )
}

#[allow(clippy::too_many_arguments)]
fn mount_gvfs_portable_with(
    gio_bin: &OsStr,
    busctl_bin: Option<&OsStr>,
    uri: &str,
    cached: Option<&DriveEntry>,
    gvfs_dir: Option<&Path>,
    gvfs_dir_display_path: &Path,
    proc_root: &Path,
    mounts_dir: &Path,
    env_warning: Option<&str>,
    poll_attempts: usize,
    poll_delay: Duration,
) -> Result<(PathBuf, String), String> {
    let discovered = if cached.is_none() {
        scan_gvfs_portable_devices_with(gio_bin, gvfs_dir)
            .into_iter()
            .find(|d| {
                d.object_path.as_deref() == Some(uri) || d.gvfs_uri.as_deref() == Some(uri)
            })
    } else {
        None
    };
    let known = cached.or(discovered.as_ref());
    let label = known
        .map(|d| d.label.clone())
        .unwrap_or_else(|| fallback_label_for_uri(uri));
    let unix_device = known
        .map(|d| d.device.as_str())
        .filter(|d| d.starts_with("/dev/bus/usb/"));

    if let Some(mp) = resolve_gvfs_mount_path_for(uri, None, unix_device, gvfs_dir) {
        return Ok((mp, label));
    }

    if let Some(warning) = env_warning {
        return Err(translate_portable_mount_error_with_context(
            &label,
            uri,
            "",
            &[],
            Some(warning),
            None,
        ));
    }

    let gio_uri = strip_synthetic_usb_fragment(uri);

    if let Some(missing_pkg) = check_gvfs_backend_installed_in(mounts_dir, gio_uri) {
        return Err(translate_portable_mount_error_with_context(
            &label,
            gio_uri,
            "",
            &[],
            None,
            Some(missing_pkg),
        ));
    }

    let run_gio_mount = || {
        let mut cmd = Command::new(gio_bin);
        cmd.env("LC_ALL", "C").args(["mount", "--", gio_uri]);
        run_command_with_timeout(cmd, Duration::from_secs(12))
    };

    let mut output = run_gio_mount().map_err(|e| {
        let holders = unix_device
            .map(|dev| find_usb_device_holders_in(proc_root, dev, false))
            .unwrap_or_default();
        translate_portable_mount_error_with_context(&label, uri, &e, &holders, None, None)
    })?;

    let mut stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    let mut stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut combined = format!("{stderr} {stdout}");
    if !output.status.success() && !combined.to_ascii_lowercase().contains("already mounted") {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        let lookup_usb = unix_device.map(str::to_owned).or_else(|| {
            parse_usb_bus_dev_from_str(detail).map(|(b, d)| format!("/dev/bus/usb/{b}/{d}"))
        });
        let mut holders = lookup_usb
            .as_deref()
            .map(|dev| find_usb_device_holders_in(proc_root, dev, false))
            .unwrap_or_default();

        // If the ONLY active USB claimant is KDE's idle `kiod6` (`org.kde.kmtpd5`) daemon
        // and no `kioworker ... mtp` transfer is active, gracefully ask `org.kde.kmtpd5` to
        // quit (D-Bus auto-reactivates it on demand for Dolphin) and retry `gio mount` once.
        let active_holders: Vec<&UsbDeviceHolder> = holders
            .iter()
            .filter(|h| !h.is_passive_usb_scanner())
            .collect();
        let can_release_idle_kmtp = busctl_bin.is_some()
            && (uri.to_ascii_lowercase().starts_with("mtp://")
                || uri.to_ascii_lowercase().starts_with("gphoto2://"))
            && !active_holders.is_empty()
            && active_holders.iter().all(|h| h.is_kde_kiod())
            && !has_active_kde_mtp_worker_in(proc_root);

        if can_release_idle_kmtp
            && let Some(busctl) = busctl_bin
            && release_idle_kde_kmtp(busctl)
        {
            if let Some(dev) = lookup_usb.as_deref() {
                let wait_steps = if poll_delay.is_zero() { 2 } else { 12 };
                for _ in 0..wait_steps {
                    let remaining = find_usb_device_holders_in(proc_root, dev, false);
                    if !remaining.iter().any(UsbDeviceHolder::is_kde_kiod) {
                        break;
                    }
                    if !poll_delay.is_zero() {
                        thread::sleep(poll_delay);
                    }
                }
            }
            output = run_gio_mount().map_err(|e| {
                let post_holders = lookup_usb
                    .as_deref()
                    .map(|dev| find_usb_device_holders_in(proc_root, dev, false))
                    .unwrap_or_default();
                translate_portable_mount_error_with_context(
                    &label,
                    uri,
                    &e,
                    &post_holders,
                    None,
                    None,
                )
            })?;
            stderr = String::from_utf8_lossy(&output.stderr).into_owned();
            stdout = String::from_utf8_lossy(&output.stdout).into_owned();
            combined = format!("{stderr} {stdout}");
            if !output.status.success()
                && !combined.to_ascii_lowercase().contains("already mounted")
            {
                holders = lookup_usb
                    .as_deref()
                    .map(|dev| find_usb_device_holders_in(proc_root, dev, false))
                    .unwrap_or_default();
            }
        }

        if !output.status.success() && !combined.to_ascii_lowercase().contains("already mounted") {
            let final_detail = if !stderr.trim().is_empty() {
                stderr.trim()
            } else {
                stdout.trim()
            };
            return Err(translate_portable_mount_error_with_context(
                &label,
                uri,
                final_detail,
                &holders,
                None,
                None,
            ));
        }
    }

    // Poll briefly while gvfsd-fuse exposes the newly mounted directory under $XDG_RUNTIME_DIR/gvfs.
    for _ in 0..poll_attempts.max(1) {
        let active_dir = gvfs_dir.or_else(|| {
            gvfs_dir_display_path
                .is_dir()
                .then_some(gvfs_dir_display_path)
        });
        if let Some(mp) = resolve_gvfs_mount_path_for(uri, None, unix_device, active_dir) {
            return Ok((mp, label));
        }
        if !poll_delay.is_zero() {
            thread::sleep(poll_delay);
        }
    }

    let pkg = if uri.to_ascii_lowercase().starts_with("afc://") {
        "gvfs-afc"
    } else if uri.to_ascii_lowercase().starts_with("gphoto2://") {
        "gvfs-gphoto2"
    } else {
        "gvfs-mtp"
    };
    Err(format!(
        "Mounted {label}, but GVFS FUSE mount folder did not appear in {} — ensure {pkg} and gvfsd-fuse are running.",
        gvfs_dir_display_path.display()
    ))
}

fn unmount_gvfs_portable(
    uri: &str,
    force: bool,
    cached: Option<&DriveEntry>,
) -> UnmountOutcome {
    let gvfs_dir = gvfs_runtime_dir();
    unmount_gvfs_portable_with(OsStr::new("gio"), uri, force, cached, gvfs_dir.as_deref())
}

fn unmount_gvfs_portable_with(
    gio_bin: &OsStr,
    uri: &str,
    force: bool,
    cached: Option<&DriveEntry>,
    gvfs_dir: Option<&Path>,
) -> UnmountOutcome {
    let discovered = if cached.is_none() {
        scan_gvfs_portable_devices_with(gio_bin, gvfs_dir)
            .into_iter()
            .find(|d| {
                d.object_path.as_deref() == Some(uri) || d.gvfs_uri.as_deref() == Some(uri)
            })
    } else {
        None
    };
    let known = cached.or(discovered.as_ref());
    let label = known
        .map(|d| d.label.clone())
        .unwrap_or_else(|| fallback_label_for_uri(uri));
    let unix_device = known
        .map(|d| d.device.as_str())
        .filter(|d| d.starts_with("/dev/bus/usb/"));
    let mount_point = known
        .and_then(|d| d.mount_point.clone())
        .or_else(|| resolve_gvfs_mount_path_for(uri, None, unix_device, gvfs_dir));

    let mut cmd = Command::new(gio_bin);
    cmd.env("LC_ALL", "C").args(["mount", "-u"]);
    if force {
        cmd.arg("-f");
    }
    cmd.arg("--");
    // Prefer the resolved FUSE mount_point when present on disk so multi-device/ambiguous
    // portable URIs always unmount the exact mounted instance; fall back to URI (minus any
    // synthetic `#usb=bus,dev` disambiguation fragment) for no-fuse mounts.
    if let Some(ref mp) = mount_point
        && mp.is_dir()
    {
        cmd.arg(mp);
    } else {
        cmd.arg(strip_synthetic_usb_fragment(uri));
    }

    let output = match run_command_with_timeout(cmd, UMOUNT_CMD_TIMEOUT) {
        Ok(out) => out,
        Err(e) => return UnmountOutcome::Err(format!("Failed to unmount {label}: {e}")),
    };
    if output.status.success() {
        return UnmountOutcome::Ok(label);
    }

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let detail = if !stderr.trim().is_empty() {
        stderr.trim()
    } else {
        stdout.trim()
    };
    let lower = detail.to_ascii_lowercase();
    if lower.contains("not mounted") || lower.contains("is not mounted") {
        return UnmountOutcome::Ok(label);
    }
    if is_busy_error(detail) || lower.contains("in use") || lower.contains("open file") {
        let mp = mount_point.unwrap_or_else(|| PathBuf::from(uri));
        let blockers = if mp.is_dir() {
            find_mount_blockers(&mp)
        } else {
            Vec::new()
        };
        return UnmountOutcome::Busy {
            label,
            mount_point: mp,
            blockers,
            drive_object_path: None,
        };
    }
    UnmountOutcome::Err(translate_drive_error(detail, "unmount"))
}

fn format_vendor_model(vendor: &str, model: &str) -> Option<String> {
    let v = vendor.trim();
    let m = model.trim();
    match (v.is_empty(), m.is_empty()) {
        (true, true) => None,
        (true, false) => Some(m.to_owned()),
        (false, true) => Some(v.to_owned()),
        (false, false) => {
            if v.eq_ignore_ascii_case("ata")
                || m.to_ascii_lowercase().starts_with(&v.to_ascii_lowercase())
            {
                Some(m.to_owned())
            } else {
                Some(format!("{v} {m}"))
            }
        }
    }
}

fn base_block_device_name(device: &str) -> Option<String> {
    let canonical = std::fs::canonicalize(device).unwrap_or_else(|_| PathBuf::from(device));
    let name = canonical.file_name()?.to_str()?;
    if name.is_empty() {
        return None;
    }
    if Path::new("/sys/block").join(name).exists() {
        return Some(name.to_owned());
    }
    if let Some((prefix, digits)) = name.rsplit_once('p')
        && !digits.is_empty()
        && digits.bytes().all(|b| b.is_ascii_digit())
        && prefix.as_bytes().last().is_some_and(u8::is_ascii_digit)
    {
        return Some(prefix.to_owned());
    }
    let stripped = name.trim_end_matches(|c: char| c.is_ascii_digit());
    if !stripped.is_empty() && stripped.len() < name.len() {
        return Some(stripped.to_owned());
    }
    Some(name.to_owned())
}

fn read_sysfs_drive_model(device: &str) -> Option<String> {
    let base = base_block_device_name(device)?;
    let sys_dev = Path::new("/sys/block").join(base).join("device");
    let vendor = std::fs::read_to_string(sys_dev.join("vendor")).unwrap_or_default();
    let model = std::fs::read_to_string(sys_dev.join("model")).unwrap_or_default();
    format_vendor_model(&vendor, &model)
}

fn lookup_uuid_for_device(device: &str) -> Option<String> {
    let target = std::fs::canonicalize(device).ok()?;
    let entries = std::fs::read_dir("/dev/disk/by-uuid").ok()?;
    for entry in entries.flatten() {
        let link = entry.path();
        if std::fs::canonicalize(&link).ok().as_ref() == Some(&target) {
            let uuid = entry.file_name().to_string_lossy().into_owned();
            if !uuid.is_empty() {
                return Some(uuid);
            }
        }
    }
    None
}

fn enrich_drive_from_mount(drive: &mut DriveEntry) {
    if let Some(mp) = drive.mount_point.as_deref()
        && let Some(info) = fs_ops::inspect_mount_storage(mp)
    {
        if drive.device.is_empty() {
            drive.device = info.device;
        }
        if drive.fs_type.is_empty() {
            drive.fs_type = info.fs_type;
        }
        drive.mount_options = info.mount_options;
        drive.read_only = drive.read_only || info.read_only;
        if drive.disk_space.is_none() && info.total_bytes > 0 {
            drive.disk_space = Some(fs_ops::DiskSpace {
                total_bytes: info.total_bytes,
                available_bytes: info.avail_bytes,
            });
        }
        if drive.size == 0 {
            drive.size = info.total_bytes;
        }
        if info.inodes_total > 0 {
            drive.inodes_total = Some(info.inodes_total);
            drive.inodes_free = Some(info.inodes_free);
        }
    }

    if !drive.device.is_empty() {
        if drive.model.is_none() {
            drive.model = read_sysfs_drive_model(&drive.device);
        }
        if drive.uuid.is_none() {
            drive.uuid = lookup_uuid_for_device(&drive.device);
        }
    }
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
        let is_boot = s == "/boot" || s.starts_with("/boot/");
        let is_efi = s == "/efi" || s.starts_with("/efi/");
        let is_sys_var = s.starts_with("/var/")
            && s != "/var/mnt"
            && !s.starts_with("/var/mnt/")
            && !s.starts_with("/var/run/media/");
        if is_boot || is_efi || is_sys_var {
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

/// Selects the best mount point for multi-mount-point filesystems (e.g. Btrfs subvolumes or
/// bind mounts): prefers `"/"`, otherwise picks the first non-skipped user mount point, and
/// falls back to the first mount point only if every mount point is skipped.
fn select_preferred_mount_point(
    device: &str,
    size: u64,
    fs_type: &str,
    mount_points: Vec<PathBuf>,
) -> Option<PathBuf> {
    if mount_points.is_empty() {
        return None;
    }
    if let Some(root) = mount_points.iter().find(|p| p.as_os_str() == "/") {
        return Some(root.clone());
    }
    if let Some(visible) = mount_points
        .iter()
        .find(|p| !should_skip_partition(device, size, fs_type, Some(p.as_path())))
    {
        return Some(visible.clone());
    }
    mount_points.into_iter().next()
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
    let mut drive_info_cache: HashMap<String, (bool, bool, Option<String>)> = HashMap::new();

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

        let mount_points: Vec<PathBuf> = fs_proxy
            .mount_points()
            .await
            .unwrap_or_default()
            .into_iter()
            .filter_map(cbytes_to_path)
            .collect();
        let mount_point = select_preferred_mount_point(&device, size, &fs_type, mount_points);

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
        let uuid = block
            .id_uuid()
            .await
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());

        let (drive_object_path, removable, can_power_off, model) = match block.drive().await {
            Ok(drive_path) if drive_path.as_str() != "/" => {
                let key = drive_path.as_str().to_owned();
                let (is_rem, can_po, drv_model) = if let Some(cached) = drive_info_cache.get(&key) {
                    cached.clone()
                } else {
                    let info = match udisks2::drive::DriveProxy::builder(conn)
                        .path(drive_path)
                        .build()
                        .await
                    {
                        Ok(drive) => {
                            let rem = drive.removable().await.unwrap_or(false);
                            let po = drive.can_power_off().await.unwrap_or(false);
                            let vendor = drive.vendor().await.unwrap_or_default();
                            let model = drive.model().await.unwrap_or_default();
                            (rem, po, format_vendor_model(&vendor, &model))
                        }
                        Err(_) => (false, false, None),
                    };
                    drive_info_cache.insert(key.clone(), info.clone());
                    info
                };
                (Some(key), is_rem, can_po, drv_model)
            }
            _ => (None, false, false, None),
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
            format_volume_size_label(size, false)
        } else {
            device.clone()
        };

        let disk_space = mount_point
            .as_deref()
            .and_then(fs_ops::disk_space_for_path);

        let mut entry = DriveEntry {
            object_path: Some(obj_path.as_str().to_owned()),
            drive_object_path,
            gvfs_uri: None,
            label,
            device,
            fs_type,
            mount_options: String::new(),
            model,
            uuid,
            size,
            mount_point,
            disk_space,
            inodes_total: None,
            inodes_free: None,
            removable,
            is_portable_device: false,
            can_power_off,
            read_only,
            is_root,
        };
        enrich_drive_from_mount(&mut entry);
        drives.push(entry);
    }

    if !has_root {
        let root_path = PathBuf::from("/");
        let disk_space = fs_ops::disk_space_for_path(&root_path);
        let mut root_entry = DriveEntry {
            object_path: None,
            drive_object_path: None,
            gvfs_uri: None,
            label: "Root (/)".to_owned(),
            device: String::new(),
            fs_type: String::new(),
            mount_options: String::new(),
            model: None,
            uuid: None,
            size: disk_space.map(|d| d.total_bytes).unwrap_or(0),
            mount_point: Some(root_path),
            disk_space,
            inodes_total: None,
            inodes_free: None,
            removable: false,
            is_portable_device: false,
            can_power_off: false,
            read_only: false,
            is_root: true,
        };
        enrich_drive_from_mount(&mut root_entry);
        drives.insert(0, root_entry);
    }

    sort_drives(&mut drives);
    Ok(drives)
}

/// Returns `true` if a UDisks2 D-Bus or `udisksctl` error indicates the mount target is busy.
pub fn is_busy_error(raw: &str) -> bool {
    let lower = raw.to_ascii_lowercase();
    lower.contains("devicebusy")
        || lower.contains("device is busy")
        || lower.contains("target is busy")
        || lower.contains("is busy")
        || lower.contains("ebusy")
}

/// Scans `/proc/<pid>/fd/*` and `/proc/<pid>/cwd` (skipping this process) to identify
/// processes holding open files or working directories inside `mount_point`.
pub fn find_mount_blockers(mount_point: &Path) -> Vec<String> {
    find_mount_blockers_with_self(mount_point, false)
}

fn find_mount_blockers_with_self(mount_point: &Path, include_self: bool) -> Vec<String> {
    find_mount_blockers_in(Path::new("/proc"), mount_point, include_self)
}

fn find_mount_blockers_in(proc_root: &Path, mount_point: &Path, include_self: bool) -> Vec<String> {
    if mount_point.as_os_str().is_empty() {
        return Vec::new();
    }
    let canon_mp = std::fs::canonicalize(mount_point).unwrap_or_else(|_| mount_point.to_path_buf());
    let my_pid = std::process::id();

    let Ok(proc_entries) = std::fs::read_dir(proc_root) else {
        return Vec::new();
    };

    let mut seen = HashSet::new();
    let mut blockers = Vec::new();

    for entry in proc_entries.flatten() {
        if blockers.len() >= MAX_MOUNT_BLOCKERS {
            break;
        }
        let Some(name_str) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let Ok(pid) = name_str.parse::<u32>() else {
            continue;
        };
        if !include_self && pid == my_pid {
            continue;
        }

        let pid_dir = entry.path();
        let comm = std::fs::read_to_string(pid_dir.join("comm"))
            .ok()
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("pid-{pid}"));
        let mut pid_count = 0usize;

        // Check /proc/<pid>/cwd
        if let Ok(cwd) = std::fs::read_link(pid_dir.join("cwd"))
            && (cwd.starts_with(&canon_mp) || cwd.starts_with(mount_point))
        {
            let desc = format!("{comm} (PID {pid}) — working directory");
            if seen.insert(desc.clone()) {
                blockers.push(desc);
                pid_count += 1;
                if blockers.len() >= MAX_MOUNT_BLOCKERS {
                    break;
                }
            }
        }

        // Check /proc/<pid>/exe (running binary located on the mounted filesystem)
        if pid_count < MAX_MOUNT_BLOCKERS_PER_PID
            && let Ok(exe) = std::fs::read_link(pid_dir.join("exe"))
        {
            let exe_raw = exe.to_string_lossy();
            let exe_clean = Path::new(exe_raw.strip_suffix(" (deleted)").unwrap_or(&exe_raw));
            if exe_clean.starts_with(&canon_mp) || exe_clean.starts_with(mount_point) {
                let desc = format!("{comm} (PID {pid}) — running executable");
                if seen.insert(desc.clone()) {
                    blockers.push(desc);
                    pid_count += 1;
                    if blockers.len() >= MAX_MOUNT_BLOCKERS {
                        break;
                    }
                }
            }
        }

        if pid_count >= MAX_MOUNT_BLOCKERS_PER_PID {
            continue;
        }

        // Check /proc/<pid>/fd/*
        let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) else {
            continue;
        };
        for fd_entry in fds.flatten() {
            if blockers.len() >= MAX_MOUNT_BLOCKERS || pid_count >= MAX_MOUNT_BLOCKERS_PER_PID {
                break;
            }
            let Ok(target) = std::fs::read_link(fd_entry.path()) else {
                continue;
            };
            let rel_match = target
                .strip_prefix(&canon_mp)
                .or_else(|_| target.strip_prefix(mount_point))
                .ok();
            if let Some(rel) = rel_match {
                let rel_str = rel.to_string_lossy();
                let clean = rel_str.strip_suffix(" (deleted)").unwrap_or(&rel_str);
                let detail = if clean.is_empty() {
                    "mount root".to_owned()
                } else {
                    Path::new(clean)
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| clean.to_owned())
                };
                let desc = format!("{comm} (PID {pid}) — {detail}");
                if seen.insert(desc.clone()) {
                    blockers.push(desc);
                    pid_count += 1;
                }
            }
        }
    }

    blockers
}

/// Translates raw UDisks2 D-Bus / `udisksctl` error strings into clear user-facing messages.
pub fn translate_drive_error(raw: &str, action: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("already mounted") || lower.contains("alreadymounted") {
        return "Drive is already mounted.".to_owned();
    }
    if is_busy_error(raw) {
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
    let mut cmd = Command::new("udisksctl");
    cmd.env("LC_ALL", "C")
        .args(["mount", "-b", device, "--no-user-interaction"]);
    let output = run_command_with_timeout(cmd, UDISKS_CMD_TIMEOUT)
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

fn udisksctl_unmount(device: &str, force: bool) -> Result<(), String> {
    let mut cmd = Command::new("udisksctl");
    cmd.env("LC_ALL", "C").args(["unmount", "-b", device]);
    if force {
        cmd.arg("--force");
    }
    cmd.arg("--no-user-interaction");
    let output = run_command_with_timeout(cmd, UDISKS_CMD_TIMEOUT)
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

fn lazy_umount(mount_point: &Path) -> Result<(), String> {
    let mut cmd = Command::new("umount");
    cmd.env("LC_ALL", "C").args(["-l", "--"]).arg(mount_point);
    let output = run_command_with_timeout(cmd, UMOUNT_CMD_TIMEOUT)
        .map_err(|e| format!("Failed to run umount -l: {e}"))?;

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
    let mut cmd = Command::new("udisksctl");
    cmd.env("LC_ALL", "C")
        .args(["power-off", "-b", device, "--no-user-interaction"]);
    let output = run_command_with_timeout(cmd, UDISKS_CMD_TIMEOUT)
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

async fn preferred_mount_point_for(
    conn: &udisks2::zbus::Connection,
    obj_path: &udisks2::zbus::ObjectPath<'_>,
    fs_proxy: &udisks2::filesystem::FilesystemProxy<'_>,
    device: &str,
) -> Option<PathBuf> {
    let mount_points: Vec<PathBuf> = fs_proxy
        .mount_points()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter_map(cbytes_to_path)
        .collect();
    if mount_points.len() <= 1 {
        return mount_points.into_iter().next();
    }
    let (size, fs_type) = match udisks2::block::BlockProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
    {
        Ok(b) => (
            b.size().await.unwrap_or(0),
            b.id_type().await.unwrap_or_default(),
        ),
        Err(_) => (0, String::new()),
    };
    select_preferred_mount_point(device, size, &fs_type, mount_points)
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

    // If already mounted, return the preferred existing mount point cleanly instead of failing.
    if let Some(existing_mp) = preferred_mount_point_for(conn, &obj_path, &fs_proxy, &device).await {
        return Ok((existing_mp, label));
    }

    match fs_proxy.mount(udisks2::standard_options(false)).await {
        Ok(mount_str) => Ok((PathBuf::from(mount_str), label)),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            let lower = raw.to_ascii_lowercase();
            if (lower.contains("alreadymounted") || lower.contains("already mounted"))
                && let Some(existing_mp) =
                    preferred_mount_point_for(conn, &obj_path, &fs_proxy, &device).await
            {
                return Ok((existing_mp, label));
            }

            if !device.is_empty() {
                match udisksctl_mount(&device) {
                    Ok(Some(mp)) => return Ok((mp, label)),
                    Ok(None) => {
                        if let Some(mp) =
                            preferred_mount_point_for(conn, &obj_path, &fs_proxy, &device).await
                        {
                            return Ok((mp, label));
                        }
                    }
                    Err(cli_err) => {
                        let cli_lower = cli_err.to_ascii_lowercase();
                        if (cli_lower.contains("alreadymounted")
                            || cli_lower.contains("already mounted"))
                            && let Some(mp) =
                                preferred_mount_point_for(conn, &obj_path, &fs_proxy, &device).await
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

enum UnmountOutcome {
    Ok(String),
    Busy {
        label: String,
        mount_point: PathBuf,
        blockers: Vec<String>,
        drive_object_path: Option<String>,
    },
    Err(String),
}

enum PowerOffOutcome {
    Ok(String),
    Busy {
        label: String,
        mount_point: PathBuf,
        blockers: Vec<String>,
    },
    Err(String),
}

async fn resolve_drive_object_path(
    conn: &udisks2::zbus::Connection,
    obj_path: &udisks2::zbus::ObjectPath<'_>,
) -> Option<String> {
    let block = udisks2::block::BlockProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
        .ok()?;
    let drive_path = block.drive().await.ok()?;
    if drive_path.as_str() != "/" {
        Some(drive_path.as_str().to_owned())
    } else {
        None
    }
}

async fn unmount_object(
    udisks: &UDisksHandle,
    object_path: &str,
    force: bool,
) -> UnmountOutcome {
    let conn = &udisks.conn;
    let obj_path = match udisks2::zbus::ObjectPath::try_from(object_path) {
        Ok(p) => p,
        Err(e) => return UnmountOutcome::Err(format!("Invalid drive path: {e}")),
    };
    let fs_proxy = match udisks2::filesystem::FilesystemProxy::builder(conn)
        .path(obj_path.clone())
        .build()
        .await
    {
        Ok(p) => p,
        Err(e) => return UnmountOutcome::Err(format!("No filesystem interface: {e}")),
    };
    let (label, device) = resolve_block_label_and_device(conn, &obj_path, "Volume").await;

    let mount_point = preferred_mount_point_for(conn, &obj_path, &fs_proxy, &device).await;

    // If already unmounted, treat as success.
    let Some(mount_point) = mount_point else {
        return UnmountOutcome::Ok(label);
    };

    let mut opts = udisks2::standard_options(false);
    if force {
        opts.insert("force", true.into());
    }

    match fs_proxy.unmount(opts).await {
        Ok(()) => UnmountOutcome::Ok(label),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            let lower = raw.to_ascii_lowercase();
            if lower.contains("notmounted") || lower.contains("not mounted") {
                return UnmountOutcome::Ok(label);
            }

            if !device.is_empty() {
                match udisksctl_unmount(&device, force) {
                    Ok(()) => return UnmountOutcome::Ok(label),
                    Err(cli_err) => {
                        let cli_lower = cli_err.to_ascii_lowercase();
                        if cli_lower.contains("notmounted") || cli_lower.contains("not mounted") {
                            return UnmountOutcome::Ok(label);
                        }
                        if force && is_busy_error(&cli_err) && lazy_umount(&mount_point).is_ok() {
                            return UnmountOutcome::Ok(label);
                        }
                        if !force && (is_busy_error(&cli_err) || is_busy_error(&raw)) {
                            let blockers = find_mount_blockers(&mount_point);
                            let drive_object_path =
                                resolve_drive_object_path(conn, &obj_path).await;
                            return UnmountOutcome::Busy {
                                label,
                                mount_point,
                                blockers,
                                drive_object_path,
                            };
                        }
                        return UnmountOutcome::Err(translate_drive_error(&cli_err, "unmount"));
                    }
                }
            }

            if force && is_busy_error(&raw) && lazy_umount(&mount_point).is_ok() {
                return UnmountOutcome::Ok(label);
            }
            if !force && is_busy_error(&raw) {
                let blockers = find_mount_blockers(&mount_point);
                let drive_object_path = resolve_drive_object_path(conn, &obj_path).await;
                return UnmountOutcome::Busy {
                    label,
                    mount_point,
                    blockers,
                    drive_object_path,
                };
            }
            UnmountOutcome::Err(translate_drive_error(&raw, "unmount"))
        }
    }
}

async fn power_off_object(
    udisks: &UDisksHandle,
    fs_object_path: &str,
    drive_object_path: &str,
    force: bool,
) -> PowerOffOutcome {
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
        match unmount_object(udisks, fs_object_path, force).await {
            UnmountOutcome::Ok(_) => {}
            UnmountOutcome::Busy {
                label,
                mount_point,
                blockers,
                ..
            } => {
                return PowerOffOutcome::Busy {
                    label,
                    mount_point,
                    blockers,
                };
            }
            UnmountOutcome::Err(err) => return PowerOffOutcome::Err(err),
        }
    }

    // Also unmount any sibling mounted partitions belonging to the same physical drive
    // so multi-partition USB drives power off cleanly without failing on busy siblings.
    if let Ok(objects) = udisks.client.object_manager().get_managed_objects().await {
        for (obj_path, interfaces) in objects {
            let obj_str = obj_path.as_str();
            if obj_str == fs_object_path
                || !interfaces.contains_key("org.freedesktop.UDisks2.Filesystem")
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
            let Ok(sibling_drive) = block.drive().await else {
                continue;
            };
            if sibling_drive.as_str() != drive_object_path {
                continue;
            }
            let Ok(sibling_fs) = udisks2::filesystem::FilesystemProxy::builder(conn)
                .path(obj_path.clone())
                .build()
                .await
            else {
                continue;
            };
            let mounted = !sibling_fs.mount_points().await.unwrap_or_default().is_empty();
            if !mounted {
                continue;
            }
            match unmount_object(udisks, obj_str, force).await {
                UnmountOutcome::Ok(_) => {}
                UnmountOutcome::Busy {
                    label,
                    mount_point,
                    blockers,
                    ..
                } => {
                    return PowerOffOutcome::Busy {
                        label,
                        mount_point,
                        blockers,
                    };
                }
                UnmountOutcome::Err(err) => return PowerOffOutcome::Err(err),
            }
        }
    }

    let drive_obj = match udisks2::zbus::ObjectPath::try_from(drive_object_path) {
        Ok(p) => p,
        Err(e) => return PowerOffOutcome::Err(format!("Invalid drive object path: {e}")),
    };
    let drive_proxy = match udisks2::drive::DriveProxy::builder(conn)
        .path(drive_obj)
        .build()
        .await
    {
        Ok(p) => p,
        Err(e) => return PowerOffOutcome::Err(format!("No drive interface: {e}")),
    };

    match drive_proxy.power_off(udisks2::standard_options(false)).await {
        Ok(()) => PowerOffOutcome::Ok(label),
        Err(dbus_err) => {
            let raw = dbus_err.to_string();
            if !device.is_empty() {
                match udisksctl_power_off(&device) {
                    Ok(()) => return PowerOffOutcome::Ok(label),
                    Err(cli_err) => {
                        return PowerOffOutcome::Err(translate_drive_error(
                            &cli_err,
                            "safely remove",
                        ));
                    }
                }
            }
            PowerOffOutcome::Err(translate_drive_error(&raw, "safely remove"))
        }
    }
}

fn usb_snapshot_bytes() -> Vec<u8> {
    let mut names = Vec::new();
    if let Ok(buses) = std::fs::read_dir("/dev/bus/usb") {
        for bus in buses.flatten() {
            let bus_name = bus.file_name().to_string_lossy().into_owned();
            if let Ok(devs) = std::fs::read_dir(bus.path()) {
                for dev in devs.flatten() {
                    names.push(format!(
                        "usb:{bus_name}/{}",
                        dev.file_name().to_string_lossy()
                    ));
                }
            }
        }
    }
    names.sort();
    names.join("\n").into_bytes()
}

fn storage_fingerprints() -> (u64, u64) {
    let usb = usb_snapshot_bytes();
    let usb_fp = storage_fingerprint_from_slices(&[&usb]);
    let mut gvfs_names = Vec::new();
    if let Some(gvfs_dir) = gvfs_runtime_dir()
        && let Ok(rd) = std::fs::read_dir(gvfs_dir)
    {
        for entry in rd.flatten() {
            gvfs_names.push(format!("gvfs:{}", entry.file_name().to_string_lossy()));
        }
    }
    gvfs_names.sort();
    let gvfs = gvfs_names.join("\n").into_bytes();
    let mounts = std::fs::read("/proc/mounts").unwrap_or_default();
    let partitions = std::fs::read("/proc/partitions").unwrap_or_default();
    let full_fp = storage_fingerprint_from_slices(&[&mounts, &partitions, &usb, &gvfs]);
    (usb_fp, full_fp)
}

fn storage_fingerprint_from_slices(slices: &[&[u8]]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf29ce484222325;
    const PRIME: u64 = 0x100000001b3;

    let mut hash = OFFSET_BASIS;
    for slice in slices {
        for &b in &(slice.len() as u64).to_le_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(PRIME);
        }
        for &b in *slice {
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

fn cbytes_to_path(mut bytes: Vec<u8>) -> Option<PathBuf> {
    while bytes.last() == Some(&0) {
        bytes.pop();
    }
    if bytes.is_empty() {
        return None;
    }
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

#[cfg(all(test, unix))]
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
            gvfs_uri: None,
            label: label.to_owned(),
            device: format!("/dev/{label}"),
            fs_type: "ext4".to_owned(),
            mount_options: "rw,relatime".to_owned(),
            model: None,
            uuid: None,
            size: 1_000_000,
            mount_point: mounted.then(|| PathBuf::from(format!("/run/media/u/{label}"))),
            disk_space: None,
            inodes_total: None,
            inodes_free: None,
            removable,
            is_portable_device: false,
            can_power_off: removable,
            read_only: false,
            is_root,
        }
    }

    #[test]
    fn enriches_drive_entry_from_mount_and_formats_vendor_model() {
        assert_eq!(
            format_vendor_model("ATA     ", "Samsung SSD 870  "),
            Some("Samsung SSD 870".to_owned())
        );
        assert_eq!(
            format_vendor_model("SanDisk", "Ultra Fit"),
            Some("SanDisk Ultra Fit".to_owned())
        );
        assert_eq!(
            format_vendor_model("Samsung", "Samsung 990 PRO"),
            Some("Samsung 990 PRO".to_owned())
        );
        assert_eq!(format_vendor_model("  ", ""), None);

        assert_eq!(base_block_device_name("/dev/sda2").as_deref(), Some("sda"));
        assert_eq!(
            base_block_device_name("/dev/nvme0n1p2").as_deref(),
            Some("nvme0n1")
        );
        assert_eq!(
            base_block_device_name("/dev/mmcblk0p1").as_deref(),
            Some("mmcblk0")
        );

        let mut root = DriveEntry {
            label: "Root (/)".to_owned(),
            mount_point: Some(PathBuf::from("/")),
            is_root: true,
            ..DriveEntry::default()
        };
        enrich_drive_from_mount(&mut root);
        assert!(!root.device.is_empty());
        assert!(!root.fs_type.is_empty());
        assert!(!root.mount_options.is_empty());
        assert!(root.disk_space.is_some());
        if let (Some(total), Some(free)) = (root.inodes_total, root.inodes_free) {
            assert!(total > 0 && free <= total);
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
    fn cbytes_to_path_converts_valid_bytes_preserves_non_utf8_and_rejects_empty() {
        use std::os::unix::ffi::OsStrExt;
        assert_eq!(
            cbytes_to_path(b"/run/media/user/USB\0".to_vec()),
            Some(PathBuf::from("/run/media/user/USB"))
        );
        let non_utf8 = cbytes_to_path(b"/run/media/\xff/USB\0\0".to_vec())
            .expect("non-UTF-8 mount path must be preserved");
        assert_eq!(non_utf8.as_os_str().as_bytes(), b"/run/media/\xff/USB");
        assert_eq!(cbytes_to_path(vec![0]), None);
        assert_eq!(cbytes_to_path(vec![]), None);
    }

    #[test]
    fn strips_synthetic_usb_fragment_before_gio_invocation() {
        assert_eq!(
            strip_synthetic_usb_fragment("afc://00008110#usb=001,016"),
            "afc://00008110"
        );
        assert_eq!(
            strip_synthetic_usb_fragment("mtp://Phone/#usb=002,005"),
            "mtp://Phone/"
        );
        assert_eq!(
            strip_synthetic_usb_fragment("afc://00008110#usb=notdigits"),
            "afc://00008110#usb=notdigits"
        );

        let root = unique_test_dir("strip-usb-frag");
        let fake_gvfs = root.join("gvfs");
        let fake_mounts = root.join("mounts");
        std::fs::create_dir_all(&fake_gvfs).unwrap();
        std::fs::create_dir_all(&fake_mounts).unwrap();
        std::fs::write(fake_mounts.join("afc.mount"), "[Mount]\nType=afc\n").unwrap();
        let arg_log = root.join("gio-args.log");
        let fake_gio = root.join("fake-gio");
        write_executable_script(
            &fake_gio,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexit 0\n",
                arg_log.display()
            ),
        );
        let cached = DriveEntry {
            object_path: Some("afc://00008110#usb=001,016".to_owned()),
            gvfs_uri: Some("afc://00008110".to_owned()),
            label: "iPhone".to_owned(),
            device: "/dev/bus/usb/001/016".to_owned(),
            is_portable_device: true,
            ..DriveEntry::default()
        };
        let _ = mount_gvfs_portable_with(
            fake_gio.as_os_str(),
            None,
            "afc://00008110#usb=001,016",
            Some(&cached),
            Some(&fake_gvfs),
            &fake_gvfs,
            &root,
            &fake_mounts,
            None,
            1,
            Duration::ZERO,
        );
        let _ = unmount_gvfs_portable_with(
            fake_gio.as_os_str(),
            "afc://00008110#usb=001,016",
            false,
            Some(&cached),
            Some(&fake_gvfs),
        );
        let logged = std::fs::read_to_string(&arg_log).unwrap();
        assert!(logged.contains("mount -- afc://00008110"), "got: {logged}");
        assert!(logged.contains("mount -u -- afc://00008110"), "got: {logged}");
        assert!(!logged.contains("#usb="), "synthetic fragment leaked to gio: {logged}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn find_mount_blockers_caps_entries_per_pid() {
        let root = unique_test_dir("blockers-per-pid");
        let fake_mount = root.join("mnt");
        let fake_proc = root.join("proc");
        std::fs::create_dir_all(&fake_mount).unwrap();
        let pid_noisy = fake_proc.join("100");
        let pid_other = fake_proc.join("200");
        std::fs::create_dir_all(pid_noisy.join("fd")).unwrap();
        std::fs::create_dir_all(pid_other.join("fd")).unwrap();
        std::fs::write(pid_noisy.join("comm"), "noisy\n").unwrap();
        std::fs::write(pid_other.join("comm"), "other\n").unwrap();
        for i in 0..10 {
            let f = fake_mount.join(format!("file_{i}.dat"));
            std::fs::write(&f, b"x").unwrap();
            std::os::unix::fs::symlink(&f, pid_noisy.join("fd").join(i.to_string())).unwrap();
        }
        let target = fake_mount.join("important.txt");
        std::fs::write(&target, b"y").unwrap();
        std::os::unix::fs::symlink(&target, pid_other.join("fd").join("3")).unwrap();

        let blockers = find_mount_blockers_in(&fake_proc, &fake_mount, true);
        let noisy_count = blockers.iter().filter(|b| b.contains("PID 100")).count();
        assert!(
            noisy_count <= MAX_MOUNT_BLOCKERS_PER_PID,
            "noisy PID should be capped at {MAX_MOUNT_BLOCKERS_PER_PID}, got {noisy_count}: {blockers:?}"
        );
        assert!(
            blockers.iter().any(|b| b.contains("PID 200")),
            "other PID must not be crowded out: {blockers:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn fingerprint_is_stable_and_detects_changes() {
        let mounts_a = b"/dev/sda2 / ext4 rw,relatime 0 0\n";
        let parts_a = b"major minor #blocks name\n 8 0 488386584 sda\n";

        let fp1 = storage_fingerprint_from_slices(&[mounts_a, parts_a]);
        let fp2 = storage_fingerprint_from_slices(&[mounts_a, parts_a]);
        assert_eq!(fp1, fp2, "identical inputs must yield identical fingerprints");

        let mounts_b = b"/dev/sda2 / ext4 rw,relatime 0 0\n/dev/sdb1 /run/media/usb vfat rw 0 0\n";
        let fp_mounts_changed = storage_fingerprint_from_slices(&[mounts_b, parts_a]);
        assert_ne!(
            fp1, fp_mounts_changed,
            "mount table change must alter fingerprint"
        );

        let parts_b = b"major minor #blocks name\n 8 0 488386584 sda\n 8 16 15633408 sdb\n";
        let fp_parts_changed = storage_fingerprint_from_slices(&[mounts_a, parts_b]);
        assert_ne!(
            fp1, fp_parts_changed,
            "partition table change must alter fingerprint"
        );

        // Domain separation: moving bytes across the mounts/partitions boundary must differ.
        assert_ne!(
            storage_fingerprint_from_slices(&[b"ab", b"c"]),
            storage_fingerprint_from_slices(&[b"a", b"bc"])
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
        // /var/mnt/* and /var/run/media/* (immutable distros) must remain visible, while /var/lib/* is hidden.
        assert!(!should_skip_partition(
            "/dev/sdc1",
            128_000_000_000,
            "ext4",
            Some(Path::new("/var/mnt/Games"))
        ));
        assert!(!should_skip_partition(
            "/dev/sdd1",
            64_000_000_000,
            "exfat",
            Some(Path::new("/var/run/media/user/Backup"))
        ));
        assert!(should_skip_partition(
            "/dev/nvme0n1p4",
            10_000_000_000,
            "ext4",
            Some(Path::new("/var/lib/containers"))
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
            parse_udisksctl_mount_output("Mounted /dev/sdb1 at /run/media/user/Ventoy.\n"),
            Some(PathBuf::from("/run/media/user/Ventoy"))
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

    #[test]
    fn is_busy_error_detects_dbus_and_cli_busy_variants() {
        assert!(is_busy_error(
            "org.freedesktop.UDisks2.Error.DeviceBusy: Error unmounting /dev/sdb1"
        ));
        assert!(is_busy_error("umount: /run/media/user/Ventoy: target is busy."));
        assert!(is_busy_error("Device or resource busy (EBUSY)"));
        assert!(!is_busy_error("org.freedesktop.UDisks2.Error.NotAuthorized"));
        assert!(!is_busy_error("org.freedesktop.UDisks2.Error.NotMounted"));
    }

    #[test]
    fn find_mount_blockers_detects_open_file_handle() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-blocker-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file_path = dir.join("held_document.pdf");
        let _open_file = std::fs::File::create(&file_path).unwrap();

        // Excluding self should not report our own test process.
        let others = find_mount_blockers(&dir);
        assert!(others.is_empty(), "unexpected external blockers: {others:?}");

        // Including self must detect our open FD on `held_document.pdf`.
        let with_self = find_mount_blockers_with_self(&dir, true);
        assert!(
            with_self
                .iter()
                .any(|b| b.contains(&format!("PID {}", std::process::id()))
                    && b.contains("held_document.pdf")),
            "expected blocker referencing held_document.pdf, got: {with_self:?}"
        );

        drop(_open_file);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_gio_mtp_ptp_afc_phones_and_resolves_gvfs_mount() {
        use std::time::{SystemTime, UNIX_EPOCH};

        let sample = "\
Drive(0): Samsung SSD 870 EVO 500GB
  Type: GProxyDrive (GProxyVolumeMonitorUDisks2)
  ids:
   unix-device: '/dev/sda'
Volume(0): SAMSUNG Android
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/011'
  activation_root=mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/
  can_mount=1
  can_eject=0
Volume(1): Canon EOS R6
  Type: GProxyVolume (GProxyVolumeMonitorGPhoto2)
  ids:
   unix-device: '/dev/bus/usb/001/012'
  activation_root=gphoto2://Canon_Inc._Canon_Digital_Camera/
  can_mount=1
Volume(2): iPhone 15
  Type: GProxyVolume (GProxyVolumeMonitorAfc)
  activation_root=afc://00008110-00123456/
  can_mount=1
";
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let mock_gvfs = std::env::temp_dir().join(format!(
            "nautix-gvfs-phone-test-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&mock_gvfs).unwrap();

        // 1. Unmounted phone: still discovered with MTP badge, USB device path, and mount URI.
        let unmounted = parse_gio_portable_volumes(sample, Some(&mock_gvfs));
        assert_eq!(unmounted.len(), 3);
        let phone = &unmounted[0];
        assert_eq!(phone.label, "SAMSUNG Android");
        assert_eq!(phone.fs_type, "MTP");
        assert_eq!(phone.device, "/dev/bus/usb/001/011");
        assert_eq!(
            phone.gvfs_uri.as_deref(),
            Some("mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/")
        );
        assert_eq!(phone.object_path, phone.gvfs_uri);
        assert!(phone.is_portable_device);
        assert!(phone.removable);
        assert!(phone.mount_point.is_none());
        assert_eq!(unmounted[1].fs_type, "PTP");
        assert_eq!(unmounted[2].fs_type, "AFC");

        // 2. Mounted phone: resolves exact FUSE mount path under mock GVFS dir.
        let mtp_dir = mock_gvfs.join("mtp:host=SAMSUNG_SAMSUNG_Android_RFCW90AAAAP");
        std::fs::create_dir_all(&mtp_dir).unwrap();
        let mounted = parse_gio_portable_volumes(sample, Some(&mock_gvfs));
        assert_eq!(mounted[0].mount_point.as_deref(), Some(mtp_dir.as_path()));

        // 3. Friendly locked-phone MTP error message.
        let msg = translate_portable_mount_error_with_context(
            "SAMSUNG Android",
            "",
            "gio: mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/: Unable to open MTP device '001,011'",
            &[],
            None,
            None,
        );
        assert!(msg.contains("unlock your phone"));
        assert!(msg.contains("File Transfer (MTP)"));

        let _ = std::fs::remove_dir_all(&mock_gvfs);
    }

    fn unique_test_dir(tag: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "nautix-drives-{tag}-{}-{nanos}-{n}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_executable_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn parses_nested_drive_volumes_afc_dual_ports_and_gphoto2() {
        let gvfs = unique_test_dir("nested-drive-vols");
        let afc_main = gvfs.join("afc:host=00008110-00123456");
        let afc_docs = gvfs.join("afc:host=00008110-00123456,port=3");
        let ptp_dir = gvfs.join("gphoto2:host=%5Busb%3A001%2C012%5D");
        std::fs::create_dir_all(&afc_main).unwrap();
        std::fs::create_dir_all(&afc_docs).unwrap();
        std::fs::create_dir_all(&ptp_dir).unwrap();

        let sample = "\
Drive(0): Apple iPhone 15
  Type: GProxyDrive (GProxyVolumeMonitorAfc)
  ids:
   unix-device: '/dev/bus/usb/001/020'
  Volume(0): iPhone 15
    Type: GProxyVolume (GProxyVolumeMonitorAfc)
    activation_root=afc://00008110-00123456/
    Mount(0): iPhone 15 -> afc://00008110-00123456/
      Type: GProxyShadowMount (GProxyVolumeMonitorAfc)
      default_location=afc://00008110-00123456/
  Volume(1): Documents on iPhone 15
    Type: GProxyVolume (GProxyVolumeMonitorAfc)
    activation_root=afc://00008110-00123456:3/
    Mount(0): Documents on iPhone 15 -> afc://00008110-00123456:3/
      Type: GProxyShadowMount (GProxyVolumeMonitorAfc)
      default_location=afc://00008110-00123456:3/
Drive(1): Canon Digital Camera
  Type: GProxyDrive (GProxyVolumeMonitorGPhoto2)
  Volume(0): Canon EOS R6
    Type: GProxyVolume (GProxyVolumeMonitorGPhoto2)
    ids:
     unix-device: '/dev/bus/usb/001/012'
    activation_root=gphoto2://Canon_Inc._Canon_Digital_Camera/
    Mount(0): Canon EOS R6 -> gphoto2://Canon_Inc._Canon_Digital_Camera/
      default_location=gphoto2://Canon_Inc._Canon_Digital_Camera/DCIM/
";

        let entries = parse_gio_portable_volumes(sample, Some(&gvfs));
        assert_eq!(entries.len(), 3, "expected 2 AFC volumes + 1 PTP camera");

        let main_vol = entries
            .iter()
            .find(|e| e.gvfs_uri.as_deref() == Some("afc://00008110-00123456/"))
            .expect("main AFC volume");
        assert_eq!(main_vol.mount_point.as_deref(), Some(afc_main.as_path()));
        assert_eq!(main_vol.device, "/dev/bus/usb/001/020");

        let docs_vol = entries
            .iter()
            .find(|e| e.gvfs_uri.as_deref() == Some("afc://00008110-00123456:3/"))
            .expect("AFC port 3 volume");
        assert_eq!(docs_vol.mount_point.as_deref(), Some(afc_docs.as_path()));
        assert_ne!(main_vol.mount_point, docs_vol.mount_point);

        let cam = entries
            .iter()
            .find(|e| e.fs_type == "PTP")
            .expect("nested GPhoto2 camera");
        // activation_root must remain authoritative even when default_location points to /DCIM/.
        assert_eq!(
            cam.gvfs_uri.as_deref(),
            Some("gphoto2://Canon_Inc._Canon_Digital_Camera/")
        );
        assert_eq!(cam.mount_point.as_deref(), Some(ptp_dir.as_path()));

        let _ = std::fs::remove_dir_all(&gvfs);
    }

    #[test]
    fn multi_device_resolution_never_hijacks_and_matches_usb_bus_dev_with_commas() {
        let gvfs = unique_test_dir("multi-device");
        let samsung_mp = gvfs.join("mtp:host=SAMSUNG_SAMSUNG_Android_RFCW90AAAAP");
        std::fs::create_dir_all(&samsung_mp).unwrap();

        let sample_one_mounted = "\
Volume(0): SAMSUNG Android
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/016'
  activation_root=mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/
Volume(1): Pixel 8
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/017'
  activation_root=mtp://Google_Pixel_8_ABCD1234/
";
        let entries = parse_gio_portable_volumes(sample_one_mounted, Some(&gvfs));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].mount_point.as_deref(), Some(samsung_mp.as_path()));
        // Unmounted Pixel 8 MUST NOT hijack mounted Samsung's FUSE mount directory!
        assert!(
            entries[1].mount_point.is_none(),
            "unmounted second phone must never hijack first phone's mount: {:?}",
            entries[1].mount_point
        );

        // Two simultaneous phones mounted by `[usb:bus,dev]` (one raw comma, one percent-encoded).
        let gvfs_usb = unique_test_dir("multi-device-usb");
        let usb16 = gvfs_usb.join("mtp:host=[usb:001,016]");
        let usb17 = gvfs_usb.join("mtp:host=%5Busb%3A001%2C017%5D");
        std::fs::create_dir_all(&usb16).unwrap();
        std::fs::create_dir_all(&usb17).unwrap();

        let both = parse_gio_portable_volumes(sample_one_mounted, Some(&gvfs_usb));
        assert_eq!(both.len(), 2);
        assert_eq!(both[0].mount_point.as_deref(), Some(usb16.as_path()));
        assert_eq!(both[1].mount_point.as_deref(), Some(usb17.as_path()));

        let _ = std::fs::remove_dir_all(&gvfs);
        let _ = std::fs::remove_dir_all(&gvfs_usb);
    }

    #[test]
    fn dedup_upgrades_device_for_gphoto2_and_afc_and_tracks_mounted_without_fuse() {
        let gvfs = unique_test_dir("dedup-no-fuse");
        let sample = "\
Mount(0): Canon EOS -> gphoto2://Canon_Camera_1/
  default_location=gphoto2://Canon_Camera_1/
Volume(0): Canon EOS
  ids:
   unix-device: '/dev/bus/usb/001/012'
  activation_root=gphoto2://Canon_Camera_1/
  Mount(0): Canon EOS -> gphoto2://Canon_Camera_1/
    default_location=gphoto2://Canon_Camera_1/
Mount(1): iPhone -> afc://00008110-ABCDEF/
  default_location=afc://00008110-ABCDEF/
Volume(1): iPhone
  ids:
   unix-device: '/dev/bus/usb/001/019'
  activation_root=afc://00008110-ABCDEF/
  Mount(0): iPhone -> afc://00008110-ABCDEF/
    default_location=afc://00008110-ABCDEF/
";
        let entries = parse_gio_portable_volumes(sample, Some(&gvfs));
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].device, "/dev/bus/usb/001/012");
        assert_eq!(entries[1].device, "/dev/bus/usb/001/019");
        // Both have nested mounts while `gvfs` has no FUSE subdirectories -> mounted-without-FUSE.
        assert!(entries[0].is_gvfs_mounted_without_fuse());
        assert!(entries[0].can_unmount());
        assert!(entries[1].is_gvfs_mounted_without_fuse());
        assert!(entries[1].can_unmount());

        // Fallback URI encoding for special chars / spaces / Unicode / AFC port.
        let unicode_dir = gvfs.join("mtp:host=%E6%9C%89%E6%96%97's%20M34");
        let afc_p3 = gvfs.join("afc:host=00008110-XYZ,port=3");
        std::fs::create_dir_all(&unicode_dir).unwrap();
        std::fs::create_dir_all(&afc_p3).unwrap();
        let fallback = parse_gio_portable_volumes("", Some(&gvfs));
        let m34 = fallback
            .iter()
            .find(|e| e.mount_point.as_deref() == Some(unicode_dir.as_path()))
            .expect("unicode MTP fallback");
        assert_eq!(m34.label, "有斗's M34");
        let m34_uri = m34.gvfs_uri.as_deref().unwrap();
        assert!(!m34_uri.contains(' '), "fallback URI must percent-encode spaces: {m34_uri}");
        assert!(!m34_uri.contains('\''), "fallback URI must percent-encode quotes: {m34_uri}");

        let afc_entry = fallback
            .iter()
            .find(|e| e.mount_point.as_deref() == Some(afc_p3.as_path()))
            .expect("AFC port 3 fallback");
        assert_eq!(afc_entry.gvfs_uri.as_deref(), Some("afc://00008110-XYZ:3/"));

        // uri_scheme_and_authority strips query/fragment.
        assert_eq!(
            uri_scheme_and_authority("mtp://Pixel_8?foo=1#bar"),
            Some(("mtp".to_owned(), "Pixel_8".to_owned()))
        );

        let _ = std::fs::remove_dir_all(&gvfs);
    }

    #[test]
    fn detects_usb_device_holders_and_distinguishes_busy_from_locked_phone() {
        use std::os::unix::fs::symlink;

        let root = unique_test_dir("usb-holders");
        let fake_proc = root.join("proc");
        let fake_gvfs = root.join("gvfs");
        let fake_mounts = root.join("gvfs-mounts");
        std::fs::create_dir_all(&fake_gvfs).unwrap();
        std::fs::create_dir_all(&fake_mounts).unwrap();
        std::fs::write(fake_mounts.join("mtp.mount"), "[Mount]\nType=mtp\n").unwrap();

        // Simulate kiod6 holding /dev/bus/usb/001/016 (plus stale deleted fd) and winedevice.exe.
        let kiod_fd = fake_proc.join("2829038").join("fd");
        std::fs::create_dir_all(&kiod_fd).unwrap();
        std::fs::write(fake_proc.join("2829038").join("comm"), "kiod6\n").unwrap();
        std::fs::write(
            fake_proc.join("2829038").join("cmdline"),
            b"/usr/lib/kf6/kiod6\0",
        )
        .unwrap();
        symlink("/dev/bus/usb/001/012 (deleted)", kiod_fd.join("30")).unwrap();
        symlink("/dev/bus/usb/001/016", kiod_fd.join("31")).unwrap();

        let wine_fd = fake_proc.join("2446059").join("fd");
        std::fs::create_dir_all(&wine_fd).unwrap();
        std::fs::write(fake_proc.join("2446059").join("comm"), "winedevice.exe\n").unwrap();
        std::fs::write(
            fake_proc.join("2446059").join("cmdline"),
            b"C:\\windows\\system32\\winedevice.exe\0",
        )
        .unwrap();
        symlink("/dev/bus/usb/001/016", wine_fd.join("144")).unwrap();

        let holders = find_usb_device_holders_in(&fake_proc, "/dev/bus/usb/001/016", true);
        assert_eq!(holders.len(), 2);
        assert!(holders.iter().any(|h| h.comm == "kiod6"));
        assert!(holders.iter().any(|h| h.comm == "winedevice.exe"));

        // Stale `(deleted)` fd also matches bus/dev 001,012 cleanly.
        let deleted_holders = find_usb_device_holders_in(&fake_proc, "'001,012'", true);
        assert_eq!(deleted_holders.len(), 1);
        assert_eq!(deleted_holders[0].comm, "kiod6");

        // Fake `gio` returning `Unable to open MTP device '001,016'` (exact gvfsd-mtp message).
        let fake_gio = root.join("fake-gio");
        write_executable_script(
            &fake_gio,
            "#!/bin/sh\n\
             if [ \"$1\" = \"mount\" ] && [ \"$2\" = \"-li\" ]; then\n\
               printf 'Volume(0): SAMSUNG Android\\n  ids:\\n   unix-device: /dev/bus/usb/001/016\\n  activation_root=mtp://SAMSUNG_M34/\\n'\n\
               exit 0\n\
             fi\n\
             echo \"gio: mtp://SAMSUNG_M34/: Unable to open MTP device '001,016'\" >&2\n\
             exit 2\n",
        );

        // With busy holders present -> reports active kiod6 holder (without falsely blaming passive winedevice.exe).
        let err_busy = mount_gvfs_portable_with(
            fake_gio.as_os_str(),
            None,
            "mtp://SAMSUNG_M34/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &fake_proc,
            &fake_mounts,
            None,
            1,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(err_busy.contains("busy"), "expected busy error, got: {err_busy}");
        assert!(err_busy.contains("kiod6"), "expected kiod6 holder, got: {err_busy}");
        assert!(
            !err_busy.contains("winedevice.exe"),
            "passive winedevice.exe should not be blamed when active kiod6 holds MTP, got: {err_busy}"
        );
        assert!(!err_busy.contains("unlock your phone"));

        // With empty /proc (no USB holders) -> reports locked phone / File Transfer (MTP).
        let empty_proc = root.join("empty-proc");
        std::fs::create_dir_all(&empty_proc).unwrap();
        let err_locked = mount_gvfs_portable_with(
            fake_gio.as_os_str(),
            None,
            "mtp://SAMSUNG_M34/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &empty_proc,
            &fake_mounts,
            None,
            1,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            err_locked.contains("unlock your phone") && err_locked.contains("File Transfer (MTP)"),
            "expected locked-phone guidance, got: {err_locked}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn reports_missing_backend_gio_use_vfs_local_and_actual_fuse_dir() {
        let root = unique_test_dir("env-backend");
        let fake_gvfs = root.join("custom-gvfs");
        let fake_mounts = root.join("mounts");
        let empty_proc = root.join("proc");
        std::fs::create_dir_all(&fake_gvfs).unwrap();
        std::fs::create_dir_all(&fake_mounts).unwrap();
        std::fs::create_dir_all(&empty_proc).unwrap();
        // Only mtp.mount exists; afc.mount is missing.
        std::fs::write(fake_mounts.join("mtp.mount"), "[Mount]\nType=mtp\n").unwrap();

        let fake_gio_ok = root.join("fake-gio-ok");
        write_executable_script(&fake_gio_ok, "#!/bin/sh\nexit 0\n");

        // 1. Missing gvfs-afc backend check.
        let err_afc = mount_gvfs_portable_with(
            fake_gio_ok.as_os_str(),
            None,
            "afc://00008110-1234/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &empty_proc,
            &fake_mounts,
            None,
            1,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            err_afc.contains("gvfs-afc"),
            "expected missing gvfs-afc hint, got: {err_afc}"
        );

        // 2. GIO_USE_VFS=local / missing D-Bus warnings.
        let vfs_warn = gvfs_environment_warning_from(Some("local"), Some("unix:path=/run/user/1000/bus"), Some("/run/user/1000"));
        assert!(vfs_warn.as_deref().is_some_and(|w| w.contains("GIO_USE_VFS=local")));
        let dbus_warn = gvfs_environment_warning_from(None, None, None);
        assert!(dbus_warn.as_deref().is_some_and(|w| w.contains("DBUS_SESSION_BUS_ADDRESS")));
        assert!(gvfs_environment_warning_from(None, Some("unix:path=/x"), Some("/run/user/1000")).is_none());

        let err_env = mount_gvfs_portable_with(
            fake_gio_ok.as_os_str(),
            None,
            "mtp://Pixel_8/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &empty_proc,
            &fake_mounts,
            vfs_warn.as_deref(),
            1,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(err_env.contains("GIO_USE_VFS=local"));

        // 3. `gio mount` succeeds but FUSE folder never appears -> cites actual gvfs path (not hardcoded `/run/user/gvfs`).
        let err_no_fuse = mount_gvfs_portable_with(
            fake_gio_ok.as_os_str(),
            None,
            "mtp://Pixel_8/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &empty_proc,
            &fake_mounts,
            None,
            2,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(
            err_no_fuse.contains(&fake_gvfs.display().to_string()),
            "expected actual GVFS dir in error, got: {err_no_fuse}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn force_unmount_passes_dash_f_and_busy_gvfs_unmount_emits_busy_outcome() {
        let root = unique_test_dir("unmount-gvfs");
        let fake_gvfs = root.join("gvfs");
        let mp = fake_gvfs.join("mtp:host=Pixel_8");
        std::fs::create_dir_all(&mp).unwrap();
        let arg_log = root.join("gio-args.log");

        let fake_gio_busy = root.join("fake-gio-busy");
        write_executable_script(
            &fake_gio_busy,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n\
                 case \"$*\" in\n\
                   *\" -f \"*) exit 0 ;;\n\
                   *) echo 'gio: mtp://Pixel_8/: Target is busy' >&2; exit 2 ;;\n\
                 esac\n",
                arg_log.display()
            ),
        );

        let cached = DriveEntry {
            object_path: Some("mtp://Pixel_8/".to_owned()),
            gvfs_uri: Some("mtp://Pixel_8/".to_owned()),
            label: "Pixel 8".to_owned(),
            mount_point: Some(mp.clone()),
            is_portable_device: true,
            ..DriveEntry::default()
        };

        // Normal unmount -> returns UnmountOutcome::Busy with mount_point.
        match unmount_gvfs_portable_with(
            fake_gio_busy.as_os_str(),
            "mtp://Pixel_8/",
            false,
            Some(&cached),
            Some(&fake_gvfs),
        ) {
            UnmountOutcome::Busy {
                label, mount_point, ..
            } => {
                assert_eq!(label, "Pixel 8");
                assert_eq!(mount_point, mp);
            }
            UnmountOutcome::Ok(_) => panic!("expected Busy outcome, got Ok"),
            UnmountOutcome::Err(e) => panic!("expected Busy outcome, got Err({e})"),
        }

        // Force unmount -> passes `-f` and succeeds.
        match unmount_gvfs_portable_with(
            fake_gio_busy.as_os_str(),
            "mtp://Pixel_8/",
            true,
            Some(&cached),
            Some(&fake_gvfs),
        ) {
            UnmountOutcome::Ok(label) => assert_eq!(label, "Pixel 8"),
            UnmountOutcome::Busy { .. } => panic!("expected Ok on force unmount, got Busy"),
            UnmountOutcome::Err(e) => panic!("expected Ok on force unmount, got Err({e})"),
        }

        let logged = std::fs::read_to_string(&arg_log).unwrap();
        let expected_mp_arg = format!("mount -u -f -- {}", mp.display());
        assert!(
            logged.contains(&expected_mp_arg),
            "ForceUnmount must pass `-f` and prefer mount_point to gio mount: {logged}"
        );

        // When mount_point is None (e.g. no-fuse GVFS mount), unmount falls back to URI.
        let cached_no_mp = DriveEntry {
            object_path: Some("mtp://Pixel_8/".to_owned()),
            gvfs_uri: Some("mtp://Pixel_8/".to_owned()),
            label: "Pixel 8".to_owned(),
            mount_point: None,
            is_portable_device: true,
            ..DriveEntry::default()
        };
        match unmount_gvfs_portable_with(
            fake_gio_busy.as_os_str(),
            "mtp://Pixel_8/",
            true,
            Some(&cached_no_mp),
            None,
        ) {
            UnmountOutcome::Ok(label) => assert_eq!(label, "Pixel 8"),
            other => panic!(
                "expected Ok on no-fuse fallback unmount, got {:?}",
                matches!(other, UnmountOutcome::Busy { .. })
            ),
        }
        let logged_after = std::fs::read_to_string(&arg_log).unwrap();
        assert!(
            logged_after.contains("mount -u -f -- mtp://Pixel_8/"),
            "No-mount-point fallback must pass URI to gio mount: {logged_after}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn run_command_with_timeout_kills_process_group_and_does_not_hang_on_grandchild_pipes() {
        let start = Instant::now();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sleep 30 & exec sleep 30"]);
        let res = run_command_with_timeout(cmd, Duration::from_millis(200));
        let elapsed = start.elapsed();

        assert!(res.is_err(), "command should time out");
        assert!(
            elapsed < Duration::from_secs(2),
            "timeout must kill grandchild process group and return promptly, took {elapsed:?}"
        );
    }

    #[test]
    fn find_usb_device_holders_ignores_nonexistent_device_cleanly() {
        let holders = find_usb_device_holders_in(Path::new("/proc"), "/dev/bus/usb/999/999", false);
        assert!(holders.is_empty());
    }

    #[test]
    fn two_identical_uri_phones_do_not_collapse_or_collide_on_mount_path() {
        // 1. Direct resolver preference: USB bus/dev disambiguation wins over bare host dir.
        let gvfs_with_bare = unique_test_dir("identical-uri-bare-vs-usb");
        let bare_mp = gvfs_with_bare.join("mtp:host=SAMSUNG_SAMSUNG_Android");
        let usb16_bare = gvfs_with_bare.join("mtp:host=%5Busb%3A001%2C016%5D");
        let usb17_bare = gvfs_with_bare.join("mtp:host=%5Busb%3A001%2C017%5D");
        std::fs::create_dir_all(&bare_mp).unwrap();
        std::fs::create_dir_all(&usb16_bare).unwrap();
        std::fs::create_dir_all(&usb17_bare).unwrap();

        assert_eq!(
            resolve_gvfs_mount_path_for(
                "mtp://SAMSUNG_SAMSUNG_Android/",
                None,
                Some("/dev/bus/usb/001/016"),
                Some(&gvfs_with_bare),
            ),
            Some(usb16_bare.clone()),
            "unix-device 001/016 must win over bare host directory"
        );
        assert_eq!(
            resolve_gvfs_mount_path_for(
                "mtp://SAMSUNG_SAMSUNG_Android/",
                None,
                Some("/dev/bus/usb/001/017"),
                Some(&gvfs_with_bare),
            ),
            Some(usb17_bare.clone()),
            "unix-device 001/017 must win over bare host directory"
        );

        // 2. Full parse_gio_portable_volumes with two simultaneous Samsung phones sharing the same URI.
        let gvfs = unique_test_dir("identical-uri-phones");
        let usb16_mp = gvfs.join("mtp:host=%5Busb%3A001%2C016%5D");
        let usb17_mp = gvfs.join("mtp:host=%5Busb%3A001%2C017%5D");
        std::fs::create_dir_all(&usb16_mp).unwrap();
        std::fs::create_dir_all(&usb17_mp).unwrap();

        let sample = "\
Volume(0): SAMSUNG Android
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/016'
  activation_root=mtp://SAMSUNG_SAMSUNG_Android/
  can_mount=1
Volume(1): SAMSUNG Android
  Type: GProxyVolume (GProxyVolumeMonitorMTP)
  ids:
   unix-device: '/dev/bus/usb/001/017'
  activation_root=mtp://SAMSUNG_SAMSUNG_Android/
  can_mount=1
";
        let entries = parse_gio_portable_volumes(sample, Some(&gvfs));
        assert_eq!(
            entries.len(),
            2,
            "two distinct USB phones sharing an activation_root URI must NOT collapse into one"
        );
        assert_eq!(entries[0].device, "/dev/bus/usb/001/016");
        assert_eq!(entries[1].device, "/dev/bus/usb/001/017");
        assert_ne!(
            entries[0].object_path, entries[1].object_path,
            "colliding phones must have distinct object_path IDs"
        );
        assert_eq!(
            entries[0].object_path.as_deref(),
            Some("mtp://[usb:001,016]/")
        );
        assert_eq!(
            entries[1].object_path.as_deref(),
            Some("mtp://[usb:001,017]/")
        );
        assert!(is_gvfs_portable_uri(
            entries[0].object_path.as_deref().unwrap()
        ));
        assert!(is_gvfs_portable_uri(
            entries[1].object_path.as_deref().unwrap()
        ));
        assert_eq!(entries[0].mount_point.as_deref(), Some(usb16_mp.as_path()));
        assert_eq!(entries[1].mount_point.as_deref(), Some(usb17_mp.as_path()));

        // 3. One phone mounted, second phone unmounted: second must remain unmounted.
        let gvfs_one = unique_test_dir("identical-uri-one-mounted");
        let only16 = gvfs_one.join("mtp:host=[usb:001,016]");
        std::fs::create_dir_all(&only16).unwrap();
        let one_mounted = parse_gio_portable_volumes(sample, Some(&gvfs_one));
        assert_eq!(one_mounted.len(), 2);
        assert_eq!(one_mounted[0].mount_point.as_deref(), Some(only16.as_path()));
        assert!(
            one_mounted[1].mount_point.is_none(),
            "second unmounted identical-URI phone must remain unmounted"
        );

        let _ = std::fs::remove_dir_all(&gvfs_with_bare);
        let _ = std::fs::remove_dir_all(&gvfs);
        let _ = std::fs::remove_dir_all(&gvfs_one);
    }

    #[test]
    fn parse_usb_bus_dev_rejects_false_positives_and_accepts_valid_tokens() {
        // False positives must return None.
        assert_eq!(parse_usb_bus_dev_from_str("1,024"), None);
        assert_eq!(parse_usb_bus_dev_from_str("12,345 bytes"), None);
        assert_eq!(parse_usb_bus_dev_from_str("Device_1,2"), None);
        assert_eq!(parse_usb_bus_dev_from_str("foo001,016bar"), None);
        assert_eq!(parse_usb_bus_dev_from_str("Size: 100,200 bytes"), None);
        assert_eq!(parse_usb_bus_dev_from_str("000,016"), None);

        // Valid USB / MTP device identifiers must parse cleanly.
        assert_eq!(
            parse_usb_bus_dev_from_str("'001,016'"),
            Some(("001".to_owned(), "016".to_owned()))
        );
        assert_eq!(
            parse_usb_bus_dev_from_str("gio: mtp://SAMSUNG/: Unable to open MTP device '001,016'"),
            Some(("001".to_owned(), "016".to_owned()))
        );
        assert_eq!(
            parse_usb_bus_dev_from_str("/dev/bus/usb/001/016 (deleted)"),
            Some(("001".to_owned(), "016".to_owned()))
        );
        assert_eq!(
            parse_usb_bus_dev_from_str("mtp:host=%5Busb%3A001%2C016%5D"),
            Some(("001".to_owned(), "016".to_owned()))
        );
    }

    #[test]
    fn in_flight_refcount_tracks_duplicate_ops_and_cleans_up_on_channel_failure() {
        let map = Arc::new(Mutex::new(HashMap::new()));
        inc_in_flight(&map, "mtp://Pixel_8/");
        inc_in_flight(&map, "mtp://Pixel_8/");
        assert_eq!(map.lock().unwrap().get("mtp://Pixel_8/").copied(), Some(2));

        // Completing the first queued op must keep the object marked in-flight.
        dec_in_flight(&map, "mtp://Pixel_8/");
        assert_eq!(map.lock().unwrap().get("mtp://Pixel_8/").copied(), Some(1));

        // Completing the second removes it cleanly.
        dec_in_flight(&map, "mtp://Pixel_8/");
        assert!(!map.lock().unwrap().contains_key("mtp://Pixel_8/"));

        // Sending on a disconnected channel must decrement/remove immediately.
        let (tx, rx) = mpsc::channel::<DriveCommand>();
        drop(rx);
        let (_, ev_rx) = mpsc::channel::<DriveEvent>();
        let worker = DriveWorker {
            tx,
            rx: ev_rx,
            in_flight_objs: Arc::new(Mutex::new(HashMap::new())),
            completed_objs: Arc::new(Mutex::new(Vec::new())),
        };
        worker.mount("mtp://DeadChannel/".to_owned());
        assert!(
            worker
                .in_flight_objs
                .lock()
                .unwrap()
                .get("mtp://DeadChannel/")
                .copied()
                .unwrap_or(0)
                == 0,
            "failed tx.send must clean up in_flight_objs"
        );
    }

    #[test]
    fn run_command_with_timeout_caps_excessive_stdout_to_max_limit() {
        let mut cmd = Command::new("sh");
        // Emit ~400 KiB of 'a' bytes (> MAX_CMD_OUTPUT_BYTES = 256 KiB).
        cmd.args([
            "-c",
            "head -c 409600 /dev/zero | tr '\\0' 'a'",
        ]);
        let out = run_command_with_timeout(cmd, Duration::from_secs(5))
            .expect("capped output command should succeed");
        assert!(out.status.success());
        assert_eq!(
            out.stdout.len(),
            MAX_CMD_OUTPUT_BYTES,
            "stdout capture must be capped at MAX_CMD_OUTPUT_BYTES"
        );
    }

    #[test]
    fn auto_releases_idle_kde_kmtp_and_filters_transient_gvfsd_and_passive_wine() {
        use std::os::unix::fs::symlink;

        let root = unique_test_dir("auto-release-kmtp");
        let fake_proc = root.join("proc");
        let fake_gvfs = root.join("gvfs");
        let fake_mounts = root.join("mounts");
        std::fs::create_dir_all(&fake_proc).unwrap();
        std::fs::create_dir_all(&fake_gvfs).unwrap();
        std::fs::create_dir_all(&fake_mounts).unwrap();
        std::fs::write(fake_mounts.join("mtp.mount"), "[Mount]\nType=mtp\n").unwrap();

        let make_proc = |pid: &str, comm: &str, cmdline: &[u8], usb_fd: Option<&str>| {
            let pdir = fake_proc.join(pid);
            let fddir = pdir.join("fd");
            std::fs::create_dir_all(&fddir).unwrap();
            std::fs::write(pdir.join("comm"), format!("{comm}\n")).unwrap();
            std::fs::write(pdir.join("cmdline"), cmdline).unwrap();
            if let Some(target) = usb_fd {
                symlink(target, fddir.join("31")).unwrap();
            }
        };

        // Populate kiod6 (active lock), winedevice.exe (passive scanner), and transient gvfsd-mtp.
        make_proc("2829038", "kiod6", b"/usr/lib/kf6/kiod6\0", Some("/dev/bus/usb/001/018"));
        make_proc(
            "3129216",
            "winedevice.exe",
            b"C:\\windows\\system32\\winedevice.exe\0",
            Some("/dev/bus/usb/001/018"),
        );
        make_proc(
            "3308680",
            "gvfsd-mtp",
            b"/usr/lib/gvfsd-mtp --spawner :1.5\0",
            Some("/dev/bus/usb/001/018"),
        );

        // 1. Transient gvfsd-mtp must be excluded from holder detection.
        let holders = find_usb_device_holders_in(&fake_proc, "/dev/bus/usb/001/018", true);
        assert!(
            !holders.iter().any(|h| h.comm == "gvfsd-mtp"),
            "transient gvfsd-mtp must not be reported as a blocking user app"
        );
        assert!(holders.iter().any(|h| h.comm == "kiod6"));

        let busctl_log = root.join("busctl.log");
        let fake_busctl = root.join("fake-busctl");
        write_executable_script(
            &fake_busctl,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nrm -rf '{}'\nexit 0\n",
                busctl_log.display(),
                fake_proc.join("2829038").display()
            ),
        );

        let fake_gio = root.join("fake-gio");
        write_executable_script(
            &fake_gio,
            &format!(
                "#!/bin/sh\n\
                 if [ \"$1\" = \"mount\" ] && [ \"$2\" = \"-li\" ]; then\n\
                   printf 'Volume(0): SAMSUNG Android\\n  ids:\\n   unix-device: /dev/bus/usb/001/018\\n  activation_root=mtp://SAMSUNG_M34/\\n'\n\
                   exit 0\n\
                 fi\n\
                 if [ -d '{}' ]; then\n\
                   echo \"gio: mtp://SAMSUNG_M34/: Unable to open MTP device '001,018'\" >&2\n\
                   exit 2\n\
                 fi\n\
                 mkdir -p '{}'\n\
                 exit 0\n",
                fake_proc.join("2829038").display(),
                fake_gvfs.join("mtp:host=SAMSUNG_M34").display()
            ),
        );

        // 2. When an active `kioworker ... mtp.so` transfer is running, do NOT quit kiod6!
        make_proc(
            "3309000",
            "kioworker",
            b"/usr/lib/kf6/kioworker /usr/lib/qt6/plugins/kf6/kio/mtp.so mtp\0",
            None,
        );
        let err_active = mount_gvfs_portable_with(
            fake_gio.as_os_str(),
            Some(fake_busctl.as_os_str()),
            "mtp://SAMSUNG_M34/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &fake_proc,
            &fake_mounts,
            None,
            2,
            Duration::ZERO,
        )
        .unwrap_err();
        assert!(err_active.contains("kiod6"), "expected kiod6 busy error, got: {err_active}");
        assert!(
            !busctl_log.exists(),
            "must NOT quit kiod6 while an active kioworker mtp transfer is running"
        );

        // 3. Remove active kioworker -> idle kiod6 is gracefully released even with winedevice.exe still open, and retry mounts cleanly!
        std::fs::remove_dir_all(fake_proc.join("3309000")).unwrap();
        let (mp, label) = mount_gvfs_portable_with(
            fake_gio.as_os_str(),
            Some(fake_busctl.as_os_str()),
            "mtp://SAMSUNG_M34/",
            None,
            Some(&fake_gvfs),
            &fake_gvfs,
            &fake_proc,
            &fake_mounts,
            None,
            2,
            Duration::ZERO,
        )
        .expect("idle kiod6 should be released gracefully and retry should mount cleanly");
        assert_eq!(label, "SAMSUNG Android");
        assert_eq!(mp, fake_gvfs.join("mtp:host=SAMSUNG_M34"));
        let logged = std::fs::read_to_string(&busctl_log).unwrap();
        assert!(
            logged.contains("--user call org.kde.kmtpd5 /MainApplication org.qtproject.Qt.QCoreApplication quit"),
            "expected graceful org.kde.kmtpd5 quit call, got: {logged}"
        );

        // 4. Only passive winedevice.exe holding fd with no kiod6 -> unlock/MTP guidance, not Wine blame.
        let wine_only_err = translate_portable_mount_error_with_context(
            "SAMSUNG Android",
            "mtp://SAMSUNG_M34/",
            "Unable to open MTP device '001,018'",
            &[UsbDeviceHolder {
                pid: 3129216,
                comm: "winedevice.exe".to_owned(),
                cmdline: "C:\\windows\\system32\\winedevice.exe".to_owned(),
                device_path: "/dev/bus/usb/001/018".to_owned(),
            }],
            None,
            None,
        );
        assert!(
            wine_only_err.contains("unlock your phone"),
            "passive winedevice.exe alone should not mask locked-phone guidance: {wine_only_err}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn select_preferred_mount_point_handles_btrfs_subvolumes_and_bind_mounts() {
        // Btrfs with /var/log, /home, and / -> must pick "/" (never drop disk or duplicate root!)
        let chosen = select_preferred_mount_point(
            "/dev/nvme0n1p2",
            512_000_000_000,
            "btrfs",
            vec![
                PathBuf::from("/var/log"),
                PathBuf::from("/home"),
                PathBuf::from("/"),
            ],
        );
        assert_eq!(chosen, Some(PathBuf::from("/")));

        // Non-root volume with a skipped mount followed by a user mount -> picks visible mount.
        let chosen2 = select_preferred_mount_point(
            "/dev/sdb1",
            128_000_000_000,
            "btrfs",
            vec![
                PathBuf::from("/var/lib/containers"),
                PathBuf::from("/run/media/user/Data"),
            ],
        );
        assert_eq!(chosen2, Some(PathBuf::from("/run/media/user/Data")));

        // All-skipped mount points -> returns first so should_skip_partition filters it.
        let chosen3 = select_preferred_mount_point(
            "/dev/nvme0n1p1",
            512_000_000,
            "vfat",
            vec![PathBuf::from("/boot/efi"), PathBuf::from("/efi")],
        );
        assert_eq!(chosen3, Some(PathBuf::from("/boot/efi")));
    }

    #[test]
    fn percent_encode_uri_host_preserves_bracketed_usb_literal() {
        assert_eq!(percent_encode_uri_host("[usb:001,016]"), "[usb:001,016]");
        assert_eq!(percent_encode_uri_host("My Phone"), "My%20Phone");
        assert_eq!(percent_encode_uri_host("SAMSUNG_Android"), "SAMSUNG_Android");
    }

    #[test]
    fn passive_winedevice_never_crowds_out_real_usb_holders_and_exe_blocker_detected() {
        let root = unique_test_dir("blockers-wine-exe");
        let fake_proc = root.join("proc");
        std::fs::create_dir_all(&fake_proc).unwrap();

        // Populate MAX_MOUNT_BLOCKERS + 4 passive winedevice.exe PIDs plus 1 real kiod6 PID.
        for i in 0..(MAX_MOUNT_BLOCKERS + 4) {
            let pid_dir = fake_proc.join(format!("{}", 10000 + i));
            std::fs::create_dir_all(pid_dir.join("fd")).unwrap();
            std::fs::write(pid_dir.join("comm"), "winedevice.exe\n").unwrap();
            std::fs::write(
                pid_dir.join("cmdline"),
                b"C:\\windows\\system32\\winedevice.exe\0",
            )
            .unwrap();
            std::os::unix::fs::symlink("/dev/bus/usb/001/016", pid_dir.join("fd/5")).unwrap();
        }
        let real_pid_dir = fake_proc.join("99999");
        std::fs::create_dir_all(real_pid_dir.join("fd")).unwrap();
        std::fs::write(real_pid_dir.join("comm"), "kiod6\n").unwrap();
        std::fs::write(real_pid_dir.join("cmdline"), b"/usr/lib/kf6/kiod6\0").unwrap();
        std::os::unix::fs::symlink("/dev/bus/usb/001/016", real_pid_dir.join("fd/9")).unwrap();

        let holders = find_usb_device_holders_in(&fake_proc, "/dev/bus/usb/001/016", true);
        assert!(
            holders.iter().any(|h| h.comm == "kiod6" && h.pid == 99999),
            "passive winedevice.exe must never crowd out real USB holder kiod6: {holders:?}"
        );
        assert_eq!(
            holders[0].comm, "kiod6",
            "active holder should sort ahead of passive scanners"
        );

        // Verify /proc/<pid>/exe detection in find_mount_blockers_in
        let fake_mount = root.join("mnt_usb");
        std::fs::create_dir_all(&fake_mount).unwrap();
        let exe_pid_dir = fake_proc.join("55555");
        std::fs::create_dir_all(&exe_pid_dir).unwrap();
        std::fs::write(exe_pid_dir.join("comm"), "appimage\n").unwrap();
        std::os::unix::fs::symlink(fake_mount.join("run.AppImage"), exe_pid_dir.join("exe"))
            .unwrap();

        let blockers = find_mount_blockers_in(&fake_proc, &fake_mount, true);
        assert!(
            blockers
                .iter()
                .any(|b| b.contains("appimage (PID 55555)") && b.contains("running executable")),
            "expected /proc/<pid>/exe blocker, got: {blockers:?}"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn drive_entry_statvfs_refresh_and_decimal_volume_label() {
        assert_eq!(format_volume_size_label(1_000_000_000, true), "1.0 GB Volume");
        assert_eq!(format_volume_size_label(1_000_000_000, false), "953.7 MiB Volume");

        let mut local = DriveEntry {
            label: "Root (/)".to_owned(),
            mount_point: Some(PathBuf::from("/")),
            is_root: true,
            ..DriveEntry::default()
        };
        assert!(local.refresh_space_from_statvfs());
        assert!(local.disk_space.is_some());
        let info = local.disk_space_info().expect("local mount should have DiskSpaceInfo");
        assert_eq!(info.used_bytes(), info.total_bytes.saturating_sub(info.free_bytes));
        assert_eq!(
            info.reserved_bytes(),
            info.free_bytes.saturating_sub(info.available_bytes)
        );

        // Portable/GVFS drives must be skipped by cheap local statvfs refresh.
        let mut portable = DriveEntry {
            label: "Phone".to_owned(),
            mount_point: Some(PathBuf::from("/run/user/1000/gvfs/mtp:host=phone")),
            is_portable_device: true,
            ..DriveEntry::default()
        };
        assert!(!portable.refresh_space_from_statvfs());
    }

    #[test]
    fn drives_helper_parsers_filters_sorting_and_error_translation_edges() {
        assert_eq!(format_vendor_model("", ""), None);
        assert_eq!(format_vendor_model("", "SSD 990"), Some("SSD 990".to_owned()));
        assert_eq!(format_vendor_model("Samsung", ""), Some("Samsung".to_owned()));
        assert_eq!(format_vendor_model("ATA", "CT1000MX"), Some("CT1000MX".to_owned()));
        assert_eq!(
            format_vendor_model("Samsung", "Samsung T7"),
            Some("Samsung T7".to_owned())
        );
        assert_eq!(
            format_vendor_model("SanDisk", "Extreme Pro"),
            Some("SanDisk Extreme Pro".to_owned())
        );

        assert_eq!(base_block_device_name("/dev/nvme0n1p2"), Some("nvme0n1".to_owned()));
        assert_eq!(base_block_device_name("/dev/sda1"), Some("sda".to_owned()));
        assert_eq!(base_block_device_name("/dev/mmcblk0p1"), Some("mmcblk0".to_owned()));
        assert_eq!(base_block_device_name(""), None);

        assert!(should_skip_device("/dev/zram0", 1024));
        assert!(should_skip_device("/dev/loop0", 0));
        assert!(!should_skip_device("/dev/loop0", 4096));
        assert!(should_skip_partition("/dev/sda2", 100, "swap", None));
        assert!(should_skip_partition("/dev/sda1", 100, "vfat", Some(Path::new("/boot/efi"))));
        assert!(should_skip_partition("/dev/sda1", 100, "ext4", Some(Path::new("/var/lib"))));
        assert!(!should_skip_partition("/dev/sda1", 100, "ext4", Some(Path::new("/var/mnt/data"))));
        assert!(!should_skip_partition("/dev/sda1", 100, "ext4", Some(Path::new("/mnt/usb"))));

        assert_eq!(
            select_preferred_mount_point("/dev/sda1", 10, "btrfs", vec![]),
            None
        );
        assert_eq!(
            select_preferred_mount_point(
                "/dev/sda1",
                10,
                "btrfs",
                vec![PathBuf::from("/var/log"), PathBuf::from("/")]
            ),
            Some(PathBuf::from("/"))
        );
        assert_eq!(
            select_preferred_mount_point(
                "/dev/sda1",
                10,
                "btrfs",
                vec![PathBuf::from("/boot"), PathBuf::from("/mnt/data")]
            ),
            Some(PathBuf::from("/mnt/data"))
        );
        assert_eq!(
            select_preferred_mount_point(
                "/dev/sda1",
                10,
                "ext4",
                vec![PathBuf::from("/boot")]
            ),
            Some(PathBuf::from("/boot"))
        );

        let mut list = vec![
            DriveEntry { label: "Internal".into(), ..DriveEntry::default() },
            DriveEntry { label: "USB Mounted".into(), removable: true, mount_point: Some(PathBuf::from("/mnt/u")), ..DriveEntry::default() },
            DriveEntry { label: "USB Unmounted".into(), removable: true, ..DriveEntry::default() },
            DriveEntry { label: "Root".into(), is_root: true, mount_point: Some(PathBuf::from("/")), ..DriveEntry::default() },
        ];
        sort_drives(&mut list);
        let labels: Vec<&str> = list.iter().map(|d| d.label.as_str()).collect();
        assert_eq!(labels, vec!["Root", "USB Mounted", "USB Unmounted", "Internal"]);

        assert_eq!(
            uri_scheme_and_authority("MTP://Google_Pixel/dir?a=1#frag"),
            Some(("mtp".to_owned(), "Google_Pixel".to_owned()))
        );
        assert_eq!(uri_scheme_and_authority("no-scheme"), None);
        assert_eq!(split_authority_host_port("[usb:001,016]:80"), ("[usb:001,016]".to_owned(), Some("80".to_owned())));
        assert_eq!(split_authority_host_port("[usb:001,016]"), ("[usb:001,016]".to_owned(), None));
        assert_eq!(split_authority_host_port("host:22"), ("host".to_owned(), Some("22".to_owned())));
        assert_eq!(
            parse_gvfs_mount_params("host=[usb:001,016],user=alice,extra,k=v"),
            vec![
                ("host".to_owned(), "[usb:001,016]".to_owned()),
                ("user".to_owned(), "alice,extra".to_owned()),
                ("k".to_owned(), "v".to_owned()),
            ]
        );
        assert_eq!(strip_synthetic_usb_fragment("mtp://Phone/#usb=001,004"), "mtp://Phone/");
        assert_eq!(strip_synthetic_usb_fragment("mtp://Phone/#keep"), "mtp://Phone/#keep");
        assert_eq!(fallback_label_for_uri("mtp://My_Phone/#usb=001,004"), "My Phone");

        assert!(translate_drive_error("AlreadyMounted", "mount").contains("already mounted"));
        assert!(translate_drive_error("DeviceBusy", "unmount").contains("busy"));
        assert!(translate_drive_error("NotAuthorized", "mount").contains("Not authorized"));
        assert!(translate_drive_error("NotMounted", "unmount").contains("not currently mounted"));
        assert_eq!(translate_drive_error("", "eject"), "eject failed.");
        assert_eq!(translate_drive_error("boom", "eject"), "eject failed: boom");

        assert!(translate_portable_mount_error_with_context("P", "mtp://x/", "", &[], Some("no gvfs"), None).contains("no gvfs"));
        assert!(translate_portable_mount_error_with_context("P", "afc://x/", "", &[], None, Some("gvfs-afc")).contains("gvfs-afc"));
        assert!(translate_portable_mount_error_with_context("P", "gphoto2://x/", "location is not mountable", &[], None, None).contains("gvfs-gphoto2"));
        assert!(translate_portable_mount_error_with_context("P", "mtp://x/", "operation timed out", &[], None, None).contains("Timed out"));
        assert!(translate_portable_mount_error_with_context("P", "afc://x/", "device locked", &[], None, None).contains("Trust This Computer"));
        assert!(translate_portable_mount_error_with_context("P", "gphoto2://x/", "cannot open", &[], None, None).contains("PTP / Camera"));
        assert!(translate_portable_mount_error_with_context("P", "mtp://x/", "libmtp", &[], None, None).contains("File Transfer"));
        assert!(translate_portable_mount_error_with_context("P", "mtp://x/", "", &[], None, None).contains("Could not mount P"));
        assert!(translate_portable_mount_error_with_context("P", "mtp://x/", "weird err", &[], None, None).contains("weird err"));

        assert_eq!(
            parse_udisksctl_mount_output("Mounted /dev/sdb1 at /run/media/u/My USB.\n"),
            Some(PathBuf::from("/run/media/u/My USB"))
        );
        assert_eq!(parse_udisksctl_mount_output("nothing here"), None);
    }
}
} // mod unix_impl

#[cfg(unix)]
pub use unix_impl::*;

#[cfg(not(unix))]
mod win_impl {
    use std::path::PathBuf;
    use std::sync::mpsc::{self, Receiver, Sender};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::Duration;

    use crate::fs_ops;

    const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_secs(2);
    const SEM_FAILCRITICALERRORS: u32 = 0x0001;
    const SEM_NOOPENFILEERRORBOX: u32 = 0x8000;
    const DRIVE_NO_ROOT_DIR: u32 = 1;
    const DRIVE_REMOVABLE: u32 = 2;
    const DRIVE_REMOTE: u32 = 4;
    const DRIVE_CDROM: u32 = 5;
    const FILE_READ_ONLY_VOLUME: u32 = 0x0008_0000;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    const FILE_SHARE_WRITE: u32 = 0x0000_0002;
    const OPEN_EXISTING: u32 = 3;
    const INVALID_HANDLE_VALUE: isize = -1;
    // CTL_CODE(IOCTL_STORAGE_BASE = 0x2d, 0x0202, METHOD_BUFFERED = 0, FILE_READ_ACCESS = 1)
    const IOCTL_STORAGE_EJECT_MEDIA: u32 = 0x002D_4808;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(lp_root_path_name: *const u16) -> u32;
        fn GetVolumeInformationW(
            lp_root_path_name: *const u16,
            lp_volume_name_buffer: *mut u16,
            n_volume_name_size: u32,
            lp_volume_serial_number: *mut u32,
            lp_maximum_component_length: *mut u32,
            lp_file_system_flags: *mut u32,
            lp_file_system_name_buffer: *mut u16,
            n_file_system_name_size: u32,
        ) -> i32;
        fn GetDiskFreeSpaceExW(
            lp_directory_name: *const u16,
            lp_free_bytes_available_to_caller: *mut u64,
            lp_total_number_of_bytes: *mut u64,
            lp_total_number_of_free_bytes: *mut u64,
        ) -> i32;
        fn SetThreadErrorMode(dw_new_mode: u32, lp_old_mode: *mut u32) -> i32;
        fn CreateFileW(
            lp_file_name: *const u16,
            dw_desired_access: u32,
            dw_share_mode: u32,
            lp_security_attributes: *mut std::ffi::c_void,
            dw_creation_disposition: u32,
            dw_flags_and_attributes: u32,
            h_template_file: isize,
        ) -> isize;
        fn DeviceIoControl(
            h_device: isize,
            dw_io_control_code: u32,
            lp_in_buffer: *const std::ffi::c_void,
            n_in_buffer_size: u32,
            lp_out_buffer: *mut std::ffi::c_void,
            n_out_buffer_size: u32,
            lp_bytes_returned: *mut u32,
            lp_overlapped: *mut std::ffi::c_void,
        ) -> i32;
        fn CloseHandle(h_object: isize) -> i32;
    }

    struct ThreadErrorModeGuard(Option<u32>);

    impl ThreadErrorModeGuard {
        fn suppress_media_errors() -> Self {
            let mut old_mode: u32 = 0;
            // SAFETY: Valid output pointer; modifies only the current thread's error mode.
            let ok = unsafe {
                SetThreadErrorMode(SEM_FAILCRITICALERRORS | SEM_NOOPENFILEERRORBOX, &mut old_mode)
            };
            Self((ok != 0).then_some(old_mode))
        }
    }

    impl Drop for ThreadErrorModeGuard {
        fn drop(&mut self) {
            if let Some(old) = self.0 {
                // SAFETY: Restores the previous thread error mode obtained from SetThreadErrorMode.
                unsafe {
                    let _ = SetThreadErrorMode(old, std::ptr::null_mut());
                }
            }
        }
    }

    struct HandleGuard(isize);

    impl Drop for HandleGuard {
        fn drop(&mut self) {
            if self.0 != 0 && self.0 != INVALID_HANDLE_VALUE {
                // SAFETY: `self.0` is a valid Win32 handle owned solely by this guard.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn decode_wide_nul(buf: &[u16]) -> String {
        let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
        String::from_utf16_lossy(&buf[..len]).trim().to_owned()
    }

    fn system_drive_letter() -> u8 {
        std::env::var("SystemDrive")
            .ok()
            .and_then(|s| s.trim().bytes().next())
            .filter(|b| b.is_ascii_alphabetic())
            .map(|b| b.to_ascii_uppercase())
            .unwrap_or(b'C')
    }

    fn parse_drive_letter(object_path: &str) -> Option<u8> {
        let bytes = object_path.trim().as_bytes();
        if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
            Some(bytes[0].to_ascii_uppercase())
        } else {
            None
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct DriveEntry {
        pub object_path: Option<String>,
        pub drive_object_path: Option<String>,
        pub gvfs_uri: Option<String>,
        pub label: String,
        pub device: String,
        pub fs_type: String,
        pub mount_options: String,
        pub model: Option<String>,
        pub uuid: Option<String>,
        pub size: u64,
        pub mount_point: Option<PathBuf>,
        pub disk_space: Option<fs_ops::DiskSpace>,
        pub inodes_total: Option<u64>,
        pub inodes_free: Option<u64>,
        pub removable: bool,
        pub is_portable_device: bool,
        pub can_power_off: bool,
        pub read_only: bool,
        pub is_root: bool,
    }

    impl DriveEntry {
        pub fn is_gvfs_mounted_without_fuse(&self) -> bool {
            false
        }

        pub fn can_unmount(&self) -> bool {
            !self.is_root
                && self.removable
                && self.object_path.is_some()
                && self.mount_point.is_some()
        }

        pub fn disk_space_info(&self) -> Option<fs_ops::DiskSpaceInfo> {
            if self.fs_type != "Network"
                && let Some(mp) = self.mount_point.as_deref()
                && let Some(info) = fs_ops::disk_space_info_for_path(mp)
            {
                return Some(info);
            }
            self.disk_space.map(|ds| {
                fs_ops::DiskSpaceInfo::from_counts(
                    ds.total_bytes,
                    ds.available_bytes,
                    ds.available_bytes,
                )
            })
        }
    }

    pub fn format_volume_size_label(size: u64, decimal: bool) -> String {
        format!("{} Volume", fs_ops::format_size_with_format(size, decimal))
    }

    pub fn is_gvfs_portable_uri(s: &str) -> bool {
        let lower = s.trim().to_ascii_lowercase();
        lower.starts_with("mtp://")
            || lower.starts_with("gphoto2://")
            || lower.starts_with("afc://")
    }

    pub fn gvfs_environment_warning() -> Option<String> {
        None
    }

    pub enum DriveCommand {
        Refresh,
        RefreshSpace,
        Unmount { object_path: String },
    }

    pub enum DriveEvent {
        Updated(Vec<DriveEntry>),
        Mounted {
            mount_point: PathBuf,
            label: String,
        },
        Unmounted {
            label: String,
        },
        PoweredOff {
            label: String,
        },
        Busy {
            object_path: String,
            drive_object_path: Option<String>,
            label: String,
            mount_point: PathBuf,
            blockers: Vec<String>,
            is_power_off: bool,
        },
        Error(String),
    }

    pub struct DriveWorker {
        tx: Sender<DriveCommand>,
        rx: Receiver<DriveEvent>,
        completed_objs: Arc<Mutex<Vec<String>>>,
    }

    fn scan_windows_drives() -> (u32, Vec<DriveEntry>) {
        let _err_guard = ThreadErrorModeGuard::suppress_media_errors();
        // SAFETY: No pointers or preconditions for GetLogicalDrives.
        let mask = unsafe { GetLogicalDrives() };
        let sys_letter = system_drive_letter();
        let mut out = Vec::new();

        for idx in 0..26u8 {
            if (mask & (1u32 << idx)) == 0 {
                continue;
            }
            let letter = b'A' + idx;
            let root_str = format!("{}:\\", letter as char);
            let root_w = to_wide_nul(&root_str);
            // SAFETY: `root_w` is a valid NUL-terminated UTF-16 drive root string.
            let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
            if dtype == 0 || dtype == DRIVE_NO_ROOT_DIR {
                continue;
            }

            let is_root = letter == sys_letter;
            let removable = matches!(dtype, DRIVE_REMOVABLE | DRIVE_CDROM);
            let root = PathBuf::from(&root_str);

            // Avoid blocking network probes on disconnected DRIVE_REMOTE shares.
            if dtype == DRIVE_REMOTE {
                out.push(DriveEntry {
                    object_path: Some(root_str.clone()),
                    label: format!("Network Drive ({}:)", letter as char),
                    device: root_str,
                    fs_type: "Network".to_owned(),
                    mount_point: Some(root),
                    removable: false,
                    is_root: false,
                    ..DriveEntry::default()
                });
                continue;
            }

            let mut vol_name = [0u16; 261];
            let mut fs_name = [0u16; 64];
            let mut serial: u32 = 0;
            let mut max_comp: u32 = 0;
            let mut fs_flags: u32 = 0;
            // SAFETY: Valid NUL-terminated UTF-16 root and properly sized output buffers.
            let vol_ok = unsafe {
                GetVolumeInformationW(
                    root_w.as_ptr(),
                    vol_name.as_mut_ptr(),
                    vol_name.len() as u32,
                    &mut serial,
                    &mut max_comp,
                    &mut fs_flags,
                    fs_name.as_mut_ptr(),
                    fs_name.len() as u32,
                )
            } != 0;

            // Skip empty optical/card-reader slots without blocking.
            if !vol_ok && removable {
                continue;
            }

            let mut avail_bytes: u64 = 0;
            let mut total_bytes: u64 = 0;
            let mut free_bytes: u64 = 0;
            // SAFETY: Valid NUL-terminated UTF-16 root and valid u64 output pointers.
            let space_ok = unsafe {
                GetDiskFreeSpaceExW(
                    root_w.as_ptr(),
                    &mut avail_bytes,
                    &mut total_bytes,
                    &mut free_bytes,
                )
            } != 0;

            let raw_label = if vol_ok {
                decode_wide_nul(&vol_name)
            } else {
                String::new()
            };
            let label = if !raw_label.is_empty() {
                format!("{raw_label} ({}:)", letter as char)
            } else if is_root {
                format!("Local Disk ({}:)", letter as char)
            } else if dtype == DRIVE_CDROM {
                format!("Optical Drive ({}:)", letter as char)
            } else if dtype == DRIVE_REMOVABLE {
                format!("Removable Drive ({}:)", letter as char)
            } else {
                format!("Local Disk ({}:)", letter as char)
            };

            let fs_type = if vol_ok {
                decode_wide_nul(&fs_name)
            } else {
                String::new()
            };
            let uuid = (vol_ok && serial != 0)
                .then(|| format!("{:04X}-{:04X}", serial >> 16, serial & 0xFFFF));
            let disk_space = space_ok.then_some(fs_ops::DiskSpace {
                total_bytes,
                available_bytes: avail_bytes,
            });

            out.push(DriveEntry {
                object_path: Some(root_str.clone()),
                label,
                device: root_str,
                fs_type,
                uuid,
                size: if space_ok { total_bytes } else { 0 },
                mount_point: Some(root),
                disk_space,
                removable,
                read_only: vol_ok && (fs_flags & FILE_READ_ONLY_VOLUME) != 0,
                is_root,
                ..DriveEntry::default()
            });
        }

        (mask, out)
    }

    fn eject_windows_drive(object_path: &str, cached_label: Option<&str>) -> Result<String, String> {
        let _err_guard = ThreadErrorModeGuard::suppress_media_errors();
        let letter = parse_drive_letter(object_path)
            .ok_or_else(|| format!("Invalid Windows drive path: {object_path}"))?;
        let label = cached_label
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Drive ({}:)", letter as char));
        if letter == system_drive_letter() {
            return Err(format!("Cannot eject system drive {label}"));
        }

        let root_w = to_wide_nul(&format!("{}:\\", letter as char));
        // SAFETY: Valid NUL-terminated UTF-16 drive root string.
        let dtype = unsafe { GetDriveTypeW(root_w.as_ptr()) };
        if !matches!(dtype, DRIVE_REMOVABLE | DRIVE_CDROM) {
            return Err(format!("{label} is not a removable or optical drive"));
        }

        let dev_path_w = to_wide_nul(&format!(r"\\.\{}:", letter as char));
        // SAFETY: Valid NUL-terminated UTF-16 volume device path.
        let raw_handle = unsafe {
            CreateFileW(
                dev_path_w.as_ptr(),
                GENERIC_READ,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null_mut(),
                OPEN_EXISTING,
                0,
                0,
            )
        };
        if raw_handle == INVALID_HANDLE_VALUE || raw_handle == 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("Failed to open {label} for eject: {err}"));
        }
        let handle = HandleGuard(raw_handle);

        let mut bytes_returned: u32 = 0;
        // SAFETY: `handle.0` is an open volume handle and `bytes_returned` is a valid output ptr.
        let ok = unsafe {
            DeviceIoControl(
                handle.0,
                IOCTL_STORAGE_EJECT_MEDIA,
                std::ptr::null(),
                0,
                std::ptr::null_mut(),
                0,
                &mut bytes_returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(format!("Failed to eject {label}: {err}"));
        }
        Ok(label)
    }

    impl DriveWorker {
        pub fn spawn(repaint_ctx: egui::Context) -> Self {
            let (tx, cmd_rx) = mpsc::channel::<DriveCommand>();
            let (ev_tx, rx) = mpsc::channel::<DriveEvent>();
            let completed_objs = Arc::new(Mutex::new(Vec::new()));
            let worker_completed = Arc::clone(&completed_objs);

            let _ = thread::Builder::new()
                .name("nautix-drives-win".to_owned())
                .spawn(move || {
                    let (mut last_mask, initial) = scan_windows_drives();
                    let mut last_drives = initial.clone();
                    let _ = ev_tx.send(DriveEvent::Updated(initial));
                    repaint_ctx.request_repaint();

                    loop {
                        match cmd_rx.recv_timeout(HOTPLUG_POLL_INTERVAL) {
                            Ok(DriveCommand::Refresh) | Ok(DriveCommand::RefreshSpace) => {
                                let (mask, drives) = scan_windows_drives();
                                last_mask = mask;
                                last_drives = drives.clone();
                                let _ = ev_tx.send(DriveEvent::Updated(drives));
                                repaint_ctx.request_repaint();
                            }
                            Ok(DriveCommand::Unmount { object_path }) => {
                                let cached_label = last_drives
                                    .iter()
                                    .find(|d| d.object_path.as_deref() == Some(&object_path))
                                    .map(|d| d.label.clone());
                                match eject_windows_drive(&object_path, cached_label.as_deref()) {
                                    Ok(label) => {
                                        let (mask, drives) = scan_windows_drives();
                                        last_mask = mask;
                                        last_drives = drives.clone();
                                        let _ = ev_tx.send(DriveEvent::Updated(drives));
                                        let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                    }
                                    Err(err) => {
                                        let _ = ev_tx.send(DriveEvent::Error(err));
                                    }
                                }
                                if let Ok(mut done) = worker_completed.lock() {
                                    done.push(object_path);
                                }
                                repaint_ctx.request_repaint();
                            }
                            Err(mpsc::RecvTimeoutError::Timeout) => {
                                // SAFETY: No pointers or preconditions for GetLogicalDrives.
                                let mask = unsafe { GetLogicalDrives() };
                                if mask != last_mask {
                                    let (fresh_mask, drives) = scan_windows_drives();
                                    last_mask = fresh_mask;
                                    last_drives = drives.clone();
                                    let _ = ev_tx.send(DriveEvent::Updated(drives));
                                    repaint_ctx.request_repaint();
                                }
                            }
                            Err(mpsc::RecvTimeoutError::Disconnected) => break,
                        }
                    }
                });

            Self {
                tx,
                rx,
                completed_objs,
            }
        }

        pub fn refresh(&self) {
            let _ = self.tx.send(DriveCommand::Refresh);
        }

        pub fn refresh_space(&self) {
            let _ = self.tx.send(DriveCommand::RefreshSpace);
        }

        pub fn mount(&self, _object_path: String) {}

        pub fn unmount(&self, object_path: String) {
            let _ = self.tx.send(DriveCommand::Unmount { object_path });
        }

        pub fn force_unmount(&self, object_path: String) {
            let _ = self.tx.send(DriveCommand::Unmount { object_path });
        }

        pub fn power_off(&self, _fs_object_path: String, _drive_object_path: String) {}
        pub fn force_power_off(&self, _fs_object_path: String, _drive_object_path: String) {}

        pub fn drain(&self) -> Vec<DriveEvent> {
            let mut out = Vec::new();
            while let Ok(ev) = self.rx.try_recv() {
                out.push(ev);
            }
            out
        }

        pub fn drain_completed_object_paths(&self) -> Vec<String> {
            self.completed_objs
                .lock()
                .map(|mut g| std::mem::take(&mut *g))
                .unwrap_or_default()
        }
    }
}

#[cfg(not(unix))]
pub use win_impl::*;
