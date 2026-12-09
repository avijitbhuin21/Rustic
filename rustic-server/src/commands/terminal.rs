//! Terminal commands — server dispatch, including PTY output streaming.
//!
//! Mirrors `src-tauri/src/commands/terminal.rs`. The desktop reader/monitor
//! threads emit via Tauri's `AppHandle`; here they capture a cloned
//! [`ServerContext`] (cheap — all `Arc`s) and emit `terminal-output` /
//! `terminal-list-changed` onto the WebSocket hub instead. Event names and
//! payload shapes are byte-identical to desktop so the frontend is unchanged.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::Value;

use rustic_agent::{AgentTerminalExit, AgentTerminalInfo, AgentTerminals, TerminalNoticeKind};
use rustic_app::context::{AppContext, EventEmitterExt};
use rustic_app::sync_ext::MutexExt;
use rustic_terminal::{append_output, BoxedChild, TerminalEmulator};

use crate::api::{ok, parse, ApiError};
use crate::context::ServerContext;

/// Idle grace period for the agent-terminal auto-close: once an agent's shell
/// has run at least one command and then sits at its prompt with no child
/// process for this long, the monitor reclaims it.
#[cfg(not(test))]
const IDLE_CLOSE_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(test)]
const IDLE_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
/// How often the session-monitor thread polls (shell-exit + idle checks).
const MONITOR_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// How long the shell must sit at its prompt (no child process) before an
/// in-flight agent command is declared finished. Absorbs the brief no-child
/// gaps between the processes of a compound command (`a; b; c`).
const CMD_DONE_CONFIRM: Duration = Duration::from_secs(3);
/// If we never observed a child process at all, wait this long after the
/// command was sent before declaring it finished — covers commands that
/// completed entirely between two monitor polls.
const CMD_NEVER_SEEN_FALLBACK: Duration = Duration::from_secs(20);

/// Tokio runtime handle captured at server startup so the (std::thread)
/// session monitors can spawn the async auto-resume turn.
static RESUME_RT: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();

/// Store the server's tokio runtime handle for terminal auto-resume. Called
/// once from server bootstrap.
pub fn init_resume_runtime(handle: tokio::runtime::Handle) {
    let _ = RESUME_RT.set(handle);
}

#[derive(Clone, Serialize)]
struct TerminalOutput {
    session_id: u64,
    data: String,
}

#[derive(Clone, Serialize)]
pub struct ShellInfo {
    pub name: String,
    pub path: String,
    pub is_default: bool,
}

pub async fn dispatch(
    ctx: &ServerContext,
    command: &str,
    args: &Value,
) -> Option<Result<Value, ApiError>> {
    Some(match command {
        "create_terminal" => create_terminal(ctx, args),
        "write_terminal" => write_terminal(ctx, args),
        "resize_terminal" => resize_terminal(ctx, args),
        "close_terminal" => close_terminal(ctx, args),
        "list_terminals" => list_terminals(ctx),
        "read_terminal_screen" => read_terminal_screen(ctx, args),
        "read_terminal_buffer" => read_terminal_buffer(ctx, args),
        "read_terminal_scrollback" => read_terminal_scrollback(ctx, args),
        "detect_shells" => detect_shells().await,
        _ => return None,
    })
}

// ─── streaming threads (emit via the WS hub instead of AppHandle) ───────────

/// Emit an event telling the frontend to re-fetch the terminal list.
pub(crate) fn emit_terminal_list_changed(ctx: &ServerContext) {
    ctx.emit("terminal-list-changed", ());
}

/// Spawn a background thread that reads PTY output, streams it to the frontend
/// via `terminal-output` events, and appends it to the session's rolling buffer
/// so the agent can read back recent output later.
pub(crate) fn spawn_output_reader(
    ctx: ServerContext,
    session_id: u64,
    mut reader: Box<dyn Read + Send>,
    buffer: Arc<Mutex<VecDeque<u8>>>,
    emulator: Arc<Mutex<TerminalEmulator>>,
) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break, // EOF
                Ok(n) => {
                    append_output(&buffer, &buf[..n]);
                    // Feed the same bytes into the headless emulator so the
                    // agent can read the rendered screen. A poisoned lock just
                    // means we skip this chunk's grid update — never fatal.
                    if let Ok(mut emu) = emulator.lock() {
                        emu.advance(&buf[..n]);
                    }
                    // PTY output may contain invalid UTF-8 — lossy conversion.
                    let text = String::from_utf8_lossy(&buf[..n]).to_string();
                    ctx.emit(
                        "terminal-output",
                        TerminalOutput {
                            session_id,
                            data: text,
                        },
                    );
                }
                Err(_) => break,
            }
        }
        // Reader ended — the pty closed. Finalize the session (idempotent,
        // races safely with the monitor thread).
        finalize_session_exit(&ctx, session_id);
    });
}

