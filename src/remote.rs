use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

const ALLOWED_SCHEMES: &[&str] = &[
    "sftp://", "smb://", "dav://", "davs://", "ftp://", "ftps://", "mtp://", "nfs://",
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteMount {
    pub label: String,
    pub uri: String,
    pub mount_path: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemoteEvent {
    Connected {
        uri: String,
        mount_path: Option<PathBuf>,
    },
    Disconnected {
        target: String,
    },
    MountsUpdated(Vec<RemoteMount>),
    Error(String),
}

enum RemoteCommand {
    Connect(String),
    Disconnect(String),
    Refresh,
}

pub struct RemoteWorker {
    cmd_tx: Sender<RemoteCommand>,
    ev_rx: Receiver<RemoteEvent>,
}

impl RemoteWorker {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<RemoteCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<RemoteEvent>();

        let _ = thread::Builder::new()
            .name("rust-fm-remote".to_owned())
            .spawn(move || {
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        RemoteCommand::Refresh => {
                            let mounts = list_gvfs_mounts();
                            let _ = ev_tx.send(RemoteEvent::MountsUpdated(mounts));
                        }
                        RemoteCommand::Connect(raw_uri) => match validate_remote_uri(&raw_uri) {
                            Err(err) => {
                                let _ = ev_tx.send(RemoteEvent::Error(err));
                            }
                            Ok(uri) => {
                                let before: HashSet<PathBuf> = list_gvfs_mounts()
                                    .into_iter()
                                    .map(|m| m.mount_path)
                                    .collect();
                                match run_gio_mount(&uri) {
                                    Ok(()) => {
                                        let after = list_gvfs_mounts();
                                        let mount_path = find_mounted_path(&after, &before, &uri);
                                        let _ = ev_tx.send(RemoteEvent::MountsUpdated(after));
                                        let _ = ev_tx.send(RemoteEvent::Connected {
                                            uri: redact_uri_credentials(&uri),
                                            mount_path,
                                        });
                                    }
                                    Err(err) => {
                                        let _ = ev_tx.send(RemoteEvent::Error(err));
                                    }
                                }
                            }
                        },
                        RemoteCommand::Disconnect(target) => {
                            let trimmed = target.trim().to_owned();
                            if trimmed.is_empty() {
                                let _ = ev_tx.send(RemoteEvent::Error(
                                    "Cannot disconnect empty remote target".to_owned(),
                                ));
                            } else {
                                match run_gio_unmount(&trimmed) {
                                    Ok(()) => {
                                        let after = list_gvfs_mounts();
                                        let _ = ev_tx.send(RemoteEvent::MountsUpdated(after));
                                        let _ = ev_tx.send(RemoteEvent::Disconnected {
                                            target: redact_uri_credentials(&trimmed),
                                        });
                                    }
                                    Err(err) => {
                                        let _ = ev_tx.send(RemoteEvent::Error(err));
                                    }
                                }
                            }
                        }
                    }
                    repaint_ctx.request_repaint();
                }
            });

        Self { cmd_tx, ev_rx }
    }

    pub fn connect(&self, uri: String) {
        let _ = self.cmd_tx.send(RemoteCommand::Connect(uri));
    }

    pub fn disconnect(&self, uri_or_path: String) {
        let _ = self.cmd_tx.send(RemoteCommand::Disconnect(uri_or_path));
    }

    pub fn refresh(&self) {
        let _ = self.cmd_tx.send(RemoteCommand::Refresh);
    }

    pub fn poll(&self) -> Option<RemoteEvent> {
        self.ev_rx.try_recv().ok()
    }
}

/// Redacts inline password credentials (`scheme://user:pass@host/...` -> `scheme://user:***@host/...`)
/// so cleartext passwords are never exposed in status bars, error banners, or logs.
pub fn redact_uri_credentials(uri: &str) -> String {
    let Some(scheme_end) = uri.find("://") else {
        return uri.to_owned();
    };
    let after_scheme = &uri[scheme_end + 3..];
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return uri.to_owned();
    };
    let Some((user, _pass)) = userinfo.split_once(':') else {
        return uri.to_owned();
    };
    let rest = &after_scheme[auth_end..];
    if user.is_empty() {
        format!("{}://***@{host}{rest}", &uri[..scheme_end])
    } else {
        format!("{}://{user}:***@{host}{rest}", &uri[..scheme_end])
    }
}

fn redact_embedded_uris(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = text;
    while let Some(idx) = cursor.find("://") {
        let token_start = cursor[..idx]
            .rfind(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | '(' | '<' | '['))
            .map(|p| p + 1)
            .unwrap_or(0);
        out.push_str(&cursor[..token_start]);
        let candidate = &cursor[token_start..];
        let token_end = candidate
            .find(|c: char| c.is_whitespace() || matches!(c, '\'' | '"' | ')' | '>' | ']'))
            .unwrap_or(candidate.len());
        out.push_str(&redact_uri_credentials(&candidate[..token_end]));
        cursor = &candidate[token_end..];
    }
    out.push_str(cursor);
    out
}

