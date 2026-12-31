use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread;
use std::time::Duration;

use crate::fs_ops;

const HOTPLUG_POLL_INTERVAL: Duration = Duration::from_secs(2);
const MAX_MOUNT_BLOCKERS: usize = 8;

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

pub enum DriveCommand {
    Refresh,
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
                                    if is_gvfs_portable_uri(&object_path) {
                                        match mount_gvfs_portable(&object_path) {
                                            Ok((mp, label)) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(udisks.as_ref());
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
                                    } else if let Some(u) = udisks.as_ref() {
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
                                    if is_gvfs_portable_uri(&object_path) {
                                        match unmount_gvfs_portable(&object_path) {
                                            Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(udisks.as_ref());
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                            }
                                            Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(unmount_object(
                                            u,
                                            &object_path,
                                            false,
                                        )) {
                                            UnmountOutcome::Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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
                                                    object_path,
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
                                DriveCommand::ForceUnmount { object_path } => {
                                    if is_gvfs_portable_uri(&object_path) {
                                        match unmount_gvfs_portable(&object_path) {
                                            Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(udisks.as_ref());
                                                let _ = ev_tx.send(DriveEvent::Updated(list));
                                                let _ = ev_tx.send(DriveEvent::Unmounted { label });
                                            }
                                            Err(err) => {
                                                let _ = ev_tx.send(DriveEvent::Error(err));
                                            }
                                        }
                                    } else if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(unmount_object(
                                            u,
                                            &object_path,
                                            true,
                                        )) {
                                            UnmountOutcome::Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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
                                            false,
                                        )) {
                                            PowerOffOutcome::Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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
                                                    object_path: fs_object_path,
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
                                }
                                DriveCommand::ForcePowerOff {
                                    fs_object_path,
                                    drive_object_path,
                                } => {
                                    if let Some(u) = udisks.as_ref() {
                                        match pollster::block_on(power_off_object(
                                            u,
                                            &fs_object_path,
                                            &drive_object_path,
                                            true,
                                        )) {
                                            PowerOffOutcome::Ok(label) => {
                                                last_fp = storage_fingerprint();
                                                let list = scan_drives(Some(u));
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

    pub fn force_unmount(&self, object_path: String) {
        let _ = self.tx.send(DriveCommand::ForceUnmount { object_path });
    }

    pub fn power_off(&self, fs_object_path: String, drive_object_path: String) {
        let _ = self.tx.send(DriveCommand::PowerOff {
            fs_object_path,
            drive_object_path,
        });
    }

    pub fn force_power_off(&self, fs_object_path: String, drive_object_path: String) {
        let _ = self.tx.send(DriveCommand::ForcePowerOff {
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
    let mut drives = if let Some(u) = udisks
        && let Ok(list) = pollster::block_on(enumerate_udisks(u))
        && !list.is_empty()
    {
        list
    } else {
        // Fallback to /proc/mounts when UDisks2 is unavailable.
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
    };

    // Append connected portable USB devices (Android MTP phones, PTP cameras, iOS AFC) via GVFS.
    for portable in scan_gvfs_portable_devices() {
        let already_present = drives.iter().any(|d| {
            (portable.gvfs_uri.is_some() && d.gvfs_uri == portable.gvfs_uri)
                || (portable.mount_point.is_some() && d.mount_point == portable.mount_point)
        });
        if !already_present {
            drives.push(portable);
        }
    }

    sort_drives(&mut drives);
    drives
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

fn gvfs_runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        return Some(PathBuf::from(dir).join("gvfs"));
    }
    // SAFETY: `geteuid` is always safe to call and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let fallback = PathBuf::from(format!("/run/user/{uid}/gvfs"));
    if fallback.is_dir() {
        Some(fallback)
    } else {
        None
    }
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
) -> Result<std::process::Output, String> {
    use std::io::Read;

    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to spawn command: {e}"))?;

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = out_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(ref mut p) = err_pipe {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = out_handle.join();
                    let _ = err_handle.join();
                    return Err("Operation timed out".to_owned());
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = out_handle.join();
                let _ = err_handle.join();
                return Err(format!("Failed waiting on command: {e}"));
            }
        }
    };

    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn uri_scheme_and_authority(uri: &str) -> Option<(String, String)> {
    let (scheme, rest) = uri.trim().split_once("://")?;
    let auth = rest.split('/').next().unwrap_or("").trim();
    if scheme.is_empty() || auth.is_empty() {
        return None;
    }
    Some((scheme.to_ascii_lowercase(), auth.to_owned()))
}

/// Resolves a GVFS portable URI (e.g. `mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/`)
/// to its mounted FUSE path inside `$XDG_RUNTIME_DIR/gvfs` (e.g. `mtp:host=...`).
fn resolve_gvfs_mount_path(uri: &str, gvfs_dir: Option<&Path>) -> Option<PathBuf> {
    let dir = gvfs_dir?;
    let (scheme, authority) = uri_scheme_and_authority(uri)?;
    let auth_decoded = crate::trash_ops::percent_decode(&authority).to_ascii_lowercase();
    let auth_lower = authority.to_ascii_lowercase();
    let prefix = format!("{scheme}:");

    let Ok(rd) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut same_scheme_candidates = Vec::new();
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
        if !lower.starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        let params = &name[prefix.len()..];
        let mut host_val: Option<String> = None;
        for kv in params.split(',') {
            if let Some((k, v)) = kv.split_once('=')
                && k.eq_ignore_ascii_case("host")
            {
                host_val = Some(v.to_owned());
                break;
            }
        }
        if let Some(raw_host) = host_val {
            let raw_lower = raw_host.to_ascii_lowercase();
            let dec_lower = crate::trash_ops::percent_decode(&raw_host).to_ascii_lowercase();
            if raw_lower == auth_lower
                || dec_lower == auth_decoded
                || raw_lower == auth_decoded
                || dec_lower == auth_lower
            {
                return Some(path);
            }
        }
        same_scheme_candidates.push(path);
    }

    // If exactly one GVFS mount exists for this scheme (common when MTP mounts by `[usb:bus,dev]`),
    // use it directly.
    if same_scheme_candidates.len() == 1 {
        return same_scheme_candidates.into_iter().next();
    }
    None
}

/// Parses `gio mount -li` output to discover connected MTP / PTP / AFC portable devices
/// (both unmounted and mounted).
pub fn parse_gio_portable_volumes(output: &str, gvfs_dir: Option<&Path>) -> Vec<DriveEntry> {
    #[derive(Default)]
    struct RawVol {
        name: String,
        kind_type: String,
        unix_device: String,
        uri: String,
        mount_uri: String,
        has_nested_mount: bool,
    }

    fn flush_vol(v: RawVol, gvfs_dir: Option<&Path>, out: &mut Vec<DriveEntry>) {
        let effective_uri = if !v.mount_uri.is_empty() && is_gvfs_portable_uri(&v.mount_uri) {
            v.mount_uri
        } else if !v.uri.is_empty() && is_gvfs_portable_uri(&v.uri) {
            v.uri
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
        let mount_point = resolve_gvfs_mount_path(&effective_uri, gvfs_dir);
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
        let mount_options = if mount_point.is_some() || v.has_nested_mount {
            format!("gvfs,{proto}")
        } else {
            String::new()
        };

        // Avoid duplicates when both a Volume(...) and a standalone Mount(...) appear for the same URI.
        if let Some(existing) = out
            .iter_mut()
            .find(|e| e.gvfs_uri.as_deref() == Some(effective_uri.as_str()))
        {
            if existing.mount_point.is_none() && mount_point.is_some() {
                existing.mount_point = mount_point;
                existing.disk_space = disk_space;
                existing.size = size;
            }
            if existing.device.starts_with("mtp://") && !device.starts_with("mtp://") {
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
            if let Some((_, rest)) = trimmed.split_once("):")
                && (trimmed.starts_with("Volume(") || trimmed.starts_with("Mount("))
            {
                current = Some(RawVol {
                    name: rest.trim().to_owned(),
                    ..Default::default()
                });
            }
            continue;
        }

        let Some(ref mut vol) = current else {
            continue;
        };

        if trimmed.starts_with("Mount(") && trimmed.contains("):") {
            vol.has_nested_mount = true;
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
            if let Some((_, params)) = name.split_once(':') {
                for kv in params.split(',') {
                    if let Some((k, v)) = kv.split_once('=')
                        && k.eq_ignore_ascii_case("host")
                    {
                        host = crate::trash_ops::percent_decode(v);
                        break;
                    }
                }
            }
            let uri = if host.is_empty() {
                format!("{scheme}://{name}/")
            } else {
                format!("{scheme}://{host}/")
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

fn scan_gvfs_portable_devices() -> Vec<DriveEntry> {
    let gvfs_dir = gvfs_runtime_dir();
    let mut cmd = Command::new("gio");
    cmd.env("LC_ALL", "C").args(["mount", "-li"]);
    let stdout = match run_command_with_timeout(cmd, Duration::from_secs(3)) {
        Ok(out) if out.status.success() => String::from_utf8_lossy(&out.stdout).into_owned(),
        _ => String::new(),
    };
    parse_gio_portable_volumes(&stdout, gvfs_dir.as_deref())
}

pub fn translate_portable_mount_error(label: &str, raw: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if lower.contains("busy") || lower.contains("claim") || lower.contains("in use") {
        return format!(
            "{label} is busy — close other apps accessing the phone (e.g. another file manager or adb) and try again."
        );
    }
    if lower.contains("unable to open mtp")
        || lower.contains("no storage")
        || lower.contains("not authorized")
        || lower.contains("permission")
        || lower.contains("locked")
        || lower.contains("libmtp")
        || lower.contains("cannot open")
    {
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
        format!("Could not mount {label}: {detail} (ensure phone is unlocked in File Transfer / MTP mode)")
    }
}

fn label_for_portable_uri(uri: &str) -> String {
    for d in scan_gvfs_portable_devices() {
        if d.gvfs_uri.as_deref() == Some(uri) {
            return d.label;
        }
    }
    uri_scheme_and_authority(uri)
        .map(|(_, a)| crate::trash_ops::percent_decode(&a).replace('_', " "))
        .unwrap_or_else(|| uri.to_owned())
}

fn mount_gvfs_portable(uri: &str) -> Result<(PathBuf, String), String> {
    let label = label_for_portable_uri(uri);
    let gvfs_dir = gvfs_runtime_dir();

    if let Some(mp) = resolve_gvfs_mount_path(uri, gvfs_dir.as_deref()) {
        return Ok((mp, label));
    }

    let mut cmd = Command::new("gio");
    cmd.env("LC_ALL", "C").args(["mount", "--", uri]);
    let output = run_command_with_timeout(cmd, Duration::from_secs(12))
        .map_err(|e| translate_portable_mount_error(&label, &e))?;

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let combined = format!("{stderr} {stdout}");
    if !output.status.success() && !combined.to_ascii_lowercase().contains("already mounted") {
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        return Err(translate_portable_mount_error(&label, detail));
    }

    // Poll briefly while gvfsd-fuse exposes the newly mounted directory under $XDG_RUNTIME_DIR/gvfs.
    for _ in 0..20 {
        if let Some(mp) = resolve_gvfs_mount_path(uri, gvfs_dir.as_deref()) {
            return Ok((mp, label));
        }
        thread::sleep(Duration::from_millis(100));
    }

    Err(format!(
        "Mounted {label}, but GVFS FUSE mount folder did not appear in /run/user/gvfs — ensure gvfs-mtp and gvfsd-fuse are running."
    ))
}

fn unmount_gvfs_portable(uri: &str) -> Result<String, String> {
    let label = label_for_portable_uri(uri);
    let mut cmd = Command::new("gio");
    cmd.env("LC_ALL", "C").args(["mount", "-u", "--", uri]);
    let output = run_command_with_timeout(cmd, Duration::from_secs(10))
        .map_err(|e| format!("Failed to unmount {label}: {e}"))?;
    if output.status.success() {
        Ok(label)
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        if detail.to_ascii_lowercase().contains("not mounted") {
            Ok(label)
        } else {
            Err(translate_drive_error(detail, "unmount"))
        }
    }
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
            format!("{} Volume", fs_ops::format_size(size))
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
    if mount_point.as_os_str().is_empty() {
        return Vec::new();
    }
    let canon_mp = std::fs::canonicalize(mount_point).unwrap_or_else(|_| mount_point.to_path_buf());
    let my_pid = std::process::id();

    let Ok(proc_entries) = std::fs::read_dir("/proc") else {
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

        // Check /proc/<pid>/cwd
        if let Ok(cwd) = std::fs::read_link(pid_dir.join("cwd"))
            && (cwd.starts_with(&canon_mp) || cwd.starts_with(mount_point))
        {
            let desc = format!("{comm} (PID {pid}) — working directory");
            if seen.insert(desc.clone()) {
                blockers.push(desc);
                if blockers.len() >= MAX_MOUNT_BLOCKERS {
                    break;
                }
            }
        }

        // Check /proc/<pid>/fd/*
        let Ok(fds) = std::fs::read_dir(pid_dir.join("fd")) else {
            continue;
        };
        for fd_entry in fds.flatten() {
            if blockers.len() >= MAX_MOUNT_BLOCKERS {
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
    let output = Command::new("udisksctl")
        .env("LC_ALL", "C")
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

fn udisksctl_unmount(device: &str, force: bool) -> Result<(), String> {
    let mut cmd = Command::new("udisksctl");
    cmd.env("LC_ALL", "C").args(["unmount", "-b", device]);
    if force {
        cmd.arg("--force");
    }
    let output = cmd
        .arg("--no-user-interaction")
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

fn lazy_umount(mount_point: &Path) -> Result<(), String> {
    let output = Command::new("umount")
        .env("LC_ALL", "C")
        .args(["-l", "--"])
        .arg(mount_point)
        .stdin(Stdio::null())
        .output()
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
    let output = Command::new("udisksctl")
        .env("LC_ALL", "C")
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

    let mount_point = fs_proxy
        .mount_points()
        .await
        .unwrap_or_default()
        .into_iter()
        .next()
        .and_then(cbytes_to_path);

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

fn usb_and_gvfs_snapshot_bytes() -> Vec<u8> {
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
    if let Some(gvfs_dir) = gvfs_runtime_dir()
        && let Ok(rd) = std::fs::read_dir(gvfs_dir)
    {
        for entry in rd.flatten() {
            names.push(format!("gvfs:{}", entry.file_name().to_string_lossy()));
        }
    }
    names.sort();
    names.join("\n").into_bytes()
}

fn storage_fingerprint() -> u64 {
    let mounts = std::fs::read("/proc/mounts").unwrap_or_default();
    let partitions = std::fs::read("/proc/partitions").unwrap_or_default();
    let usb_gvfs = usb_and_gvfs_snapshot_bytes();
    storage_fingerprint_from_slices(&[&mounts, &partitions, &usb_gvfs])
}

#[cfg(test)]
fn storage_fingerprint_from_bytes(mounts: &[u8], partitions: &[u8]) -> u64 {
    storage_fingerprint_from_slices(&[mounts, partitions])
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
            "rust-fm-blocker-test-{}-{nanos}",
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
            "rust-fm-gvfs-phone-test-{}-{nanos}",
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
        let msg = translate_portable_mount_error(
            "SAMSUNG Android",
            "gio: mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/: Unable to open MTP device '001,011'",
        );
        assert!(msg.contains("unlock your phone"));
        assert!(msg.contains("File Transfer (MTP)"));

        let _ = std::fs::remove_dir_all(&mock_gvfs);
    }
}