/// Tear down a session exactly once: atomically remove it from the manager,
/// queue a pty-exit notification for the owning agent task (if any), and tell
/// the UI to drop the row.
fn finalize_session_exit(ctx: &ServerContext, session_id: u64) {
    rustic_agent::file_history::background::on_session_closed(session_id);
    let state = ctx.state();
    let snapshot = match state.terminal_manager.lock() {
        Ok(mut manager) => manager.take_for_exit(session_id, 4 * 1024),
        Err(_) => None,
    };
    // None → the session was already removed. Nothing left to do.
    let Some((task_id_opt, label, last_command, tail, cmd_was_in_flight)) = snapshot else {
        return;
    };

    // Agent-owned sessions route an exit notification to their task so the
    // executor can surface "your terminal closed" to the model next turn.
    if let Some(task_id) = task_id_opt {
        let exited_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let entry = AgentTerminalExit {
            session_id,
            label,
            last_command,
            output_tail: tail,
            exited_at_ms,
            kind: TerminalNoticeKind::Exited,
            output_delivered: !cmd_was_in_flight,
        };
        if let Ok(mut q) = state.agent_terminal_exits.lock() {
            q.entry(task_id.clone()).or_default().push(entry);
        }
        // A shell that died while its command was still running is something
        // the agent promised to act on — wake the task if it's idle. Idle
        // reclaims (no command in flight) don't resume anything; their notice
        // is drained on the next real turn.
        if cmd_was_in_flight {
            maybe_autoresume_task(ctx, &task_id);
        }
    }

    emit_terminal_list_changed(ctx);
}

/// An in-flight agent command finished (shell back at prompt): clear the
/// marker, queue a CommandFinished notice for the owning task, and wake the
/// task if it is idle.
fn on_agent_command_finished(ctx: &ServerContext, session_id: u64) {
    rustic_agent::file_history::background::on_command_finished(session_id);
    let state = ctx.state();
    let snapshot = {
        let manager = match state.terminal_manager.lock() {
            Ok(m) => m,
            Err(_) => return,
        };
        manager.clear_command_in_flight(session_id);
        let info = manager
            .list_sessions()
            .into_iter()
            .find(|s| s.id == session_id);
        info.map(|i| {
            let tail = manager
                .read_output_tail(session_id, 4 * 1024)
                .unwrap_or_default();
            (i.task_id, i.label, i.last_command, tail)
        })
    };
    // The `running` flag on the session just flipped to false — refresh the UI
    // even when the session has no owning task (nothing else emits here).
    emit_terminal_list_changed(ctx);
    let Some((Some(task_id), label, last_command, tail)) = snapshot else {
        return;
    };
    let exited_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let entry = AgentTerminalExit {
        session_id,
        label,
        last_command,
        output_tail: tail,
        exited_at_ms,
        kind: TerminalNoticeKind::CommandFinished,
        output_delivered: false,
    };
    if let Ok(mut q) = state.agent_terminal_exits.lock() {
        q.entry(task_id.clone()).or_default().push(entry);
    }
    maybe_autoresume_task(ctx, &task_id);
}

/// Wake an idle task whose background terminal produced a notice: drain the
/// task's pending notices into one synthetic SYSTEM message and start a new
/// turn with it. No-ops when the task is running/preparing (the executor's
/// mid-turn drain handles it), was cancelled by the user, or no longer exists.
fn maybe_autoresume_task(ctx: &ServerContext, task_id: &str) {
    let state = ctx.state();
    let idle = {
        let agent = match state.agent.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        match agent.tasks.get(task_id) {
            Some(t) => matches!(
                t.info.status,
                rustic_agent::TaskStatus::Completed | rustic_agent::TaskStatus::Failed
            ),
            None => false,
        }
    };
    if !idle {
        return;
    }
    let notices = {
        let mut q = match state.agent_terminal_exits.lock() {
            Ok(g) => g,
            Err(_) => return,
        };
        q.remove(task_id).unwrap_or_default()
    };
    if notices.is_empty() {
        return;
    }
    let Some(rt) = RESUME_RT.get() else {
        tracing::warn!(
            task_id = %task_id,
            "terminal auto-resume skipped: runtime handle not initialized"
        );
        return;
    };
    let message = rustic_agent::format_terminal_notices(&notices);
    let ctx = ctx.clone();
    let task_id = task_id.to_string();
    tracing::info!(
        task_id = %task_id,
        notices = notices.len(),
        "auto-resuming idle task after background terminal event"
    );
    rt.spawn(async move {
        let args = serde_json::json!({ "taskId": task_id, "message": message });
        if let Err(e) = crate::commands::agent_chat::send_message(&ctx, &args).await {
            tracing::warn!(
                task_id = %task_id,
                error = %e.message,
                "terminal auto-resume send_message failed"
            );
        }
    });
}