/// Validates that `uri` uses a supported remote scheme (`sftp://`, `smb://`, `dav://`, `davs://`,
/// `ftp://`, `ftps://`, `mtp://`, `nfs://`) and has a non-empty host/target.
pub fn validate_remote_uri(uri: &str) -> Result<String, String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return Err("Remote URI cannot be empty".to_owned());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("Remote URI contains invalid control characters".to_owned());
    }

    let Some(sep_idx) = trimmed.find("://") else {
        return Err(
            "Remote URI must include a scheme (e.g. sftp://, smb://, davs://, ftp://)".to_owned(),
        );
    };

    let scheme_lower = format!("{}://", trimmed[..sep_idx].to_ascii_lowercase());
    if !ALLOWED_SCHEMES.contains(&scheme_lower.as_str()) {
        return Err(format!(
            "Unsupported remote scheme '{}'. Supported: sftp, smb, dav, davs, ftp, ftps, mtp, nfs",
            &trimmed[..sep_idx]
        ));
    }

    let rest = &trimmed[sep_idx + 3..];
    let authority = rest.split('/').next().unwrap_or("");
    let host_part = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if host_part.trim().is_empty() {
        return Err("Remote URI must include a host or device name".to_owned());
    }

    Ok(format!("{scheme_lower}{rest}"))
}

/// Scans `$XDG_RUNTIME_DIR/gvfs` for active GVFS remote mounts.
pub fn list_gvfs_mounts() -> Vec<RemoteMount> {
    let Some(gvfs_dir) = gvfs_runtime_dir() else {
        return Vec::new();
    };
    list_gvfs_mounts_in(&gvfs_dir)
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

fn list_gvfs_mounts_in(gvfs_dir: &Path) -> Vec<RemoteMount> {
    let Ok(read_dir) = std::fs::read_dir(gvfs_dir) else {
        return Vec::new();
    };

    let mut mounts = Vec::new();
    for entry in read_dir.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_dir() {
            continue;
        }
        let path = entry.path();
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        let (label, uri) = parse_gvfs_dir_name(&name);
        mounts.push(RemoteMount {
            label,
            uri,
            mount_path: path,
        });
    }

    mounts.sort_by_key(|a| a.label.to_lowercase());
    mounts
}

fn parse_gvfs_dir_name(dir_name: &str) -> (String, String) {
    let Some((raw_scheme, params_str)) = dir_name.split_once(':') else {
        return (dir_name.to_owned(), dir_name.to_owned());
    };

    let mut host = String::new();
    let mut server = String::new();
    let mut share = String::new();
    let mut user = String::new();
    let mut port = String::new();
    let mut ssl = false;
    let mut prefix = String::new();

    for kv in params_str.split(',') {
        if let Some((k, v)) = kv.split_once('=') {
            let decoded = percent_decode(v);
            match k {
                "host" => host = decoded,
                "server" => server = decoded,
                "share" => share = decoded,
                "user" => user = decoded,
                "port" => port = decoded,
                "ssl" => ssl = decoded == "true",
                "prefix" => prefix = decoded,
                _ => {}
            }
        }
    }

    let scheme = match raw_scheme {
        "smb-share" => "smb",
        "dav" if ssl => "davs",
        "ftp" if ssl => "ftps",
        other => other,
    };

    let target_host = if !host.is_empty() { host } else { server };
    if target_host.is_empty() {
        return (dir_name.to_owned(), format!("{scheme}://{params_str}"));
    }

    let mut authority = String::new();
    if !user.is_empty() {
        authority.push_str(&user);
        authority.push('@');
    }
    authority.push_str(&target_host);
    if !port.is_empty() {
        authority.push(':');
        authority.push_str(&port);
    }

    let path_suffix = if !share.is_empty() {
        format!("/{}", share.trim_start_matches('/'))
    } else if !prefix.is_empty() {
        format!("/{}", prefix.trim_start_matches('/'))
    } else {
        String::new()
    };

    let uri = format!("{scheme}://{authority}{path_suffix}");
    let label = if !share.is_empty() {
        format!("{target_host}/{share} ({scheme})")
    } else if !user.is_empty() {
        format!("{user}@{target_host} ({scheme})")
    } else {
        format!("{target_host} ({scheme})")
    };

    (label, uri)
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn run_gio_mount(uri: &str) -> Result<(), String> {
    let output = Command::new("gio")
        .args(["mount", "--", uri])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run 'gio mount': {e} (is gvfs installed?)"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = redact_embedded_uris(String::from_utf8_lossy(&output.stderr).trim());
        let safe_uri = redact_uri_credentials(uri);
        if stderr.is_empty() {
            Err(format!("Failed to mount {safe_uri} ({})", output.status))
        } else {
            Err(stderr)
        }
    }
}

