#[cfg(unix)]
use std::io;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::io::AsRawFd;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

pub const MAX_DRAWER_LINES: usize = 500;
const MAX_LINE_BYTES: usize = 16 * 1024;
const EVENT_CHANNEL_CAP: usize = 1024;
#[cfg(unix)]
const POST_EXIT_DRAIN_GRACE: Duration = Duration::from_millis(150);
const FINISHED_SEND_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CmdOutputLine {
    pub text: String,
    pub is_stderr: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CmdEvent {
    Line(CmdOutputLine),
    Finished(Option<i32>),
    Error(String),
}

pub fn push_bounded_line(
    lines: &mut Vec<CmdOutputLine>,
    line: CmdOutputLine,
    max_lines: usize,
) {
    if max_lines == 0 {
        lines.clear();
        return;
    }
    lines.push(line);
    if lines.len() > max_lines {
        let excess = lines.len() - max_lines;
        lines.drain(..excess);
    }
}

struct CmdJob {
    id: u64,
    dir: PathBuf,
    command: String,
    cancel: Arc<AtomicBool>,
}

#[cfg(windows)]
mod win_job {
    use std::ffi::c_void;

    const JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS: u32 = 9;
    const JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE: u32 = 0x0000_2000;

    #[repr(C)]
    #[derive(Default)]
    struct IoCounters {
        read_operation_count: u64,
        write_operation_count: u64,
        other_operation_count: u64,
        read_transfer_count: u64,
        write_transfer_count: u64,
        other_transfer_count: u64,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectBasicLimitInformation {
        per_process_user_time_limit: i64,
        per_job_user_time_limit: i64,
        limit_flags: u32,
        minimum_working_set_size: usize,
        maximum_working_set_size: usize,
        active_process_limit: u32,
        affinity: usize,
        priority_class: u32,
        scheduling_class: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct JobObjectExtendedLimitInformation {
        basic_limit_information: JobObjectBasicLimitInformation,
        io_info: IoCounters,
        process_memory_limit: usize,
        job_memory_limit: usize,
        peak_process_memory_used: usize,
        peak_job_memory_used: usize,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CreateJobObjectW(
            lp_job_attributes: *mut c_void,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetInformationJobObject(
            h_job: *mut c_void,
            job_object_info_class: u32,
            lp_job_object_info: *const c_void,
            cb_job_object_info_length: u32,
        ) -> i32;
        fn AssignProcessToJobObject(
            h_job: *mut c_void,
            h_process: *mut c_void,
        ) -> i32;
        fn TerminateJobObject(h_job: *mut c_void, u_exit_code: u32) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
    }

    pub(super) struct WinJobObject(*mut c_void);

    // SAFETY: Windows kernel job object handles are process-global and thread-safe
    // for `TerminateJobObject` and `CloseHandle`.
    unsafe impl Send for WinJobObject {}
    unsafe impl Sync for WinJobObject {}

    impl WinJobObject {
        pub(super) fn new() -> Option<Self> {
            let handle = unsafe { CreateJobObjectW(std::ptr::null_mut(), std::ptr::null()) };
            if handle.is_null() {
                return None;
            }
            let mut info = JobObjectExtendedLimitInformation::default();
            info.basic_limit_information.limit_flags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = unsafe {
                SetInformationJobObject(
                    handle,
                    JOB_OBJECT_EXTENDED_LIMIT_INFORMATION_CLASS,
                    (&info as *const JobObjectExtendedLimitInformation).cast(),
                    std::mem::size_of::<JobObjectExtendedLimitInformation>() as u32,
                )
            };
            if ok == 0 {
                unsafe {
                    CloseHandle(handle);
                }
                return None;
            }
            Some(Self(handle))
        }

        pub(super) fn assign(&self, process_handle: *mut c_void) -> bool {
            if process_handle.is_null() {
                return false;
            }
            unsafe { AssignProcessToJobObject(self.0, process_handle) != 0 }
        }

        pub(super) fn terminate(&self) {
            unsafe {
                TerminateJobObject(self.0, 1);
            }
        }
    }

    impl Drop for WinJobObject {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe {
                    CloseHandle(self.0);
                }
            }
        }
    }
}

#[cfg(any(windows, test))]
fn format_windows_cmd_arg(trimmed: &str) -> String {
    format!("/S /C \"{trimmed}\"")
}

#[cfg(windows)]
fn resolve_windows_comspec() -> PathBuf {
    std::env::var_os("ComSpec")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("cmd.exe"))
}

fn clear_active_pgid(guard: &mut ActiveJobState, pid: u32) {
    if guard.pgid == Some(pid) {
        guard.pgid = None;
        #[cfg(windows)]
        {
            guard.win_job = None;
        }
    }
}

#[derive(Default)]
struct ActiveJobState {
    job_id: u64,
    pgid: Option<u32>,
    #[cfg(windows)]
    win_job: Option<Arc<win_job::WinJobObject>>,
    cancel: Option<Arc<AtomicBool>>,
}

struct CmdRunnerInner {
    cmd_tx: Option<Sender<CmdJob>>,
    ev_rx: Option<Receiver<(u64, CmdEvent)>>,
    active_job: Arc<Mutex<ActiveJobState>>,
    latest_job_id: Arc<AtomicU64>,
    running: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    startup_error: Mutex<Option<String>>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for CmdRunnerInner {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.cancel();
        self.cmd_tx.take();
        // Drop receiver before joining worker so bounded sync_channel sends unblock immediately.
        self.ev_rx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

/// Lazily spawns the `nautix-cmd-drawer` worker thread on first command execution so
/// idle sessions pay zero thread overhead when the Command Drawer is unused.
pub struct CmdRunner {
    repaint_ctx: egui::Context,
    inner: std::sync::OnceLock<CmdRunnerInner>,
}

impl CmdRunner {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        Self {
            repaint_ctx,
            inner: std::sync::OnceLock::new(),
        }
    }

    pub fn run(&self, dir: PathBuf, command: String) {
        if command.trim().is_empty() {
            return;
        }
        let inner = self
            .inner
            .get_or_init(|| CmdRunnerInner::spawn(self.repaint_ctx.clone()));
        inner.run(dir, command);
    }

    pub fn cancel(&self) {
        if let Some(inner) = self.inner.get() {
            inner.cancel();
        }
    }

    pub fn is_running(&self) -> bool {
        self.inner.get().is_some_and(CmdRunnerInner::is_running)
    }

    pub fn drain(&self) -> Vec<CmdEvent> {
        self.inner
            .get()
            .map(CmdRunnerInner::drain)
            .unwrap_or_default()
    }
}

impl CmdRunnerInner {
    #[cfg(unix)]
    fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CmdJob>();
        let (ev_tx, ev_rx) = mpsc::sync_channel::<(u64, CmdEvent)>(EVENT_CHANNEL_CAP);
        let active_job = Arc::new(Mutex::new(ActiveJobState::default()));
        let latest_job_id = Arc::new(AtomicU64::new(0));
        let running = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));

        let active_ref = Arc::clone(&active_job);
        let latest_ref = Arc::clone(&latest_job_id);
        let run_ref = Arc::clone(&running);
        let shutdown_ref = Arc::clone(&shutdown);

        let (handle, cmd_tx, startup_error) = match thread::Builder::new()
            .name("nautix-cmd-drawer".to_owned())
            .spawn(move || {
                while let Ok(mut job) = cmd_rx.recv() {
                    while let Ok(newer) = cmd_rx.try_recv() {
                        job = newer;
                    }
                    if shutdown_ref.load(Ordering::SeqCst) {
                        break;
                    }
                    if job.cancel.load(Ordering::SeqCst)
                        || latest_ref.load(Ordering::SeqCst) != job.id
                    {
                        if latest_ref.load(Ordering::SeqCst) == job.id {
                            run_ref.store(false, Ordering::SeqCst);
                            let _ = send_finished_bounded(
                                &ev_tx,
                                job.id,
                                CmdEvent::Finished(None),
                                &repaint_ctx,
                                &shutdown_ref,
                                &latest_ref,
                            );
                        }
                        continue;
                    }

                    let trimmed = job.command.trim();
                    if trimmed.is_empty() {
                        if latest_ref.load(Ordering::SeqCst) == job.id {
                            run_ref.store(false, Ordering::SeqCst);
                        }
                        continue;
                    }

                    run_ref.store(true, Ordering::SeqCst);
                    let spawn_res = Command::new("sh")
                        .arg("-c")
                        .arg(trimmed)
                        .current_dir(&job.dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .process_group(0)
                        .spawn();

                    match spawn_res {
                        Err(e) => {
                            if latest_ref.load(Ordering::SeqCst) == job.id {
                                run_ref.store(false, Ordering::SeqCst);
                            }
                            let _ = send_event_bounded(
                                &ev_tx,
                                job.id,
                                CmdEvent::Error(format!("Failed to start command: {e}")),
                                &repaint_ctx,
                                &job.cancel,
                                &shutdown_ref,
                                &latest_ref,
                            );
                        }
                        Ok(mut child) => {
                            let pid = child.id();

                            // Atomically register PGID and check for cancel/supersede race
                            // while holding `active_job` lock so `cancel()`/`run()` can never
                            // miss a just-spawned child.
                            let aborted_at_spawn = {
                                if let Ok(mut guard) = active_ref.lock() {
                                    if job.cancel.load(Ordering::SeqCst)
                                        || shutdown_ref.load(Ordering::SeqCst)
                                        || latest_ref.load(Ordering::SeqCst) != job.id
                                    {
                                        true
                                    } else {
                                        guard.job_id = job.id;
                                        guard.pgid = Some(pid);
                                        false
                                    }
                                } else {
                                    true
                                }
                            };

                            if aborted_at_spawn {
                                kill_process_group(pid);
                                let _ = child.wait();
                                if latest_ref.load(Ordering::SeqCst) == job.id {
                                    run_ref.store(false, Ordering::SeqCst);
                                    let _ = send_finished_bounded(
                                        &ev_tx,
                                        job.id,
                                        CmdEvent::Finished(None),
                                        &repaint_ctx,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                }
                                continue;
                            }

                            let mut stdout = child.stdout.take();
                            let mut stderr = child.stderr.take();
                            if let Some(ref f) = stdout {
                                set_nonblocking(f.as_raw_fd());
                            }
                            if let Some(ref f) = stderr {
                                set_nonblocking(f.as_raw_fd());
                            }

                            let mut out_acc = LineAccumulator::new(false);
                            let mut err_acc = LineAccumulator::new(true);
                            let mut exited_at: Option<Instant> = None;

                            // Single-thread poll loop:
                            // - Keeps PGID active (unreaped via `WNOWAIT`) until pipe drain finishes
                            //   so `cancel()`/`Drop` can always kill background grandchildren.
                            // - Bounds post-exit pipe drain to `POST_EXIT_DRAIN_GRACE` so detached
                            //   grandchildren holding stdout/stderr never hang `is_running()` or `Drop`.
                            loop {
                                if job.cancel.load(Ordering::SeqCst)
                                    || shutdown_ref.load(Ordering::SeqCst)
                                    || latest_ref.load(Ordering::SeqCst) != job.id
                                {
                                    kill_process_group(pid);
                                    break;
                                }

                                if exited_at.is_none() {
                                    match child_exited_unreaped(pid) {
                                        Ok(true) | Err(_) => exited_at = Some(Instant::now()),
                                        Ok(false) => {}
                                    }
                                }

                                let has_out = stdout.is_some();
                                let has_err = stderr.is_some();
                                if !has_out && !has_err {
                                    if exited_at.is_some() {
                                        break;
                                    }
                                    thread::sleep(Duration::from_millis(15));
                                    continue;
                                }

                                let poll_ms = if let Some(t) = exited_at {
                                    let elapsed = t.elapsed();
                                    if elapsed >= POST_EXIT_DRAIN_GRACE {
                                        break;
                                    }
                                    POST_EXIT_DRAIN_GRACE
                                        .saturating_sub(elapsed)
                                        .as_millis()
                                        .min(25) as i32
                                } else {
                                    25
                                };

                                let mut fds = [
                                    libc::pollfd {
                                        fd: stdout.as_ref().map_or(-1, |f| f.as_raw_fd()),
                                        events: libc::POLLIN,
                                        revents: 0,
                                    },
                                    libc::pollfd {
                                        fd: stderr.as_ref().map_or(-1, |f| f.as_raw_fd()),
                                        events: libc::POLLIN,
                                        revents: 0,
                                    },
                                ];

                                let rc = unsafe {
                                    libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, poll_ms)
                                };
                                if rc < 0 {
                                    let err = io::Error::last_os_error();
                                    if err.raw_os_error() == Some(libc::EINTR) {
                                        continue;
                                    }
                                    break;
                                }

                                if fds[0].revents != 0
                                    && let Some(ref mut f) = stdout
                                {
                                    let eof = drain_pipe_nonblocking(
                                        f,
                                        &mut out_acc,
                                        job.id,
                                        &ev_tx,
                                        &repaint_ctx,
                                        &job.cancel,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                    if eof {
                                        stdout = None;
                                    }
                                }

                                if fds[1].revents != 0
                                    && let Some(ref mut f) = stderr
                                {
                                    let eof = drain_pipe_nonblocking(
                                        f,
                                        &mut err_acc,
                                        job.id,
                                        &ev_tx,
                                        &repaint_ctx,
                                        &job.cancel,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                    if eof {
                                        stderr = None;
                                    }
                                }
                            }

                            // Drop pipe read ends before reaping so any detached grandchild receives
                            // SIGPIPE if it writes later instead of stalling.
                            drop(stdout);
                            drop(stderr);

                            // Clear PGID BEFORE reaping `child.wait()` so the OS cannot recycle
                            // `pid` while `cancel()` still holds it. Match on `guard.pgid == Some(pid)`
                            // rather than `job_id` so a superseded job never leaves a stale PID behind.
                            if let Ok(mut guard) = active_ref.lock() {
                                clear_active_pgid(&mut guard, pid);
                            }
                            let exit_code = child.wait().ok().and_then(|s| s.code());

                            // Flush any trailing partial lines when not superseded/shutting down.
                            if !shutdown_ref.load(Ordering::SeqCst)
                                && latest_ref.load(Ordering::SeqCst) == job.id
                            {
                                if let Some(line) = out_acc.finish() {
                                    let _ = send_event_bounded(
                                        &ev_tx,
                                        job.id,
                                        CmdEvent::Line(line),
                                        &repaint_ctx,
                                        &job.cancel,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                }
                                if let Some(line) = err_acc.finish() {
                                    let _ = send_event_bounded(
                                        &ev_tx,
                                        job.id,
                                        CmdEvent::Line(line),
                                        &repaint_ctx,
                                        &job.cancel,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                }
                            }

                            if latest_ref.load(Ordering::SeqCst) == job.id {
                                run_ref.store(false, Ordering::SeqCst);
                            }

                            if !shutdown_ref.load(Ordering::SeqCst)
                                && latest_ref.load(Ordering::SeqCst) == job.id
                            {
                                let _ = send_finished_bounded(
                                    &ev_tx,
                                    job.id,
                                    CmdEvent::Finished(exit_code),
                                    &repaint_ctx,
                                    &shutdown_ref,
                                    &latest_ref,
                                );
                            }
                        }
                    }
                }
            })
        {
            Ok(h) => (Some(h), Some(cmd_tx), None),
            Err(e) => (
                None,
                None,
                Some(format!("Failed to start command drawer worker: {e}")),
            ),
        };

        Self {
            cmd_tx,
            ev_rx: Some(ev_rx),
            active_job,
            latest_job_id,
            running,
            shutdown,
            startup_error: Mutex::new(startup_error),
            handle,
        }
    }

    #[cfg(not(unix))]
    fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CmdJob>();
        let (ev_tx, ev_rx) = mpsc::sync_channel::<(u64, CmdEvent)>(EVENT_CHANNEL_CAP);
        let active_job = Arc::new(Mutex::new(ActiveJobState::default()));
        let latest_job_id = Arc::new(AtomicU64::new(0));
        let running = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));

        let active_ref = Arc::clone(&active_job);
        let latest_ref = Arc::clone(&latest_job_id);
        let run_ref = Arc::clone(&running);
        let shutdown_ref = Arc::clone(&shutdown);

        let (handle, cmd_tx, startup_error) = match thread::Builder::new()
            .name("nautix-cmd-drawer".to_owned())
            .spawn(move || {
                while let Ok(mut job) = cmd_rx.recv() {
                    while let Ok(newer) = cmd_rx.try_recv() {
                        job = newer;
                    }
                    if shutdown_ref.load(Ordering::SeqCst) {
                        break;
                    }
                    if job.cancel.load(Ordering::SeqCst)
                        || latest_ref.load(Ordering::SeqCst) != job.id
                    {
                        if latest_ref.load(Ordering::SeqCst) == job.id {
                            run_ref.store(false, Ordering::SeqCst);
                            let _ = send_finished_bounded(
                                &ev_tx,
                                job.id,
                                CmdEvent::Finished(None),
                                &repaint_ctx,
                                &shutdown_ref,
                                &latest_ref,
                            );
                        }
                        continue;
                    }
                    let trimmed = job.command.trim();
                    if trimmed.is_empty() {
                        if latest_ref.load(Ordering::SeqCst) == job.id {
                            run_ref.store(false, Ordering::SeqCst);
                        }
                        continue;
                    }
                    run_ref.store(true, Ordering::SeqCst);
                    #[cfg(windows)]
                    let mut cmd = {
                        use std::os::windows::process::CommandExt;
                        let mut c = Command::new(resolve_windows_comspec());
                        c.raw_arg(format_windows_cmd_arg(trimmed))
                            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
                        c
                    };
                    #[cfg(not(windows))]
                    let mut cmd = {
                        let mut c = Command::new("cmd");
                        c.args(["/C", trimmed]);
                        c
                    };
                    cmd.current_dir(&job.dir)
                        .stdin(Stdio::null())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped());
                    let spawn_res = cmd.spawn();
                    match spawn_res {
                        Err(e) => {
                            if latest_ref.load(Ordering::SeqCst) == job.id {
                                run_ref.store(false, Ordering::SeqCst);
                            }
                            let _ = send_event_bounded(
                                &ev_tx,
                                job.id,
                                CmdEvent::Error(format!("Failed to start command: {e}")),
                                &repaint_ctx,
                                &job.cancel,
                                &shutdown_ref,
                                &latest_ref,
                            );
                        }
                        Ok(mut child) => {
                            let pid = child.id();
                            #[cfg(windows)]
                            let win_job_obj = {
                                use std::os::windows::io::AsRawHandle;
                                let job_obj = win_job::WinJobObject::new().map(Arc::new);
                                if let Some(ref jo) = job_obj {
                                    let _ = jo.assign(child.as_raw_handle());
                                }
                                job_obj
                            };

                            let aborted_at_spawn = {
                                if let Ok(mut guard) = active_ref.lock() {
                                    if job.cancel.load(Ordering::SeqCst)
                                        || shutdown_ref.load(Ordering::SeqCst)
                                        || latest_ref.load(Ordering::SeqCst) != job.id
                                    {
                                        true
                                    } else {
                                        guard.job_id = job.id;
                                        guard.pgid = Some(pid);
                                        #[cfg(windows)]
                                        {
                                            guard.win_job = win_job_obj.clone();
                                        }
                                        false
                                    }
                                } else {
                                    true
                                }
                            };

                            if aborted_at_spawn {
                                #[cfg(windows)]
                                if let Some(ref jo) = win_job_obj {
                                    jo.terminate();
                                }
                                let _ = child.kill();
                                let _ = child.wait();
                                if latest_ref.load(Ordering::SeqCst) == job.id {
                                    run_ref.store(false, Ordering::SeqCst);
                                    let _ = send_finished_bounded(
                                        &ev_tx,
                                        job.id,
                                        CmdEvent::Finished(None),
                                        &repaint_ctx,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                }
                                continue;
                            }

                            let out_handle = child.stdout.take().map(|mut out| {
                                let tx = ev_tx.clone();
                                let ctx = repaint_ctx.clone();
                                let cancel = Arc::clone(&job.cancel);
                                let sd = Arc::clone(&shutdown_ref);
                                let latest = Arc::clone(&latest_ref);
                                let jid = job.id;
                                thread::Builder::new()
                                    .name("nautix-cmd-out".to_owned())
                                    .spawn(move || {
                                        drain_reader_lossy(
                                            &mut out,
                                            false,
                                            jid,
                                            &tx,
                                            &ctx,
                                            &cancel,
                                            &sd,
                                            &latest,
                                        );
                                    })
                                    .ok()
                            });
                            let err_handle = child.stderr.take().map(|mut err| {
                                let tx = ev_tx.clone();
                                let ctx = repaint_ctx.clone();
                                let cancel = Arc::clone(&job.cancel);
                                let sd = Arc::clone(&shutdown_ref);
                                let latest = Arc::clone(&latest_ref);
                                let jid = job.id;
                                thread::Builder::new()
                                    .name("nautix-cmd-err".to_owned())
                                    .spawn(move || {
                                        drain_reader_lossy(
                                            &mut err,
                                            true,
                                            jid,
                                            &tx,
                                            &ctx,
                                            &cancel,
                                            &sd,
                                            &latest,
                                        );
                                    })
                                    .ok()
                            });
                            let code = loop {
                                if job.cancel.load(Ordering::SeqCst)
                                    || shutdown_ref.load(Ordering::SeqCst)
                                    || latest_ref.load(Ordering::SeqCst) != job.id
                                {
                                    #[cfg(windows)]
                                    if let Some(ref jo) = win_job_obj {
                                        jo.terminate();
                                    }
                                    let _ = child.kill();
                                    let _ = child.wait();
                                    break None;
                                }
                                match child.try_wait() {
                                    Ok(Some(st)) => break st.code(),
                                    Ok(None) => thread::sleep(Duration::from_millis(20)),
                                    Err(_) => break None,
                                }
                            };
                            #[cfg(windows)]
                            if let Some(ref jo) = win_job_obj {
                                // Kill any lingering grandchildren holding stdout/stderr handles so
                                // joining reader threads cannot deadlock Drop or hang `is_running()`.
                                jo.terminate();
                            }
                            if let Ok(mut guard) = active_ref.lock() {
                                clear_active_pgid(&mut guard, pid);
                            }
                            if let Some(Some(h)) = out_handle {
                                let _ = h.join();
                            }
                            if let Some(Some(h)) = err_handle {
                                let _ = h.join();
                            }
                            if latest_ref.load(Ordering::SeqCst) == job.id {
                                run_ref.store(false, Ordering::SeqCst);
                                if !shutdown_ref.load(Ordering::SeqCst) {
                                    let _ = send_finished_bounded(
                                        &ev_tx,
                                        job.id,
                                        CmdEvent::Finished(code),
                                        &repaint_ctx,
                                        &shutdown_ref,
                                        &latest_ref,
                                    );
                                }
                            }
                        }
                    }
                }
            })
        {
            Ok(h) => (Some(h), Some(cmd_tx), None),
            Err(e) => (
                None,
                None,
                Some(format!("Failed to start command drawer worker: {e}")),
            ),
        };

        Self {
            cmd_tx,
            ev_rx: Some(ev_rx),
            active_job,
            latest_job_id,
            running,
            shutdown,
            startup_error: Mutex::new(startup_error),
            handle,
        }
    }

    fn run(&self, dir: PathBuf, command: String) {
        if command.trim().is_empty() {
            return;
        }
        let Some(tx) = &self.cmd_tx else {
            self.running.store(false, Ordering::SeqCst);
            return;
        };
        let job_cancel = Arc::new(AtomicBool::new(false));
        let job_id = {
            let mut guard = self
                .active_job
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(prev_cancel) = &guard.cancel {
                prev_cancel.store(true, Ordering::SeqCst);
            }
            #[cfg(windows)]
            if let Some(ref jo) = guard.win_job {
                jo.terminate();
            }
            if let Some(pid) = guard.pgid {
                kill_process_group(pid);
            }
            let next_id = self.latest_job_id.fetch_add(1, Ordering::SeqCst) + 1;
            guard.job_id = next_id;
            guard.cancel = Some(Arc::clone(&job_cancel));
            self.running.store(true, Ordering::SeqCst);
            next_id
        };

        let _ = tx.send(CmdJob {
            id: job_id,
            dir,
            command,
            cancel: job_cancel,
        });
    }

    fn cancel(&self) {
        if let Ok(guard) = self.active_job.lock() {
            if let Some(cancel) = &guard.cancel {
                cancel.store(true, Ordering::SeqCst);
            }
            #[cfg(windows)]
            if let Some(ref jo) = guard.win_job {
                jo.terminate();
            }
            if let Some(pid) = guard.pgid {
                kill_process_group(pid);
            }
        }
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    fn drain(&self) -> Vec<CmdEvent> {
        let current = self.latest_job_id.load(Ordering::SeqCst);
        let mut out = Vec::new();
        if let Ok(mut err) = self.startup_error.lock()
            && let Some(msg) = err.take()
        {
            out.push(CmdEvent::Error(msg));
        }
        if let Some(rx) = &self.ev_rx {
            while let Ok((job_id, ev)) = rx.try_recv() {
                if job_id == current {
                    out.push(ev);
                }
            }
        }
        out
    }
}

/// Non-blocking check whether direct child `pid` has exited, leaving it unreaped (`WNOWAIT`)
/// so the OS cannot recycle `pid` before `active_job.pgid` is cleared.
#[cfg(unix)]
fn child_exited_unreaped(pid: u32) -> io::Result<bool> {
    if pid == 0 {
        return Ok(true);
    }
    loop {
        let mut si: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut si,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        if rc == 0 {
            let exited_pid = unsafe { si.si_pid() };
            return Ok(exited_pid != 0);
        }
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        return Err(err);
    }
}

#[cfg(unix)]
fn set_nonblocking(fd: libc::c_int) {
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags >= 0 {
            let _ = libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }
}

/// Truncate `raw` to at most `max_bytes` without slicing in the middle of a valid UTF-8 codepoint.
fn truncate_utf8_safe(raw: &mut Vec<u8>, max_bytes: usize) {
    if raw.len() <= max_bytes {
        return;
    }
    let mut cut = max_bytes;
    // Walk back across UTF-8 continuation bytes (`10xxxxxx`), up to 3 bytes, to find the
    // start byte of any character straddling `max_bytes`.
    let mut lead = cut;
    let mut back = 0usize;
    while lead > 0 && back < 4 && (raw[lead - 1] & 0b1100_0000) == 0b1000_0000 {
        lead -= 1;
        back += 1;
    }
    if lead > 0 {
        let first = raw[lead - 1];
        let expected_len = if first < 0x80 {
            1
        } else if (first & 0b1110_0000) == 0b1100_0000 {
            2
        } else if (first & 0b1111_0000) == 0b1110_0000 {
            3
        } else if (first & 0b1111_1000) == 0b1111_0000 {
            4
        } else {
            // Invalid leading byte; keep original byte cut.
            0
        };
        let char_start = lead - 1;
        if expected_len > 1 && char_start + expected_len > cut {
            cut = char_start;
        }
    }
    raw.truncate(cut);
}

struct LineAccumulator {
    is_stderr: bool,
    buf: Vec<u8>,
    truncated: bool,
}

impl LineAccumulator {
    fn new(is_stderr: bool) -> Self {
        Self {
            is_stderr,
            buf: Vec::new(),
            truncated: false,
        }
    }

    fn push_bytes(&mut self, data: &[u8], out: &mut Vec<CmdOutputLine>) {
        for &b in data {
            if b == b'\n' {
                if !self.truncated && self.buf.last() == Some(&b'\r') {
                    self.buf.pop();
                }
                out.push(self.take_line());
            } else if !self.truncated {
                if self.buf.len() < MAX_LINE_BYTES {
                    self.buf.push(b);
                } else {
                    // Check if adding one more byte would split a trailing UTF-8 char at boundary.
                    self.buf.push(b);
                    truncate_utf8_safe(&mut self.buf, MAX_LINE_BYTES);
                    self.truncated = true;
                }
            }
        }
    }

    fn take_line(&mut self) -> CmdOutputLine {
        let mut text = String::from_utf8_lossy(&self.buf).into_owned();
        if self.truncated {
            text.push_str("… [truncated]");
        }
        self.buf.clear();
        self.truncated = false;
        CmdOutputLine {
            text,
            is_stderr: self.is_stderr,
        }
    }

    fn finish(&mut self) -> Option<CmdOutputLine> {
        if self.buf.is_empty() && !self.truncated {
            return None;
        }
        if !self.truncated && self.buf.last() == Some(&b'\r') {
            self.buf.pop();
        }
        Some(self.take_line())
    }
}

#[cfg(not(unix))]
#[allow(clippy::too_many_arguments)]
fn drain_reader_lossy<R: Read>(
    stream: &mut R,
    is_stderr: bool,
    job_id: u64,
    tx: &SyncSender<(u64, CmdEvent)>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
    shutdown: &AtomicBool,
    latest_job_id: &AtomicU64,
) {
    let mut acc = LineAccumulator::new(is_stderr);
    let mut chunk = [0u8; 8192];
    let mut lines = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed)
            || shutdown.load(Ordering::Relaxed)
            || latest_job_id.load(Ordering::Relaxed) != job_id
        {
            break;
        }
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                acc.push_bytes(&chunk[..n], &mut lines);
                for line in lines.drain(..) {
                    if !send_event_bounded(tx, job_id, CmdEvent::Line(line), ctx, cancel, shutdown, latest_job_id) {
                        return;
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !cancel.load(Ordering::Relaxed)
        && !shutdown.load(Ordering::Relaxed)
        && latest_job_id.load(Ordering::Relaxed) == job_id
        && let Some(tail) = acc.finish()
    {
        let _ = send_event_bounded(tx, job_id, CmdEvent::Line(tail), ctx, cancel, shutdown, latest_job_id);
    }
}

#[allow(clippy::too_many_arguments)]
#[cfg(unix)]
fn drain_pipe_nonblocking<R: Read>(
    stream: &mut R,
    acc: &mut LineAccumulator,
    job_id: u64,
    tx: &SyncSender<(u64, CmdEvent)>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
    shutdown: &AtomicBool,
    latest_job_id: &AtomicU64,
) -> bool {
    let mut chunk = [0u8; 8192];
    let mut lines = Vec::new();
    let mut eof = false;

    loop {
        match stream.read(&mut chunk) {
            Ok(0) => {
                eof = true;
                break;
            }
            Ok(n) => {
                acc.push_bytes(&chunk[..n], &mut lines);
                for line in lines.drain(..) {
                    if !send_event_bounded(
                        tx,
                        job_id,
                        CmdEvent::Line(line),
                        ctx,
                        cancel,
                        shutdown,
                        latest_job_id,
                    ) {
                        return true;
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => {
                eof = true;
                break;
            }
        }
    }

    eof
}

fn send_event_bounded(
    tx: &SyncSender<(u64, CmdEvent)>,
    job_id: u64,
    mut event: CmdEvent,
    ctx: &egui::Context,
    cancel: &AtomicBool,
    shutdown: &AtomicBool,
    latest_job_id: &AtomicU64,
) -> bool {
    loop {
        match tx.try_send((job_id, event)) {
            Ok(()) => {
                ctx.request_repaint();
                return true;
            }
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full((_, returned))) => {
                if cancel.load(Ordering::Relaxed)
                    || shutdown.load(Ordering::Relaxed)
                    || latest_job_id.load(Ordering::Relaxed) != job_id
                {
                    return false;
                }
                event = returned;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

fn send_finished_bounded(
    tx: &SyncSender<(u64, CmdEvent)>,
    job_id: u64,
    mut event: CmdEvent,
    ctx: &egui::Context,
    shutdown: &AtomicBool,
    latest_job_id: &AtomicU64,
) -> bool {
    let deadline = Instant::now() + FINISHED_SEND_TIMEOUT;
    loop {
        match tx.try_send((job_id, event)) {
            Ok(()) => {
                ctx.request_repaint();
                return true;
            }
            Err(TrySendError::Disconnected(_)) => return false,
            Err(TrySendError::Full((_, returned))) => {
                if shutdown.load(Ordering::Relaxed)
                    || latest_job_id.load(Ordering::Relaxed) != job_id
                    || Instant::now() >= deadline
                {
                    return false;
                }
                event = returned;
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    if let Ok(pgid) = i32::try_from(pid)
        && pgid > 0
    {
        // SAFETY: `kill` with negative PID targets the child's own process group (created via
        // `process_group(0)`), ensuring both `sh` and any spawned subcommands terminate cleanly.
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
            libc::kill(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_process_group(_pid: u32) {}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "nautix-cmd-test-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("failed to create temp dir");
        dir
    }

    #[test]
    fn runs_command_in_cwd_and_captures_stdout_and_stderr() {
        let dir = unique_temp_dir("cwd");
        let runner = CmdRunner::spawn(egui::Context::default());
        runner.run(
            dir.clone(),
            "pwd && echo out_line && echo err_line >&2".to_owned(),
        );

        let mut lines = Vec::new();
        let mut finished = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.drain() {
                match ev {
                    CmdEvent::Line(l) => lines.push(l),
                    CmdEvent::Finished(code) => finished = Some(code),
                    CmdEvent::Error(e) => panic!("unexpected error: {e}"),
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(finished, Some(Some(0)));
        assert!(!runner.is_running());

        let canon_dir = std::fs::canonicalize(&dir).unwrap_or(dir.clone());
        let expected_pwd = canon_dir.to_string_lossy();
        assert!(
            lines
                .iter()
                .any(|l| !l.is_stderr && l.text.trim() == expected_pwd.as_ref()),
            "expected pwd {expected_pwd}, got {lines:?}"
        );
        assert!(lines.iter().any(|l| !l.is_stderr && l.text == "out_line"));
        assert!(lines.iter().any(|l| l.is_stderr && l.text == "err_line"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancels_sleeping_process_cleanly() {
        let dir = unique_temp_dir("cancel");
        let runner = CmdRunner::spawn(egui::Context::default());
        runner.run(dir.clone(), "sleep 30".to_owned());

        let wait_start = Instant::now() + Duration::from_secs(2);
        while Instant::now() < wait_start && !runner.is_running() {
            thread::sleep(Duration::from_millis(10));
        }
        assert!(runner.is_running(), "command should be running");

        let t0 = Instant::now();
        runner.cancel();

        let mut finished = false;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            for ev in runner.drain() {
                if matches!(ev, CmdEvent::Finished(_)) {
                    finished = true;
                }
            }
            if finished && !runner.is_running() {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert!(finished, "cancelled process should emit Finished");
        assert!(!runner.is_running());
        assert!(t0.elapsed() < Duration::from_secs(3));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_grandchild_does_not_hang_or_deadlock_drop() {
        let dir = unique_temp_dir("grandchild");
        let pidfile = dir.join("bg.pid");
        let runner = CmdRunner::spawn(egui::Context::default());
        runner.run(
            dir.clone(),
            format!(
                "echo started; sleep 30 & echo $! > '{}'",
                pidfile.display()
            ),
        );

        let mut lines = Vec::new();
        let mut finished = None;
        let start = Instant::now();
        let deadline = start + Duration::from_secs(3);
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.drain() {
                match ev {
                    CmdEvent::Line(l) => lines.push(l),
                    CmdEvent::Finished(code) => finished = Some(code),
                    CmdEvent::Error(e) => panic!("unexpected error: {e}"),
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(finished, Some(Some(0)), "command with background grandchild must finish promptly");
        assert!(!runner.is_running(), "is_running must clear after sh exits");
        assert!(lines.iter().any(|l| l.text == "started"));
        assert!(start.elapsed() < Duration::from_secs(2));

        let drop_start = Instant::now();
        drop(runner);
        assert!(
            drop_start.elapsed() < Duration::from_secs(1),
            "CmdRunner::drop must not deadlock on background grandchild"
        );

        // Clean up the spawned sleep grandchild.
        if let Ok(pid_str) = std::fs::read_to_string(&pidfile)
            && let Ok(bg_pid) = pid_str.trim().parse::<i32>()
            && bg_pid > 0
        {
            unsafe {
                libc::kill(bg_pid, libc::SIGKILL);
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stale_events_from_superseded_job_do_not_leak_into_new_job() {
        let dir = unique_temp_dir("stale");
        let runner = CmdRunner::spawn(egui::Context::default());
        runner.run(dir.clone(), "echo stale_a; sleep 10".to_owned());
        thread::sleep(Duration::from_millis(40));
        runner.run(dir.clone(), "echo fresh_b".to_owned());

        let mut lines = Vec::new();
        let mut finished = None;
        let deadline = Instant::now() + Duration::from_secs(4);
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.drain() {
                match ev {
                    CmdEvent::Line(l) => lines.push(l),
                    CmdEvent::Finished(code) => finished = Some(code),
                    CmdEvent::Error(e) => panic!("unexpected error: {e}"),
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(finished, Some(Some(0)));
        assert!(lines.iter().any(|l| l.text == "fresh_b"));
        assert!(
            !lines.iter().any(|l| l.text.contains("stale_a")),
            "stale events from cancelled job must not leak: {lines:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn full_unpolled_channel_does_not_deadlock_drop() {
        let dir = unique_temp_dir("fullchan");
        let runner = CmdRunner::spawn(egui::Context::default());
        runner.run(
            dir.clone(),
            "i=0; while [ $i -lt 1500 ]; do echo line_$i; i=$((i+1)); done".to_owned(),
        );
        thread::sleep(Duration::from_millis(100));

        let t0 = Instant::now();
        drop(runner);
        assert!(
            t0.elapsed() < Duration::from_secs(2),
            "CmdRunner::drop must not wedge on full event channel"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn utf8_safe_truncation_never_splits_multibyte_codepoints() {
        let mut acc = LineAccumulator::new(false);
        // Fill just before MAX_LINE_BYTES with ASCII, then place a 4-byte emoji straddling the boundary.
        let mut payload = vec![b'a'; MAX_LINE_BYTES - 2];
        payload.extend_from_slice("🚀".as_bytes()); // 4 bytes: straddles MAX_LINE_BYTES
        payload.extend_from_slice(b"tail\n");

        let mut out = Vec::new();
        acc.push_bytes(&payload, &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].text.ends_with("… [truncated]"));
        assert!(
            !out[0].text.contains('\u{FFFD}'),
            "UTF-8 truncation must not emit replacement char: {:?}",
            &out[0].text[out[0].text.len().saturating_sub(32)..]
        );
    }

    #[test]
    fn push_bounded_line_enforces_ring_buffer_cap() {
        let mut lines = Vec::new();
        for i in 0..600 {
            push_bounded_line(
                &mut lines,
                CmdOutputLine {
                    text: format!("line-{i}"),
                    is_stderr: i % 2 == 1,
                },
                MAX_DRAWER_LINES,
            );
        }
        assert_eq!(lines.len(), MAX_DRAWER_LINES);
        assert_eq!(lines.first().unwrap().text, "line-100");
        assert_eq!(lines.last().unwrap().text, "line-599");
    }

    #[test]
    fn handles_non_utf8_and_caps_oversized_lines_without_aborting() {
        let dir = unique_temp_dir("lossy-cap");
        let runner = CmdRunner::spawn(egui::Context::default());
        // Emit an invalid UTF-8 line, an oversized 24 KiB line, and a trailing valid line.
        runner.run(
            dir.clone(),
            "printf 'bad\\377byte\\n'; head -c 24576 /dev/zero | tr '\\0' 'A'; printf '\\nafter_ok\\n'"
                .to_owned(),
        );

        let mut lines = Vec::new();
        let mut finished = None;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && finished.is_none() {
            for ev in runner.drain() {
                match ev {
                    CmdEvent::Line(l) => lines.push(l),
                    CmdEvent::Finished(code) => finished = Some(code),
                    CmdEvent::Error(e) => panic!("unexpected error: {e}"),
                }
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_eq!(finished, Some(Some(0)));
        assert!(lines.iter().any(|l| l.text.contains("bad") && l.text.contains("byte")));
        assert!(
            lines
                .iter()
                .any(|l| l.text.ends_with("[truncated]") && l.text.len() <= MAX_LINE_BYTES + 32)
        );
        assert!(lines.iter().any(|l| l.text == "after_ok"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn clear_active_pgid_matches_pid_even_when_job_id_has_advanced() {
        let mut state = ActiveJobState {
            job_id: 2,
            pgid: Some(4242),
            cancel: None,
        };
        clear_active_pgid(&mut state, 9999);
        assert_eq!(state.pgid, Some(4242));
        clear_active_pgid(&mut state, 4242);
        assert_eq!(state.pgid, None);
    }

    #[test]
    fn windows_cmd_arg_uses_s_c_outer_quotes_and_line_acc_handles_oem_bytes() {
        assert_eq!(
            format_windows_cmd_arg(r#""C:\Program Files\app.exe" "a b""#),
            r#"/S /C ""C:\Program Files\app.exe" "a b"""#
        );
        let mut acc = LineAccumulator::new(false);
        let mut out = Vec::new();
        acc.push_bytes(b"OEM\x82\xffline\r\n", &mut out);
        assert_eq!(out.len(), 1);
        assert!(out[0].text.starts_with("OEM") && out[0].text.ends_with("line"));
        assert!(out[0].text.contains('\u{FFFD}'));
    }
}