/// Per-session monitor thread. Owns the shell's `Child` handle and polls it so
/// we learn the shell exited independently of the output reader's EOF — which
/// on Windows ConPTY never arrives until the master PseudoConsole is closed.
/// Also implements the agent-terminal idle auto-close.
pub(crate) fn spawn_session_monitor(
    ctx: ServerContext,
    session_id: u64,
    mut child: BoxedChild,
    is_agent: bool,
    pid: Option<u32>,
) {
    std::thread::spawn(move || {
        let mut idle_since: Option<Instant> = None;
        let mut seen_running = false;
        // Last reported "idle with a background job" state, so the list is
        // refreshed when a `cmd &` job starts or ends.
        let mut last_bg = false;
        // Per-command completion tracking (agent sessions): the marker is the
        // send-instant of the current in-flight command; a marker change means
        // a new command was sent and the trackers reset.
        let mut cmd_marker: Option<Instant> = None;
        let mut cmd_seen_running = false;
        let mut cmd_idle_since: Option<Instant> = None;

        loop {
            // (1) Shell-exit detection — the reliable, cross-platform signal.
            match child.try_wait() {
                Ok(Some(_status)) => {
                    finalize_session_exit(&ctx, session_id);
                    break;
                }
                Err(_) => {
                    finalize_session_exit(&ctx, session_id);
                    break;
                }
                Ok(None) => {}
            }

            // If another path already finalized this session, stop monitoring.
            if !state_session_exists(&ctx, session_id) {
                break;
            }

            // (2) Idle auto-close (agent terminals) + command-completion
            // tracking. Completion tracking also runs on USER-opened
            // terminals while an agent command is in flight there (the agent
            // can run commands in the user's terminal); idle auto-close
            // remains agent-only so a user's shell is never reclaimed.
            if let Some(pid) = pid {
                let (marker, completed) = ctx
                    .state()
                    .terminal_manager
                    .lock()
                    .ok()
                    .map(|m| {
                        (
                            m.command_in_flight_since(session_id),
                            m.command_completed(session_id),
                        )
                    })
                    .unwrap_or((None, false));
                // `run_command` finishes a fast command itself, off its end
                // marker, without this thread ever seeing it run.
                if completed {
                    seen_running = true;
                }
                if marker != cmd_marker {
                    cmd_marker = marker;
                    cmd_seen_running = false;
                    cmd_idle_since = None;
                }
                let sentinel_done = cmd_marker.is_some()
                    && ctx
                        .state()
                        .terminal_manager
                        .lock()
                        .map(|m| m.expected_end_seen(session_id))
                        .unwrap_or(false);
                if sentinel_done {
                    on_agent_command_finished(&ctx, session_id);
                    seen_running = true;
                    cmd_marker = None;
                    cmd_seen_running = false;
                    cmd_idle_since = None;
                }
                if is_agent || cmd_marker.is_some() {
                    // Completion follows the FOREGROUND job (`cmd &` leaves the
                    // shell at its prompt); idle auto-close follows ANY child so
                    // a shell with a live background job is never reclaimed.
                    let has_children = rustic_terminal::process_has_children(pid);
                    let cmd_busy = ctx
                        .state()
                        .terminal_manager
                        .lock()
                        .ok()
                        .and_then(|m| m.command_busy(session_id))
                        .or(has_children);
                    // On Windows an MSYS (Git Bash) command's process is
                    // re-parented to an exited fork stub, so the tree looks
                    // idle while it runs. A sentinel command still waiting
                    // for its end marker is busy, whatever the tree says.
                    let marker_pending = cfg!(windows)
                        && ctx
                            .state()
                            .terminal_manager
                            .lock()
                            .map(|m| m.expected_end_pending(session_id))
                            .unwrap_or(false);
                    let (has_children, cmd_busy) = if marker_pending {
                        (Some(true), Some(true))
                    } else {
                        (has_children, cmd_busy)
                    };
                    let bg = cmd_marker.is_none()
                        && cmd_busy == Some(false)
                        && has_children == Some(true);
                    if bg != last_bg {
                        last_bg = bg;
                        emit_terminal_list_changed(&ctx);
                    }
                    match cmd_busy {
                        Some(true) => {
                            if cmd_marker.is_some() {
                                cmd_seen_running = true;
                                cmd_idle_since = None;
                            }
                        }
                        Some(false) => {
                            // Command-completion: the shell is back at its
                            // prompt while an agent command is marked in
                            // flight. Confirm the idle state briefly (compound
                            // commands have no-child gaps), then notify + wake
                            // the owning task.
                            if let Some(sent_at) = cmd_marker {
                                if cmd_seen_running || sent_at.elapsed() >= CMD_NEVER_SEEN_FALLBACK
                                {
                                    let since = cmd_idle_since.get_or_insert_with(Instant::now);
                                    if since.elapsed() >= CMD_DONE_CONFIRM {
                                        on_agent_command_finished(&ctx, session_id);
                                        // A command was sent and completed —
                                        // even if it was too fast to ever be
                                        // observed running, the shell has now
                                        // "run something", so arm the idle
                                        // auto-close.
                                        seen_running = true;
                                        cmd_marker = None;
                                        cmd_seen_running = false;
                                        cmd_idle_since = None;
                                    }
                                }
                            }
                        }
                        None => {}
                    }
                    match has_children {
                        Some(true) => {
                            seen_running = true;
                            idle_since = None;
                        }
                        Some(false) => {
                            if is_agent && seen_running {
                                let since = idle_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= IDLE_CLOSE_TIMEOUT {
                                    finalize_session_exit(&ctx, session_id);
                                    break;
                                }
                            }
                        }
                        None => {}
                    }
                }
            }

            std::thread::sleep(MONITOR_POLL_INTERVAL);
        }
        // Every way out of the loop means the session is gone. Closing it only
        // drops our end of the pty; end the shell and collect its status here,
        // or each closed terminal leaves a zombie (or a live shell) behind.
        rustic_terminal::reap_shell(&mut child);
    });
}