fn run_gio_unmount(target: &str) -> Result<(), String> {
    let output = Command::new("gio")
        .args(["mount", "-u", "--", target])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed to run 'gio mount -u': {e}"))?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = redact_embedded_uris(String::from_utf8_lossy(&output.stderr).trim());
        let safe_target = redact_uri_credentials(target);
        if stderr.is_empty() {
            Err(format!("Failed to unmount {safe_target} ({})", output.status))
        } else {
            Err(stderr)
        }
    }
}

fn find_mounted_path(
    after: &[RemoteMount],
    before: &HashSet<PathBuf>,
    uri: &str,
) -> Option<PathBuf> {
    if let Some(new_mount) = after.iter().find(|m| !before.contains(&m.mount_path)) {
        return Some(new_mount.mount_path.clone());
    }
    let uri_lower = uri.trim_end_matches('/').to_ascii_lowercase();
    after
        .iter()
        .find(|m| m.uri.trim_end_matches('/').to_ascii_lowercase() == uri_lower)
        .map(|m| m.mount_path.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-remote-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn validates_supported_and_rejected_uris() {
        assert_eq!(
            validate_remote_uri("sftp://alice@example.com/home/alice").unwrap(),
            "sftp://alice@example.com/home/alice"
        );
        assert_eq!(
            validate_remote_uri("  SMB://nas.local/media  ").unwrap(),
            "smb://nas.local/media"
        );
        assert_eq!(
            validate_remote_uri("davs://cloud.example.com/dav").unwrap(),
            "davs://cloud.example.com/dav"
        );
        assert!(validate_remote_uri("ftp://ftp.example.com").is_ok());
        assert!(validate_remote_uri("ftps://ftp.example.com").is_ok());
        assert!(validate_remote_uri("mtp://Pixel_8").is_ok());
        assert!(validate_remote_uri("nfs://192.168.1.10/export").is_ok());

        assert!(validate_remote_uri("").is_err());
        assert!(validate_remote_uri("http://example.com").is_err());
        assert!(validate_remote_uri("file:///etc/passwd").is_err());
        assert!(validate_remote_uri("sftp://").is_err());
        assert!(validate_remote_uri("sftp://user@").is_err());
        assert!(validate_remote_uri("sftp://host\nwithnewline").is_err());
    }

    #[test]
    fn scans_gvfs_directory_and_parses_mount_names() {
        let dir = unique_temp_dir("gvfs");
        std::fs::create_dir_all(dir.join("sftp:host=box.local,user=alice")).unwrap();
        std::fs::create_dir_all(dir.join("smb-share:server=nas.local,share=photos")).unwrap();
        std::fs::create_dir_all(dir.join("dav:host=cloud.org,ssl=true,prefix=%2Fremote%2Fdav"))
            .unwrap();

        let mounts = list_gvfs_mounts_in(&dir);
        assert_eq!(mounts.len(), 3);

        let sftp = mounts.iter().find(|m| m.uri.starts_with("sftp://")).unwrap();
        assert_eq!(sftp.uri, "sftp://alice@box.local");
        assert_eq!(sftp.label, "alice@box.local (sftp)");

        let smb = mounts.iter().find(|m| m.uri.starts_with("smb://")).unwrap();
        assert_eq!(smb.uri, "smb://nas.local/photos");
        assert_eq!(smb.label, "nas.local/photos (smb)");

        let dav = mounts.iter().find(|m| m.uri.starts_with("davs://")).unwrap();
        assert_eq!(dav.uri, "davs://cloud.org/remote/dav");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_inline_uri_credentials_without_altering_clean_uris() {
        assert_eq!(
            redact_uri_credentials("sftp://alice:s3cr3t@nas.local/home/alice"),
            "sftp://alice:***@nas.local/home/alice"
        );
        assert_eq!(
            redact_uri_credentials("smb://bob:p@ss:word@192.168.1.5/media"),
            "smb://bob:***@192.168.1.5/media"
        );
        assert_eq!(
            redact_uri_credentials("ftp://:onlypass@ftp.example.com/pub"),
            "ftp://***@ftp.example.com/pub"
        );
        assert_eq!(
            redact_uri_credentials("sftp://alice@nas.local/home"),
            "sftp://alice@nas.local/home"
        );
        assert_eq!(
            redact_embedded_uris("gio: sftp://alice:hunter2@box.local/dir: Connection refused"),
            "gio: sftp://alice:***@box.local/dir: Connection refused"
        );
    }
}
