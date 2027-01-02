use std::collections::HashSet;
use std::fmt;
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(not(unix))]
use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

const ALLOWED_SCHEMES: &[&str] = &[
    "sftp://",
    "ssh://",
    "smb://",
    "dav://",
    "davs://",
    "ftp://",
    "ftps://",
    "ftpis://",
    "mtp://",
    "nfs://",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProtocolSpec {
    pub scheme: &'static str,
    pub label: &'static str,
    pub example: &'static str,
    pub install_hint: &'static str,
}

const PROTOCOL_SPECS: &[ProtocolSpec] = &[
    ProtocolSpec {
        scheme: "sftp",
        label: "SFTP / SSH",
        example: "sftp://user@host/path",
        install_hint: "Install gvfs (sftp backend)",
    },
    ProtocolSpec {
        scheme: "smb",
        label: "SMB / Windows Share",
        example: "smb://server/share",
        install_hint: "Install gvfs-smb",
    },
    ProtocolSpec {
        scheme: "ftp",
        label: "FTP",
        example: "ftp://host/path",
        install_hint: "Install gvfs (ftp backend)",
    },
    ProtocolSpec {
        scheme: "ftps",
        label: "FTPS",
        example: "ftps://host/path",
        install_hint: "Install gvfs (ftps backend)",
    },
    ProtocolSpec {
        scheme: "dav",
        label: "WebDAV",
        example: "dav://host/path",
        install_hint: "Install gvfs-dnssd / gvfs-dav",
    },
    ProtocolSpec {
        scheme: "davs",
        label: "WebDAV (HTTPS)",
        example: "davs://host/path",
        install_hint: "Install gvfs-dnssd / gvfs-dav",
    },
    ProtocolSpec {
        scheme: "nfs",
        label: "NFS",
        example: "nfs://host/export",
        install_hint: "Install gvfs-nfs",
    },
    ProtocolSpec {
        scheme: "mtp",
        label: "MTP (Android)",
        example: "mtp://device/",
        install_hint: "Install gvfs-mtp",
    },
    ProtocolSpec {
        scheme: "afc",
        label: "AFC (iOS)",
        example: "afc://device/",
        install_hint: "Install gvfs-afc",
    },
    ProtocolSpec {
        scheme: "gphoto2",
        label: "Camera (gPhoto2)",
        example: "gphoto2://camera/",
        install_hint: "Install gvfs-gphoto2",
    },
];

/// Returns metadata for all known remote/GVFS protocol chips in Connect to Server.
pub fn known_protocol_specs() -> &'static [ProtocolSpec] {
    PROTOCOL_SPECS
}

/// Returns `true` if `scheme` (e.g. `"sftp"`, `"smb://"`, `"ssh"`) is backed by `gio` + an installed GVFS mount.
pub fn is_scheme_supported(scheme: &str, gvfs: &crate::sys_caps::GvfsCaps) -> bool {
    gvfs.supports_scheme(scheme)
}

const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
const DEFAULT_UNMOUNT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_FUSE_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_secs(2);
const DEFAULT_PROMPT_WAIT_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_CAPTURE_BYTES: usize = 256 * 1024;
const MAX_INTERACTIVE_AUTH_ROUNDS: u32 = 3;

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

/// Structured options for connecting to a remote server without placing passwords in argv.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct RemoteConnectOptions {
    pub uri: String,
    pub username: Option<String>,
    pub domain: Option<String>,
    pub password: Option<String>,
    pub anonymous: bool,
    pub accept_host_key: bool,
}

impl fmt::Debug for RemoteConnectOptions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteConnectOptions")
            .field("uri", &redact_uri_credentials(&self.uri))
            .field("username", &self.username)
            .field("domain", &self.domain)
            .field(
                "password",
                &self.password.as_ref().map(|_| "[REDACTED]"),
            )
            .field("anonymous", &self.anonymous)
            .field("accept_host_key", &self.accept_host_key)
            .finish()
    }
}

impl RemoteConnectOptions {
    pub fn from_uri(uri: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            ..Default::default()
        }
    }
}

/// Kind of interactive prompt emitted by `gio mount` while connecting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RemotePromptKind {
    Credentials {
        ask_user: bool,
        ask_domain: bool,
        ask_password: bool,
        default_user: Option<String>,
        default_domain: Option<String>,
    },
    HostKey {
        message: String,
        choices: Vec<String>,
        is_mismatch: bool,
    },
    Question {
        message: String,
        choices: Vec<String>,
    },
}

/// Request delivered from `RemoteWorker` to the UI when `gio mount` needs interactive input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemotePromptRequest {
    pub id: u64,
    pub uri: String,
    pub message: String,
    pub kind: RemotePromptKind,
}

/// User response sent back to `RemoteWorker` via `respond_prompt`.
#[derive(Clone, PartialEq, Eq)]
pub enum RemotePromptResponse {
    Credentials {
        username: Option<String>,
        domain: Option<String>,
        password: Option<String>,
        anonymous: bool,
    },
    /// 1-based choice index matching `RemotePromptKind::{HostKey, Question}::choices`.
    Choice(usize),
    Cancel,
}

impl fmt::Debug for RemotePromptResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Credentials {
                username,
                domain,
                password,
                anonymous,
            } => f
                .debug_struct("Credentials")
                .field("username", username)
                .field("domain", domain)
                .field("password", &password.as_ref().map(|_| "[REDACTED]"))
                .field("anonymous", anonymous)
                .finish(),
            Self::Choice(idx) => f.debug_tuple("Choice").field(idx).finish(),
            Self::Cancel => f.write_str("Cancel"),
        }
    }
}

enum RemoteCommand {
    Connect {
        op_id: u64,
        opts: RemoteConnectOptions,
        cancel: Arc<AtomicBool>,
    },
    Disconnect {
        op_id: u64,
        target: String,
        mount_path: Option<PathBuf>,
        force: bool,
        cancel: Arc<AtomicBool>,
    },
    Refresh,
}

struct WorkerOpState {
    next_op_id: u64,
    active_cancels: Vec<(u64, Arc<AtomicBool>)>,
}

impl WorkerOpState {
    fn new() -> Self {
        Self {
            next_op_id: 1,
            active_cancels: Vec::new(),
        }
    }
}

fn finish_worker_op(op_state: &Mutex<WorkerOpState>, pending_ops: &AtomicUsize, op_id: u64) {
    {
        let mut st = op_state.lock().unwrap_or_else(|e| e.into_inner());
        st.active_cancels.retain(|(id, _)| *id != op_id);
    }
    pending_ops.fetch_sub(1, Ordering::SeqCst);
}

#[derive(Clone, Debug)]
struct RemoteWorkerConfig {
    gio_bin: PathBuf,
    gvfs_dir_override: Option<PathBuf>,
    connect_timeout: Duration,
    unmount_timeout: Duration,
    fuse_wait_timeout: Duration,
    poll_interval: Duration,
    prompt_wait_timeout: Duration,
}

impl Default for RemoteWorkerConfig {
    fn default() -> Self {
        Self {
            gio_bin: PathBuf::from("gio"),
            gvfs_dir_override: None,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            unmount_timeout: DEFAULT_UNMOUNT_TIMEOUT,
            fuse_wait_timeout: DEFAULT_FUSE_WAIT_TIMEOUT,
            poll_interval: DEFAULT_POLL_INTERVAL,
            prompt_wait_timeout: DEFAULT_PROMPT_WAIT_TIMEOUT,
        }
    }
}

pub struct RemoteWorker {
    cmd_tx: Sender<RemoteCommand>,
    ev_tx_local: Sender<RemoteEvent>,
    ev_rx: Receiver<RemoteEvent>,
    prompt_rx: Receiver<RemotePromptRequest>,
    prompt_resp_tx: Sender<(u64, RemotePromptResponse)>,
    op_state: Arc<Mutex<WorkerOpState>>,
    pending_ops: Arc<AtomicUsize>,
    interactive_prompts: Arc<AtomicBool>,
}

impl RemoteWorker {
    pub fn new(repaint_ctx: egui::Context) -> Self {
        Self::with_config(repaint_ctx, RemoteWorkerConfig::default())
    }

    fn with_config(repaint_ctx: egui::Context, config: RemoteWorkerConfig) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<RemoteCommand>();
        let (ev_tx, ev_rx) = mpsc::channel::<RemoteEvent>();
        let ev_tx_local = ev_tx.clone();
        let (prompt_tx, prompt_rx) = mpsc::channel::<RemotePromptRequest>();
        let (prompt_resp_tx, prompt_resp_rx) = mpsc::channel::<(u64, RemotePromptResponse)>();
        let op_state = Arc::new(Mutex::new(WorkerOpState::new()));
        let pending_ops = Arc::new(AtomicUsize::new(0));
        let interactive_prompts = Arc::new(AtomicBool::new(false));
        let next_prompt_id = Arc::new(AtomicU64::new(1));

        let worker_op_state = Arc::clone(&op_state);
        let worker_pending_ops = Arc::clone(&pending_ops);
        let worker_interactive = Arc::clone(&interactive_prompts);
        let worker_prompt_id = Arc::clone(&next_prompt_id);
        let spawn_repaint = repaint_ctx.clone();