/// Close every agent terminal `task_id` started and drop its queued terminal
/// notices. Called when the task is deleted: nothing is left to read them.
pub(crate) fn close_task_terminals(ctx: &ServerContext, task_id: &str) {
    let state = ctx.state();
    let closed = state
        .terminal_manager
        .lock()
        .map(|mut m| m.destroy_agent_sessions_for_task(task_id))
        .unwrap_or_default();
    if let Ok(mut exits) = state.agent_terminal_exits.lock() {
        exits.remove(task_id);
    }
    if !closed.is_empty() {
        emit_terminal_list_changed(ctx);
    }
}

fn state_session_exists(ctx: &ServerContext, session_id: u64) -> bool {
    ctx.state()
        .terminal_manager
        .lock()
        .map(|m| m.exists(session_id))
        .unwrap_or(false)
}

// ─── shell preference + validation (ported from desktop) ────────────────────

/// Default shell for USER terminals and external CLI agents (agent terminals
/// use `rustic_agent::agent_shell` instead). Mirrors
/// `commands::agent_terminals::default_terminal_shell`.
#[cfg(target_os = "windows")]
pub(crate) fn default_terminal_shell() -> Option<String> {
    if let Some(p) = find_in_path("pwsh.exe") {
        return Some(p);
    }
    let legacy = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
    if Path::new(legacy).exists() {
        return Some(legacy.to_string());
    }
    None
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn default_terminal_shell() -> Option<String> {
    // On Unix, $SHELL / portable-pty's default is already the user's shell.
    None
}

/// Env for agent shells (shared with the desktop host).
pub(crate) const AGENT_SHELL_ENV: &[(&str, &str)] = rustic_agent::agent_shell::AGENT_SHELL_ENV;

/// Validate that a `shell_program` supplied to `create_terminal` matches a
/// detected shell on this machine (anti-XSS: an arbitrary executable path must
/// not be smuggled in).
fn validate_shell_program(candidate: &str) -> Result<(), String> {
    let allowed = detect_shells_blocking().unwrap_or_default();
    if allowed.iter().any(|s| s.path == candidate) {
        return Ok(());
    }
    if allowed
        .iter()
        .any(|s| s.name.eq_ignore_ascii_case(candidate))
    {
        return Ok(());
    }
    Err(format!(
        "shell_program `{}` is not in the allowlist returned by detect_shells; refusing to spawn",
        candidate
    ))
}

// ─── commands ───────────────────────────────────────────────────────────────

fn create_terminal(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        cwd: Option<String>,
        label: Option<String>,
        is_agent: bool,
        shell_program: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
    }
    let a: A = parse(args)?;

    let cwd = a
        .cwd
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let label = a.label.unwrap_or_else(|| "Terminal".to_string());

    if let Some(ref prog) = a.shell_program {
        validate_shell_program(prog)?;
    }
    let shell_program = a.shell_program.or_else(default_terminal_shell);

    let initial_size = match (a.cols, a.rows) {
        (Some(c), Some(r)) if c > 0 && r > 0 => Some((c, r)),
        _ => None,
    };

    let (info, reader, buffer, emulator, child) = {
        let mut manager = ctx.state().terminal_manager.lock_safe();
        manager
            .create_session(cwd, label, a.is_agent, shell_program, initial_size, &[])
            .map_err(|e| e.to_string())?
    };

    let session_id = info.id;
    let pid = info.pid;
    spawn_output_reader(ctx.clone(), session_id, reader, buffer, emulator);
    spawn_session_monitor(ctx.clone(), session_id, child, a.is_agent, pid);
    emit_terminal_list_changed(ctx);

    ok(info)
}

