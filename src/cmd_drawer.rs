use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;

pub const MAX_DRAWER_LINES: usize = 500;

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
    ev_rx: Receiver<CmdEvent>,
    active_pid: Arc<Mutex<Option<u32>>>,
    running: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl Drop for CmdRunner {
    fn drop(&mut self) {
        self.cancel();
        self.cmd_tx.take();
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

impl CmdRunner {
    pub fn spawn(repaint_ctx: egui::Context) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<CmdJob>();
        let (ev_tx, ev_rx) = mpsc::channel::<CmdEvent>();
        let active_pid: Arc<Mutex<Option<u32>>> = Arc::new(Mutex::new(None));
        let running = Arc::new(AtomicBool::new(false));

        let pid_ref = Arc::clone(&active_pid);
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
                            let _ = ev_tx.send(CmdEvent::Error(format!(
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
                                thread::spawn(move || {
                                    for line in BufReader::new(stdout).lines().map_while(Result::ok)
                                    {
                                        if tx
                                            .send(CmdEvent::Line(CmdOutputLine {
                                                text: line,
                                                is_stderr: false,
                                            }))
                                            .is_err()
                                        {
                                            break;
                                        }
                                        ctx.request_repaint();
                                    }
                                })
                            });

                            let err_handle = child.stderr.take().map(|stderr| {
                                let tx = ev_tx.clone();
                                let ctx = repaint_ctx.clone();
                                thread::spawn(move || {
                                    for line in BufReader::new(stderr).lines().map_while(Result::ok)
                                    {
                                        if tx
                                            .send(CmdEvent::Line(CmdOutputLine {
                                                text: line,
                                                is_stderr: true,
                                            }))
                                            .is_err()
                                        {
                                            break;
                                        }
                                        ctx.request_repaint();
                                    }
                                })
                            });

                            let exit_code = child.wait().ok().and_then(|s| s.code());
                            if let Some(h) = out_handle {
                                let _ = h.join();
                            }
                            if let Some(h) = err_handle {
                                let _ = h.join();
                            }

                            if let Ok(mut guard) = pid_ref.lock() {
                                *guard = None;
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
            ev_rx,
            active_pid,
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
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        out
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
}