        if let Err(e) = thread::Builder::new()
            .name("nautix-remote".to_owned())
            .spawn(move || {
                // Startup auto-scan: populate already-mounted GVFS remote shares immediately.
                let mut last_mounts = scan_mounts_with_config(&config);
                let _ = ev_tx.send(RemoteEvent::MountsUpdated(last_mounts.clone()));
                repaint_ctx.request_repaint();

                loop {
                    match cmd_rx.recv_timeout(config.poll_interval) {
                        Ok(cmd) => {
                            match cmd {
                                RemoteCommand::Refresh => {
                                    let mounts = scan_mounts_with_config(&config);
                                    last_mounts = mounts.clone();
                                    let _ = ev_tx.send(RemoteEvent::MountsUpdated(mounts));
                                }
                                RemoteCommand::Connect {
                                    op_id,
                                    opts,
                                    cancel,
                                } => {
                                    // Drain any stale prompt responses from an earlier operation.
                                    while prompt_resp_rx.try_recv().is_ok() {}
                                    if cancel.load(Ordering::SeqCst) {
                                        finish_worker_op(
                                            &worker_op_state,
                                            &worker_pending_ops,
                                            op_id,
                                        );
                                        let _ = ev_tx.send(RemoteEvent::Error(format!(
                                            "Cancelled connecting to {}",
                                            redact_uri_credentials(&opts.uri)
                                        )));
                                    } else {
                                        match validate_remote_uri(&opts.uri) {
                                            Err(err) => {
                                                finish_worker_op(
                                                    &worker_op_state,
                                                    &worker_pending_ops,
                                                    op_id,
                                                );
                                                let _ = ev_tx.send(RemoteEvent::Error(err));
                                            }
                                            Ok(validated_uri) => {
                                                let mut clean_opts = opts;
                                                clean_opts.uri = validated_uri;
                                                let gvfs_dir = resolve_gvfs_dir(&config);
                                                let before: HashSet<PathBuf> = gvfs_dir
                                                    .as_deref()
                                                    .map(list_all_gvfs_paths_in)
                                                    .unwrap_or_default();
                                                let prompt_ctx = PromptChannel {
                                                    enabled: &worker_interactive,
                                                    next_id: &worker_prompt_id,
                                                    req_tx: &prompt_tx,
                                                    resp_rx: &prompt_resp_rx,
                                                    repaint_ctx: &repaint_ctx,
                                                    timeout: config.prompt_wait_timeout,
                                                };
                                                match run_gio_mount_with_config(
                                                    &clean_opts,
                                                    &config,
                                                    &cancel,
                                                    &prompt_ctx,
                                                ) {
                                                    Ok(effective_uri) => {
                                                        let (after, mount_path) =
                                                            wait_for_mounted_path(
                                                                &config,
                                                                &before,
                                                                &effective_uri,
                                                                &cancel,
                                                            );
                                                        last_mounts = after.clone();
                                                        let _ = ev_tx.send(
                                                            RemoteEvent::MountsUpdated(after),
                                                        );
                                                        finish_worker_op(
                                                            &worker_op_state,
                                                            &worker_pending_ops,
                                                            op_id,
                                                        );
                                                        let _ = ev_tx.send(RemoteEvent::Connected {
                                                            uri: redact_uri_credentials(
                                                                &effective_uri,
                                                            ),
                                                            mount_path,
                                                        });
                                                    }
                                                    Err(err) => {
                                                        finish_worker_op(
                                                            &worker_op_state,
                                                            &worker_pending_ops,
                                                            op_id,
                                                        );
                                                        let _ = ev_tx.send(RemoteEvent::Error(err));
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                RemoteCommand::Disconnect {
                                    op_id,
                                    target,
                                    mount_path,
                                    force,
                                    cancel,
                                } => {
                                    if cancel.load(Ordering::SeqCst) {
                                        let display_target = if !target.trim().is_empty() {
                                            redact_uri_credentials(target.trim())
                                        } else {
                                            mount_path
                                                .as_deref()
                                                .map(|p| p.display().to_string())
                                                .unwrap_or_default()
                                        };
                                        finish_worker_op(
                                            &worker_op_state,
                                            &worker_pending_ops,
                                            op_id,
                                        );
                                        let _ = ev_tx.send(RemoteEvent::Error(format!(
                                            "Cancelled disconnecting {display_target}"
                                        )));
                                    } else {
                                        let trimmed = target.trim().to_owned();
                                        if trimmed.is_empty() && mount_path.is_none() {
                                            finish_worker_op(
                                                &worker_op_state,
                                                &worker_pending_ops,
                                                op_id,
                                            );
                                            let _ = ev_tx.send(RemoteEvent::Error(
                                                "Cannot disconnect empty remote target".to_owned(),
                                            ));
                                        } else {
                                            let current_mounts = scan_mounts_with_config(&config);
                                            let effective_target = resolve_unmount_target(
                                                &trimmed,
                                                mount_path.as_deref(),
                                                &current_mounts,
                                            );
                                            let display_target = if !trimmed.is_empty() {
                                                redact_uri_credentials(&trimmed)
                                            } else {
                                                redact_uri_credentials(&effective_target)
                                            };
                                            match run_gio_unmount_with_config(
                                                &effective_target,
                                                force,
                                                &config,
                                                &cancel,
                                            ) {
                                                Ok(()) => {
                                                    let after = scan_mounts_with_config(&config);
                                                    last_mounts = after.clone();
                                                    let _ = ev_tx
                                                        .send(RemoteEvent::MountsUpdated(after));
                                                    finish_worker_op(
                                                        &worker_op_state,
                                                        &worker_pending_ops,
                                                        op_id,
                                                    );
                                                    let _ = ev_tx.send(RemoteEvent::Disconnected {
                                                        target: display_target,
                                                    });
                                                }
                                                Err(err) => {
                                                    finish_worker_op(
                                                        &worker_op_state,
                                                        &worker_pending_ops,
                                                        op_id,
                                                    );
                                                    let _ = ev_tx.send(RemoteEvent::Error(err));
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                            repaint_ctx.request_repaint();
                        }
                        Err(RecvTimeoutError::Timeout) => {
                            let current = scan_mounts_with_config(&config);
                            if current != last_mounts {
                                last_mounts = current.clone();
                                let _ = ev_tx.send(RemoteEvent::MountsUpdated(current));
                                repaint_ctx.request_repaint();
                            }
                        }
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
        {
            let _ = ev_tx_local.send(RemoteEvent::Error(format!(
                "Failed to start remote worker thread: {e}"
            )));
            spawn_repaint.request_repaint();
        }

        Self {
            cmd_tx,
            ev_tx_local,
            ev_rx,
            prompt_rx,
            prompt_resp_tx,
            op_state,
            pending_ops,
            interactive_prompts,
        }
    }

    fn begin_op(&self) -> (u64, Arc<AtomicBool>) {
        let mut st = self.op_state.lock().unwrap_or_else(|e| e.into_inner());
        let op_id = st.next_op_id;
        st.next_op_id = st.next_op_id.wrapping_add(1).max(1);
        let cancel = Arc::new(AtomicBool::new(false));
        st.active_cancels.push((op_id, Arc::clone(&cancel)));
        self.pending_ops.fetch_add(1, Ordering::SeqCst);
        (op_id, cancel)
    }

    fn abort_enqueued_op(&self, op_id: u64, err_msg: String) {
        finish_worker_op(&self.op_state, &self.pending_ops, op_id);
        let _ = self.ev_tx_local.send(RemoteEvent::Error(err_msg));
    }

    pub fn connect_with_options(&self, opts: RemoteConnectOptions) {
        let (op_id, cancel) = self.begin_op();
        if self
            .cmd_tx
            .send(RemoteCommand::Connect {
                op_id,
                opts,
                cancel,
            })
            .is_err()
        {
            self.abort_enqueued_op(op_id, "Remote worker thread is unavailable".to_owned());
        }
    }

    pub fn disconnect_mount(&self, mount: &RemoteMount, force: bool) {
        let (op_id, cancel) = self.begin_op();
        if self
            .cmd_tx
            .send(RemoteCommand::Disconnect {
                op_id,
                target: mount.uri.clone(),
                mount_path: Some(mount.mount_path.clone()),
                force,
                cancel,
            })
            .is_err()
        {
            self.abort_enqueued_op(op_id, "Remote worker thread is unavailable".to_owned());
        }
    }

    pub fn refresh(&self) {
        let _ = self.cmd_tx.send(RemoteCommand::Refresh);
    }

    pub fn cancel_active(&self) {
        {
            let st = self.op_state.lock().unwrap_or_else(|e| e.into_inner());
            for (_, flag) in &st.active_cancels {
                flag.store(true, Ordering::SeqCst);
            }
        }
        let _ = self.prompt_resp_tx.send((0, RemotePromptResponse::Cancel));
    }

    pub fn is_busy(&self) -> bool {
        self.pending_ops.load(Ordering::SeqCst) > 0
    }

    /// Enables live UI prompt forwarding via `poll_prompt()` / `respond_prompt()`.
    /// Disabled by default until the UI hooks up the prompt modal so non-interactive
    /// callers immediately receive an actionable error instead of waiting for a UI response.
    pub fn set_interactive_prompts(&self, enabled: bool) {
        self.interactive_prompts.store(enabled, Ordering::SeqCst);
    }

    pub fn poll(&self) -> Option<RemoteEvent> {
        self.ev_rx.try_recv().ok()
    }

    pub fn poll_prompt(&self) -> Option<RemotePromptRequest> {
        self.prompt_rx.try_recv().ok()
    }

    pub fn respond_prompt(&self, id: u64, response: RemotePromptResponse) {
        let _ = self.prompt_resp_tx.send((id, response));
    }
}

/// Returns `true` if `input` starts with a supported remote URI scheme.
pub fn is_remote_uri(input: &str) -> bool {
    let trimmed = input.trim();
    let Some(sep) = trimmed.find("://") else {
        return false;
    };
    let scheme = format!("{}://", trimmed[..sep].to_ascii_lowercase());
    ALLOWED_SCHEMES.contains(&scheme.as_str())
}

/// Returns `true` if `uri` targets a portable USB GVFS backend managed in the Drives sidebar.
pub fn is_portable_uri(uri: &str) -> bool {
    let lower = uri.trim().to_ascii_lowercase();
    lower.starts_with("mtp://") || lower.starts_with("gphoto2://") || lower.starts_with("afc://")
}

/// Redacts inline password credentials (`scheme://user:pass@host/...` -> `scheme://user:***@host/...`)
/// so cleartext passwords are never exposed in status bars, error banners, or logs.
/// Handles adversarial passwords containing `@`, `:`, `/`, `?`, `#`, `]`, `)`, `>`, quotes, and spaces.
pub fn redact_uri_credentials(uri: &str) -> String {
    let Some(scheme_end) = uri.find("://") else {
        return uri.to_owned();
    };
    let scheme = &uri[..scheme_end];
    let after_scheme = &uri[scheme_end + 3..];
    if after_scheme.is_empty() {
        return uri.to_owned();
    }

    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];

    if let Some((userinfo, host)) = authority.rsplit_once('@') {
        let Some((user, _pass)) = userinfo.split_once(':') else {
            return uri.to_owned();
        };
        // Only override a bare hostname with a later `@host` after `/` when it cannot be a
        // normal hostname + path (e.g. `sftp://alice:pw@server/home/bob@corp.com/file` must
        // stay on `server`, while `sftp://alice:p@a/b@box.local/dir` still redacts cleanly).
        if let Some(at_pos) = find_credential_at_separator(after_scheme, auth_end)
            && should_override_bare_host_with_later_at(host, after_scheme, auth_end, at_pos)
        {
            let after_at = &after_scheme[at_pos + 1..];
            return if user.is_empty() {
                format!("{scheme}://***@{after_at}")
            } else {
                format!("{scheme}://{user}:***@{after_at}")
            };
        }
        let rest = &after_scheme[auth_end..];
        return if user.is_empty() {
            format!("{scheme}://***@{host}{rest}")
        } else {
            format!("{scheme}://{user}:***@{host}{rest}")
        };
    }

    // Fallback for unencoded passwords containing `/`, `?`, or `#` (e.g. `sftp://alice:p/ass@host/dir`
    // or numeric pre-`/` prefixes like `sftp://alice:1234/pw@host/`).
    if !authority.starts_with('[')
        && let Some((user, after_colon)) = authority.split_once(':')
        && let Some(at_pos) = find_credential_at_separator(after_scheme, user.len() + 1)
        && looks_like_credential_with_numeric_prefix(scheme, user, after_colon, after_scheme, at_pos)
    {
        let after_at = &after_scheme[at_pos + 1..];
        return if user.is_empty() {
            format!("{scheme}://***@{after_at}")
        } else {
            format!("{scheme}://{user}:***@{after_at}")
        };
    }

    uri.to_owned()
}

fn looks_like_explicit_host(s: &str) -> bool {
    s.contains('.') || s.eq_ignore_ascii_case("localhost") || s.starts_with('[')
}

fn looks_like_explicit_host_or_port(s: &str) -> bool {
    looks_like_explicit_host(s)
        || s.rsplit_once(':')
            .is_some_and(|(h, p)| !h.is_empty() && is_valid_port_str(p))
}

fn should_override_bare_host_with_later_at(
    host: &str,
    after_scheme: &str,
    auth_end: usize,
    at_pos: usize,
) -> bool {
    if looks_like_explicit_host_or_port(host) || at_pos <= auth_end {
        return false;
    }
    if after_scheme.as_bytes().get(auth_end) != Some(&b'/') {
        return false;
    }
    let between = &after_scheme[auth_end..at_pos];
    let after_at = &after_scheme[at_pos + 1..];
    let tail_host_end = after_at.find(['/', '?', '#']).unwrap_or(after_at.len());
    let tail_host = &after_at[..tail_host_end];
    between.matches('/').count() == 1
        && looks_like_explicit_host_or_port(tail_host)
        && (host.len() <= 1 || !host.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
}

fn is_plausible_host_cand(host_cand: &str) -> bool {
    if host_cand.is_empty()
        || host_cand.contains('@')
        || host_cand.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return false;
    }
    validate_host_port(host_cand, true).is_ok()
}

fn looks_like_credential_with_numeric_prefix(
    scheme: &str,
    user: &str,
    after_colon: &str,
    after_scheme: &str,
    at_pos: usize,
) -> bool {
    if !is_valid_port_str(after_colon) {
        return true;
    }
    // `after_colon` is all digits `1..=65535`, which could be a real port
    // (e.g. `sftp://box.local:22/home/user@domain/file`) or a numeric password prefix
    // before `/` (e.g. `sftp://alice:1234/pw@host/`).
    if !looks_like_explicit_host(user) {
        return true;
    }
    let tail = &after_scheme[at_pos + 1..];
    let host_end = tail.find(['/', '?', '#']).unwrap_or(tail.len());
    let host_cand = &tail[..host_end];
    if host_cand.contains(':') || host_cand.starts_with('[') {
        return true;
    }
    let scheme_lower = scheme.to_ascii_lowercase();
    let port_num = after_colon.parse::<u16>().ok();
    let is_default_port = port_num.is_some() && port_num == default_port_for_scheme(&scheme_lower);
    let between = &after_scheme[user.len() + 1 + after_colon.len()..at_pos];
    !is_default_port && host_cand.contains('.') && between.matches('/').count() <= 1
}

fn find_credential_at_separator(after_scheme: &str, search_from: usize) -> Option<usize> {
    if search_from >= after_scheme.len() {
        return None;
    }
    // Prefer the *last* valid `@host` separator so passwords containing both `/` and `@`
    // (e.g. `sftp://alice:p/a@ss@box.local/dir`) never leak trailing password fragments.
    let mut best = None;
    for (rel_idx, ch) in after_scheme[search_from..].char_indices() {
        if ch != '@' {
            continue;
        }
        let abs_idx = search_from + rel_idx;
        let tail = &after_scheme[abs_idx + 1..];
        let host_end = tail.find(['/', '?', '#']).unwrap_or(tail.len());
        let host_cand = &tail[..host_end];
        if is_plausible_host_cand(host_cand) {
            best = Some(abs_idx);
        }
    }
    best
}

fn find_embedded_at_host(slice: &str) -> Option<usize> {
    let mut best = None;
    for (rel_idx, ch) in slice.char_indices() {
        if ch != '@' {
            continue;
        }
        let tail = &slice[rel_idx + 1..];
        let host_end = if tail.starts_with('[') {
            if let Some(cb) = tail.find(']') {
                let after_bracket = &tail[cb + 1..];
                let port_len = if let Some(rest) = after_bracket.strip_prefix(':') {
                    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
                    if digits > 0 { 1 + digits } else { 0 }
                } else {
                    0
                };
                cb + 1 + port_len
            } else {
                continue;
            }
        } else {
            let mut end = tail.len();
            for (i, c) in tail.char_indices() {
                if c.is_whitespace()
                    || matches!(c, '/' | '?' | '#' | '\'' | '"' | ')' | '>' | ']')
                    || (c == ':' && tail[i..].starts_with(": "))
                {
                    end = i;
                    break;
                }
            }
            end
        };
        let host_cand = &tail[..host_end];
        if is_plausible_host_cand(host_cand) {
            best = Some(rel_idx);
        }
    }
    best
}

pub(crate) fn redact_embedded_uris(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = text;
    while let Some(idx) = cursor.find("://") {
        let token_start = cursor[..idx]
            .rmatch_indices(|c: char| {
                c.is_whitespace() || matches!(c, '\'' | '"' | '(' | '<' | '[' | '`' | '{')
            })
            .next()
            .map(|(p, m)| p + m.len())
            .unwrap_or(0);
        out.push_str(&cursor[..token_start]);
        let candidate = &cursor[token_start..];
        let opening_delim = if token_start > 0 {
            cursor[..token_start].chars().next_back()
        } else {
            None
        };
        let token_end = find_embedded_uri_end(candidate, opening_delim);
        out.push_str(&redact_uri_credentials(&candidate[..token_end]));
        cursor = &candidate[token_end..];
    }
    out.push_str(cursor);
    out
}

fn find_embedded_uri_end(candidate: &str, opening_delim: Option<char>) -> usize {
    let line_end = candidate
        .find(['\n', '\r'])
        .unwrap_or(candidate.len());
    let line = &candidate[..line_end];
    let Some(scheme_end) = line.find("://") else {
        return line_end;
    };
    let after_scheme_start = scheme_end + 3;
    let after_scheme = &line[after_scheme_start..];

    let closing_quote = match opening_delim {
        Some('\'') => Some('\''),
        Some('"') => Some('"'),
        Some('`') => Some('`'),
        Some('(') => Some(')'),
        Some('<') => Some('>'),
        _ => None,
    };

    // Determine whether this URI contains inline `user:pass@...` where `pass` might contain
    // delimiters such as `]`, `)`, `>`, quotes, `": "`, or spaces.
    let scheme = &line[..scheme_end];
    let first_sep = after_scheme
        .find(['/', '?', '#', ' ', '\t'])
        .unwrap_or(after_scheme.len());
    let head = &after_scheme[..first_sep];
    let maybe_has_cred_colon = !head.starts_with('[')
        && head.split_once(':').is_some_and(|(u, rest)| {
            if u.contains('@') {
                return false;
            }
            if !is_valid_port_str(rest) {
                return true;
            }
            if !looks_like_explicit_host(u) {
                return after_scheme.contains('@');
            }
            let before_err = after_scheme.find(": ").unwrap_or(after_scheme.len());
            find_embedded_at_host(&after_scheme[..before_err]).is_some_and(|at_rel| {
                looks_like_credential_with_numeric_prefix(scheme, u, rest, after_scheme, at_rel)
            })
        });

    let min_end_after_host = if maybe_has_cred_colon {
        // Do NOT cut at `": "` before `@` so passwords containing `": "` are kept whole.
        // Stop at the earliest `": "` boundary that already contains a valid `@host`, so an
        // unrelated email address later in the error prose is never swallowed.
        let mut found_at = None;
        let mut search_pos = 0usize;
        while search_pos <= after_scheme.len() {
            let limit = after_scheme[search_pos..]
                .find(": ")
                .map(|p| search_pos + p)
                .unwrap_or(after_scheme.len());
            if let Some(at_rel) = find_embedded_at_host(&after_scheme[..limit]) {
                found_at = Some(at_rel);
                break;
            }
            if limit == after_scheme.len() {
                break;
            }
            search_pos = limit + 2;
        }
        if let Some(at_rel) = found_at {
            let host_start = after_scheme_start + at_rel + 1;
            let host_tail = &line[host_start..];
            // Advance past IPv6 `[...]` if present so `]` in host doesn't prematurely split.
            if host_tail.starts_with('[')
                && let Some(cb) = host_tail.find(']')
            {
                host_start + cb + 1
            } else {
                host_start
            }
        } else {
            after_scheme_start
        }
    } else if after_scheme.starts_with('[')
        && let Some(cb) = after_scheme.find(']')
    {
        after_scheme_start + cb + 1
    } else {
        after_scheme_start
    };

    // Scan forward from `min_end_after_host` for a normal URI terminator.
    let mut i = min_end_after_host;
    while i < line.len() {
        let rest = &line[i..];
        let ch = rest.chars().next().unwrap();
        if ch.is_whitespace() {
            return i;
        }
        if Some(ch) == closing_quote {
            return i;
        }
        if matches!(ch, '\'' | '"' | ')' | '>' | ']') {
            return i;
        }
        if ch == ':' && rest.starts_with(": ") {
            return i;
        }
        i += ch.len_utf8();
    }
    line.len()
}

fn redact_literal_secret(text: &str, secret: Option<&str>) -> String {
    let Some(s) = secret.filter(|s| !s.is_empty()) else {
        return text.to_owned();
    };
    text.replace(s, "***")
}

/// Validates that `uri` uses a supported remote scheme (`sftp://`, `ssh://`, `smb://`, `dav://`,
/// `davs://`, `ftp://`, `ftps://`, `ftpis://`, `mtp://`, `nfs://`) and has a syntactically valid
/// host/device authority and optional numeric port (`1..=65535`).
pub fn validate_remote_uri(uri: &str) -> Result<String, String> {
    let trimmed = uri.trim();
    if trimmed.is_empty() {
        return Err("Remote URI cannot be empty".to_owned());
    }
    if trimmed.chars().any(|c| c.is_control()) {
        return Err("Remote URI contains invalid control characters".to_owned());
    }
    if trimmed.chars().any(|c| c.is_whitespace()) {
        return Err(
            "Remote URI contains spaces or whitespace (percent-encode spaces as %20)".to_owned(),
        );
    }

    let Some(sep_idx) = trimmed.find("://") else {
        return Err(
            "Remote URI must include a scheme (e.g. sftp://, smb://, davs://, ftp://)".to_owned(),
        );
    };

    let scheme_lower = format!("{}://", trimmed[..sep_idx].to_ascii_lowercase());
    if !ALLOWED_SCHEMES.contains(&scheme_lower.as_str()) {
        return Err(format!(
            "Unsupported remote scheme '{}'. Supported: sftp, ssh, smb, dav, davs, ftp, ftps, ftpis, mtp, nfs",
            &trimmed[..sep_idx]
        ));
    }

    let rest = &trimmed[sep_idx + 3..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return Err("Remote URI must include a host or device name".to_owned());
    }

    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    if host_port.is_empty() {
        return Err("Remote URI must include a host or device name".to_owned());
    }

    let is_mtp = scheme_lower == "mtp://";
    validate_host_port(host_port, is_mtp)?;

    Ok(format!("{scheme_lower}{rest}"))
}

fn is_valid_port_str(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && s.parse::<u16>().is_ok_and(|p| p >= 1)
}

fn validate_host_port(host_port: &str, allow_mtp_usb_bracket: bool) -> Result<(), String> {
    if host_port.starts_with('[') {
        let Some(close_idx) = host_port.find(']') else {
            return Err("Remote URI has malformed IPv6 brackets (missing closing ']')".to_owned());
        };
        let inner = &host_port[1..close_idx];
        if inner.is_empty() || inner.contains('[') || inner.contains(']') {
            return Err("Remote URI bracketed host is empty or malformed".to_owned());
        }
        let valid_bracketed = if allow_mtp_usb_bracket && inner.to_ascii_lowercase().starts_with("usb:") {
            let spec = &inner[4..];
            spec.split_once(',').is_some_and(|(bus, dev)| {
                !bus.is_empty()
                    && !dev.is_empty()
                    && bus.bytes().all(|b| b.is_ascii_digit())
                    && dev.bytes().all(|b| b.is_ascii_digit())
            })
        } else {
            inner.contains(':')
                && inner.chars().all(|c| {
                    c.is_ascii_hexdigit() || matches!(c, ':' | '.' | '%' | '-' | '_' | '~')
                })
        };
        if !valid_bracketed {
            return Err("Remote URI has an invalid IPv6 host address".to_owned());
        }

        let after_bracket = &host_port[close_idx + 1..];
        if !after_bracket.is_empty() {
            let Some(port_str) = after_bracket.strip_prefix(':') else {
                return Err("Remote URI has unexpected characters after IPv6 host".to_owned());
            };
            if !is_valid_port_str(port_str) {
                return Err("Remote URI has an invalid port (expected 1-65535)".to_owned());
            }
        }
        return Ok(());
    }

    if host_port.contains('[') || host_port.contains(']') {
        return Err("Remote URI has malformed brackets in host".to_owned());
    }

    if let Some((host, port_str)) = host_port.rsplit_once(':') {
        if host.contains(':') {
            return Err(
                "IPv6 hosts must be enclosed in square brackets (e.g. sftp://[::1]/)".to_owned(),
            );
        }
        if host.is_empty() {
            return Err("Remote URI must include a host name before ':'".to_owned());
        }
        if !is_valid_port_str(port_str) {
            // Never echo raw `port_str` — it may be an inline password prefix when an unencoded
            // `/` split `user:pass/rest@host` before `@`.
            return Err(
                "Remote URI has an invalid port (expected 1-65535); percent-encode special characters in passwords or use the password field"
                    .to_owned(),
            );
        }
    }

    Ok(())
}

/// Strips any inline `:password` from `uri`, returning `(clean_uri, extracted_password)`.
/// Safe for UI fields (e.g. `Ctrl+L` -> `ConnectServer`) so cleartext passwords are moved into
/// the masked password input instead of rendered in the URI box.
pub fn strip_uri_password(uri: &str) -> (String, Option<String>) {
    let (clean, _, _, pass) = split_uri_credentials(uri);
    (clean, pass)
}

/// Strips any inline `:password` from `uri` so passwords are NEVER passed in `gio` argv,
/// returning `(clean_uri, extracted_domain, extracted_user, extracted_password)`.
pub(crate) fn split_uri_credentials(
    uri: &str,
) -> (String, Option<String>, Option<String>, Option<String>) {
    let Some(scheme_end) = uri.find("://") else {
        return (uri.to_owned(), None, None, None);
    };
    let scheme = &uri[..scheme_end];
    let after_scheme = &uri[scheme_end + 3..];
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let rest = &after_scheme[auth_end..];

    if let Some((userinfo, host_port)) = authority.rsplit_once('@') {
        // Only override a bare hostname with a later `@host` after `/` when it cannot be a
        // normal hostname + path (keep `sftp://alice:pw@server/home/bob@corp.com/file` on `server`).
        if let Some((user_domain, _)) = userinfo.split_once(':')
            && let Some(at_pos) = find_credential_at_separator(after_scheme, auth_end)
            && should_override_bare_host_with_later_at(host_port, after_scheme, auth_end, at_pos)
        {
            let raw_pass = &after_scheme[user_domain.len() + 1..at_pos];
            let after_at = &after_scheme[at_pos + 1..];
            let (domain, user) = if scheme.eq_ignore_ascii_case("smb")
                && let Some((d, u)) = user_domain.split_once(';')
            {
                (
                    (!d.is_empty()).then(|| crate::trash_ops::percent_decode(d)),
                    (!u.is_empty()).then(|| crate::trash_ops::percent_decode(u)),
                )
            } else {
                (
                    None,
                    (!user_domain.is_empty())
                        .then(|| crate::trash_ops::percent_decode(user_domain)),
                )
            };
            let clean_uri = if user_domain.is_empty() {
                format!("{scheme}://{after_at}")
            } else {
                format!("{scheme}://{user_domain}@{after_at}")
            };
            return (
                clean_uri,
                domain,
                user,
                Some(crate::trash_ops::percent_decode(raw_pass)),
            );
        }

        let (user_domain, password) = match userinfo.split_once(':') {
            Some((ud, pass)) => (ud, Some(crate::trash_ops::percent_decode(pass))),
            None => (userinfo, None),
        };

        let (domain, user) = if scheme.eq_ignore_ascii_case("smb")
            && let Some((d, u)) = user_domain.split_once(';')
        {
            (
                (!d.is_empty()).then(|| crate::trash_ops::percent_decode(d)),
                (!u.is_empty()).then(|| crate::trash_ops::percent_decode(u)),
            )
        } else {
            (
                None,
                (!user_domain.is_empty()).then(|| crate::trash_ops::percent_decode(user_domain)),
            )
        };

        let clean_uri = if user_domain.is_empty() {
            format!("{scheme}://{host_port}{rest}")
        } else {
            format!("{scheme}://{user_domain}@{host_port}{rest}")
        };

        return (clean_uri, domain, user, password);
    }

    // Fallback for unencoded passwords containing `/`, `?`, or `#` (e.g. `sftp://alice:p/ass@host/dir`
    // or numeric pre-`/` prefixes like `sftp://alice:1234/pw@host/`).
    if !authority.starts_with('[')
        && let Some((user_domain, after_colon)) = authority.split_once(':')
        && let Some(at_pos) = find_credential_at_separator(after_scheme, user_domain.len() + 1)
        && looks_like_credential_with_numeric_prefix(
            scheme,
            user_domain,
            after_colon,
            after_scheme,
            at_pos,
        )
    {
        let raw_pass = &after_scheme[user_domain.len() + 1..at_pos];
        let after_at = &after_scheme[at_pos + 1..];
        let (domain, user) = if scheme.eq_ignore_ascii_case("smb")
            && let Some((d, u)) = user_domain.split_once(';')
        {
            (
                (!d.is_empty()).then(|| crate::trash_ops::percent_decode(d)),
                (!u.is_empty()).then(|| crate::trash_ops::percent_decode(u)),
            )
        } else {
            (
                None,
                (!user_domain.is_empty()).then(|| crate::trash_ops::percent_decode(user_domain)),
            )
        };
        let clean_uri = if user_domain.is_empty() {
            format!("{scheme}://{after_at}")
        } else {
            format!("{scheme}://{user_domain}@{after_at}")
        };
        return (
            clean_uri,
            domain,
            user,
            Some(crate::trash_ops::percent_decode(raw_pass)),
        );
    }

    (uri.to_owned(), None, None, None)
}

fn validate_credential_field(label: &str, value: Option<&str>) -> Result<(), String> {
    if let Some(v) = value
        && v.chars().any(|c| matches!(c, '\r' | '\n' | '\0'))
    {
        return Err(format!(
            "Invalid {label}: newline or NUL control characters are not allowed"
        ));
    }
    Ok(())
}

fn replace_uri_user_domain(
    clean_uri: &str,
    username: Option<&str>,
    domain: Option<&str>,
) -> String {
    let Some(scheme_end) = clean_uri.find("://") else {
        return clean_uri.to_owned();
    };
    let scheme = &clean_uri[..scheme_end];
    let after_scheme = &clean_uri[scheme_end + 3..];
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let rest = &after_scheme[auth_end..];
    let stripped = format!("{scheme}://{host_port}{rest}");
    inject_uri_user_domain(&stripped, username, domain)
}

/// Injects `username` (and SMB `domain`) into a clean URI when the URI authority does not
/// already specify a user, so GVFS connects as the intended user without exposing passwords.
fn inject_uri_user_domain(
    clean_uri: &str,
    username: Option<&str>,
    domain: Option<&str>,
) -> String {
    let user = username.map(str::trim).filter(|s| !s.is_empty());
    let dom = domain.map(str::trim).filter(|s| !s.is_empty());
    if user.is_none() && dom.is_none() {
        return clean_uri.to_owned();
    }
    let Some(scheme_end) = clean_uri.find("://") else {
        return clean_uri.to_owned();
    };
    let scheme = &clean_uri[..scheme_end];
    let after_scheme = &clean_uri[scheme_end + 3..];
    let auth_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..auth_end];
    if authority.contains('@') {
        return clean_uri.to_owned();
    }
    let rest = &after_scheme[auth_end..];
    let is_smb = scheme.eq_ignore_ascii_case("smb");
    let userinfo = match (is_smb, dom, user) {
        (true, Some(d), Some(u)) => {
            format!(
                "{};{}",
                percent_encode_userinfo(d),
                percent_encode_userinfo(u)
            )
        }
        (_, _, Some(u)) => percent_encode_userinfo(u),
        _ => return clean_uri.to_owned(),
    };
    format!("{scheme}://{userinfo}@{authority}{rest}")
}

fn resolve_gvfs_dir(config: &RemoteWorkerConfig) -> Option<PathBuf> {
    if let Some(ref dir) = config.gvfs_dir_override {
        return dir.is_dir().then(|| dir.clone());
    }
    gvfs_runtime_dir()
}

fn scan_mounts_with_config(config: &RemoteWorkerConfig) -> Vec<RemoteMount> {
    let Some(gvfs_dir) = resolve_gvfs_dir(config) else {
        return Vec::new();
    };
    list_gvfs_mounts_in(&gvfs_dir)
}

fn gvfs_runtime_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR")
        && !dir.is_empty()
    {
        let candidate = PathBuf::from(dir).join("gvfs");
        return candidate.is_dir().then_some(candidate);
    }
    #[cfg(unix)]
    {
        // SAFETY: `geteuid` is always safe to call and has no preconditions.
        let uid = unsafe { libc::geteuid() };
        let fallback = PathBuf::from(format!("/run/user/{uid}/gvfs"));
        fallback.is_dir().then_some(fallback)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn list_all_gvfs_paths_in(gvfs_dir: &Path) -> HashSet<PathBuf> {
    let Ok(read_dir) = std::fs::read_dir(gvfs_dir) else {
        return HashSet::new();
    };
    read_dir
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|ft| ft.is_dir()))
        .map(|e| e.path())
        .collect()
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
        // Portable USB devices (phones/cameras via MTP/PTP/AFC) are managed in the DRIVES section.
        let lower = name.to_ascii_lowercase();
        if lower.starts_with("mtp:") || lower.starts_with("gphoto2:") || lower.starts_with("afc:") {
            continue;
        }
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

fn percent_encode_userinfo(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn percent_encode_path_segments(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn format_uri_host(host: &str) -> String {
    if host.starts_with('[') && host.ends_with(']') {
        host.to_owned()
    } else if host.contains(':') {
        format!("[{host}]")
    } else {
        let mut out = String::with_capacity(host.len());
        for &b in host.as_bytes() {
            if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }
}

#[derive(Clone, Debug, Default)]
struct GvfsDirSpec {
    scheme: String,
    host: String,
    share: String,
    user: String,
    domain: String,
    port: Option<u16>,
    prefix: String,
}

fn split_gvfs_params(params: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (idx, ch) in params.char_indices() {
        match ch {
            '[' => depth += 1,
            ']' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&params[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    if start <= params.len() {
        parts.push(&params[start..]);
    }
    parts
}

fn parse_gvfs_dir_spec(dir_name: &str) -> Option<GvfsDirSpec> {
    let (raw_scheme, params_str) = dir_name.split_once(':')?;

    let mut host = String::new();
    let mut server = String::new();
    let mut share = String::new();
    let mut user = String::new();
    let mut domain = String::new();
    let mut port = String::new();
    let mut ssl = false;
    let mut prefix = String::new();
    let mut mountpoint = String::new();

    let mut pairs: Vec<(&str, String)> = Vec::new();
    for seg in split_gvfs_params(params_str) {
        if let Some((k, v)) = seg.split_once('=') {
            pairs.push((k, v.to_owned()));
        } else if let Some((_, last_val)) = pairs.last_mut() {
            // Continuation of previous parameter value containing an unescaped comma.
            last_val.push(',');
            last_val.push_str(seg);
        }
    }

    for (k, raw_v) in pairs {
        let decoded = crate::trash_ops::percent_decode(&raw_v);
        match k {
            "host" => host = decoded,
            "server" => server = decoded,
            "share" => share = decoded,
            "user" => user = decoded,
            "domain" => domain = decoded,
            "port" => port = decoded,
            "ssl" => ssl = decoded.eq_ignore_ascii_case("true"),
            "prefix" => prefix = decoded,
            "mountpoint" => mountpoint = decoded,
            _ => {}
        }
    }

    let raw_lower = raw_scheme.to_ascii_lowercase();
    let scheme = match raw_lower.as_str() {
        "smb-share" | "smb-server" | "smb-network" => "smb".to_owned(),
        "dav" if ssl => "davs".to_owned(),
        "ftp" if ssl => "ftps".to_owned(),
        other => other.to_owned(),
    };

    let target_host = if !host.is_empty() { host } else { server };
    let effective_prefix = if !prefix.is_empty() {
        prefix
    } else {
        mountpoint
    };
    let parsed_port = port.parse::<u16>().ok().filter(|&p| p >= 1);

    Some(GvfsDirSpec {
        scheme,
        host: target_host,
        share,
        user,
        domain,
        port: parsed_port,
        prefix: effective_prefix,
    })
}

fn parse_gvfs_dir_name(dir_name: &str) -> (String, String) {
    let Some(spec) = parse_gvfs_dir_spec(dir_name) else {
        return (dir_name.to_owned(), dir_name.to_owned());
    };

    if spec.host.is_empty() {
        let params = dir_name.split_once(':').map(|(_, p)| p).unwrap_or("");
        return (dir_name.to_owned(), format!("{}://{params}", spec.scheme));
    }

    let mut authority = String::new();
    if spec.scheme == "smb" && !spec.domain.is_empty() && !spec.user.is_empty() {
        authority.push_str(&percent_encode_userinfo(&spec.domain));
        authority.push(';');
        authority.push_str(&percent_encode_userinfo(&spec.user));
        authority.push('@');
    } else if !spec.user.is_empty() {
        authority.push_str(&percent_encode_userinfo(&spec.user));
        authority.push('@');
    }
    authority.push_str(&format_uri_host(&spec.host));
    if let Some(p) = spec.port {
        authority.push(':');
        authority.push_str(&p.to_string());
    }

    let path_suffix = if !spec.share.is_empty() {
        let clean = spec.share.trim_start_matches('/');
        format!("/{}", percent_encode_path_segments(clean))
    } else if !spec.prefix.is_empty() {
        let clean = spec.prefix.trim_start_matches('/');
        format!("/{}", percent_encode_path_segments(clean))
    } else {
        String::new()
    };

    let uri = format!("{}://{authority}{path_suffix}", spec.scheme);
    let label = if !spec.share.is_empty() {
        if !spec.domain.is_empty() && !spec.user.is_empty() {
            format!(
                "{};{}@{}/{} ({})",
                spec.domain, spec.user, spec.host, spec.share, spec.scheme
            )
        } else if !spec.user.is_empty() {
            format!("{}@{}/{} ({})", spec.user, spec.host, spec.share, spec.scheme)
        } else {
            format!("{}/{} ({})", spec.host, spec.share, spec.scheme)
        }
    } else if !spec.user.is_empty() {
        format!("{}@{} ({})", spec.user, spec.host, spec.scheme)
    } else {
        format!("{} ({})", spec.host, spec.scheme)
    };

    (label, uri)
}

fn default_port_for_scheme(scheme: &str) -> Option<u16> {
    match scheme {
        "sftp" | "ssh" => Some(22),
        "ftp" | "ftps" => Some(21),
        "ftpis" => Some(990),
        "smb" => Some(445),
        "dav" => Some(80),
        "davs" => Some(443),
        "nfs" => Some(2049),
        _ => None,
    }
}

fn normalize_host_for_match(host: &str) -> String {
    let trimmed = host.trim();
    let unbracketed = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .unwrap_or(trimmed);
    crate::trash_ops::percent_decode(unbracketed).to_ascii_lowercase()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct NormalizedRemoteUri {
    scheme: String,
    domain: Option<String>,
    user: Option<String>,
    host: String,
    port: Option<u16>,
    path: String,
}

fn normalize_remote_uri(uri: &str) -> Option<NormalizedRemoteUri> {
    let (clean, domain, user, _) = split_uri_credentials(uri.trim());
    let (raw_scheme, rest) = clean.split_once("://")?;
    let mut scheme = raw_scheme.to_ascii_lowercase();
    if scheme == "ssh" {
        scheme = "sftp".to_owned();
    }

    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    let raw_path_and_more = &rest[auth_end..];
    let path_end = raw_path_and_more
        .find(['?', '#'])
        .unwrap_or(raw_path_and_more.len());
    let raw_path = &raw_path_and_more[..path_end];

    let host_port = authority
        .rsplit_once('@')
        .map(|(_, h)| h)
        .unwrap_or(authority);
    let (host_raw, port) = if host_port.starts_with('[')
        && let Some(cb) = host_port.find(']')
    {
        let h = &host_port[1..cb];
        let p = host_port[cb + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok());
        (h, p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':')
        && !h.contains(':')
        && let Ok(p) = p_str.parse::<u16>()
    {
        (h, Some(p))
    } else {
        (host_port, None)
    };

    let default_port = default_port_for_scheme(&scheme);
    let norm_port = port.filter(|&p| Some(p) != default_port);
    let decoded_path = crate::trash_ops::percent_decode(raw_path);
    let clean_path = decoded_path.trim_end_matches('/').to_owned();

    Some(NormalizedRemoteUri {
        scheme,
        domain: domain.map(|d| d.to_ascii_lowercase()),
        user: user.map(|u| u.to_ascii_lowercase()),
        host: normalize_host_for_match(host_raw),
        port: norm_port,
        path: clean_path,
    })
}

fn sanitize_relative_subpath(rel: &str) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in Path::new(rel.trim_start_matches('/')).components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    out
}

fn apply_subpath_to_mount(mount_root: &Path, mount_spec: Option<&GvfsDirSpec>, req: &NormalizedRemoteUri) -> PathBuf {
    let req_path = req.path.trim_matches('/');
    if req_path.is_empty() {
        return mount_root.to_path_buf();
    }

    let rel_str: Option<&str> = match req.scheme.as_str() {
        "smb" => {
            // First segment is the share name; remaining segments are the subpath inside the share.
            if let Some((_, rest)) = req_path.split_once('/') {
                Some(rest)
            } else {
                None
            }
        }
        "dav" | "davs" | "nfs" => {
            if let Some(spec) = mount_spec {
                let prefix = spec.prefix.trim_matches('/');
                if prefix.is_empty() {
                    Some(req_path)
                } else if req_path.eq_ignore_ascii_case(prefix) {
                    None
                } else {
                    req_path
                        .strip_prefix(prefix)
                        .and_then(|s| s.strip_prefix('/'))
                }
            } else {
                Some(req_path)
            }
        }
        _ => Some(req_path),
    };

    if let Some(rel) = rel_str {
        let safe_rel = sanitize_relative_subpath(rel);
        if !safe_rel.as_os_str().is_empty() {
            let candidate = mount_root.join(safe_rel);
            if candidate.is_dir()
                && let (Ok(canon_root), Ok(canon_cand)) =
                    (std::fs::canonicalize(mount_root), std::fs::canonicalize(&candidate))
                && canon_cand.starts_with(&canon_root)
            {
                return candidate;
            }
        }
    }
    mount_root.to_path_buf()
}

fn mount_matches_normalized(mount: &RemoteMount, req: &NormalizedRemoteUri) -> bool {
    let dir_name = mount
        .mount_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if let Some(spec) = parse_gvfs_dir_spec(dir_name) {
        let spec_scheme = if spec.scheme == "ssh" {
            "sftp"
        } else {
            spec.scheme.as_str()
        };
        if spec_scheme != req.scheme {
            return false;
        }
        if normalize_host_for_match(&spec.host) != req.host {
            return false;
        }
        let spec_port = spec
            .port
            .filter(|&p| Some(p) != default_port_for_scheme(spec_scheme));
        if spec_port != req.port {
            return false;
        }
        if let Some(ref req_user) = req.user
            && !spec.user.is_empty()
            && !spec.user.eq_ignore_ascii_case(req_user)
        {
            return false;
        }
        if let Some(ref req_domain) = req.domain
            && !spec.domain.is_empty()
            && !spec.domain.eq_ignore_ascii_case(req_domain)
        {
            return false;
        }
        if spec_scheme == "smb" {
            let req_share = req.path.trim_start_matches('/').split('/').next().unwrap_or("");
            if !spec.share.is_empty() && !req_share.is_empty() && !spec.share.eq_ignore_ascii_case(req_share) {
                return false;
            }
            if spec.share.is_empty() && !req_share.is_empty() {
                return false;
            }
        } else if matches!(spec_scheme, "dav" | "davs" | "nfs") && !spec.prefix.is_empty() {
            let pref = spec.prefix.trim_matches('/');
            let rp = req.path.trim_matches('/');
            if !rp.is_empty()
                && !rp.eq_ignore_ascii_case(pref)
                && !rp.to_ascii_lowercase().starts_with(&format!("{}/", pref.to_ascii_lowercase()))
            {
                return false;
            }
        }
        return true;
    }

    // Fallback: compare normalized mount.uri
    if let Some(m_norm) = normalize_remote_uri(&mount.uri) {
        return m_norm.scheme == req.scheme
            && m_norm.host == req.host
            && m_norm.port == req.port
            && (req.user.is_none() || m_norm.user.is_none() || m_norm.user == req.user);
    }
    false
}

fn find_mounted_path(
    after: &[RemoteMount],
    before: &HashSet<PathBuf>,
    uri: &str,
) -> Option<PathBuf> {
    let req = normalize_remote_uri(uri);

    // 1. Prefer a newly mounted directory that matches the requested URI.
    if let Some(ref r) = req
        && let Some(m) = after
            .iter()
            .find(|m| !before.contains(&m.mount_path) && mount_matches_normalized(m, r))
    {
        let spec = m
            .mount_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_gvfs_dir_spec);
        return Some(apply_subpath_to_mount(&m.mount_path, spec.as_ref(), r));
    }

    // 2. Re-mount / already mounted: normalized structural match across all active mounts.
    // Checked BEFORE single-new-mount fallback so an unrelated concurrent GVFS mount
    // cannot hijack an already-mounted target.
    if let Some(ref r) = req
        && let Some(m) = after.iter().find(|m| mount_matches_normalized(m, r))
    {
        let spec = m
            .mount_path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(parse_gvfs_dir_spec);
        return Some(apply_subpath_to_mount(&m.mount_path, spec.as_ref(), r));
    }

    // 3. Case-insensitive exact URI match across active mounts.
    let uri_lower = redact_uri_credentials(uri)
        .trim_end_matches('/')
        .to_ascii_lowercase();
    if let Some(m) = after
        .iter()
        .find(|m| m.uri.trim_end_matches('/').to_ascii_lowercase() == uri_lower)
    {
        return Some(m.mount_path.clone());
    }

    // 4. Fallback: if exactly one new mount appeared in GVFS (e.g. server alias/redirect),
    // verify scheme parity before adopting it so cross-protocol concurrent mounts never hijack.
    let newly_mounted: Vec<&RemoteMount> = after
        .iter()
        .filter(|m| !before.contains(&m.mount_path))
        .collect();
    if newly_mounted.len() == 1 {
        let m = newly_mounted[0];
        if let Some(ref r) = req {
            let spec = m
                .mount_path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(parse_gvfs_dir_spec);
            let mount_scheme = spec
                .as_ref()
                .map(|s| s.scheme.as_str())
                .or_else(|| {
                    m.uri
                        .split_once("://")
                        .map(|(s, _)| s)
                })
                .map(|s| {
                    let low = s.to_ascii_lowercase();
                    if low == "ssh" { "sftp".to_owned() } else { low }
                });
            if mount_scheme.as_deref() == Some(r.scheme.as_str()) {
                return Some(apply_subpath_to_mount(&m.mount_path, spec.as_ref(), r));
            }
            return None;
        }
        return Some(m.mount_path.clone());
    }

    None
}

fn find_portable_mount_path_in(
    gvfs_dir: &Path,
    before: &HashSet<PathBuf>,
    uri: &str,
) -> Option<PathBuf> {
    let req = normalize_remote_uri(uri)?;
    let prefix = format!("{}:", req.scheme);
    let Ok(rd) = std::fs::read_dir(gvfs_dir) else {
        return None;
    };

    let mut new_candidates = Vec::new();
    for entry in rd.flatten() {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !name.to_ascii_lowercase().starts_with(&prefix) {
            continue;
        }
        let path = entry.path();
        if let Some(spec) = parse_gvfs_dir_spec(&name)
            && normalize_host_for_match(&spec.host) == req.host
        {
            return Some(apply_subpath_to_mount(&path, Some(&spec), &req));
        }
        if !before.contains(&path) {
            new_candidates.push(path);
        }
    }

    if new_candidates.len() == 1 {
        return Some(new_candidates.remove(0));
    }
    None
}

fn wait_for_mounted_path(
    config: &RemoteWorkerConfig,
    before: &HashSet<PathBuf>,
    uri: &str,
    cancel_flag: &AtomicBool,
) -> (Vec<RemoteMount>, Option<PathBuf>) {
    let deadline = Instant::now() + config.fuse_wait_timeout;
    let portable = is_portable_uri(uri);

    loop {
        let gvfs_dir = resolve_gvfs_dir(config);
        let after = gvfs_dir
            .as_deref()
            .map(list_gvfs_mounts_in)
            .unwrap_or_default();

        let found = if portable {
            gvfs_dir
                .as_deref()
                .and_then(|d| find_portable_mount_path_in(d, before, uri))
        } else {
            find_mounted_path(&after, before, uri)
        };

        if found.is_some()
            || Instant::now() >= deadline
            || cancel_flag.load(Ordering::SeqCst)
        {
            return (after, found);
        }
        thread::sleep(Duration::from_millis(50));
    }
}

fn resolve_unmount_target(
    target: &str,
    explicit_mount_path: Option<&Path>,
    mounts: &[RemoteMount],
) -> String {
    if let Some(mp) = explicit_mount_path
        && mp.exists()
    {
        return mp.to_string_lossy().into_owned();
    }
    if !target.is_empty() {
        let as_path = Path::new(target);
        if as_path.is_absolute() && as_path.exists() {
            return target.to_owned();
        }
        // If caller passed a URI (e.g. `mount.uri` from sidebar), prefer its local FUSE
        // `mount_path` so shares with spaces, `#`, SMB domains, or `smb-server:` unmount cleanly.
        if let Some(m) = mounts.iter().find(|m| m.uri == target)
            && m.mount_path.exists()
        {
            return m.mount_path.to_string_lossy().into_owned();
        }
        if let Some(req) = normalize_remote_uri(target)
            && let Some(m) = mounts.iter().find(|m| mount_matches_normalized(m, &req))
            && m.mount_path.exists()
        {
            return m.mount_path.to_string_lossy().into_owned();
        }
    }
    if let Some(mp) = explicit_mount_path {
        return mp.to_string_lossy().into_owned();
    }
    target.to_owned()
}

struct PromptChannel<'a> {
    enabled: &'a AtomicBool,
    next_id: &'a AtomicU64,
    req_tx: &'a Sender<RemotePromptRequest>,
    resp_rx: &'a Receiver<(u64, RemotePromptResponse)>,
    repaint_ctx: &'a egui::Context,
    timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DetectedGioPrompt {
    User {
        default_val: Option<String>,
        context: String,
    },
    Domain {
        default_val: Option<String>,
        context: String,
    },
    Password {
        context: String,
    },
    Question {
        message: String,
        choices: Vec<String>,
        is_host_key: bool,
        is_mismatch: bool,
        is_yes_no: bool,
    },
}

fn parse_bracket_default(line: &str, prefix: &str) -> Option<Option<String>> {
    let rest = line.strip_prefix(prefix)?;
    let trimmed = rest.trim();
    if trimmed == ":" {
        return Some(None);
    }
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix("]:")) {
        let val = inner.trim();
        return Some((!val.is_empty()).then(|| val.to_owned()));
    }
    None
}

fn parse_numbered_choices(text: &str) -> Vec<String> {
    let mut choices = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('[')
            && let Some((num, label)) = rest.split_once(']')
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && label.starts_with(char::is_whitespace)
            && !label.trim().is_empty()
        {
            choices.push(label.trim().to_owned());
        } else if let Some((num, label)) = trimmed.split_once(')')
            && !num.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && !label.trim().is_empty()
        {
            choices.push(label.trim().to_owned());
        }
    }
    choices
}

fn detect_gio_prompt(pending: &str) -> Option<DetectedGioPrompt> {
    let trimmed_end = pending.trim_end_matches([' ', '\t']);
    if trimmed_end.is_empty() {
        return None;
    }
    let last_line = trimmed_end.rsplit('\n').next().unwrap_or(trimmed_end).trim();

    if let Some(default_val) = parse_bracket_default(last_line, "User") {
        return Some(DetectedGioPrompt::User {
            default_val,
            context: pending.trim().to_owned(),
        });
    }
    if let Some(default_val) = parse_bracket_default(last_line, "Domain") {
        return Some(DetectedGioPrompt::Domain {
            default_val,
            context: pending.trim().to_owned(),
        });
    }
    let last_line_lower = last_line.to_ascii_lowercase();
    if last_line == "Password:"
        || (last_line.starts_with("Password [") && last_line.ends_with("]:"))
        || last_line_lower == "passphrase:"
        || (last_line_lower.starts_with("passphrase [") && last_line.ends_with("]:"))
        || (last_line_lower.starts_with("enter passphrase") && last_line.ends_with(':'))
    {
        return Some(DetectedGioPrompt::Password {
            context: pending.trim().to_owned(),
        });
    }
    let is_yes_no =
        last_line.ends_with("(yes/no)?") || last_line.ends_with("(yes/no/[fingerprint])?");
    if (last_line.starts_with("Choice [") && last_line.ends_with("]:"))
        || last_line == "Choice:"
        || is_yes_no
    {
        let lower = pending.to_ascii_lowercase();
        let is_mismatch = lower.contains("host key")
            && (lower.contains("changed") || lower.contains("mismatch"))
            || lower.contains("remote host identification has changed");
        let is_host_key = is_mismatch
            || lower.contains("identity of the remote computer")
            || lower.contains("authenticity of host")
            || lower.contains("fingerprint");
        let mut choices = parse_numbered_choices(pending);
        if choices.is_empty() && is_yes_no {
            choices = vec!["Yes".to_owned(), "No".to_owned()];
        }
        return Some(DetectedGioPrompt::Question {
            message: pending.trim().to_owned(),
            choices,
            is_host_key,
            is_mismatch,
            is_yes_no,
        });
    }

    None
}

fn format_question_reply(choice_idx: usize, choices: &[String], is_yes_no: bool) -> String {
    if is_yes_no {
        let is_yes = choices
            .get(choice_idx.saturating_sub(1))
            .map(|label| {
                let l = label.to_ascii_lowercase();
                l == "yes" || l.contains("log in") || l.contains("continue") || l.contains("accept")
            })
            .unwrap_or(choice_idx == 1);
        if is_yes {
            "yes".to_owned()
        } else {
            "no".to_owned()
        }
    } else {
        choice_idx.to_string()
    }
}

fn write_stdin_line(stdin: &mut Option<std::process::ChildStdin>, line: &str) -> Result<(), String> {
    if line.chars().any(|c| matches!(c, '\r' | '\n' | '\0')) {
        return Err("Invalid stdin reply: newline or NUL control characters are not allowed".to_owned());
    }
    if let Some(w) = stdin.as_mut() {
        writeln!(w, "{line}")
            .map_err(|e| format!("Failed to send input to 'gio mount': {e}"))?;
        w.flush()
            .map_err(|e| format!("Failed to flush input to 'gio mount': {e}"))?;
    }
    Ok(())
}

fn find_accept_choice_index(choices: &[String]) -> Option<usize> {
    choices.iter().enumerate().find_map(|(idx, label)| {
        let l = label.to_ascii_lowercase();
        if l.contains("log in") || l.contains("continue") || l == "yes" || l.contains("accept") {
            Some(idx + 1)
        } else {
            None
        }
    })
}

#[cfg(unix)]
fn set_nonblocking(fd: i32) {
    // SAFETY: valid open fd from ChildStdout/ChildStderr.
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

#[cfg(unix)]
fn child_exited_unreaped(pid: libc::pid_t) -> io::Result<bool> {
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
        // SAFETY: reading `si_pid` from a valid `siginfo_t` populated by `waitid`.
        Ok(unsafe { info.si_pid() } != 0)
    } else {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            Ok(false)
        } else {
            Err(err)
        }
    }
}

/// Terminates the entire isolated process group (`-pid`) while `child` is still unreaped
/// (preventing PID/PGID recycling races), escalating `SIGTERM -> 150ms -> SIGKILL` so
/// stubborn grandchildren holding pipe FDs are always killed before reaping `child`.
#[cfg(unix)]
fn kill_process_group_and_reap(child: &mut Child, child_already_exited: bool) {
    let pid = child.id() as libc::pid_t;
    if pid > 0 {
        // SAFETY: `child` was spawned with `process_group(0)` and has NOT been reaped yet,
        // so its PID/PGID is pinned in the process table and cannot be recycled.
        unsafe {
            let _ = libc::killpg(pid, libc::SIGTERM);
        }
        let grace = Instant::now() + Duration::from_millis(150);
        if !child_already_exited {
            while Instant::now() < grace {
                if child_exited_unreaped(pid).unwrap_or(true) {
                    break;
                }
                thread::sleep(Duration::from_millis(10));
            }
        } else {
            thread::sleep(Duration::from_millis(40));
        }
        // Always follow up with SIGKILL on the process group to clean up any stubborn
        // grandchildren before reaping the group leader.
        unsafe {
            let _ = libc::killpg(pid, libc::SIGKILL);
        }
    } else {
        let _ = child.kill();
    }
    let _ = child.wait();
}

#[cfg(unix)]
const MAX_PROMPT_TAIL_BYTES: usize = 16 * 1024;

#[cfg(unix)]
fn append_prompt_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    if chunk.is_empty() {
        return;
    }
    if chunk.len() >= MAX_PROMPT_TAIL_BYTES {
        tail.clear();
        tail.extend_from_slice(&chunk[chunk.len() - MAX_PROMPT_TAIL_BYTES..]);
        return;
    }
    let overflow = (tail.len() + chunk.len()).saturating_sub(MAX_PROMPT_TAIL_BYTES);
    if overflow > 0 {
        tail.drain(..overflow);
    }
    tail.extend_from_slice(chunk);
}

#[cfg(unix)]
fn drain_nonblocking<R: Read>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    mut prompt_tail: Option<&mut Vec<u8>>,
) -> bool {
    let mut tmp = [0u8; 4096];
    loop {
        match reader.read(&mut tmp) {
            Ok(0) => return true, // EOF
            Ok(n) => {
                if buf.len() < MAX_CAPTURE_BYTES {
                    let take = n.min(MAX_CAPTURE_BYTES - buf.len());
                    buf.extend_from_slice(&tmp[..take]);
                }
                if let Some(tail) = prompt_tail.as_deref_mut() {
                    append_prompt_tail(tail, &tmp[..n]);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return false,
            Err(_) => return true,
        }
    }
}

enum MountAttemptOutcome {
    Success,
    RetryAnonymous,
    RetryWithUpdatedCreds,
    Failed(String),
}

fn run_gio_mount_with_config(
    opts: &RemoteConnectOptions,
    config: &RemoteWorkerConfig,
    cancel_flag: &AtomicBool,
    prompt_ctx: &PromptChannel<'_>,
) -> Result<String, String> {
    let (stripped_uri, uri_domain, uri_user, uri_pass) = split_uri_credentials(&opts.uri);
    let (effective_user, effective_domain, effective_pass, mount_uri) = if opts.anonymous {
        (
            None,
            None,
            None,
            replace_uri_user_domain(&stripped_uri, None, None),
        )
    } else {
        let effective_user = opts.username.clone().or(uri_user);
        let effective_domain = opts.domain.clone().or(uri_domain);
        let effective_pass = opts.password.clone().or(uri_pass);

        validate_credential_field("username", effective_user.as_deref())?;
        validate_credential_field("domain", effective_domain.as_deref())?;
        validate_credential_field("password", effective_pass.as_deref())?;

        let mount_uri = replace_uri_user_domain(
            &stripped_uri,
            effective_user.as_deref(),
            effective_domain.as_deref(),
        );
        (effective_user, effective_domain, effective_pass, mount_uri)
    };

    let mut run_opts = RemoteConnectOptions {
        uri: mount_uri,
        username: effective_user,
        domain: effective_domain,
        password: effective_pass,
        anonymous: opts.anonymous,
        accept_host_key: opts.accept_host_key,
    };

    for _attempt in 0..=MAX_INTERACTIVE_AUTH_ROUNDS {
        match execute_gio_mount_once(&mut run_opts, config, cancel_flag, prompt_ctx) {
            MountAttemptOutcome::Success => return Ok(run_opts.uri),
            MountAttemptOutcome::RetryAnonymous => {
                run_opts.anonymous = true;
                run_opts.username = None;
                run_opts.domain = None;
                run_opts.password = None;
                run_opts.uri = replace_uri_user_domain(&run_opts.uri, None, None);
            }
            MountAttemptOutcome::RetryWithUpdatedCreds => {
                run_opts.uri = replace_uri_user_domain(
                    &run_opts.uri,
                    run_opts.username.as_deref(),
                    run_opts.domain.as_deref(),
                );
            }
            MountAttemptOutcome::Failed(e) => return Err(e),
        }
    }

    Err(format!(
        "Authentication failed for {}: too many login attempts",
        redact_uri_credentials(&run_opts.uri)
    ))
}

#[cfg(unix)]
fn execute_gio_mount_once(
    opts: &mut RemoteConnectOptions,
    config: &RemoteWorkerConfig,
    cancel_flag: &AtomicBool,
    prompt_ctx: &PromptChannel<'_>,
) -> MountAttemptOutcome {
    let safe_uri = redact_uri_credentials(&opts.uri);
    let mut cmd = Command::new(&config.gio_bin);
    cmd.env("LC_ALL", "C").arg("mount");
    if opts.anonymous {
        cmd.arg("-a");
    }
    cmd.args(["--", &opts.uri])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return MountAttemptOutcome::Failed(format!(
                "Failed to run 'gio mount': {e} (is gvfs installed?)"
            ));
        }
    };
    let pid = child.id() as libc::pid_t;

    let mut stdin = child.stdin.take();
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(ref s) = stdout {
        set_nonblocking(s.as_raw_fd());
    }
    if let Some(ref s) = stderr {
        set_nonblocking(s.as_raw_fd());
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut prompt_tail = Vec::new();
    let mut stdout_eof = stdout.is_none();
    let mut stderr_eof = stderr.is_none();
    let mut deadline = Instant::now() + config.connect_timeout;
    let mut child_exited = false;
    let mut exit_seen_at: Option<Instant> = None;

    let mut submitted_password_rounds: u32 = 0;
    let mut creds_used_in_round = false;
    let mut user_supplied_interactive_in_round = false;

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            drop(stdin);
            kill_process_group_and_reap(&mut child, child_exited);
            return MountAttemptOutcome::Failed(format!("Cancelled connecting to {safe_uri}"));
        }

        if !child_exited && Instant::now() >= deadline {
            drop(stdin);
            kill_process_group_and_reap(&mut child, false);
            return MountAttemptOutcome::Failed(format!(
                "Timed out connecting to {safe_uri} after {}s (server unreachable or not responding)",
                config.connect_timeout.as_secs()
            ));
        }

        let mut poll_fds = [
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut nfds = 0usize;
        let mut stdout_idx = None;
        let mut stderr_idx = None;
        if !stdout_eof && let Some(ref s) = stdout {
            stdout_idx = Some(nfds);
            poll_fds[nfds].fd = s.as_raw_fd();
            nfds += 1;
        }
        if !stderr_eof && let Some(ref s) = stderr {
            stderr_idx = Some(nfds);
            poll_fds[nfds].fd = s.as_raw_fd();
            nfds += 1;
        }

        if nfds > 0 {
            // SAFETY: poll_fds contains valid open descriptors up to `nfds`.
            let _ = unsafe { libc::poll(poll_fds.as_mut_ptr(), nfds as libc::nfds_t, 50) };
            if let Some(i) = stdout_idx
                && poll_fds[i].revents != 0
                && let Some(ref mut s) = stdout
            {
                stdout_eof = drain_nonblocking(s, &mut stdout_buf, Some(&mut prompt_tail));
            }
            if let Some(i) = stderr_idx
                && poll_fds[i].revents != 0
                && let Some(ref mut s) = stderr
            {
                stderr_eof = drain_nonblocking(s, &mut stderr_buf, None);
            }
        } else {
            thread::sleep(Duration::from_millis(20));
        }

        // Handle interactive prompts emitted on stdout while child is still alive.
        if !child_exited && !prompt_tail.is_empty() {
            let pending = String::from_utf8_lossy(&prompt_tail).into_owned();
            if let Some(detected) = detect_gio_prompt(&pending) {
                prompt_tail.clear();

                match detected {
                    DetectedGioPrompt::User {
                        default_val,
                        context,
                    } => {
                        let repeated_auth =
                            submitted_password_rounds > 0 && !user_supplied_interactive_in_round;
                        if repeated_auth {
                            if !prompt_ctx.enabled.load(Ordering::SeqCst)
                                || submitted_password_rounds >= MAX_INTERACTIVE_AUTH_ROUNDS
                            {
                                drop(stdin);
                                kill_process_group_and_reap(&mut child, false);
                                return MountAttemptOutcome::Failed(format!(
                                    "Authentication failed for {safe_uri}: invalid username, domain, or password"
                                ));
                            }
                            // Clear failed password so the user can fix username/domain/password.
                            opts.password = None;
                        }

                        if repeated_auth || (opts.username.is_none() && opts.password.is_none()) {
                            if prompt_ctx.enabled.load(Ordering::SeqCst) {
                                let prompt_msg = if repeated_auth {
                                    format!("Previous credentials were rejected.\n{context}")
                                } else {
                                    context
                                };
                                match request_interactive_prompt(
                                    prompt_ctx,
                                    &safe_uri,
                                    &prompt_msg,
                                    RemotePromptKind::Credentials {
                                        ask_user: true,
                                        ask_domain: opts.uri.starts_with("smb://"),
                                        ask_password: true,
                                        default_user: opts
                                            .username
                                            .clone()
                                            .or_else(|| default_val.clone()),
                                        default_domain: opts.domain.clone(),
                                    },
                                    cancel_flag,
                                ) {
                                    Ok(RemotePromptResponse::Credentials {
                                        username,
                                        domain,
                                        password,
                                        anonymous,
                                    }) => {
                                        if anonymous {
                                            drop(stdin);
                                            kill_process_group_and_reap(&mut child, false);
                                            return MountAttemptOutcome::RetryAnonymous;
                                        }
                                        if let Err(err) = validate_credential_field(
                                            "username",
                                            username.as_deref(),
                                        )
                                        .and_then(|()| {
                                            validate_credential_field("domain", domain.as_deref())
                                        })
                                        .and_then(|()| {
                                            validate_credential_field(
                                                "password",
                                                password.as_deref(),
                                            )
                                        }) {
                                            drop(stdin);
                                            kill_process_group_and_reap(&mut child, false);
                                            return MountAttemptOutcome::Failed(err);
                                        }
                                        opts.username = username.or(default_val.clone());
                                        if domain.is_some() {
                                            opts.domain = domain;
                                        }
                                        opts.password = password;
                                        user_supplied_interactive_in_round = true;
                                        deadline = Instant::now() + config.connect_timeout;
                                    }
                                    Ok(RemotePromptResponse::Cancel)
                                    | Ok(RemotePromptResponse::Choice(_)) => {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(format!(
                                            "Authentication cancelled for {safe_uri}"
                                        ));
                                    }
                                    Err(err) => {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(err);
                                    }
                                }
                            } else {
                                drop(stdin);
                                kill_process_group_and_reap(&mut child, false);
                                return MountAttemptOutcome::Failed(format!(
                                    "Authentication required for {safe_uri}: provide username and password (or enable anonymous/SSH key auth)"
                                ));
                            }
                        }

                        let reply = opts
                            .username
                            .as_deref()
                            .or(default_val.as_deref())
                            .unwrap_or("");
                        if let Err(err) = write_stdin_line(&mut stdin, reply) {
                            drop(stdin);
                            kill_process_group_and_reap(&mut child, false);
                            return MountAttemptOutcome::Failed(err);
                        }
                        creds_used_in_round = true;
                    }
                    DetectedGioPrompt::Domain {
                        default_val,
                        context,
                    } => {
                        if opts.domain.is_none()
                            && opts.password.is_none()
                            && !user_supplied_interactive_in_round
                            && prompt_ctx.enabled.load(Ordering::SeqCst)
                        {
                            match request_interactive_prompt(
                                prompt_ctx,
                                &safe_uri,
                                &context,
                                RemotePromptKind::Credentials {
                                    ask_user: false,
                                    ask_domain: true,
                                    ask_password: true,
                                    default_user: opts.username.clone(),
                                    default_domain: default_val.clone(),
                                },
                                cancel_flag,
                            ) {
                                Ok(RemotePromptResponse::Credentials {
                                    domain,
                                    password,
                                    anonymous,
                                    ..
                                }) => {
                                    if anonymous {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::RetryAnonymous;
                                    }
                                    if let Err(err) =
                                        validate_credential_field("domain", domain.as_deref())
                                            .and_then(|()| {
                                                validate_credential_field(
                                                    "password",
                                                    password.as_deref(),
                                                )
                                            })
                                    {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(err);
                                    }
                                    opts.domain = domain.or(default_val.clone());
                                    if password.is_some() {
                                        opts.password = password;
                                    }
                                    user_supplied_interactive_in_round = true;
                                    deadline = Instant::now() + config.connect_timeout;
                                }
                                Ok(_) => {
                                    drop(stdin);
                                    kill_process_group_and_reap(&mut child, false);
                                    return MountAttemptOutcome::Failed(format!(
                                        "Authentication cancelled for {safe_uri}"
                                    ));
                                }
                                Err(err) => {
                                    drop(stdin);
                                    kill_process_group_and_reap(&mut child, false);
                                    return MountAttemptOutcome::Failed(err);
                                }
                            }
                        }
                        let final_dom = opts
                            .domain
                            .as_deref()
                            .or(default_val.as_deref())
                            .unwrap_or("");
                        if let Err(err) = write_stdin_line(&mut stdin, final_dom) {
                            drop(stdin);
                            kill_process_group_and_reap(&mut child, false);
                            return MountAttemptOutcome::Failed(err);
                        }
                    }
                    DetectedGioPrompt::Password { context } => {
                        let repeated_auth =
                            submitted_password_rounds > 0 && !user_supplied_interactive_in_round;
                        if repeated_auth {
                            if !prompt_ctx.enabled.load(Ordering::SeqCst)
                                || submitted_password_rounds >= MAX_INTERACTIVE_AUTH_ROUNDS
                            {
                                drop(stdin);
                                kill_process_group_and_reap(&mut child, false);
                                return MountAttemptOutcome::Failed(format!(
                                    "Authentication failed for {safe_uri}: invalid username, domain, or password"
                                ));
                            }
                            opts.password = None;
                        }

                        if opts.password.is_none() {
                            if prompt_ctx.enabled.load(Ordering::SeqCst) {
                                let prompt_msg = if submitted_password_rounds > 0 {
                                    format!("Previous credentials were rejected.\n{context}")
                                } else {
                                    context
                                };
                                let ask_user = repeated_auth;
                                let ask_domain = opts.uri.starts_with("smb://")
                                    && (repeated_auth || opts.domain.is_none());
                                match request_interactive_prompt(
                                    prompt_ctx,
                                    &safe_uri,
                                    &prompt_msg,
                                    RemotePromptKind::Credentials {
                                        ask_user,
                                        ask_domain,
                                        ask_password: true,
                                        default_user: opts.username.clone(),
                                        default_domain: opts.domain.clone(),
                                    },
                                    cancel_flag,
                                ) {
                                    Ok(RemotePromptResponse::Credentials {
                                        username,
                                        domain,
                                        password,
                                        anonymous,
                                    }) => {
                                        if anonymous {
                                            drop(stdin);
                                            kill_process_group_and_reap(&mut child, false);
                                            return MountAttemptOutcome::RetryAnonymous;
                                        }
                                        if let Err(err) = validate_credential_field(
                                            "username",
                                            username.as_deref(),
                                        )
                                        .and_then(|()| {
                                            validate_credential_field("domain", domain.as_deref())
                                        })
                                        .and_then(|()| {
                                            validate_credential_field(
                                                "password",
                                                password.as_deref(),
                                            )
                                        }) {
                                            drop(stdin);
                                            kill_process_group_and_reap(&mut child, false);
                                            return MountAttemptOutcome::Failed(err);
                                        }
                                        let user_changed = username
                                            .as_deref()
                                            .is_some_and(|u| opts.username.as_deref() != Some(u));
                                        let domain_changed = domain
                                            .as_deref()
                                            .is_some_and(|d| opts.domain.as_deref() != Some(d));
                                        if username.is_some() {
                                            opts.username = username;
                                        }
                                        if domain.is_some() {
                                            opts.domain = domain;
                                        }
                                        opts.password = password;
                                        if (repeated_auth && user_changed) || domain_changed {
                                            drop(stdin);
                                            kill_process_group_and_reap(&mut child, false);
                                            return MountAttemptOutcome::RetryWithUpdatedCreds;
                                        }
                                        deadline = Instant::now() + config.connect_timeout;
                                    }
                                    Ok(_) => {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(format!(
                                            "Authentication cancelled for {safe_uri}"
                                        ));
                                    }
                                    Err(err) => {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(err);
                                    }
                                }
                            } else {
                                drop(stdin);
                                kill_process_group_and_reap(&mut child, false);
                                return MountAttemptOutcome::Failed(format!(
                                    "Authentication required for {safe_uri}: provide a password (or configure SSH key/keyring)"
                                ));
                            }
                        }

                        let pass = opts.password.as_deref().unwrap_or("");
                        if let Err(err) = write_stdin_line(&mut stdin, pass) {
                            drop(stdin);
                            kill_process_group_and_reap(&mut child, false);
                            return MountAttemptOutcome::Failed(err);
                        }
                        submitted_password_rounds += 1;
                        creds_used_in_round = true;
                        user_supplied_interactive_in_round = false;
                    }
                    DetectedGioPrompt::Question {
                        message,
                        choices,
                        is_host_key,
                        is_mismatch,
                        is_yes_no,
                    } => {
                        if is_mismatch {
                            drop(stdin);
                            kill_process_group_and_reap(&mut child, false);
                            return MountAttemptOutcome::Failed(format!(
                                "SSH host key mismatch for {safe_uri}: remote host key changed (check ~/.ssh/known_hosts)"
                            ));
                        }
                        if is_host_key && opts.accept_host_key {
                            let idx = find_accept_choice_index(&choices).unwrap_or(1);
                            let reply = format_question_reply(idx, &choices, is_yes_no);
                            if let Err(err) = write_stdin_line(&mut stdin, &reply) {
                                drop(stdin);
                                kill_process_group_and_reap(&mut child, false);
                                return MountAttemptOutcome::Failed(err);
                            }
                        } else if prompt_ctx.enabled.load(Ordering::SeqCst) {
                            let kind = if is_host_key {
                                RemotePromptKind::HostKey {
                                    message: message.clone(),
                                    choices: choices.clone(),
                                    is_mismatch,
                                }
                            } else {
                                RemotePromptKind::Question {
                                    message: message.clone(),
                                    choices: choices.clone(),
                                }
                            };
                            match request_interactive_prompt(
                                prompt_ctx,
                                &safe_uri,
                                &message,
                                kind,
                                cancel_flag,
                            ) {
                                Ok(RemotePromptResponse::Choice(idx)) if idx >= 1 => {
                                    let reply = format_question_reply(idx, &choices, is_yes_no);
                                    if let Err(err) = write_stdin_line(&mut stdin, &reply) {
                                        drop(stdin);
                                        kill_process_group_and_reap(&mut child, false);
                                        return MountAttemptOutcome::Failed(err);
                                    }
                                    deadline = Instant::now() + config.connect_timeout;
                                }
                                Ok(_) => {
                                    drop(stdin);
                                    kill_process_group_and_reap(&mut child, false);
                                    return MountAttemptOutcome::Failed(format!(
                                        "Connection cancelled at prompt for {safe_uri}"
                                    ));
                                }
                                Err(err) => {
                                    drop(stdin);
                                    kill_process_group_and_reap(&mut child, false);
                                    return MountAttemptOutcome::Failed(err);
                                }
                            }
                        } else {
                            drop(stdin);
                            kill_process_group_and_reap(&mut child, false);
                            if is_host_key {
                                return MountAttemptOutcome::Failed(format!(
                                    "SSH host key verification required for {safe_uri}: host is not in ~/.ssh/known_hosts (connect once via ssh or approve the host key)"
                                ));
                            }
                            return MountAttemptOutcome::Failed(format!(
                                "Interactive confirmation required for {safe_uri}: {}",
                                redact_literal_secret(
                                    &redact_embedded_uris(&message),
                                    opts.password.as_deref()
                                )
                            ));
                        }
                    }
                }
            }
        }

        if !child_exited {
            match child_exited_unreaped(pid) {
                Ok(true) => {
                    child_exited = true;
                    exit_seen_at = Some(Instant::now());
                }
                Ok(false) => {}
                Err(e) => {
                    drop(stdin);
                    kill_process_group_and_reap(&mut child, false);
                    return MountAttemptOutcome::Failed(format!(
                        "Failed while waiting for 'gio mount': {e}"
                    ));
                }
            }
        }

        if child_exited
            && ((stdout_eof && stderr_eof)
                || exit_seen_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(100)))
        {
            break;
        }
    }

    drop(stdin);
    // Clean up any stubborn grandchild still holding inherited pipe FDs BEFORE reaping `child`
    // so PID/PGID cannot be recycled.
    if !stdout_eof || !stderr_eof {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGTERM);
            }
            thread::sleep(Duration::from_millis(40));
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    let status = match child.wait() {
        Ok(st) => st,
        Err(e) => {
            return MountAttemptOutcome::Failed(format!(
                "Failed to collect 'gio mount' exit status: {e}"
            ));
        }
    };
    if status.success() {
        MountAttemptOutcome::Success
    } else {
        let raw_stdout = String::from_utf8_lossy(&stdout_buf);
        let raw_stderr = String::from_utf8_lossy(&stderr_buf);
        let combined_lower = format!("{raw_stderr}\n{raw_stdout}").to_ascii_lowercase();
        if combined_lower.contains("already mounted") {
            return MountAttemptOutcome::Success;
        }
        let clean_stdout = redact_literal_secret(
            &redact_embedded_uris(raw_stdout.trim()),
            opts.password.as_deref(),
        );
        let clean_stderr = redact_literal_secret(
            &redact_embedded_uris(raw_stderr.trim()),
            opts.password.as_deref(),
        );
        if creds_used_in_round
            && clean_stderr.is_empty()
            && clean_stdout.to_ascii_lowercase().contains("authentication required")
        {
            return MountAttemptOutcome::Failed(format!(
                "Authentication failed for {safe_uri}: invalid username, domain, or password"
            ));
        }
        MountAttemptOutcome::Failed(classify_remote_error(
            &opts.uri,
            &clean_stdout,
            &clean_stderr,
            status.code(),
        ))
    }
}

fn request_interactive_prompt(
    prompt_ctx: &PromptChannel<'_>,
    safe_uri: &str,
    message: &str,
    kind: RemotePromptKind,
    cancel_flag: &AtomicBool,
) -> Result<RemotePromptResponse, String> {
    let id = prompt_ctx.next_id.fetch_add(1, Ordering::SeqCst);
    let req = RemotePromptRequest {
        id,
        uri: safe_uri.to_owned(),
        message: redact_embedded_uris(message),
        kind,
    };
    if prompt_ctx.req_tx.send(req).is_err() {
        return Err(format!("Prompt channel closed for {safe_uri}"));
    }
    prompt_ctx.repaint_ctx.request_repaint();

    let deadline = Instant::now() + prompt_ctx.timeout;
    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            return Ok(RemotePromptResponse::Cancel);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "Timed out waiting for prompt response for {safe_uri}"
            ));
        }
        match prompt_ctx.resp_rx.recv_timeout(Duration::from_millis(50)) {
            Ok((resp_id, resp)) if resp_id == id || resp_id == 0 => return Ok(resp),
            Ok(_) => continue, // Ignore stale response from an earlier prompt ID.
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => {
                return Err(format!("Prompt channel disconnected for {safe_uri}"));
            }
        }
    }
}

#[cfg(not(unix))]
fn execute_gio_mount_once(
    _opts: &mut RemoteConnectOptions,
    _config: &RemoteWorkerConfig,
    _cancel_flag: &AtomicBool,
    _prompt_ctx: &PromptChannel<'_>,
) -> MountAttemptOutcome {
    MountAttemptOutcome::Failed(
        "GVFS remote mounts are available on Linux; on Windows, enter UNC paths (\\\\server\\share) directly in the location bar.".to_owned(),
    )
}

#[cfg(unix)]
fn run_gio_unmount_with_config(
    target: &str,
    force: bool,
    config: &RemoteWorkerConfig,
    cancel_flag: &AtomicBool,
) -> Result<(), String> {
    let safe_target = redact_uri_credentials(target);
    let mut cmd = Command::new(&config.gio_bin);
    cmd.env("LC_ALL", "C").args(["mount", "-u"]);
    if force {
        cmd.arg("-f");
    }
    cmd.args(["--", target])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0);

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to run 'gio mount -u': {e}"))?;
    let pid = child.id() as libc::pid_t;

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if let Some(ref s) = stdout {
        set_nonblocking(s.as_raw_fd());
    }
    if let Some(ref s) = stderr {
        set_nonblocking(s.as_raw_fd());
    }

    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    let mut stdout_eof = stdout.is_none();
    let mut stderr_eof = stderr.is_none();
    let deadline = Instant::now() + config.unmount_timeout;
    let mut child_exited = false;
    let mut exit_seen_at: Option<Instant> = None;

    loop {
        if cancel_flag.load(Ordering::SeqCst) {
            kill_process_group_and_reap(&mut child, child_exited);
            return Err(format!("Cancelled disconnecting {safe_target}"));
        }
        if !child_exited && Instant::now() >= deadline {
            kill_process_group_and_reap(&mut child, false);
            return Err(format!(
                "Timed out disconnecting {safe_target} after {}s",
                config.unmount_timeout.as_secs()
            ));
        }

        let mut poll_fds = [
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: -1,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let mut nfds = 0usize;
        let mut stdout_idx = None;
        let mut stderr_idx = None;
        if !stdout_eof && let Some(ref s) = stdout {
            stdout_idx = Some(nfds);
            poll_fds[nfds].fd = s.as_raw_fd();
            nfds += 1;
        }
        if !stderr_eof && let Some(ref s) = stderr {
            stderr_idx = Some(nfds);
            poll_fds[nfds].fd = s.as_raw_fd();
            nfds += 1;
        }

        if nfds > 0 {
            // SAFETY: poll_fds contains valid open descriptors up to `nfds`.
            let _ = unsafe { libc::poll(poll_fds.as_mut_ptr(), nfds as libc::nfds_t, 50) };
            if let Some(i) = stdout_idx
                && poll_fds[i].revents != 0
                && let Some(ref mut s) = stdout
            {
                stdout_eof = drain_nonblocking(s, &mut stdout_buf, None);
            }
            if let Some(i) = stderr_idx
                && poll_fds[i].revents != 0
                && let Some(ref mut s) = stderr
            {
                stderr_eof = drain_nonblocking(s, &mut stderr_buf, None);
            }
        } else {
            thread::sleep(Duration::from_millis(20));
        }

        if !child_exited {
            match child_exited_unreaped(pid) {
                Ok(true) => {
                    child_exited = true;
                    exit_seen_at = Some(Instant::now());
                }
                Ok(false) => {}
                Err(e) => {
                    kill_process_group_and_reap(&mut child, false);
                    return Err(format!("Failed while waiting for 'gio mount -u': {e}"));
                }
            }
        }

        if child_exited
            && ((stdout_eof && stderr_eof)
                || exit_seen_at.is_some_and(|t| t.elapsed() >= Duration::from_millis(100)))
        {
            break;
        }
    }

    if !stdout_eof || !stderr_eof {
        let pgid = child.id() as libc::pid_t;
        if pgid > 0 {
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGTERM);
            }
            thread::sleep(Duration::from_millis(40));
            unsafe {
                let _ = libc::killpg(pgid, libc::SIGKILL);
            }
        }
    }

    let status = child
        .wait()
        .map_err(|e| format!("Failed to collect 'gio mount -u' exit status: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        let raw_stderr = String::from_utf8_lossy(&stderr_buf);
        let raw_stdout = String::from_utf8_lossy(&stdout_buf);
        let combined_lower = format!("{raw_stderr}\n{raw_stdout}").to_ascii_lowercase();
        if combined_lower.contains("not mounted") {
            return Ok(());
        }
        let clean_stderr = redact_embedded_uris(raw_stderr.trim());
        let clean_stdout = redact_embedded_uris(raw_stdout.trim());
        if !clean_stderr.is_empty() {
            Err(clean_stderr)
        } else if !clean_stdout.is_empty() {
            Err(clean_stdout)
        } else {
            Err(format!("Failed to unmount {safe_target} ({status})"))
        }
    }
}

#[cfg(not(unix))]
fn run_gio_unmount_with_config(
    _target: &str,
    _force: bool,
    _config: &RemoteWorkerConfig,
    _cancel_flag: &AtomicBool,
) -> Result<(), String> {
    Err("GVFS unmount is only available on Linux.".to_owned())
}

/// Maps raw `gio mount` stdout/stderr output and URI scheme to an actionable user diagnostic.
pub fn classify_remote_error(
    uri: &str,
    stdout: &str,
    stderr: &str,
    exit_code: Option<i32>,
) -> String {
    let safe_uri = redact_uri_credentials(uri);
    let clean_err = redact_embedded_uris(stderr.trim());
    let clean_out = redact_embedded_uris(stdout.trim());
    let combined_lower = format!("{clean_err}\n{clean_out}").to_ascii_lowercase();
    let scheme = uri
        .trim()
        .split_once("://")
        .map(|(s, _)| s.to_ascii_lowercase())
        .unwrap_or_default();

    // Check for disabled GVFS / missing D-Bus session bus.
    let vfs_local = std::env::var("GIO_USE_VFS")
        .is_ok_and(|v| v.trim().eq_ignore_ascii_case("local"));
    let dbus_missing = std::env::var_os("DBUS_SESSION_BUS_ADDRESS")
        .is_none_or(|v| v.is_empty());

    if combined_lower.contains("location is not mountable")
        || combined_lower.contains("operation not supported")
        || combined_lower.contains("volume doesn't implement mount")
    {
        if vfs_local {
            return format!(
                "Cannot mount {safe_uri}: GVFS is disabled because GIO_USE_VFS=local is set in the environment"
            );
        }
        if dbus_missing {
            return format!(
                "Cannot mount {safe_uri}: D-Bus session bus (DBUS_SESSION_BUS_ADDRESS) is unavailable for GVFS"
            );
        }
        return match scheme.as_str() {
            "dav" | "davs" => format!(
                "WebDAV backend not installed for {safe_uri}: install 'gvfs-dnssd' (Arch) or 'gvfs-backends' (Debian/Ubuntu) to enable dav:// and davs:// mounts"
            ),
            "smb" => format!(
                "SMB backend not installed for {safe_uri}: install 'gvfs-smb' (or 'gvfs-backends')"
            ),
            "nfs" => format!(
                "NFS backend not installed for {safe_uri}: install 'gvfs-nfs' (or 'gvfs-backends')"
            ),
            "mtp" => format!(
                "MTP backend not installed for {safe_uri}: install 'gvfs-mtp' (or 'gvfs-backends')"
            ),
            "afc" => format!(
                "iOS AFC backend not installed for {safe_uri}: install 'gvfs-afc' (or 'gvfs-backends')"
            ),
            _ => format!(
                "Location {safe_uri} is not mountable (ensure the matching GVFS backend is installed)"
            ),
        };
    }

    if (combined_lower.contains("host key")
        && (combined_lower.contains("changed") || combined_lower.contains("mismatch")))
        || combined_lower.contains("remote host identification has changed")
    {
        return format!(
            "SSH host key mismatch for {safe_uri}: remote host key does not match ~/.ssh/known_hosts"
        );
    }

    if combined_lower.contains("identity of the remote computer")
        || combined_lower.contains("authenticity of host")
    {
        return format!(
            "SSH host key verification required for {safe_uri}: host is not in ~/.ssh/known_hosts"
        );
    }

    if combined_lower.contains("authentication required")
        || combined_lower.contains("enter password")
        || combined_lower.contains("enter user and password")
        || combined_lower.contains("password dialog cancelled")
    {
        return format!(
            "Authentication required for {safe_uri}: provide credentials or configure SSH key/keyring"
        );
    }

    if !clean_err.is_empty() {
        clean_err
    } else if !clean_out.is_empty() {
        clean_out
    } else if let Some(code) = exit_code {
        format!("Failed to mount {safe_uri} (exit status: {code})")
    } else {
        format!("Failed to mount {safe_uri}")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::time::{SystemTime, UNIX_EPOCH};

    impl RemoteWorker {
        fn connect(&self, uri: String) {
            self.connect_with_options(RemoteConnectOptions::from_uri(uri));
        }

        fn disconnect_with_force(&self, uri_or_path: String, force: bool) {
            let (op_id, cancel) = self.begin_op();
            if self
                .cmd_tx
                .send(RemoteCommand::Disconnect {
                    op_id,
                    target: uri_or_path,
                    mount_path: None,
                    force,
                    cancel,
                })
                .is_err()
            {
                self.abort_enqueued_op(op_id, "Remote worker thread is unavailable".to_owned());
            }
        }
    }

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-remote-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    fn write_executable_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, body).expect("write script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("chmod +x");
        path
    }

    fn wait_for_event(worker: &RemoteWorker, timeout: Duration) -> Option<RemoteEvent> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(ev) = worker.poll() {
                return Some(ev);
            }
            thread::sleep(Duration::from_millis(15));
        }
        None
    }

    fn drain_initial_mounts(worker: &RemoteWorker) -> Vec<RemoteMount> {
        match wait_for_event(worker, Duration::from_secs(2)) {
            Some(RemoteEvent::MountsUpdated(m)) => m,
            other => panic!("expected initial MountsUpdated, got {other:?}"),
        }
    }

    #[test]
    fn validates_supported_and_rejected_uris() {
        assert_eq!(
            validate_remote_uri("sftp://alice@example.com/home/alice").unwrap(),
            "sftp://alice@example.com/home/alice"
        );
        assert_eq!(
            validate_remote_uri("ssh://alice@example.com:2222/srv").unwrap(),
            "ssh://alice@example.com:2222/srv"
        );
        assert_eq!(
            validate_remote_uri("  SMB://nas.local/media  ").unwrap(),
            "smb://nas.local/media"
        );
        assert_eq!(
            validate_remote_uri("smb://CORP;alice@nas.local/My%20Share/%E6%97%A5%E6%9C%AC")
                .unwrap(),
            "smb://CORP;alice@nas.local/My%20Share/%E6%97%A5%E6%9C%AC"
        );
        assert_eq!(
            validate_remote_uri("davs://cloud.example.com/dav").unwrap(),
            "davs://cloud.example.com/dav"
        );
        assert!(validate_remote_uri("dav://cloud.example.com:8080/dav").is_ok());
        assert!(validate_remote_uri("ftp://ftp.example.com").is_ok());
        assert!(validate_remote_uri("ftps://ftp.example.com").is_ok());
        assert!(validate_remote_uri("ftpis://ftp.example.com:990/pub").is_ok());
        assert!(validate_remote_uri("mtp://Pixel_8").is_ok());
        assert!(validate_remote_uri("mtp://[usb:001,016]/").is_ok());
        assert!(validate_remote_uri("nfs://192.168.1.10/export").is_ok());
        assert!(validate_remote_uri("sftp://[::1]:2222/dir").is_ok());
        assert!(validate_remote_uri("sftp://alice@[2001:db8::1]/").is_ok());
        assert!(validate_remote_uri("sftp://host.local?a=@").is_ok());

        // Malformed / rejected cases
        for bad in [
            "",
            "   ",
            "http://example.com",
            "file:///etc/passwd",
            "javascript://alert(1)",
            "sftp://",
            "sftp://user@",
            "sftp://:22/",
            "sftp://user@:22/",
            "sftp://host:0",
            "sftp://host:65536",
            "sftp://host:99999/",
            "sftp://host:abc",
            "sftp://host:",
            "sftp://[]/",
            "sftp://[::1/",
            "sftp://::1/",
            "sftp://[::1]:abc/",
            "sftp://[::1]extra/",
            "sftp://?query",
            "sftp://#frag",
            "sftp://bad host/dir",
            "sftp://host\nwithnewline",
            "sftp://host\twith-tab",
        ] {
            assert!(
                validate_remote_uri(bad).is_err(),
                "expected URI to be rejected: {bad:?}"
            );
        }
    }

    #[test]
    fn scans_gvfs_directory_and_parses_mount_names() {
        let dir = unique_temp_dir("gvfs");
        std::fs::create_dir_all(dir.join("sftp:host=box.local,user=alice")).unwrap();
        std::fs::create_dir_all(dir.join("smb-share:server=nas.local,share=photos")).unwrap();
        std::fs::create_dir_all(dir.join("dav:host=cloud.org,ssl=true,prefix=%2Fremote%2Fdav"))
            .unwrap();
        // Portable USB phone mounts are surfaced in DRIVES, not duplicated under NETWORK.
        std::fs::create_dir_all(dir.join("mtp:host=SAMSUNG_SAMSUNG_Android_RFCW90AAAAP")).unwrap();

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
    fn parse_gvfs_dir_name_handles_domain_ipv6_smb_server_and_special_chars() {
        let (label, uri) = parse_gvfs_dir_name(
            "smb-share:domain=CORP,server=nas.local,share=My%20%231%20Share,user=alice%40corp.com",
        );
        assert_eq!(uri, "smb://CORP;alice%40corp.com@nas.local/My%20%231%20Share");
        assert_eq!(label, "CORP;alice@corp.com@nas.local/My #1 Share (smb)");

        let (label, uri) = parse_gvfs_dir_name("smb-server:server=nas.local");
        assert_eq!(uri, "smb://nas.local");
        assert_eq!(label, "nas.local (smb)");

        let (_, uri_unbracketed_v6) = parse_gvfs_dir_name("sftp:host=::1,port=2222,user=alice");
        assert_eq!(uri_unbracketed_v6, "sftp://alice@[::1]:2222");

        let (_, uri_bracketed_v6) = parse_gvfs_dir_name("sftp:host=[::1],port=2222");
        assert_eq!(uri_bracketed_v6, "sftp://[::1]:2222");

        let (_, uri_nfs) = parse_gvfs_dir_name("nfs:host=10.0.0.5,prefix=%2Fexport%2Fdata");
        assert_eq!(uri_nfs, "nfs://10.0.0.5/export/data");

        let (_, uri_ftpis) = parse_gvfs_dir_name("ftpis:host=ftp.org,port=990");
        assert_eq!(uri_ftpis, "ftpis://ftp.org:990");
    }

    #[test]
    fn redacts_inline_uri_credentials_including_adversarial_passwords() {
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
        // Unencoded `/`, `?`, `#` in passwords must still redact cleanly!
        assert_eq!(
            redact_uri_credentials("sftp://alice:p/ass@box.local/dir"),
            "sftp://alice:***@box.local/dir"
        );
        assert_eq!(
            redact_uri_credentials("smb://alice:p#ss?word@nas.local/share"),
            "smb://alice:***@nas.local/share"
        );
        // Normal host:port with `@` in path must NOT be mangled!
        assert_eq!(
            redact_uri_credentials("sftp://box.local:22/home/user@domain/file"),
            "sftp://box.local:22/home/user@domain/file"
        );
        // Bracketed IPv6 with adversarial password containing `]` / `)` / quotes
        assert_eq!(
            redact_uri_credentials("sftp://alice:p]s)s@[::1]:2222/dir"),
            "sftp://alice:***@[::1]:2222/dir"
        );
        assert_eq!(
            redact_embedded_uris("gio: sftp://alice:hunter2@box.local/dir: Connection refused"),
            "gio: sftp://alice:***@box.local/dir: Connection refused"
        );
        let embedded = redact_embedded_uris(
            "gio: 'sftp://alice:p)s]s'\"q@box.local/dir': Connection refused",
        );
        assert!(!embedded.contains("p)s]s"), "password leaked: {embedded}");
        assert!(embedded.contains("sftp://alice:***@box.local/dir"));

        let embedded_v6 = redact_embedded_uris(
            "gio: sftp://alice:p)s]@[::1]:2222/dir: Permission denied",
        );
        assert!(!embedded_v6.contains("p)s]"), "password leaked: {embedded_v6}");
        assert!(embedded_v6.contains("sftp://alice:***@[::1]:2222/dir"));
    }

    #[test]
    fn find_mounted_path_preserves_subpath_and_normalizes_remounts() {
        let dir = unique_temp_dir("find-mp");
        let sftp_root = dir.join("sftp:host=box.local,user=alice");
        let sftp_sub = sftp_root.join("var").join("www");
        std::fs::create_dir_all(&sftp_sub).unwrap();

        let smb_root = dir.join("smb-share:domain=CORP,server=nas.local,share=photos,user=alice");
        let smb_sub = smb_root.join("2026");
        std::fs::create_dir_all(&smb_sub).unwrap();

        let mounts = list_gvfs_mounts_in(&dir);
        let before: HashSet<PathBuf> = mounts.iter().map(|m| m.mount_path.clone()).collect();

        // Already mounted SFTP with ssh:// alias, default port :22, uppercase host, inline password, and subpath
        let matched = find_mounted_path(
            &mounts,
            &before,
            "ssh://alice:secret@BOX.LOCAL:22/var/www/",
        );
        assert_eq!(matched, Some(sftp_sub));

        // Already mounted SMB with domain and subfolder inside share
        let matched_smb = find_mounted_path(
            &mounts,
            &before,
            "smb://CORP;alice@nas.local/photos/2026/",
        );
        assert_eq!(matched_smb, Some(smb_sub));

        // Subpath traversal (`..`) is sanitized and never escapes mount root
        let traversal = find_mounted_path(&mounts, &before, "sftp://alice@box.local/../../etc");
        assert_eq!(traversal, Some(sftp_root));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn startup_autoscan_and_external_mount_sync() {
        let dir = unique_temp_dir("autoscan");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(gvfs.join("sftp:host=alpha.local,user=bob")).unwrap();

        let cfg = RemoteWorkerConfig {
            gio_bin: PathBuf::from("/bin/true"),
            gvfs_dir_override: Some(gvfs.clone()),
            poll_interval: Duration::from_millis(60),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);

        let initial = drain_initial_mounts(&worker);
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].uri, "sftp://bob@alpha.local");

        // External mount appears without calling refresh()
        std::fs::create_dir_all(gvfs.join("smb-share:server=nas.local,share=media")).unwrap();
        let updated = match wait_for_event(&worker, Duration::from_secs(2)) {
            Some(RemoteEvent::MountsUpdated(m)) => m,
            other => panic!("expected external MountsUpdated, got {other:?}"),
        };
        assert_eq!(updated.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_auth_prompt_feeds_password_via_stdin_never_argv_and_detects_bad_creds() {
        let dir = unique_temp_dir("auth-stdin");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let argv_log = dir.join("argv.log");

        // Fake `gio` script: logs argv, prompts for Password:, succeeds only for "correct-pass",
        // and creates the GVFS mount dir slightly delayed in a detached session (modeling
        // `gvfsd-fuse` running as a separate daemon) to verify FUSE visibility retry.
        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
printf 'Authentication Required\nEnter password for "alice" on "box.local":\nPassword: '
IFS= read -r pw || exit 2
if [ "$pw" = "correct-pass" ]; then
  setsid sh -c 'sleep 0.15; mkdir -p "{}/sftp:host=box.local,user=alice/srv/app"' </dev/null >/dev/null 2>&1 &
  exit 0
fi
printf 'Authentication Required\nEnter password for "alice" on "box.local":\nPassword: '
IFS= read -r _ || exit 2
exit 2
"#,
                argv_log.display(),
                gvfs.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(2),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // 1. Connect with inline password -> must strip password from argv, feed via stdin, and navigate to subpath!
        worker.connect("sftp://alice:correct-pass@box.local/srv/app".to_owned());
        let mut connected_ev = None;
        for _ in 0..4 {
            if let Some(ev) = wait_for_event(&worker, Duration::from_secs(3))
                && matches!(ev, RemoteEvent::Connected { .. })
            {
                connected_ev = Some(ev);
                break;
            }
        }
        let Some(RemoteEvent::Connected { uri, mount_path }) = connected_ev else {
            panic!("expected Connected event");
        };
        assert!(!uri.contains("correct-pass"), "Connected URI leaked password: {uri}");
        assert_eq!(
            mount_path,
            Some(gvfs.join("sftp:host=box.local,user=alice").join("srv").join("app"))
        );

        let logged_argv = std::fs::read_to_string(&argv_log).unwrap();
        assert!(
            !logged_argv.contains("correct-pass"),
            "password MUST NEVER appear in gio argv: {logged_argv}"
        );

        // 2. Wrong password -> must detect repeated prompt and return clear auth-failed error (no infinite loop!)
        worker.connect_with_options(RemoteConnectOptions {
            uri: "sftp://alice@box.local/".to_owned(),
            password: Some("wrong-pass".to_owned()),
            ..Default::default()
        });
        let err_ev = wait_for_event(&worker, Duration::from_secs(3));
        match err_ev {
            Some(RemoteEvent::Error(msg)) => {
                assert!(
                    msg.to_ascii_lowercase().contains("authentication failed"),
                    "expected auth failed error, got: {msg}"
                );
                assert!(!msg.contains("wrong-pass"), "password leaked in error: {msg}");
            }
            other => panic!("expected auth failure error, got {other:?}"),
        }

        // 3. No password in non-interactive mode -> clear auth-required message (not opaque exit status 2!)
        worker.connect("sftp://alice@box.local/".to_owned());
        let err_ev = wait_for_event(&worker, Duration::from_secs(3));
        match err_ev {
            Some(RemoteEvent::Error(msg)) => {
                assert!(
                    msg.to_ascii_lowercase().contains("authentication required"),
                    "expected auth required error, got: {msg}"
                );
            }
            other => panic!("expected auth required error, got {other:?}"),
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_interactive_prompt_channel_and_anonymous_retry() {
        let dir = unique_temp_dir("interactive-prompt");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
if [ "$2" = "-a" ]; then
  mkdir -p "{}/ftp:host=pub.local"
  exit 0
fi
printf 'The identity of the remote computer (pub.local) is unknown.\n1) Log In Anyway\n2) Cancel Login\nChoice [1-2]: '
IFS= read -r choice || exit 2
[ "$choice" = "1" ] || exit 2
printf 'Authentication Required\nEnter user and password for "pub.local":\nUser: '
IFS= read -r user || exit 2
printf 'Password: '
IFS= read -r pass || exit 2
if [ "$user" = "bob" ] && [ "$pass" = "topsecret" ]; then
  mkdir -p "{}/sftp:host=pub.local,user=bob"
  exit 0
fi
exit 2
"#,
                gvfs.display(),
                gvfs.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(2),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        worker.set_interactive_prompts(true);
        let _ = drain_initial_mounts(&worker);

        // Connect: worker should ask HostKey prompt, then Credentials prompt, then succeed.
        worker.connect("sftp://pub.local/".to_owned());

        let deadline = Instant::now() + Duration::from_secs(3);
        let host_req = loop {
            if let Some(req) = worker.poll_prompt() {
                break req;
            }
            assert!(Instant::now() < deadline, "timed out waiting for host-key prompt");
            thread::sleep(Duration::from_millis(15));
        };
        assert!(matches!(host_req.kind, RemotePromptKind::HostKey { is_mismatch: false, .. }));
        worker.respond_prompt(host_req.id, RemotePromptResponse::Choice(1));

        let deadline = Instant::now() + Duration::from_secs(3);
        let cred_req = loop {
            if let Some(req) = worker.poll_prompt() {
                break req;
            }
            assert!(Instant::now() < deadline, "timed out waiting for credentials prompt");
            thread::sleep(Duration::from_millis(15));
        };
        assert!(matches!(
            cred_req.kind,
            RemotePromptKind::Credentials { ask_user: true, ask_password: true, .. }
        ));
        worker.respond_prompt(
            cred_req.id,
            RemotePromptResponse::Credentials {
                username: Some("bob".to_owned()),
                domain: None,
                password: Some("topsecret".to_owned()),
                anonymous: false,
            },
        );

        let mut connected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=pub.local,user=bob")));
                connected = true;
                break;
            }
        }
        assert!(connected, "interactive host-key + credentials connect must succeed");

        // Also test explicit anonymous option `-a`
        worker.connect_with_options(RemoteConnectOptions {
            uri: "ftp://pub.local/".to_owned(),
            anonymous: true,
            ..Default::default()
        });
        let mut anon_ok = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("ftp:host=pub.local")));
                anon_ok = true;
                break;
            }
        }
        assert!(anon_ok, "anonymous mount with -a must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_timeout_kills_grandchild_and_worker_recovers() {
        let dir = unique_temp_dir("timeout-killpg");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        // First call hangs with a grandchild holding stdout open; second call succeeds immediately.
        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
case "$*" in
  *hang.local*)
    sleep 30 &
    sleep 30
    ;;
  *ok.local*)
    mkdir -p "{}/sftp:host=ok.local"
    exit 0
    ;;
esac
exit 1
"#,
                gvfs.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_millis(350),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        let t0 = Instant::now();
        worker.connect("sftp://hang.local/".to_owned());
        let ev = wait_for_event(&worker, Duration::from_secs(3));
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "hanging mount must abort promptly via process-group kill"
        );
        match ev {
            Some(RemoteEvent::Error(msg)) => {
                assert!(msg.to_ascii_lowercase().contains("timed out"), "got: {msg}");
            }
            other => panic!("expected timeout Error, got {other:?}"),
        }

        // Worker must remain responsive after timeout!
        worker.connect("sftp://ok.local/".to_owned());
        let mut recovered = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=ok.local")));
                recovered = true;
                break;
            }
        }
        assert!(recovered, "worker must recover cleanly after timeout");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_disconnect_uses_mount_path_and_supports_force() {
        let dir = unique_temp_dir("disconnect-mp");
        let gvfs = dir.join("gvfs");
        let mp = gvfs.join("smb-share:domain=CORP,server=nas.local,share=My%20%231%20Share,user=alice");
        std::fs::create_dir_all(&mp).unwrap();
        let unmount_log = dir.join("unmount.log");

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
echo "$@" > "{}"
# Last argument is the unmount target path
for last; do :; done
rmdir "$last" 2>/dev/null || rm -rf "$last"
exit 0
"#,
                unmount_log.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            unmount_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let initial = drain_initial_mounts(&worker);
        assert_eq!(initial.len(), 1);

        // Even when called with `mount.uri` (legacy app.rs call site), disconnect resolves to `mount_path`!
        worker.disconnect_with_force(initial[0].uri.clone(), true);
        let mut disconnected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Disconnected { .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                disconnected = true;
                break;
            }
        }
        assert!(disconnected);
        let args = std::fs::read_to_string(&unmount_log).unwrap();
        assert!(args.contains("-u -f --"), "expected -u -f --, got: {args}");
        assert!(
            args.contains(&mp.to_string_lossy().into_owned()),
            "expected unmount by mount_path, got: {args}"
        );
        assert!(!mp.exists(), "mount dir should be removed by fake unmount");