fn write_terminal(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
        data: String,
    }
    let a: A = parse(args)?;
    let mut manager = ctx.state().terminal_manager.lock_safe();
    manager
        .write_session(a.session_id, a.data.as_bytes())
        .map_err(|e| e.to_string())?;
    ok(serde_json::json!(null))
}

fn resize_terminal(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
        cols: u16,
        rows: u16,
    }
    let a: A = parse(args)?;
    let manager = ctx.state().terminal_manager.lock_safe();
    manager
        .resize_session(a.session_id, a.cols, a.rows)
        .map_err(|e| e.to_string())?;
    ok(serde_json::json!(null))
}

fn close_terminal(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
    }
    let a: A = parse(args)?;
    rustic_agent::file_history::background::on_session_closed(a.session_id);
    {
        let mut manager = ctx.state().terminal_manager.lock_safe();
        manager.destroy_session(a.session_id);
    }
    emit_terminal_list_changed(ctx);
    ok(serde_json::json!(null))
}

fn list_terminals(ctx: &ServerContext) -> Result<Value, ApiError> {
    let manager = ctx.state().terminal_manager.lock_safe();
    ok(manager.list_sessions())
}

fn read_terminal_screen(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
    }
    let a: A = parse(args)?;
    let manager = ctx.state().terminal_manager.lock_safe();
    ok(manager
        .render_screen(a.session_id)
        .map_err(|e| e.to_string())?)
}

fn read_terminal_buffer(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
    }
    let a: A = parse(args)?;
    let manager = ctx.state().terminal_manager.lock_safe();
    ok(manager
        .read_output_tail(a.session_id, rustic_terminal::OUTPUT_BUFFER_MAX_BYTES)
        .map_err(|e| e.to_string())?)
}

fn read_terminal_scrollback(ctx: &ServerContext, args: &Value) -> Result<Value, ApiError> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct A {
        session_id: u64,
    }
    let a: A = parse(args)?;
    let manager = ctx.state().terminal_manager.lock_safe();
    ok(manager
        .render_scrollback_ansi(a.session_id)
        .map_err(|e| e.to_string())?)
}

async fn detect_shells() -> Result<Value, ApiError> {
    let shells = tokio::task::spawn_blocking(detect_shells_blocking)
        .await
        .map_err(|e| ApiError::bad(format!("detect_shells task panicked: {e}")))??;
    ok(shells)
}

fn detect_shells_blocking() -> Result<Vec<ShellInfo>, String> {
    let mut shells: Vec<ShellInfo> = Vec::new();

    #[cfg(target_os = "windows")]
    {
        if let Some(path) = find_in_path("pwsh.exe") {
            shells.push(ShellInfo {
                name: "PowerShell".to_string(),
                path,
                is_default: false,
            });
        }
        let win_ps = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
        if Path::new(win_ps).exists() {
            shells.push(ShellInfo {
                name: "Windows PowerShell".to_string(),
                path: win_ps.to_string(),
                is_default: false,
            });
        }
        let cmd = r"C:\Windows\System32\cmd.exe";
        if Path::new(cmd).exists() {
            shells.push(ShellInfo {
                name: "Command Prompt".to_string(),
                path: cmd.to_string(),
                is_default: false,
            });
        }
        let mut git_bash_found = false;
        let mut git_bash_candidates: Vec<PathBuf> = vec![
            PathBuf::from(r"C:\Program Files\Git\bin\bash.exe"),
            PathBuf::from(r"C:\Program Files (x86)\Git\bin\bash.exe"),
        ];
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            git_bash_candidates.push(PathBuf::from(&local).join(r"Programs\Git\bin\bash.exe"));
        }
        if let Ok(appdata) = std::env::var("APPDATA") {
            git_bash_candidates
                .push(PathBuf::from(&appdata).join(r"..\Local\Programs\Git\bin\bash.exe"));
        }
        if let Some(git_exe) = find_in_path("git.exe") {
            let git_path = PathBuf::from(&git_exe);
            if let Some(parent) = git_path.parent() {
                git_bash_candidates.push(parent.join("bash.exe"));
                git_bash_candidates.push(parent.join(r"..\bin\bash.exe"));
            }
        }
        for candidate in &git_bash_candidates {
            if candidate.exists() {
                shells.push(ShellInfo {
                    name: "Git Bash".to_string(),
                    path: candidate.to_string_lossy().to_string(),
                    is_default: false,
                });
                git_bash_found = true;
                break;
            }
        }
        if !git_bash_found {
            if let Some(path) = find_in_path("bash.exe") {
                shells.push(ShellInfo {
                    name: "Git Bash".to_string(),
                    path,
                    is_default: false,
                });
            }
        }
        if !shells.is_empty() {
            shells[0].is_default = true;
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let unix_shells = [
            ("/bin/zsh", "zsh"),
            ("/bin/bash", "bash"),
            ("/bin/sh", "sh"),
            ("/bin/fish", "fish"),
            ("/usr/bin/fish", "fish"),
        ];
        let mut seen = std::collections::HashSet::new();
        for (path, name) in &unix_shells {
            if Path::new(path).exists() && seen.insert(*name) {
                shells.push(ShellInfo {
                    name: name.to_string(),
                    path: path.to_string(),
                    is_default: false,
                });
            }
        }
        if let Ok(default_shell) = std::env::var("SHELL") {
            for s in &mut shells {
                if s.path == default_shell {
                    s.is_default = true;
                    break;
                }
            }
        }
        if !shells.iter().any(|s| s.is_default) && !shells.is_empty() {
            shells[0].is_default = true;
        }
    }

    Ok(shells)
}

