use std::io::{BufRead, BufReader, Read};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub const MAX_DRAWER_LINES: usize = 500;
const MAX_LINE_BYTES: usize = 16 * 1024;
const EVENT_CHANNEL_CAP: usize = 1024;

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
    dir: PathBuf,
    command: String,
}

pub struct CmdRunner {
    cmd_tx: Option<Sender<CmdJob>>,
    ev_rx: Option<Receiver<CmdEvent>>,
    active_pid: Arc<Mutex<Option<u32>>>,
    job_cancel: Arc<AtomicBool>,
    running: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for CmdRunner {
    fn drop(&mut self) {
        self.cancel();
        self.cmd_tx.take();
        // Drop receiver before joining worker so bounded sync_channel sends unblock immediately.
        self.ev_rx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl CmdRunner {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CmdJob>();
        let (ev_tx, ev_rx) = mpsc::sync_channel::<CmdEvent>(EVENT_CHANNEL_CAP);
        let active_pid: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
        let job_cancel = Arc::new(AtomicBool::new(false));
        let running = Arc::new(AtomicBool::new(false));

        let pid_ref = Arc::clone(&active_pid);
        let cancel_ref = Arc::clone(&job_cancel);
        let run_ref = Arc::clone(&running);

        let handle = thread::Builder::new()
            .name("rust-fm-cmd-drawer".to_owned())
            .spawn(move || {
                while let Ok(mut job) = cmd_rx.recv() {
                    while let Ok(newer) = cmd_rx.try_recv() {
                        job = newer;
                    }
                    let trimmed = job.command.trim();
                    if trimmed.is_empty() {
                        continue;
                    }

                    cancel_ref.store(false, Ordering::SeqCst);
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
                            run_ref.store(false, Ordering::SeqCst);
                            let _ = ev_tx.try_send(CmdEvent::Error(format!(
                                "Failed to start command: {e}"
                            )));
                            repaint_ctx.request_repaint();
                        }
                        Ok(mut child) => {
                            let pid = child.id();
                            if let Ok(mut guard) = pid_ref.lock() {
                                *guard = Some(pid);
                            }

                            let out_handle = child.stdout.take().map(|stdout| {
                                let tx = ev_tx.clone();
                                let ctx = repaint_ctx.clone();
                                let cancel = Arc::clone(&cancel_ref);
                                thread::spawn(move || {
                                    read_stream_lossy(stdout, false, &tx, &ctx, &cancel);
                                })
                            });

                            let err_handle = child.stderr.take().map(|stderr| {
                                let tx = ev_tx.clone();
                                let ctx = repaint_ctx.clone();
                                let cancel = Arc::clone(&cancel_ref);
                                thread::spawn(move || {
                                    read_stream_lossy(stderr, true, &tx, &ctx, &cancel);
                                })
                            });

                            // Wait for child exit WITHOUT reaping yet (`WNOWAIT`) so its PID stays
                            // pinned and cannot be reused, then clear `active_pid` BEFORE `child.wait()`
                            // reaps it — eliminating any PID-reuse wrong-process SIGKILL race!
                            wait_unreaped(pid);
                            if let Ok(mut guard) = pid_ref.lock() {
                                *guard = None;
                            }
                            let exit_code = child.wait().ok().and_then(|s| s.code());

                            if let Some(h) = out_handle {
                                let _ = h.join();
                            }
                            if let Some(h) = err_handle {
                                let _ = h.join();
                            }

                            run_ref.store(false, Ordering::SeqCst);

                            let _ = ev_tx.send(CmdEvent::Finished(exit_code));
                            repaint_ctx.request_repaint();
                        }
                    }
                }
            })
            .expect("failed to spawn cmd drawer runner thread");

        Self {
            cmd_tx: Some(cmd_tx),
            ev_rx: Some(ev_rx),
            active_pid,
            job_cancel,
            running,
            handle: Some(handle),
        }
    }

    pub fn run(&self, dir: PathBuf, command: String) {
        self.cancel();
        if let Some(tx) = &self.cmd_tx {
            let _ = tx.send(CmdJob { dir, command });
        }
    }

    pub fn cancel(&self) {
        self.job_cancel.store(true, Ordering::SeqCst);
        if let Ok(guard) = self.active_pid.lock()
            && let Some(pid) = *guard
        {
            kill_process_group(pid);
        }
    }

    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    pub fn drain(&self) -> Vec<CmdEvent> {
        let mut out = Vec::new();
        if let Some(rx) = &self.ev_rx {
            while let Ok(ev) = rx.try_recv() {
                out.push(ev);
            }
        }
        out
    }
}

/// Waits until child `pid` has exited while leaving it unreaped (`WNOWAIT`) so the OS
/// cannot recycle `pid` before `active_pid` is cleared.
fn wait_unreaped(pid: u32) {
    if pid == 0 {
        return;
    }
    loop {
        // SAFETY: `siginfo_t` is zero-initialized and `waitid` writes to it for our direct child.
        let rc = unsafe {
            let mut si: libc::siginfo_t = std::mem::zeroed();
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut si,
                libc::WEXITED | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            break;
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::EINTR) {
            continue;
        }
        break;
    }
}

fn read_stream_lossy<R: Read>(
    stream: R,
    is_stderr: bool,
    tx: &SyncSender<CmdEvent>,
    ctx: &egui::Context,
    cancel: &AtomicBool,
) {
    let mut reader = BufReader::new(stream);
    let mut raw = Vec::new();

    loop {
        raw.clear();
        let read_res = reader
            .by_ref()
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut raw);
        let Ok(n) = read_res else {
            break;
        };
        if n == 0 {
            break;
        }

        let truncated = if !raw.ends_with(b"\n") && raw.len() > MAX_LINE_BYTES {
            raw.truncate(MAX_LINE_BYTES);
            // Discard remaining bytes of this oversized line until the next '\n' or EOF.
            loop {
                match reader.fill_buf() {
                    Ok([]) | Err(_) => break,
                    Ok(avail) => {
                        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
                            reader.consume(pos + 1);
                            break;
                        }
                        let len = avail.len();
                        reader.consume(len);
                    }
                }
            }
            true
        } else {
            if raw.last() == Some(&b'\n') {
                raw.pop();
            }
            if raw.last() == Some(&b'\r') {
                raw.pop();
            }
            false
        };

        let mut text = String::from_utf8_lossy(&raw).into_owned();
        if truncated {
            text.push_str("… [truncated]");
        }

        let mut event = CmdEvent::Line(CmdOutputLine { text, is_stderr });
        loop {
            match tx.try_send(event) {
                Ok(()) => {
                    ctx.request_repaint();
                    break;
                }
                Err(TrySendError::Disconnected(_)) => return,
                Err(TrySendError::Full(returned)) => {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    event = returned;
                    thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }
}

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

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "rust-fm-cmd-test-{tag}-{}-{nanos}",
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
        assert!(lines.iter().any(|l| l.text.ends_with("[truncated]") && l.text.len() <= MAX_LINE_BYTES + 32));
        assert!(lines.iter().any(|l| l.text == "after_ok"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
