use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread;

use eframe::egui;

use super::log::{append_bounded, normalize_log_chunk};

/// Detect a usable `wingpv` binary without spawning a shell.
pub fn detect_wingpv_binary() -> PathBuf {
    let exe_name = if cfg!(windows) {
        "wingpv.exe"
    } else {
        "wingpv"
    };

    if let Ok(cur_exe) = std::env::current_exe() {
        if let Some(dir) = cur_exe.parent() {
            let sibling = dir.join(exe_name);
            if sibling.is_file() {
                return sibling;
            }
            // Also check repo root target/{release,debug} when running from tools/wingpv-mini-ui/target/...
            for ancestor in dir.ancestors().take(6) {
                for profile in ["release", "debug"] {
                    let cand = ancestor.join("target").join(profile).join(exe_name);
                    if cand.is_file() {
                        return cand;
                    }
                }
            }
        }
    }

    if let Ok(cwd) = std::env::current_dir() {
        for profile in ["release", "debug"] {
            let cand = cwd.join("target").join(profile).join(exe_name);
            if cand.is_file() {
                return cand;
            }
        }
    }

    PathBuf::from(exe_name)
}

/// Build a `Command` for invoking `wingpv` with the Mini UI protocol flag, non-interactive stdio,
/// no-color env vars, and Windows `CREATE_NO_WINDOW`.
pub(crate) fn build_cli_command(
    bin_path: &Path,
    args: &[String],
    work_dir: Option<&Path>,
) -> Command {
    let mut cmd = Command::new(bin_path);
    cmd.arg(crate::CLI_PROTOCOL_ARG);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    if let Some(dir) = work_dir.filter(|p| !p.as_os_str().is_empty() && p.is_dir()) {
        cmd.current_dir(dir);
    }
    cmd.args(args)
        .env("NO_COLOR", "1")
        .env("CLICOLOR", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

#[derive(Debug, Clone, Default)]
pub struct RunnerSnapshot {
    pub running: bool,
    pub command_line: String,
    pub stdout: String,
    pub stderr: String,
    pub exit_status: Option<String>,
    pub exit_code: Option<i32>,
    /// Optional preview signature for two-step preview -> confirm -> execute workflow.
    pub preview_key: Option<String>,
}

#[derive(Default)]
pub(super) struct SharedOutput {
    pub(super) running: bool,
    pub(super) command_line: String,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) exit_status: Option<String>,
    pub(super) exit_code: Option<i32>,
    pub(super) preview_key: Option<String>,
    pub(super) child: Option<Child>,
    pub(super) cancel_requested: bool,
}

/// Non-blocking background runner for `wingpv` CLI commands.
pub struct CommandRunner {
    pub(super) shared: Arc<Mutex<SharedOutput>>,
}

impl Default for CommandRunner {
    fn default() -> Self {
        Self {
            shared: Arc::new(Mutex::new(SharedOutput::default())),
        }
    }
}

impl CommandRunner {
    pub fn is_running(&self) -> bool {
        self.shared.lock().map(|s| s.running).unwrap_or(false)
    }

    pub fn snapshot(&self) -> RunnerSnapshot {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        RunnerSnapshot {
            running: guard.running,
            command_line: guard.command_line.clone(),
            stdout: guard.stdout.clone(),
            stderr: guard.stderr.clone(),
            exit_status: guard.exit_status.clone(),
            exit_code: guard.exit_code,
            preview_key: guard.preview_key.clone(),
        }
    }

    /// Returns `true` when the latest completed run was a dry-run preview matching `expected_key`
    /// and exited cleanly with code 0.
    pub fn has_verified_preview(&self, expected_key: &str) -> bool {
        let guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        !guard.running
            && guard.exit_code == Some(0)
            && guard.preview_key.as_deref() == Some(expected_key)
    }

    pub fn clear(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            if !guard.running {
                guard.command_line.clear();
                guard.stdout.clear();
                guard.stderr.clear();
                guard.exit_status = None;
                guard.exit_code = None;
                guard.preview_key = None;
            }
        }
    }

    pub fn cancel(&self) {
        if let Ok(mut guard) = self.shared.lock() {
            if guard.running {
                guard.cancel_requested = true;
                guard.preview_key = None;
                if let Some(child) = guard.child.as_mut() {
                    if let Err(err) = child.kill() {
                        append_bounded(&mut guard.stderr, &format!("中断に失敗しました: {err}\n"));
                    }
                }
            }
        }
    }

    pub fn spawn(
        &self,
        bin_path: PathBuf,
        args: Vec<String>,
        work_dir: Option<PathBuf>,
        preview_key: Option<String>,
        ctx: egui::Context,
    ) {
        {
            let mut guard = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if guard.running {
                return;
            }
            guard.running = true;
            guard.cancel_requested = false;
            guard.command_line = format!("{} {}", bin_path.display(), args.join(" "));
            guard.stdout.clear();
            guard.stderr.clear();
            guard.exit_status = None;
            guard.exit_code = None;
            guard.preview_key = preview_key;
            guard.child = None;
        }

        let shared = Arc::clone(&self.shared);
        thread::spawn(move || {
            let mut cmd = build_cli_command(&bin_path, &args, work_dir.as_deref());

            {
                let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                if guard.cancel_requested {
                    guard.running = false;
                    guard.exit_status = Some("起動前に中断しました".into());
                    drop(guard);
                    ctx.request_repaint();
                    return;
                }
            }
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(err) => {
                    if let Ok(mut guard) = shared.lock() {
                        append_bounded(
                            &mut guard.stderr,
                            &format!(
                                "wingpv の起動に失敗しました ('{}'): {err}\n設定画面で wingpv バイナリパスを確認してください。\n",
                                bin_path.display()
                            ),
                        );
                        guard.running = false;
                        guard.exit_status = Some("起動エラー".to_string());
                        guard.exit_code = None;
                    }
                    ctx.request_repaint();
                    return;
                }
            };

            let stdout = child.stdout.take();
            let stderr = child.stderr.take();

            if let Ok(mut guard) = shared.lock() {
                // Cancellation may have arrived while the OS was starting the CLI.
                if guard.cancel_requested {
                    if let Err(err) = child.kill() {
                        append_bounded(&mut guard.stderr, &format!("中断に失敗しました: {err}\n"));
                    }
                }
                guard.child = Some(child);
            }

            let shared_out = Arc::clone(&shared);
            let ctx_out = ctx.clone();
            let t_out = thread::spawn(move || {
                if let Some(pipe) = stdout {
                    stream_pipe(pipe, &shared_out, false, &ctx_out);
                }
            });

            let shared_err = Arc::clone(&shared);
            let ctx_err = ctx.clone();
            let t_err = thread::spawn(move || {
                if let Some(pipe) = stderr {
                    stream_pipe(pipe, &shared_err, true, &ctx_err);
                }
            });

            let _ = t_out.join();
            let _ = t_err.join();

            let (status_text, exit_code) = {
                let mut child_opt = shared.lock().ok().and_then(|mut g| g.child.take());
                match child_opt.as_mut().map(Child::wait) {
                    Some(Ok(st)) => match st.code() {
                        Some(0) => ("完了 (exit 0)".to_string(), Some(0)),
                        Some(code) => (format!("エラー終了 (exit {code})"), Some(code)),
                        None => ("中断されました".to_string(), None),
                    },
                    Some(Err(err)) => (format!("wait error: {err}"), None),
                    None => ("完了".to_string(), None),
                }
            };

            if let Ok(mut guard) = shared.lock() {
                guard.running = false;
                if guard.cancel_requested {
                    guard.exit_status = Some(format!("中断要求あり（{status_text}）"));
                    guard.exit_code = None;
                } else {
                    guard.exit_status = Some(status_text);
                    guard.exit_code = exit_code;
                }
            }
            ctx.request_repaint();
        });
    }
}

fn stream_pipe<R: std::io::Read>(
    pipe: R,
    shared: &Arc<Mutex<SharedOutput>>,
    is_stderr: bool,
    ctx: &egui::Context,
) {
    let mut reader = BufReader::new(pipe);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf) {
            Ok(0) => break,
            Ok(_) => {
                let normalized = normalize_log_chunk(&buf);
                if let Ok(mut guard) = shared.lock() {
                    if is_stderr {
                        append_bounded(&mut guard.stderr, &normalized);
                    } else {
                        append_bounded(&mut guard.stdout, &normalized);
                    }
                }
                ctx.request_repaint();
            }
            Err(_) => break,
        }
    }
}