/// Search PATH for an executable.
fn find_in_path(exe: &str) -> Option<String> {
    if let Ok(path_var) = std::env::var("PATH") {
        let separator = if cfg!(windows) { ';' } else { ':' };
        for dir in path_var.split(separator) {
            let full = PathBuf::from(dir).join(exe);
            if full.exists() {
                return Some(full.to_string_lossy().to_string());
            }
        }
    }
    None
}

// ─── agent-owned background terminals (AgentTerminals broker) ────────────────
//
// Server implementation of the `rustic_agent::AgentTerminals` trait — the
// bridge the agent's terminal tools (spawn/send/read/kill a shell) call. Mirrors
// the desktop `commands::agent_terminals::TauriAgentTerminals`, but reaches state
// + emits through a cloned [`ServerContext`] instead of an `AppHandle`, and
// reuses this module's hub-emitting reader/monitor threads.

/// Block up to `timeout` waiting for a freshly-spawned shell to print its first
/// output, so the first writes don't land before the PTY input loop is live.
pub(crate) fn wait_for_shell_output(buffer: &Arc<Mutex<VecDeque<u8>>>, timeout: Duration) {
    let start = Instant::now();
    loop {
        let has_output = buffer.lock().map(|b| !b.is_empty()).unwrap_or(true);
        if has_output || start.elapsed() >= timeout {
            return;
        }
        std::thread::sleep(Duration::from_millis(40));
    }
}

/// Map a user-supplied `shell` value (short name or full path) to an executable
/// `portable_pty` can spawn. `None` when blank → caller falls back to default.
fn resolve_shell_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Some(trimmed.to_string());
    }
    #[cfg(target_os = "windows")]
    {
        match trimmed.to_ascii_lowercase().as_str() {
            "cmd" => Some(r"C:\Windows\System32\cmd.exe".to_string()),
            "powershell" | "ps" => {
                let legacy = r"C:\Windows\System32\WindowsPowerShell\v1.0\powershell.exe";
                if Path::new(legacy).exists() {
                    Some(legacy.to_string())
                } else {
                    find_in_path("powershell.exe")
                }
            }
            "pwsh" => find_in_path("pwsh.exe"),
            "bash" => rustic_agent::agent_shell::git_bash_path(),
            "zsh" => find_in_path("zsh.exe"),
            "sh" => find_in_path("sh.exe"),
            "fish" => find_in_path("fish.exe"),
            other => find_in_path(&format!("{}.exe", other)),
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        find_in_path(trimmed)
    }
}

/// Server-side `AgentTerminals` broker. Cheap to construct (holds a cloned ctx).
pub(crate) struct ServerAgentTerminals {
    ctx: ServerContext,
}

impl ServerAgentTerminals {
    pub(crate) fn new(ctx: ServerContext) -> Self {
        Self { ctx }
    }
}

impl AgentTerminals for ServerAgentTerminals {
    fn spawn(
        &self,
        cwd: PathBuf,
        label: String,
        task_id: &str,
        shell_override: Option<String>,
    ) -> Result<u64, String> {
        let state = self.ctx.state();
        let mut manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        let shell = shell_override
            .as_deref()
            .and_then(resolve_shell_name)
            .or_else(rustic_agent::agent_shell::agent_shell_path);
        let is_powershell = shell
            .as_ref()
            .map(|p| {
                let low = p.to_lowercase();
                low.ends_with("powershell.exe")
                    || low.ends_with("pwsh.exe")
                    || low == "powershell"
                    || low == "pwsh"
            })
            .unwrap_or(false);
        let agent_env: Vec<(String, String)> = AGENT_SHELL_ENV
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        let (info, reader, buffer, emulator, child) = manager
            .create_session(cwd, label, true, shell.clone(), None, &agent_env)
            .map_err(|e| e.to_string())?;
        let id = info.id;
        let pid = info.pid;
        let _ = manager.set_task_id(id, task_id);
        drop(manager);

        let poll_buffer = Arc::clone(&buffer);
        spawn_output_reader(self.ctx.clone(), id, reader, buffer, emulator);
        spawn_session_monitor(self.ctx.clone(), id, child, true, pid);

        wait_for_shell_output(&poll_buffer, Duration::from_millis(1500));

        if is_powershell {
            let init = "Set-ExecutionPolicy -Scope Process Bypass -Force; Clear-Host\r";
            if let Ok(mut manager) = state.terminal_manager.lock() {
                let _ = manager.write_session(id, init.as_bytes());
            }
        }

        emit_terminal_list_changed(&self.ctx);
        Ok(id)
    }