        // Also test explicit `disconnect_mount(&mount, false)` directly.
        std::fs::create_dir_all(&mp).unwrap();
        worker.disconnect_mount(&initial[0], false);
        let mut disconnected2 = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Disconnected { .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                disconnected2 = true;
                break;
            }
        }
        assert!(disconnected2);
        let args2 = std::fs::read_to_string(&unmount_log).unwrap();
        assert!(
            args2.contains("-u --") && !args2.contains(" -f "),
            "expected non-force unmount without -f flag, got: {args2}"
        );
        assert!(!mp.exists());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_uri_and_gvfs_path_predicates() {
        assert!(is_remote_uri("sftp://alice@box.local/dir"));
        assert!(is_remote_uri("SSH://box.local"));
        assert!(is_remote_uri("ftpis://ftp.example.com:990"));
        assert!(!is_remote_uri("/home/user/sftp://fake"));
        assert!(!is_remote_uri("https://example.com"));

        assert!(is_portable_uri("mtp://Pixel_8/"));
        assert!(is_portable_uri("gphoto2://[usb:001,016]/"));
        assert!(is_portable_uri("afc://udid/"));
        assert!(!is_portable_uri("sftp://box.local/"));

        assert!(crate::fs_ops::is_gvfs_path(Path::new(
            "/run/user/1000/gvfs/sftp:host=box"
        )));
        assert!(!crate::fs_ops::is_gvfs_path(Path::new(
            "/home/user/gvfs_notes"
        )));
    }

    #[test]
    fn local_mock_ftp_and_blackhole_socket_end_to_end() {
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;
        use std::sync::Mutex;

        if !Path::new("/usr/bin/gio").exists()
            || std::env::var_os("DBUS_SESSION_BUS_ADDRESS").is_none_or(|v| v.is_empty())
        {
            return;
        }

        // 1. In-process mock FTP server that always denies login (never creates a real GVFS mount)
        //    while recording exact FTP commands received from real `gio mount` + `gvfsd-ftp`.
        let ftp_listener = TcpListener::bind("127.0.0.1:0").expect("bind mock ftp");
        let ftp_port = ftp_listener.local_addr().unwrap().port();
        let stop_ftp = Arc::new(AtomicBool::new(false));
        let stop_ftp_srv = Arc::clone(&stop_ftp);
        let ftp_cmds = Arc::new(Mutex::new(Vec::<String>::new()));
        let ftp_cmds_srv = Arc::clone(&ftp_cmds);
        ftp_listener.set_nonblocking(true).unwrap();

        let ftp_handle = thread::spawn(move || {
            while !stop_ftp_srv.load(Ordering::SeqCst) {
                match ftp_listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(8)));
                        let _ = stream.write_all(b"220 Mock FTP Server\r\n");
                        let _ = stream.flush();
                        let reader_stream = stream.try_clone().unwrap();
                        let mut reader = BufReader::new(reader_stream);
                        let mut line = String::new();
                        while reader.read_line(&mut line).unwrap_or(0) > 0 {
                            let cmd = line.trim().to_owned();
                            if !cmd.is_empty() {
                                ftp_cmds_srv.lock().unwrap().push(cmd.clone());
                                let up = cmd.to_ascii_uppercase();
                                let resp: &[u8] = if up.starts_with("USER ") {
                                    b"331 Password required\r\n"
                                } else if up.starts_with("PASS ") {
                                    b"530 Login incorrect\r\n"
                                } else if up.starts_with("QUIT") {
                                    let _ = stream.write_all(b"221 Bye\r\n");
                                    break;
                                } else {
                                    b"500 Unknown\r\n"
                                };
                                if stream.write_all(resp).is_err() {
                                    break;
                                }
                                let _ = stream.flush();
                            }
                            line.clear();
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        // 2. In-process blackhole TCP socket that accepts and never responds.
        let blackhole = TcpListener::bind("127.0.0.1:0").expect("bind blackhole");
        let bh_port = blackhole.local_addr().unwrap().port();
        let stop_bh = Arc::new(AtomicBool::new(false));
        let stop_bh_srv = Arc::clone(&stop_bh);
        blackhole.set_nonblocking(true).unwrap();
        let bh_handle = thread::spawn(move || {
            let mut held = Vec::new();
            while !stop_bh_srv.load(Ordering::SeqCst) {
                match blackhole.accept() {
                    Ok((s, _)) => held.push(s),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(20));
                    }
                    Err(_) => break,
                }
            }
            drop(held);
        });

        let dir = unique_temp_dir("mock-socket");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let cfg = RemoteWorkerConfig {
            gio_bin: PathBuf::from("/usr/bin/gio"),
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(8),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // A. Real `gio mount` with structured credentials -> must send USER/PASS via stdin, detect
        //    repeated prompt as invalid credentials, and never leak the password in the error.
        worker.connect_with_options(RemoteConnectOptions {
            uri: format!("ftp://127.0.0.1:{ftp_port}/"),
            username: Some("alice".to_owned()),
            password: Some("s3cr3t-ftp-pw".to_owned()),
            ..Default::default()
        });
        match wait_for_event(&worker, Duration::from_secs(12)) {
            Some(RemoteEvent::Error(msg)) => {
                assert!(!msg.contains("s3cr3t-ftp-pw"), "password leaked: {msg}");
                assert!(
                    msg.to_ascii_lowercase().contains("authentication"),
                    "expected actionable auth error, got: {msg}"
                );
            }
            other => panic!("expected auth Error from mock FTP, got {other:?}"),
        }
        let received = ftp_cmds.lock().unwrap().clone();
        assert!(
            received.iter().any(|c| c == "USER alice")
                && received.iter().any(|c| c == "PASS s3cr3t-ftp-pw"),
            "real gio mount must have transmitted USER + PASS via stdin; got {received:?}"
        );

        // B. Real `gio mount -a` (anonymous) -> sends USER anonymous and reports Anonymous access denied.
        ftp_cmds.lock().unwrap().clear();
        worker.connect_with_options(RemoteConnectOptions {
            uri: format!("ftp://127.0.0.1:{ftp_port}/"),
            anonymous: true,
            ..Default::default()
        });
        match wait_for_event(&worker, Duration::from_secs(12)) {
            Some(RemoteEvent::Error(msg)) => {
                assert!(
                    msg.to_ascii_lowercase().contains("anonymous"),
                    "expected anonymous denied error, got: {msg}"
                );
            }
            other => panic!("expected anonymous Error from mock FTP, got {other:?}"),
        }
        assert!(
            ftp_cmds
                .lock()
                .unwrap()
                .iter()
                .any(|c| c.eq_ignore_ascii_case("USER anonymous"))
        );

        // C. Real `gio mount` against blackhole TCP socket -> dedicated 2s timeout worker.
        let bh_cfg = RemoteWorkerConfig {
            gio_bin: PathBuf::from("/usr/bin/gio"),
            gvfs_dir_override: Some(gvfs),
            connect_timeout: Duration::from_secs(2),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let bh_worker = RemoteWorker::with_config(egui::Context::default(), bh_cfg);
        let _ = drain_initial_mounts(&bh_worker);
        let t0 = Instant::now();
        bh_worker.connect(format!("ftp://127.0.0.1:{bh_port}/"));
        match wait_for_event(&bh_worker, Duration::from_secs(8)) {
            Some(RemoteEvent::Error(msg)) => {
                assert!(t0.elapsed() < Duration::from_secs(6));
                assert!(msg.to_ascii_lowercase().contains("timed out"), "got: {msg}");
            }
            other => panic!("expected timeout Error from blackhole socket, got {other:?}"),
        }

        stop_ftp.store(true, Ordering::SeqCst);
        stop_bh.store(true, Ordering::SeqCst);
        let _ = ftp_handle.join();
        let _ = bh_handle.join();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn classifies_missing_backends_and_host_key_errors_actionably() {
        let dav_err = classify_remote_error(
            "davs://cloud.example.com/dav",
            "",
            "gio: davs://cloud.example.com/dav: Location is not mountable",
            Some(2),
        );
        assert!(dav_err.contains("gvfs-dnssd"), "got: {dav_err}");

        let smb_err = classify_remote_error(
            "smb://nas.local/share",
            "",
            "gio: smb://nas.local/share: Location is not mountable",
            Some(2),
        );
        assert!(smb_err.contains("gvfs-smb"), "got: {smb_err}");

        let auth_stdout_err = classify_remote_error(
            "sftp://alice@box.local/",
            "Authentication Required\nEnter password for \"alice\":\nPassword: ",
            "",
            Some(2),
        );
        assert!(
            auth_stdout_err.to_ascii_lowercase().contains("authentication required"),
            "got: {auth_stdout_err}"
        );

        let mismatch_err = classify_remote_error(
            "sftp://box.local/",
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!",
            "",
            Some(2),
        );
        assert!(
            mismatch_err.to_ascii_lowercase().contains("mismatch"),
            "got: {mismatch_err}"
        );
    }

    #[test]
    fn resolves_mtp_portable_mount_path_when_connected_via_remote_worker() {
        let dir = unique_temp_dir("mtp-resolve");
        let gvfs = dir.join("gvfs");
        let mtp_dir = gvfs.join("mtp:host=SAMSUNG_SAMSUNG_Android_RFCW90AAAAP");
        std::fs::create_dir_all(&mtp_dir).unwrap();

        // Still hidden from NETWORK list (belongs in DRIVES),
        assert!(list_gvfs_mounts_in(&gvfs).is_empty());
        // Yet wait_for_mounted_path resolves it so Connect-to-Server `mtp://` navigates cleanly!
        let cfg = RemoteWorkerConfig {
            gvfs_dir_override: Some(gvfs.clone()),
            fuse_wait_timeout: Duration::from_millis(200),
            ..Default::default()
        };
        let cancel = AtomicBool::new(false);
        let (_, found) = wait_for_mounted_path(
            &cfg,
            &HashSet::new(),
            "mtp://SAMSUNG_SAMSUNG_Android_RFCW90AAAAP/",
            &cancel,
        );
        assert_eq!(found, Some(mtp_dir));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_active_aborts_hanging_mount_promptly() {
        let dir = unique_temp_dir("cancel-active");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            "#!/bin/sh\nsleep 30\n",
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(20),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        worker.connect("sftp://slow.local/".to_owned());
        let wait_busy = Instant::now() + Duration::from_secs(2);
        while !worker.is_busy() && Instant::now() < wait_busy {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(worker.is_busy(), "worker should report busy while connecting");

        let t0 = Instant::now();
        worker.cancel_active();
        let ev = wait_for_event(&worker, Duration::from_secs(2));
        assert!(t0.elapsed() < Duration::from_secs(1));
        match ev {
            Some(RemoteEvent::Error(msg)) => {
                assert!(msg.to_ascii_lowercase().contains("cancelled"), "got: {msg}");
            }
            other => panic!("expected Cancelled error, got {other:?}"),
        }
        assert!(!worker.is_busy());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validate_remote_uri_never_leaks_password_and_debug_redacts_secrets() {
        let err = validate_remote_uri("sftp://alice:hunter2/x@host/").unwrap_err();
        assert!(
            !err.contains("hunter2"),
            "validate_remote_uri leaked inline password: {err}"
        );

        let (clean, pass) = strip_uri_password("sftp://alice:s3cr3t%21@box.local/dir");
        assert_eq!(clean, "sftp://alice@box.local/dir");
        assert_eq!(pass.as_deref(), Some("s3cr3t!"));

        let (clean_slash, pass_slash) = strip_uri_password("sftp://alice:p/ass@box.local/dir");
        assert_eq!(clean_slash, "sftp://alice@box.local/dir");
        assert_eq!(pass_slash.as_deref(), Some("p/ass"));

        let opts = RemoteConnectOptions {
            uri: "sftp://alice:inlinepw@box.local/".to_owned(),
            username: Some("alice".to_owned()),
            domain: None,
            password: Some("supersecret".to_owned()),
            anonymous: false,
            accept_host_key: false,
        };
        let dbg_opts = format!("{opts:?}");
        assert!(!dbg_opts.contains("supersecret"), "Debug leaked password: {dbg_opts}");
        assert!(!dbg_opts.contains("inlinepw"), "Debug leaked URI password: {dbg_opts}");
        assert!(dbg_opts.contains("[REDACTED]"));

        let resp = RemotePromptResponse::Credentials {
            username: Some("alice".to_owned()),
            domain: Some("CORP".to_owned()),
            password: Some("my-secret-pw".to_owned()),
            anonymous: false,
        };
        let dbg_resp = format!("{resp:?}");
        assert!(!dbg_resp.contains("my-secret-pw"), "Debug leaked response password: {dbg_resp}");
        assert!(dbg_resp.contains("[REDACTED]"));
    }

    #[test]
    fn rejects_stdin_newline_and_nul_injection_before_spawning_gio() {
        let dir = unique_temp_dir("newline-inj");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let spawned_marker = dir.join("spawned.flag");

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!("#!/bin/sh\ntouch \"{}\"\nexit 0\n", spawned_marker.display()),
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(3),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // 1. Percent-encoded newline in inline URI password (`sftp://user:pass%0A1@host/`)
        worker.connect("sftp://user:pass%0A1@host.local/".to_owned());
        match wait_for_event(&worker, Duration::from_secs(2)) {
            Some(RemoteEvent::Error(msg)) => {
                assert!(
                    msg.to_ascii_lowercase().contains("newline")
                        || msg.to_ascii_lowercase().contains("control"),
                    "unexpected error: {msg}"
                );
            }
            other => panic!("expected injection error, got {other:?}"),
        }
        assert!(
            !spawned_marker.exists(),
            "gio must NOT be spawned when inline password contains %0A"
        );

        // 2. Newline / CR / NUL in RemoteConnectOptions fields
        for opts in [
            RemoteConnectOptions {
                uri: "sftp://host.local/".to_owned(),
                username: Some("alice\nbob".to_owned()),
                ..Default::default()
            },
            RemoteConnectOptions {
                uri: "smb://host.local/share".to_owned(),
                domain: Some("CORP\rEVIL".to_owned()),
                ..Default::default()
            },
            RemoteConnectOptions {
                uri: "sftp://alice@host.local/".to_owned(),
                password: Some("pw\0extra".to_owned()),
                ..Default::default()
            },
        ] {
            worker.connect_with_options(opts);
            assert!(matches!(
                wait_for_event(&worker, Duration::from_secs(2)),
                Some(RemoteEvent::Error(_))
            ));
        }
        assert!(
            !spawned_marker.exists(),
            "gio must NOT be spawned when option fields contain newline/CR/NUL"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_subpath_blocks_symlink_escape_and_normalizes_parent_dir() {
        let dir = unique_temp_dir("symlink-subpath");
        let outside = dir.join("outside_secret");
        let gvfs = dir.join("gvfs");
        let mount_root = gvfs.join("sftp:host=box.local,user=alice");
        let var_lib = mount_root.join("var").join("lib");
        let var_www = mount_root.join("var").join("www");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(&var_lib).unwrap();
        std::fs::create_dir_all(&var_www).unwrap();

        let escape_link = mount_root.join("escape");
        std::os::unix::fs::symlink(&outside, &escape_link).unwrap();

        let mounts = list_gvfs_mounts_in(&gvfs);
        let before: HashSet<PathBuf> = mounts.iter().map(|m| m.mount_path.clone()).collect();

        // Symlink pointing outside mount_root must NOT escape -> fall back to mount_root.
        let escaped = find_mounted_path(&mounts, &before, "sftp://alice@box.local/escape");
        assert_eq!(escaped, Some(mount_root.clone()));

        // `..` pops the preceding segment cleanly (`/var/www/../lib` -> `<mount_root>/var/lib`).
        let popped = find_mounted_path(&mounts, &before, "sftp://alice@box.local/var/www/../lib");
        assert_eq!(popped, Some(var_lib));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_openssh_yes_no_prompt_sends_yes_instead_of_numeric_choice() {
        let dir = unique_temp_dir("yes-no-prompt");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let reply_log = dir.join("reply.log");

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
printf "The authenticity of host 'sshbox.local' can't be established.\nED25519 key fingerprint is SHA256:abc.\nAre you sure you want to continue connecting (yes/no/[fingerprint])? "
IFS= read -r ans || exit 2
echo "$ans" > "{}"
if [ "$ans" = "yes" ]; then
  mkdir -p "{}/sftp:host=sshbox.local"
  exit 0
fi
exit 2
"#,
                reply_log.display(),
                gvfs.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        worker.connect_with_options(RemoteConnectOptions {
            uri: "sftp://sshbox.local/".to_owned(),
            accept_host_key: true,
            ..Default::default()
        });
        let mut connected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=sshbox.local")));
                connected = true;
                break;
            }
        }
        assert!(connected, "OpenSSH (yes/no) prompt must succeed when answered 'yes'");
        assert_eq!(std::fs::read_to_string(&reply_log).unwrap().trim(), "yes");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fake_gio_interactive_repeated_auth_prompts_for_username_fix() {
        let dir = unique_temp_dir("retry-user");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
printf 'Authentication Required\nEnter user and password for "box.local":\nUser: '
IFS= read -r u1 || exit 2
printf 'Password: '
IFS= read -r p1 || exit 2
if [ "$u1" = "alice" ] && [ "$p1" = "ok" ]; then
  mkdir -p "{}/sftp:host=box.local,user=alice"
  exit 0
fi
printf 'Authentication Required\nEnter user and password for "box.local":\nUser [%s]: ' "$u1"
IFS= read -r u2 || exit 2
printf 'Password: '
IFS= read -r p2 || exit 2
if [ "$u2" = "alice" ] && [ "$p2" = "ok" ]; then
  mkdir -p "{}/sftp:host=box.local,user=alice"
  exit 0
fi
exit 2
"#,
                gvfs.display(),
                gvfs.display()
            ),
        );

        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        worker.set_interactive_prompts(true);
        let _ = drain_initial_mounts(&worker);

        // Start with mistyped username "alce" + password "ok" -> rejected on round 1, must re-prompt with ask_user: true!
        worker.connect_with_options(RemoteConnectOptions {
            uri: "sftp://box.local/".to_owned(),
            username: Some("alce".to_owned()),
            password: Some("ok".to_owned()),
            ..Default::default()
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        let retry_req = loop {
            if let Some(req) = worker.poll_prompt() {
                break req;
            }
            assert!(Instant::now() < deadline, "expected interactive retry prompt");
            thread::sleep(Duration::from_millis(15));
        };
        assert!(
            matches!(
                retry_req.kind,
                RemotePromptKind::Credentials {
                    ask_user: true,
                    ask_password: true,
                    ref default_user,
                    ..
                } if default_user.as_deref() == Some("alce")
            ),
            "retry prompt must allow editing username, got: {:?}",
            retry_req.kind
        );
        worker.respond_prompt(
            retry_req.id,
            RemotePromptResponse::Credentials {
                username: Some("alice".to_owned()),
                domain: None,
                password: Some("ok".to_owned()),
                anonymous: false,
            },
        );

        let mut connected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=box.local,user=alice")));
                connected = true;
                break;
            }
        }
        assert!(connected, "fixing mistyped username on retry prompt must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_gvfs_dir_spec_preserves_bracketed_commas_and_portable_does_not_hijack() {
        let spec = parse_gvfs_dir_spec("mtp:host=[usb:001,016],user=ignored").unwrap();
        assert_eq!(spec.scheme, "mtp");
        assert_eq!(spec.host, "[usb:001,016]");

        let dir = unique_temp_dir("portable-no-hijack");
        let gvfs = dir.join("gvfs");
        let phone_a = gvfs.join("mtp:host=SAMSUNG_Phone_A");
        std::fs::create_dir_all(&phone_a).unwrap();

        let before: HashSet<PathBuf> = [phone_a.clone()].into_iter().collect();
        // Querying an unmounted Phone B must NOT hijack already-mounted Phone A!
        assert_eq!(
            find_portable_mount_path_in(&gvfs, &before, "mtp://Pixel_8/"),
            None
        );
        // Exact match for Phone A still resolves cleanly.
        assert_eq!(
            find_portable_mount_path_in(&gvfs, &before, "mtp://SAMSUNG_Phone_A/"),
            Some(phone_a)
        );
        // Bracketed [usb:001,016] mount resolves cleanly too.
        let usb_phone = gvfs.join("mtp:host=[usb:001,016]");
        std::fs::create_dir_all(&usb_phone).unwrap();
        assert_eq!(
            find_portable_mount_path_in(&gvfs, &before, "mtp://[usb:001,016]/"),
            Some(usb_phone)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_numbered_choices_supports_real_gio_brackets_and_parens() {
        let real_gio_prompt = "The identity of the remote computer (box.local) is unknown.\n\
            This happens when you log in to a computer the first time.\n\
            The identity sent by the remote computer is \"aa:bb:cc\".\n\
            [1] Log In Anyway\n\
            [2] Cancel Login\n\
            Choice [1-2]: ";
        assert_eq!(
            parse_numbered_choices(real_gio_prompt),
            vec!["Log In Anyway".to_owned(), "Cancel Login".to_owned()]
        );
        match detect_gio_prompt(real_gio_prompt) {
            Some(DetectedGioPrompt::Question {
                choices,
                is_host_key: true,
                is_mismatch: false,
                ..
            }) => {
                assert_eq!(choices, vec!["Log In Anyway", "Cancel Login"]);
            }
            other => panic!("expected HostKey Question with bracket choices, got {other:?}"),
        }

        // Also verify accept_host_key selects the right index when "Log In Anyway" is [2].
        let dir = unique_temp_dir("gio-bracket-choice");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let reply_log = dir.join("choice.log");
        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
printf 'The identity of the remote computer (box.local) is unknown.\n[1] Cancel Login\n[2] Log In Anyway\nChoice [1-2]: '
IFS= read -r ans || exit 2
echo "$ans" > "{}"
if [ "$ans" = "2" ]; then
  mkdir -p "{}/sftp:host=box.local"
  exit 0
fi
exit 2
"#,
                reply_log.display(),
                gvfs.display()
            ),
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);
        worker.connect_with_options(RemoteConnectOptions {
            uri: "sftp://box.local/".to_owned(),
            accept_host_key: true,
            ..Default::default()
        });
        let mut ok = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=box.local")));
                ok = true;
                break;
            }
        }
        assert!(ok, "accept_host_key must select [2] Log In Anyway from real gio output");
        assert_eq!(std::fs::read_to_string(&reply_log).unwrap().trim(), "2");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn already_mounted_mount_and_not_mounted_unmount_succeed() {
        let dir = unique_temp_dir("already-not-mounted");
        let gvfs = dir.join("gvfs");
        let mp = gvfs.join("sftp:host=box.local,user=alice");
        let sub = mp.join("srv");
        std::fs::create_dir_all(&sub).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            r#"#!/bin/sh
if [ "$2" = "-u" ]; then
  echo "gio: sftp://alice@box.local: Location is NOT mounted" >&2
  exit 2
fi
echo "gio: sftp://alice@box.local/srv: Location is ALREADY mounted" >&2
exit 2
"#,
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            unmount_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // Non-zero exit with "already mounted" must resolve the active mount + subpath.
        worker.connect("sftp://alice@box.local/srv".to_owned());
        let mut connected_mp = None;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                connected_mp = mount_path;
                break;
            }
        }
        assert_eq!(connected_mp, Some(sub));

        // Non-zero unmount exit with "not mounted" must succeed as Disconnected.
        worker.disconnect_with_force("sftp://alice@box.local".to_owned(), false);
        let mut disconnected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Disconnected { .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                disconnected = true;
                break;
            }
        }
        assert!(disconnected, "unmount reporting 'not mounted' must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn redacts_and_strips_passwords_with_slash_at_colon_space_and_numeric_prefix() {
        // Password containing BOTH `/` and `@` must redact up to the LAST valid `@host`.
        assert_eq!(
            redact_uri_credentials("sftp://alice:p/a@ss@box.local/dir"),
            "sftp://alice:***@box.local/dir"
        );
        let (clean, pass) = strip_uri_password("sftp://alice:p/a@ss@box.local/dir");
        assert_eq!(clean, "sftp://alice@box.local/dir");
        assert_eq!(pass.as_deref(), Some("p/a@ss"));

        assert_eq!(
            redact_uri_credentials("sftp://alice:p@a/b@box.local/dir"),
            "sftp://alice:***@box.local/dir"
        );

        // Embedded URI whose password contains `": "` must NOT cut before `@`.
        let colon_space = redact_embedded_uris(
            "gio: sftp://alice:pa: ss@box.local/dir: Connection refused",
        );
        assert_eq!(
            colon_space,
            "gio: sftp://alice:***@box.local/dir: Connection refused"
        );

        // Error prose email AFTER `: ` must NOT be swallowed once `@host` was already found.
        let prose_email = redact_embedded_uris(
            "gio: sftp://alice:pw@box.local/dir: Contact admin@example.com",
        );
        assert_eq!(
            prose_email,
            "gio: sftp://alice:***@box.local/dir: Contact admin@example.com"
        );

        // Numeric pre-`/` password prefix (`1234/pw`) must be BOTH redacted AND stripped from argv.
        assert_eq!(
            redact_uri_credentials("sftp://alice:1234/pw@host/"),
            "sftp://alice:***@host/"
        );
        let (clean_num, pass_num) = strip_uri_password("sftp://alice:1234/pw@host/");
        assert_eq!(clean_num, "sftp://alice@host/");
        assert_eq!(pass_num.as_deref(), Some("1234/pw"));

        let embedded_num = redact_embedded_uris(
            "gio: sftp://alice:1234/p)w: x@host/dir: Connection refused",
        );
        assert_eq!(
            embedded_num,
            "gio: sftp://alice:***@host/dir: Connection refused"
        );

        // Normal host:port with `@` in path remains untouched.
        assert_eq!(
            redact_uri_credentials("sftp://box.local:22/home/user@domain/file"),
            "sftp://box.local:22/home/user@domain/file"
        );
        let (clean_port, pass_port) =
            strip_uri_password("sftp://box.local:22/home/user@domain/file");
        assert_eq!(clean_port, "sftp://box.local:22/home/user@domain/file");
        assert_eq!(pass_port, None);
    }

    #[test]
    fn find_mounted_path_prefers_existing_match_over_unrelated_concurrent_mount() {
        let dir = unique_temp_dir("concurrent-mount");
        let sftp_root = dir.join("sftp:host=box.local,user=alice");
        let sftp_sub = sftp_root.join("var");
        std::fs::create_dir_all(&sftp_sub).unwrap();

        let before: HashSet<PathBuf> = [sftp_root.clone()].into_iter().collect();

        // Unrelated SMB mount appears concurrently while re-connecting to already-mounted SFTP.
        let smb_root = dir.join("smb-share:server=nas.local,share=photos");
        std::fs::create_dir_all(&smb_root).unwrap();

        let after = list_gvfs_mounts_in(&dir);
        let found = find_mounted_path(&after, &before, "sftp://alice@box.local/var");
        assert_eq!(found, Some(sftp_sub));

        // If requested SFTP target is NOT mounted, a single unrelated SMB new mount must NOT hijack it.
        let hijack = find_mounted_path(&after, &before, "sftp://other.local/dir");
        assert_eq!(hijack, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_gvfs_dir_spec_merges_unescaped_commas_in_share_and_prefix() {
        let smb = parse_gvfs_dir_spec("smb-share:server=nas.local,share=Photos, 2026,user=alice")
            .unwrap();
        assert_eq!(smb.scheme, "smb");
        assert_eq!(smb.host, "nas.local");
        assert_eq!(smb.share, "Photos, 2026");
        assert_eq!(smb.user, "alice");

        let dav = parse_gvfs_dir_spec("dav:host=cloud.org,ssl=true,prefix=/team/a,b,c").unwrap();
        assert_eq!(dav.scheme, "davs");
        assert_eq!(dav.host, "cloud.org");
        assert_eq!(dav.prefix, "/team/a,b,c");
    }

    #[test]
    fn initial_mount_applies_user_domain_overrides_and_strips_user_for_anonymous() {
        let dir = unique_temp_dir("user-domain-anon");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();
        let argv_log = dir.join("argv.log");

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
echo "$@" >> "{}"
exit 0
"#,
                argv_log.display()
            ),
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_millis(50),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // 1. Domain/username overrides must apply even when URI already contains `user@`.
        worker.connect_with_options(RemoteConnectOptions {
            uri: "smb://alice@nas.local/share".to_owned(),
            username: Some("bob".to_owned()),
            domain: Some("CORP".to_owned()),
            ..Default::default()
        });
        for _ in 0..4 {
            if matches!(
                wait_for_event(&worker, Duration::from_secs(3)),
                Some(RemoteEvent::Connected { .. })
            ) {
                break;
            }
        }

        // 2. Initial `anonymous: true` must strip `user@` from URI.
        worker.connect_with_options(RemoteConnectOptions {
            uri: "ftp://alice@pub.local/".to_owned(),
            anonymous: true,
            ..Default::default()
        });
        for _ in 0..4 {
            if matches!(
                wait_for_event(&worker, Duration::from_secs(3)),
                Some(RemoteEvent::Connected { .. })
            ) {
                break;
            }
        }

        let log = std::fs::read_to_string(&argv_log).unwrap();
        let lines: Vec<&str> = log.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 gio invocations, got: {log}");
        assert!(
            lines[0].contains("smb://CORP;bob@nas.local/share"),
            "domain/user override was dropped: {}",
            lines[0]
        );
        assert!(
            lines[1].contains("-a -- ftp://pub.local/") && !lines[1].contains("alice@"),
            "anonymous mount kept user@: {}",
            lines[1]
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn smb_first_round_domain_prompt_allows_custom_domain_before_forcing_workgroup() {
        let dir = unique_temp_dir("smb-domain-round1");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
printf 'Authentication Required\nEnter password for "alice" on "nas.local":\nDomain [WORKGROUP]: '
IFS= read -r dom || exit 2
printf 'Password: '
IFS= read -r pw || exit 2
if [ "$dom" = "CORP" ] && [ "$pw" = "pw123" ]; then
  mkdir -p "{}/smb-share:domain=CORP,server=nas.local,share=docs,user=alice"
  exit 0
fi
exit 2
"#,
                gvfs.display()
            ),
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(5),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        worker.set_interactive_prompts(true);
        let _ = drain_initial_mounts(&worker);

        worker.connect("smb://alice@nas.local/docs".to_owned());

        let deadline = Instant::now() + Duration::from_secs(3);
        let req = loop {
            if let Some(r) = worker.poll_prompt() {
                break r;
            }
            assert!(Instant::now() < deadline, "expected round-1 SMB domain+password prompt");
            thread::sleep(Duration::from_millis(15));
        };
        assert!(
            matches!(
                req.kind,
                RemotePromptKind::Credentials {
                    ask_domain: true,
                    ask_password: true,
                    ref default_domain,
                    ..
                } if default_domain.as_deref() == Some("WORKGROUP")
            ),
            "expected round-1 ask_domain: true with default WORKGROUP, got {:?}",
            req.kind
        );
        worker.respond_prompt(
            req.id,
            RemotePromptResponse::Credentials {
                username: Some("alice".to_owned()),
                domain: Some("CORP".to_owned()),
                password: Some("pw123".to_owned()),
                anonymous: false,
            },
        );

        let mut connected = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(
                    mount_path,
                    Some(gvfs.join("smb-share:domain=CORP,server=nas.local,share=docs,user=alice"))
                );
                connected = true;
                break;
            }
        }
        assert!(connected, "first-round custom SMB domain login must succeed");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_worker_busy_at_enqueue_and_cancel_not_dropped_while_queued() {
        let dir = unique_temp_dir("cancel-queued");
        let gvfs = dir.join("gvfs");
        std::fs::create_dir_all(&gvfs).unwrap();

        let fake_gio = write_executable_script(
            &dir,
            "fake-gio",
            &format!(
                r#"#!/bin/sh
case "$*" in
  *slow1.local*) sleep 10 ;;
  *queued2.local*) sleep 10 ;;
  *ok3.local*)
    mkdir -p "{}/sftp:host=ok3.local"
    exit 0
    ;;
esac
exit 1
"#,
                gvfs.display()
            ),
        );
        let cfg = RemoteWorkerConfig {
            gio_bin: fake_gio,
            gvfs_dir_override: Some(gvfs.clone()),
            connect_timeout: Duration::from_secs(10),
            fuse_wait_timeout: Duration::from_secs(1),
            poll_interval: Duration::from_secs(10),
            ..Default::default()
        };
        let worker = RemoteWorker::with_config(egui::Context::default(), cfg);
        let _ = drain_initial_mounts(&worker);

        // Immediately busy upon enqueue (no dequeue window).
        worker.connect("sftp://slow1.local/".to_owned());
        assert!(worker.is_busy(), "worker must be busy immediately after connect()");

        // Queue a second slow op while the first is still active, then cancel both.
        worker.connect("sftp://queued2.local/".to_owned());
        worker.cancel_active();

        let ev1 = wait_for_event(&worker, Duration::from_secs(2));
        let ev2 = wait_for_event(&worker, Duration::from_secs(2));
        for ev in [&ev1, &ev2] {
            match ev {
                Some(RemoteEvent::Error(msg)) => {
                    assert!(
                        msg.to_ascii_lowercase().contains("cancelled"),
                        "expected Cancelled error, got: {msg}"
                    );
                }
                other => panic!("expected Cancelled error for queued op, got {other:?}"),
            }
        }
        assert!(!worker.is_busy(), "worker must not be busy after all ops cancel");

        // A new op enqueued AFTER cancel_active() must succeed normally.
        worker.connect("sftp://ok3.local/".to_owned());
        let mut ok3 = false;
        for _ in 0..4 {
            if let Some(RemoteEvent::Connected { mount_path, .. }) =
                wait_for_event(&worker, Duration::from_secs(3))
            {
                assert_eq!(mount_path, Some(gvfs.join("sftp:host=ok3.local")));
                ok3 = true;
                break;
            }
        }
        assert!(ok3, "op enqueued after cancel_active() must succeed");
        assert!(!worker.is_busy());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn known_protocol_specs_and_gvfs_support_check() {
        let specs = known_protocol_specs();
        for expected in ["sftp", "smb", "ftp", "ftps", "dav", "davs", "nfs", "mtp", "afc", "gphoto2"]
        {
            assert!(
                specs.iter().any(|s| s.scheme == expected),
                "missing protocol spec for {expected}"
            );
        }

        let mut gvfs = crate::sys_caps::GvfsCaps {
            gio: Some(PathBuf::from("/usr/bin/gio")),
            ..Default::default()
        };
        gvfs.schemes.insert("sftp".to_owned());
        gvfs.schemes.insert("ssh".to_owned());
        gvfs.schemes.insert("smb".to_owned());

        assert!(is_scheme_supported("sftp", &gvfs));
        assert!(is_scheme_supported("ssh://", &gvfs));
        assert!(is_scheme_supported("SMB", &gvfs));
        assert!(!is_scheme_supported("dav", &gvfs));

        gvfs.gio = None;
        assert!(!is_scheme_supported("sftp", &gvfs));
    }

    #[test]
    fn bare_hostname_with_at_in_path_is_not_misrouted_or_misredacted() {
        let uri = "sftp://alice:pw@server/home/bob@corp.com/file";
        assert_eq!(
            redact_uri_credentials(uri),
            "sftp://alice:***@server/home/bob@corp.com/file"
        );
        let (clean, pass) = strip_uri_password(uri);
        assert_eq!(clean, "sftp://alice@server/home/bob@corp.com/file");
        assert_eq!(pass.as_deref(), Some("pw"));

        let single_seg = "sftp://alice:pw@nas/bob@corp.com/file";
        assert_eq!(
            redact_uri_credentials(single_seg),
            "sftp://alice:***@nas/bob@corp.com/file"
        );
        let (clean_single, pass_single) = strip_uri_password(single_seg);
        assert_eq!(clean_single, "sftp://alice@nas/bob@corp.com/file");
        assert_eq!(pass_single.as_deref(), Some("pw"));

        let embedded = redact_embedded_uris(
            "gio:\u{00A0}sftp://alice:pw@server/home/bob@corp.com/file: Denied",
        );
        assert_eq!(
            embedded,
            "gio:\u{00A0}sftp://alice:***@server/home/bob@corp.com/file: Denied"
        );
    }

    #[test]
    fn redact_embedded_uris_handles_multibyte_unicode_whitespace() {
        let nbsp = "prefix\u{00A0}sftp://alice:s3cr3t@box.local/dir error";
        assert_eq!(
            redact_embedded_uris(nbsp),
            "prefix\u{00A0}sftp://alice:***@box.local/dir error"
        );
        let ideographic = "エラー\u{3000}smb://bob:hunter2@nas.local/share\u{3000}失敗";
        assert_eq!(
            redact_embedded_uris(ideographic),
            "エラー\u{3000}smb://bob:***@nas.local/share\u{3000}失敗"
        );
    }

    #[test]
    fn mtp_usb_bracket_validation_and_ssh_passphrase_prompt_detection() {
        assert!(validate_remote_uri("mtp://[usb:001,016]/").is_ok());
        assert!(validate_remote_uri("mtp://[usb:garbage]/").is_err());
        assert!(validate_remote_uri("mtp://[usb:001,]/").is_err());
        assert!(validate_remote_uri("mtp://[usb:,016]/").is_err());
        assert!(validate_remote_uri("mtp://[usb:1,2,3]/").is_err());

        assert!(matches!(
            detect_gio_prompt("Enter passphrase for key '/home/alice/.ssh/id_ed25519': "),
            Some(DetectedGioPrompt::Password { .. })
        ));
        assert!(matches!(
            detect_gio_prompt("Passphrase: "),
            Some(DetectedGioPrompt::Password { .. })
        ));
    }

    #[test]
    fn prompt_tail_keeps_recent_prompt_after_exceeding_capture_cap() {
        let mut tail = Vec::new();
        let noise = vec![b'x'; MAX_CAPTURE_BYTES + 1024];
        append_prompt_tail(&mut tail, &noise);
        append_prompt_tail(&mut tail, b"\nPassword: ");
        assert!(tail.len() <= MAX_PROMPT_TAIL_BYTES);
        let pending = String::from_utf8_lossy(&tail);
        assert!(matches!(
            detect_gio_prompt(&pending),
            Some(DetectedGioPrompt::Password { .. })
        ));
    }

    #[test]
    fn redact_handles_empty_user_with_slash_password_without_underflow() {
        assert_eq!(
            redact_uri_credentials("sftp://:p/ass@host.local/dir"),
            "sftp://***@host.local/dir"
        );
        assert_eq!(
            redact_uri_credentials("sftp://alice:p/ass@host.local/dir"),
            "sftp://alice:***@host.local/dir"
        );
    }
}