    fn send_command(&self, session_id: u64, command: &str, task_id: &str) -> Result<(), String> {
        self.send_command_line(session_id, command, command, task_id)
    }

    fn send_command_line(
        &self,
        session_id: u64,
        command: &str,
        typed: &str,
        task_id: &str,
    ) -> Result<(), String> {
        let state = self.ctx.state();
        let manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        // Tag the session with the issuing task so the completion/exit notice
        // routes back to it — this is what adopts a USER-opened terminal for
        // notice routing when the agent runs a command inside it.
        manager
            .set_last_command(session_id, command)
            .map_err(|e| e.to_string())?;
        let _ = manager.set_task_id(session_id, task_id);
        let mark = format!("\n$ {}\n", command);
        let _ = manager.append_buffer(session_id, mark.as_bytes());
        drop(manager);

        let mut manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        let mut line = typed.to_string();
        line.push('\r');
        let write_result = manager.write_session(session_id, line.as_bytes());
        drop(manager);
        write_result.map_err(|e| e.to_string())?;

        // Presume the command is running until the session monitor observes
        // the shell back at its prompt — that transition is what queues the
        // "command finished" notice and wakes an idle task.
        if let Ok(manager) = state.terminal_manager.lock() {
            let _ = manager.mark_command_in_flight(session_id);
        }

        emit_terminal_list_changed(&self.ctx);
        Ok(())
    }

    fn read_output(&self, session_id: u64, max_bytes: usize) -> Result<String, String> {
        let state = self.ctx.state();
        let manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        manager
            .read_output_tail(session_id, max_bytes)
            .map_err(|e| e.to_string())
    }

    fn expect_end(&self, session_id: u64, marker: &str) {
        let state = self.ctx.state();
        if let Ok(manager) = state.terminal_manager.lock() {
            manager.set_expected_end(session_id, marker);
        }
    }

    fn finish_command(&self, session_id: u64) {
        let state = self.ctx.state();
        if let Ok(manager) = state.terminal_manager.lock() {
            manager.clear_command_in_flight(session_id);
        }
        emit_terminal_list_changed(&self.ctx);
    }

    fn render_screen(&self, session_id: u64) -> Result<String, String> {
        let state = self.ctx.state();
        let manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        manager.render_screen(session_id).map_err(|e| e.to_string())
    }

    fn kill(&self, session_id: u64) -> Result<(), String> {
        let state = self.ctx.state();
        let mut manager = state
            .terminal_manager
            .lock()
            .map_err(|e| format!("terminal manager lock poisoned: {}", e))?;
        manager.destroy_session(session_id);
        drop(manager);
        emit_terminal_list_changed(&self.ctx);
        Ok(())
    }

    fn is_agent_session(&self, session_id: u64) -> bool {
        let state = self.ctx.state();
        let manager = match state.terminal_manager.lock() {
            Ok(m) => m,
            Err(_) => return false,
        };
        manager.exists(session_id) && manager.is_agent(session_id)
    }

    fn drain_pending_exits(&self, task_id: &str) -> Vec<AgentTerminalExit> {
        let state = self.ctx.state();
        let mut q = match state.agent_terminal_exits.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        q.remove(task_id).unwrap_or_default()
    }

    fn take_command_finished(&self, task_id: &str, session_id: u64) -> Vec<AgentTerminalExit> {
        let state = self.ctx.state();
        let mut q = match state.agent_terminal_exits.lock() {
            Ok(g) => g,
            Err(_) => return Vec::new(),
        };
        let Some(queue) = q.get_mut(task_id) else {
            return Vec::new();
        };
        let taken: Vec<AgentTerminalExit> = queue
            .iter()
            .filter(|e| e.session_id == session_id)
            .cloned()
            .collect();
        queue.retain(|e| e.session_id != session_id);
        if queue.is_empty() {
            q.remove(task_id);
        }
        taken
    }

    fn available_shells(&self) -> Vec<String> {
        // First entry = the model's default; matches the system prompt's shell.
        rustic_agent::agent_shell::preferred_shell_order()
            .iter()
            .filter(|name| resolve_shell_name(name).is_some())
            .map(|s| s.to_string())
            .collect()
    }

    fn list_agent_sessions(&self) -> Vec<AgentTerminalInfo> {
        let state = self.ctx.state();
        let manager = match state.terminal_manager.lock() {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        manager
            .list_sessions()
            .into_iter()
            .filter(|s| s.is_agent)
            .map(|s| AgentTerminalInfo {
                session_id: s.id,
                label: s.label,
                cwd: s.cwd,
                last_command: s.last_command,
                task_id: s.task_id,
                is_agent: true,
                created_at_ms: s.created_at_ms,
            })
            .collect()
    }

    fn list_all_sessions(&self) -> Vec<AgentTerminalInfo> {
        let state = self.ctx.state();
        let manager = match state.terminal_manager.lock() {
            Ok(m) => m,
            Err(_) => return Vec::new(),
        };
        manager
            .list_sessions()
            .into_iter()
            .map(|s| AgentTerminalInfo {
                session_id: s.id,
                label: s.label,
                cwd: s.cwd,
                last_command: s.last_command,
                task_id: s.task_id,
                is_agent: s.is_agent,
                created_at_ms: s.created_at_ms,
            })
            .collect()
    }
}

#[cfg(all(test, unix))]
mod idle_close_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;
    use std::sync::atomic::{AtomicU16, Ordering};

    static SEQ: AtomicU16 = AtomicU16::new(0);

    /// Shared server state on its own data dir, with the runtime it was built under.
    fn test_shared() -> (tokio::runtime::Runtime, Arc<crate::app::Shared>) {
        let n = SEQ.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!("rustic-term-{}-{}", std::process::id(), n));
        std::fs::create_dir_all(&dir).unwrap();
        let config = rustic_app::config::ServerConfig {
            auth_password: "pw".to_string(),
            session_secret: b"terminal-test-secret".to_vec(),
            bind_addr: "127.0.0.1:0".parse().unwrap(),
            data_dir: dir.clone(),
            static_dir: dir,
            session_ttl_secs: 3600,
            login_max_attempts: 5,
            login_lockout_secs: 300,
            preview_domain: None,
            cookie_domain: None,
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let shared = {
            let _guard = rt.enter();
            crate::build_shared(config).unwrap()
        };
        (rt, shared)
    }

    /// Poll `cond` until it holds or `within` elapses.
    fn wait_until(within: Duration, cond: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        while start.elapsed() < within {
            if cond() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    /// `run_command` usually sees a fast command's end marker before the
    /// monitor's next poll and finishes it through `finish_command`. Such a
    /// command never shows the monitor a child process, and the terminal must
    /// still be reclaimed once it has sat idle.
    #[test]
    fn terminal_whose_command_was_finished_by_the_tool_idle_closes() {
        let (rt, shared) = test_shared();
        let ctx = shared.ctx.clone();
        let broker = ServerAgentTerminals::new(ctx.clone());
        let id = broker
            .spawn(std::env::temp_dir(), "t".into(), "task-1", None)
            .expect("spawn");

        // A shell builtin: nothing is forked, so no poll can observe a child.
        // No `expect_end`, so the monitor cannot win the race for the marker.
        let line = " printf '\\137\\137RSTC_E_%s_%d\\n' 77 0";
        broker
            .send_command_line(id, "true", line, "task-1")
            .expect("send");
        assert!(
            wait_until(Duration::from_secs(5), || broker
                .read_output(id, 8 * 1024)
                .is_ok_and(|o| o.contains("__RSTC_E_77_"))),
            "end marker never reached the output"
        );
        broker.finish_command(id);
        let pid = ctx
            .state()
            .terminal_manager
            .lock()
            .ok()
            .and_then(|m| m.list_sessions().into_iter().find(|s| s.id == id))
            .and_then(|s| s.pid)
            .expect("shell pid");

        assert!(
            wait_until(IDLE_CLOSE_TIMEOUT + Duration::from_secs(5), || {
                !state_session_exists(&ctx, id)
            }),
            "agent terminal was not reclaimed after its command finished"
        );
        // Tracker issue #19: the reclaimed shell must be gone, not a zombie.
        #[cfg(unix)]
        assert!(
            wait_until(Duration::from_secs(6), || {
                !std::process::Command::new("kill")
                    .args(["-0", &pid.to_string()])
                    .stderr(std::process::Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success())
            }),
            "shell {pid} outlived its closed terminal"
        );
        let _ = pid;

        drop(broker);
        drop(ctx);
        drop(shared);
        drop(rt);
    }

    #[test]
    fn agent_terminal_that_ran_nothing_is_not_reclaimed() {
        let (rt, shared) = test_shared();
        let ctx = shared.ctx.clone();
        let broker = ServerAgentTerminals::new(ctx.clone());
        let id = broker
            .spawn(std::env::temp_dir(), "t".into(), "task-1", None)
            .expect("spawn");

        std::thread::sleep(IDLE_CLOSE_TIMEOUT + Duration::from_secs(2));
        assert!(
            state_session_exists(&ctx, id),
            "a terminal that never ran a command must stay open"
        );

        broker.kill(id).expect("kill");
        drop(broker);
        drop(ctx);
        drop(shared);
        drop(rt);
    }
}
