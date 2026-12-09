use crate::emulator::TerminalEmulator;
use crate::pty::{append_output, read_tail, BoxedChild, PtySession, SessionId};
use anyhow::Result;
use serde::Serialize;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Serialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub label: String,
    pub cwd: String,
    pub is_agent: bool,
    /// OS process id of the spawned shell. `None` if the backend couldn't
    /// obtain one (rare; some pty implementations don't expose it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// Most recent command sent by the agent to this terminal, if any. Used for UI display.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_command: Option<String>,
    /// Task id that spawned this session, if it was spawned by an agent task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Unix-ms timestamp when the session was created.
    pub created_at_ms: u64,
    /// True when the shell process has exited but the row is retained so the
    /// user can still read its scrollback. Retired sessions accept no input.
    pub exited: bool,
    /// True while an agent-issued command is still executing in this shell.
    #[serde(default)]
    pub running: bool,
    /// Shell is at its prompt but still has a child process (`cmd &` job).
    #[serde(default)]
    pub background_job: bool,
}

/// How many exited (retired) sessions to retain for the UI before evicting
/// the oldest. Keeps a long-running app from accumulating dead tabs' buffers.
const MAX_EXITED_SESSIONS: usize = 12;
/// Cap on the retained scrollback snapshot per exited session (bytes).
const MAX_EXITED_SCROLLBACK_BYTES: usize = 256 * 1024;

/// Lightweight snapshot of a session whose shell exited: the UI keeps showing
/// the tab (flagged `exited`) with its frozen scrollback until the user
/// explicitly closes it.
struct ExitedSession {
    info: SessionInfo,
    scrollback_ansi: String,
    exited_at_ms: u64,
}

/// How many closed agent terminals keep their last output readable.
const MAX_CLOSED_AGENT_SESSIONS: usize = 32;
/// Cap on the raw output kept per closed agent terminal (bytes) — the most
/// one `read_terminal_output` call returns.
const MAX_CLOSED_AGENT_OUTPUT_BYTES: usize = 32 * 1024;

/// Last output of an agent terminal that has closed. Agent terminals are
/// reclaimed shortly after their command finishes, often before the agent
/// reads them; this keeps that read working. Never listed, so the UI and the
/// `exited` store for the user's own tabs are unaffected.
struct ClosedAgentSession {
    output: String,
    screen: String,
    order: u64,
}

pub struct TerminalManager {
    sessions: HashMap<SessionId, PtySession>,
    exited: HashMap<SessionId, ExitedSession>,
    closed_agent: HashMap<SessionId, ClosedAgentSession>,
    closed_agent_order: u64,
}

impl Default for TerminalManager {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalManager {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
            exited: HashMap::new(),
            closed_agent: HashMap::new(),
            closed_agent_order: 0,
        }
    }

    /// Keep the last output of an agent session that is being removed.
    fn retain_closed_agent(&mut self, session: &PtySession) {
        let output = read_tail(&session.output_buffer, MAX_CLOSED_AGENT_OUTPUT_BYTES);
        let screen = session
            .emulator
            .lock()
            .ok()
            .map(|emu| emu.render_screen())
            .unwrap_or_default();
        self.remember_closed_agent(session.id, output, screen);
    }

    /// Store a closed agent terminal's last output, evicting the oldest entry beyond the cap.
    fn remember_closed_agent(&mut self, id: SessionId, output: String, screen: String) {
        self.closed_agent_order += 1;
        self.closed_agent.insert(
            id,
            ClosedAgentSession {
                output,
                screen,
                order: self.closed_agent_order,
            },
        );
        while self.closed_agent.len() > MAX_CLOSED_AGENT_SESSIONS {
            let oldest = self
                .closed_agent
                .iter()
                .min_by_key(|(_, c)| c.order)
                .map(|(k, _)| *k);
            match oldest {
                Some(k) => {
                    self.closed_agent.remove(&k);
                }
                None => break,
            }
        }
    }

    /// True when `id` is an agent terminal that has closed but whose last output is still readable.
    pub fn is_closed_agent(&self, id: SessionId) -> bool {
        self.closed_agent.contains_key(&id)
    }

    /// Create a new terminal session. Returns the session info, the reader
    /// to stream output, and a handle to the shared output buffer (so the
    /// caller can fan output into both the Tauri event stream and the buffer).
    #[allow(clippy::type_complexity)]
    pub fn create_session(
        &mut self,
        cwd: PathBuf,
        label: String,
        is_agent: bool,
        shell_program: Option<String>,
        initial_size: Option<(u16, u16)>,
        extra_env: &[(String, String)],
    ) -> Result<(
        SessionInfo,
        Box<dyn std::io::Read + Send>,
        Arc<Mutex<VecDeque<u8>>>,
        Arc<Mutex<TerminalEmulator>>,
        BoxedChild,
    )> {
        let mut session =
            PtySession::new(cwd, label, is_agent, shell_program, initial_size, extra_env)?;
        let reader = session
            .take_reader()
            .ok_or_else(|| anyhow::anyhow!("Reader already taken"))?;
        let child = session
            .take_child()
            .ok_or_else(|| anyhow::anyhow!("Child already taken"))?;
        let buffer = Arc::clone(&session.output_buffer);
        let emulator = Arc::clone(&session.emulator);

        let info = session_info(&session);
        self.closed_agent.remove(&session.id);
        self.sessions.insert(session.id, session);
        Ok((info, reader, buffer, emulator, child))
    }

    pub fn write_session(&mut self, id: SessionId, data: &[u8]) -> Result<()> {
        let session = self
            .sessions
            .get_mut(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        session.write(data)
    }

    pub fn resize_session(&self, id: SessionId, cols: u16, rows: u16) -> Result<()> {
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        session.resize(cols, rows)
    }

    pub fn destroy_session(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.remove(&id) {
            if session.is_agent {
                self.retain_closed_agent(&session);
            }
        }
        self.exited.remove(&id);
    }

    /// Remove every agent-owned session started by `task_id` and return their
    /// ids. User terminals a task merely ran a command in are left alone.
    pub fn destroy_agent_sessions_for_task(&mut self, task_id: &str) -> Vec<SessionId> {
        let ids: Vec<SessionId> = self
            .sessions
            .values()
            .filter(|s| {
                s.is_agent
                    && s.task_id
                        .lock()
                        .is_ok_and(|owner| owner.as_deref() == Some(task_id))
            })
            .map(|s| s.id)
            .collect();
        for id in &ids {
            self.destroy_session(*id);
        }
        ids
    }

    pub fn exists(&self, id: SessionId) -> bool {
        self.sessions.contains_key(&id)
    }

    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.sessions
            .values()
            .map(session_info)
            .chain(self.exited.values().map(|e| e.info.clone()))
            .collect()
    }

    /// Read the tail of a session's output buffer as a lossy UTF-8 string.
    /// A closed agent terminal answers with its retained last output.
    pub fn read_output_tail(&self, id: SessionId, max_bytes: usize) -> Result<String> {
        if let Some(session) = self.sessions.get(&id) {
            return Ok(read_tail(&session.output_buffer, max_bytes));
        }
        if let Some(retired) = self.exited.get(&id) {
            return Ok(str_tail(&retired.scrollback_ansi, max_bytes).to_string());
        }
        if let Some(closed) = self.closed_agent.get(&id) {
            return Ok(str_tail(&closed.output, max_bytes).to_string());
        }
        Err(anyhow::anyhow!("Session not found: {}", id))
    }

    /// Render the *current visible screen* of a session as plain text, with all
    /// escape sequences resolved by the headless emulator. This is what the
    /// agent should read when it wants "what's on screen now" (e.g. a TUI),
    /// versus `read_output_tail` which returns the raw byte scrollback. A
    /// closed agent terminal answers with the screen it had when it closed.
    pub fn render_screen(&self, id: SessionId) -> Result<String> {
        let Some(session) = self.sessions.get(&id) else {
            return match self.closed_agent.get(&id) {
                Some(closed) => Ok(closed.screen.clone()),
                None => Err(anyhow::anyhow!("Session not found: {}", id)),
            };
        };
        let emu = session
            .emulator
            .lock()
            .map_err(|_| anyhow::anyhow!("emulator lock poisoned"))?;
        Ok(emu.render_screen())
    }

    /// Serialize a session's full scrollback + screen as a clean ANSI string
    /// (see [`TerminalEmulator::render_scrollback_ansi`]). Used by the frontend
    /// to rehydrate an xterm instance's history WITHOUT the duplicated repaint
    /// frames that replaying the raw ConPTY byte buffer produces.
    ///
    /// [`TerminalEmulator::render_scrollback_ansi`]: crate::emulator::TerminalEmulator::render_scrollback_ansi
    pub fn render_scrollback_ansi(&self, id: SessionId) -> Result<String> {
        if let Some(retired) = self.exited.get(&id) {
            return Ok(retired.scrollback_ansi.clone());
        }
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        let emu = session
            .emulator
            .lock()
            .map_err(|_| anyhow::anyhow!("emulator lock poisoned"))?;
        Ok(emu.render_rehydrate_ansi())
    }

    /// Record the most recent agent-issued command on a session (for UI display).
    pub fn set_last_command(&self, id: SessionId, command: &str) -> Result<()> {
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        if let Ok(mut slot) = session.last_command.lock() {
            *slot = Some(command.to_string());
        }
        Ok(())
    }

    /// Mark that an agent-issued command was just sent to this session and is
    /// presumed running until the monitor observes the shell back at its prompt.
    pub fn mark_command_in_flight(&self, id: SessionId) -> Result<()> {
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        if let Ok(mut slot) = session.command_in_flight.lock() {
            *slot = Some(std::time::Instant::now());
        }
        Ok(())
    }

    /// Clear the in-flight command marker (the monitor detected completion).
    pub fn clear_command_in_flight(&self, id: SessionId) {
        if let Some(session) = self.sessions.get(&id) {
            if let Ok(mut slot) = session.command_in_flight.lock() {
                if slot.take().is_some() {
                    session
                        .command_completed
                        .store(true, std::sync::atomic::Ordering::Relaxed);
                }
            }
            if let Ok(mut slot) = session.expected_end.lock() {
                *slot = None;
            }
        }
    }

    /// True once an agent command sent to this session has been marked finished.
    pub fn command_completed(&self, id: SessionId) -> bool {
        self.sessions.get(&id).is_some_and(|s| {
            s.command_completed
                .load(std::sync::atomic::Ordering::Relaxed)
        })
    }

    /// Record the end marker the next agent command will print on completion.
    pub fn set_expected_end(&self, id: SessionId, marker: &str) {
        if let Some(session) = self.sessions.get(&id) {
            if let Ok(mut slot) = session.expected_end.lock() {
                *slot = Some(marker.to_string());
            }
        }
    }

    /// True when the in-flight command's end marker has reached the output.
    pub fn expected_end_seen(&self, id: SessionId) -> bool {
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        let Some(marker) = session.expected_end.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };
        crate::pty::read_tail(&session.output_buffer, 16 * 1024).contains(&marker)
    }

    /// True while an agent command's end marker is expected but hasn't
    /// arrived yet. Read-only: completion clears the expectation.
    pub fn expected_end_pending(&self, id: SessionId) -> bool {
        let Some(session) = self.sessions.get(&id) else {
            return false;
        };
        let Some(marker) = session.expected_end.lock().ok().and_then(|g| g.clone()) else {
            return false;
        };
        !crate::pty::read_tail(&session.output_buffer, 16 * 1024).contains(&marker)
    }

    /// When an agent command is in flight on this session, returns the instant
    /// it was sent. `None` if idle, unknown, or not an agent session.
    pub fn command_in_flight_since(&self, id: SessionId) -> Option<std::time::Instant> {
        self.sessions
            .get(&id)
            .and_then(|s| s.command_in_flight.lock().ok().and_then(|g| *g))
    }

    /// Is the session's shell busy with a foreground command? Background
    /// `cmd &` jobs don't count (see [`crate::pty::shell_command_busy`]).
    pub fn command_busy(&self, id: SessionId) -> Option<bool> {
        let s = self.sessions.get(&id)?;
        crate::pty::shell_command_busy(s.pid?, s.foreground_pgid())
    }

    /// Append a literal string to the session's output buffer. Used to record
    /// agent-issued commands so they appear in `read_terminal_output` alongside
    /// actual pty output (pty echo may lag on some platforms).
    pub fn append_buffer(&self, id: SessionId, data: &[u8]) -> Result<()> {
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        append_output(&session.output_buffer, data);
        Ok(())
    }

    pub fn is_agent(&self, id: SessionId) -> bool {
        self.sessions.get(&id).map(|s| s.is_agent).unwrap_or(false)
    }

    /// Tag an (agent-owned) session with the task_id that spawned it, so the
    /// output-reader thread can route pty-exit notifications back to that task.
    pub fn set_task_id(&self, id: SessionId, task_id: &str) -> Result<()> {
        let session = self
            .sessions
            .get(&id)
            .ok_or_else(|| anyhow::anyhow!("Session not found: {}", id))?;
        if let Ok(mut slot) = session.task_id.lock() {
            *slot = Some(task_id.to_string());
        }
        Ok(())
    }

    /// Atomically remove a session AND return the data needed for its exit
    /// notification. Because both the output-reader thread (on EOF) and the
    /// session-monitor thread (on shell exit / idle timeout) race to finalize
    /// the same session, this is the single gate that decides which one "wins":
    /// the `HashMap::remove` is the atomic operation, so exactly one caller
    /// gets `Some(..)` and proceeds to notify/emit; the loser gets `None` and
    /// does nothing. Returns `None` for an already-removed (or never-existing)
    /// session.
    #[allow(clippy::type_complexity)] // (task_id, label, last_command, tail, in_flight)
    pub fn take_for_exit(
        &mut self,
        id: SessionId,
        tail_bytes: usize,
    ) -> Option<(Option<String>, String, Option<String>, String, bool)> {
        let session = self.sessions.remove(&id)?;
        let task_id = session.task_id.lock().ok().and_then(|g| g.clone());
        let label = session.label.clone();
        let last_command = session.last_command.lock().ok().and_then(|g| g.clone());
        let tail = crate::pty::read_tail(&session.output_buffer, tail_bytes);
        let command_was_in_flight = session
            .command_in_flight
            .lock()
            .ok()
            .map(|g| g.is_some())
            .unwrap_or(false);
        // Retire (rather than forget) user-owned sessions so the UI can keep
        // the tab visible with an "exited" marker + frozen scrollback. Agent
        // sessions route their exit to the owning task instead and vanish
        // from the list, but their last output stays readable.
        if session.is_agent {
            self.retain_closed_agent(&session);
        } else {
            let mut scrollback_ansi = session
                .emulator
                .lock()
                .ok()
                .map(|emu| emu.render_scrollback_ansi())
                .unwrap_or_default();
            if scrollback_ansi.len() > MAX_EXITED_SCROLLBACK_BYTES {
                let start = scrollback_ansi.len() - MAX_EXITED_SCROLLBACK_BYTES;
                let start = (start..scrollback_ansi.len())
                    .find(|i| scrollback_ansi.is_char_boundary(*i))
                    .unwrap_or(0);
                scrollback_ansi = scrollback_ansi[start..].to_string();
            }
            let mut info = session_info(&session);
            info.exited = true;
            info.running = false;
            info.background_job = false;
            let exited_at_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            self.exited.insert(
                id,
                ExitedSession {
                    info,
                    scrollback_ansi,
                    exited_at_ms,
                },
            );
            while self.exited.len() > MAX_EXITED_SESSIONS {
                let oldest = self
                    .exited
                    .iter()
                    .min_by_key(|(_, e)| e.exited_at_ms)
                    .map(|(k, _)| *k);
                match oldest {
                    Some(k) => {
                        self.exited.remove(&k);
                    }
                    None => break,
                }
            }
        }
        Some((task_id, label, last_command, tail, command_was_in_flight))
    }
}

/// The last `max_bytes` of `s`, moved forward to a char boundary.
fn str_tail(s: &str, max_bytes: usize) -> &str {
    let start = s.len().saturating_sub(max_bytes);
    let start = (start..s.len())
        .find(|i| s.is_char_boundary(*i))
        .unwrap_or(s.len());
    &s[start..]
}

fn session_info(s: &PtySession) -> SessionInfo {
    let running = s
        .command_in_flight
        .lock()
        .map(|g| g.is_some())
        .unwrap_or(false);
    let background_job = !running
        && s.pid
            .is_some_and(|pid| shell_has_background_job(pid, s.foreground_pgid()));
    SessionInfo {
        id: s.id,
        label: s.label.clone(),
        cwd: s.cwd.to_string_lossy().to_string(),
        is_agent: s.is_agent,
        pid: s.pid,
        last_command: s.last_command.lock().ok().and_then(|g| g.clone()),
        task_id: s.task_id.lock().ok().and_then(|g| g.clone()),
        created_at_ms: s.created_at_ms,
        exited: false,
        running,
        background_job,
    }
}

/// Shell is idle at its prompt (no foreground job) yet still has children.
pub fn shell_has_background_job(pid: u32, foreground_pgid: Option<i32>) -> bool {
    crate::pty::shell_command_busy(pid, foreground_pgid) == Some(false)
        && crate::pty::process_has_children(pid) == Some(true)
}

#[cfg(test)]
mod expected_end_tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A sentinel end marker typed by a real shell is seen within ~1 s of
    /// sending — the signal that makes agent commands finish as fast as a
    /// human sees them.
    #[test]
    fn expected_end_is_seen_promptly_for_a_real_shell() {
        let shell = if cfg!(windows) {
            ["C:\\Program Files\\Git\\bin\\bash.exe"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
        } else {
            ["/bin/zsh", "/bin/bash"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
        };
        let Some(shell) = shell else { return };
        let mut m = TerminalManager::new();
        let (info, mut reader, buffer, _emu, _child) = m
            .create_session(
                std::env::temp_dir(),
                "t".into(),
                true,
                Some(shell.into()),
                None,
                &[],
            )
            .expect("spawn");
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = std::io::Read::read(&mut reader, &mut b) {
                if n == 0 {
                    break;
                }
                append_output(&buffer, &b[..n]);
            }
        });
        let id = info.id;
        m.mark_command_in_flight(id).expect("mark");
        m.set_expected_end(id, "__RSTC_E_77_");
        assert!(!m.expected_end_seen(id));
        assert!(
            m.expected_end_pending(id),
            "marker expected, not yet printed"
        );
        m.write_session(id, b" printf '\\137\\137RSTC_E_%s_%d\\n' 77 0\r")
            .expect("write");
        let start = Instant::now();
        while !m.expected_end_seen(id) && start.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(m.expected_end_seen(id), "end marker never seen");
        assert!(
            !m.expected_end_pending(id),
            "seen marker is no longer pending"
        );
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
        m.clear_command_in_flight(id);
        assert!(!m.expected_end_seen(id));
        m.destroy_session(id);
    }
}

#[cfg(all(test, unix))]
mod lifecycle_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn test_shell() -> Option<&'static str> {
        ["/bin/zsh", "/bin/bash", "/bin/sh"]
            .into_iter()
            .find(|p| std::path::Path::new(p).is_file())
    }

    /// Whether `pid` still has a process-table entry (running or zombie).
    fn pid_exists(pid: u32) -> bool {
        // SAFETY: signal 0 only checks that the pid can be signalled.
        unsafe { libc::kill(pid as i32, 0) == 0 }
    }

    fn spawn(m: &mut TerminalManager, is_agent: bool) -> Option<(SessionInfo, crate::BoxedChild)> {
        let shell = test_shell()?;
        let Ok((info, mut reader, _buffer, _emu, child)) = m.create_session(
            std::env::temp_dir(),
            "t".into(),
            is_agent,
            Some(shell.into()),
            None,
            &[],
        ) else {
            panic!("could not spawn {shell}");
        };
        // Drain the pty so the shell never blocks on a full output buffer.
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while matches!(std::io::Read::read(&mut reader, &mut b), Ok(n) if n > 0) {}
        });
        Some((info, child))
    }

    /// Tracker issue #19: closing a terminal must end its shell and collect
    /// the exit status, even while a command is still running in it.
    #[test]
    fn a_closed_terminal_leaves_no_shell_and_no_zombie() {
        let mut m = TerminalManager::new();
        let Some((info, mut child)) = spawn(&mut m, true) else {
            return;
        };
        let pid = info.pid.expect("shell pid");
        m.write_session(info.id, b" sleep 300\r").expect("write");
        let start = Instant::now();
        while crate::process_has_children(pid) != Some(true) {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "sleep never started"
            );
            std::thread::sleep(Duration::from_millis(20));
        }

        m.destroy_session(info.id);
        std::thread::sleep(Duration::from_millis(400));
        assert!(
            pid_exists(pid),
            "closing the session alone neither stops nor collects the shell"
        );

        let start = Instant::now();
        crate::reap_shell(&mut child);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "{:?}",
            start.elapsed()
        );
        assert!(!pid_exists(pid), "shell {pid} is still running or a zombie");
        assert!(matches!(child.try_wait(), Ok(Some(_))));
        // Reaping twice is harmless.
        crate::reap_shell(&mut child);
    }

    #[test]
    fn an_idle_shell_that_already_left_is_collected_without_a_signal() {
        let mut m = TerminalManager::new();
        let Some((info, mut child)) = spawn(&mut m, true) else {
            return;
        };
        let pid = info.pid.expect("shell pid");
        m.write_session(info.id, b" exit\r").expect("write");
        let start = Instant::now();
        while crate::process_has_children(pid).is_some() && start.elapsed() < Duration::from_secs(5)
        {
            std::thread::sleep(Duration::from_millis(50));
            if !matches!(child.try_wait(), Ok(None)) {
                break;
            }
        }
        m.destroy_session(info.id);
        crate::reap_shell(&mut child);
        assert!(!pid_exists(pid));
    }

    #[test]
    fn deleting_a_task_closes_only_the_agent_terminals_it_started() {
        let mut m = TerminalManager::new();
        let Some((mine, mut c1)) = spawn(&mut m, true) else {
            return;
        };
        let (other, mut c2) = spawn(&mut m, true).expect("spawn");
        let (user, mut c3) = spawn(&mut m, false).expect("spawn");
        m.set_task_id(mine.id, "task-a").expect("tag");
        m.set_task_id(other.id, "task-b").expect("tag");
        // The agent of task-a ran a command in the user's own terminal.
        m.set_task_id(user.id, "task-a").expect("tag");

        assert_eq!(m.destroy_agent_sessions_for_task("task-a"), vec![mine.id]);
        assert!(!m.exists(mine.id));
        assert!(m.exists(other.id) && m.exists(user.id));
        assert!(m.destroy_agent_sessions_for_task("task-a").is_empty());

        m.destroy_session(other.id);
        m.destroy_session(user.id);
        for child in [&mut c1, &mut c2, &mut c3] {
            crate::reap_shell(child);
        }
    }

    #[test]
    // `rlim_t` is u64 on macOS and Linux but not on every Unix.
    #[allow(clippy::unnecessary_cast)]
    fn the_descriptor_limit_is_raised_and_never_lowered() {
        let (before, after) = crate::raise_fd_limit().expect("limit readable");
        assert!(after >= before, "{before} -> {after}");
        let mut now = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `now` is a valid, writable rlimit.
        assert_eq!(unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut now) }, 0);
        assert_eq!(now.rlim_cur as u64, after);
        assert!(
            after >= 1024 || now.rlim_max < 1024,
            "soft limit {after} with hard limit {}",
            now.rlim_max
        );
        // A second call has nothing left to do.
        assert_eq!(crate::raise_fd_limit(), Some((after, after)));
    }
}

#[cfg(test)]
mod closed_agent_tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn test_shell() -> Option<&'static str> {
        if cfg!(windows) {
            ["C:\\Program Files\\Git\\bin\\bash.exe"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
        } else {
            ["/bin/zsh", "/bin/bash", "/bin/sh"]
                .into_iter()
                .find(|p| std::path::Path::new(p).is_file())
        }
    }

    /// Spawn a session, print a marker, and wait until it is in the buffer.
    fn session_with_output(m: &mut TerminalManager, is_agent: bool, marker: &str) -> Option<u64> {
        let shell = test_shell()?;
        let (info, mut reader, buffer, _emu, _child) = m
            .create_session(
                std::env::temp_dir(),
                "t".into(),
                is_agent,
                Some(shell.into()),
                None,
                &[],
            )
            .expect("spawn");
        std::thread::spawn(move || {
            let mut b = [0u8; 4096];
            while let Ok(n) = std::io::Read::read(&mut reader, &mut b) {
                if n == 0 {
                    break;
                }
                append_output(&buffer, &b[..n]);
            }
        });
        // Octal escape so the typed command line does not contain the marker.
        let line = format!(" printf '\\137{marker}\\n'\r");
        m.write_session(info.id, line.as_bytes()).expect("write");
        let want = format!("_{marker}");
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if m.read_output_tail(info.id, 16 * 1024)
                .is_ok_and(|s| s.contains(&want))
            {
                return Some(info.id);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("marker never reached the output buffer");
    }

    /// Tracker issue #14: an agent terminal reclaimed after its command
    /// finished must still answer a read with its last output.
    #[test]
    fn closed_agent_terminal_keeps_its_last_output_readable() {
        let mut m = TerminalManager::new();
        let Some(id) = session_with_output(&mut m, true, "CLOSEDOUT") else {
            return;
        };

        assert!(m.take_for_exit(id, 4 * 1024).is_some());

        assert!(!m.exists(id));
        assert!(m.is_closed_agent(id));
        assert!(
            m.list_sessions().iter().all(|s| s.id != id),
            "a closed agent terminal must not be listed"
        );
        let out = m.read_output_tail(id, 32 * 1024).expect("retained output");
        assert!(out.contains("_CLOSEDOUT"), "{out:?}");
        assert!(m.read_output_tail(id, 4).expect("tail").len() <= 4);
        assert!(m.render_screen(id).is_ok());
        assert!(
            m.write_session(id, b"x").is_err(),
            "a closed terminal accepts no input"
        );
    }

    #[test]
    fn explicitly_destroyed_agent_terminal_keeps_its_last_output() {
        let mut m = TerminalManager::new();
        let Some(id) = session_with_output(&mut m, true, "KILLEDOUT") else {
            return;
        };
        m.destroy_session(id);
        let out = m.read_output_tail(id, 32 * 1024).expect("retained output");
        assert!(out.contains("_KILLEDOUT"), "{out:?}");
    }

    #[test]
    fn destroyed_user_terminal_is_forgotten() {
        let mut m = TerminalManager::new();
        let Some(id) = session_with_output(&mut m, false, "USEROUT") else {
            return;
        };
        m.destroy_session(id);
        assert!(!m.is_closed_agent(id));
        assert!(m.read_output_tail(id, 1024).is_err());
    }

    #[test]
    fn unknown_terminal_still_reports_not_found() {
        let m = TerminalManager::new();
        let err = m.read_output_tail(999, 1024).unwrap_err().to_string();
        assert!(err.contains("Session not found"), "{err}");
        assert!(m.render_screen(999).is_err());
    }

    /// The idle auto-close is armed by a finished command, whoever finished
    /// it — not by a session that was merely created.
    #[test]
    fn finishing_an_in_flight_command_marks_the_session_completed() {
        let mut m = TerminalManager::new();
        let Some(id) = session_with_output(&mut m, true, "ARMOUT") else {
            return;
        };
        assert!(!m.command_completed(id));
        m.clear_command_in_flight(id);
        assert!(
            !m.command_completed(id),
            "clearing with nothing in flight is not a completed command"
        );

        m.mark_command_in_flight(id).expect("mark");
        assert!(!m.command_completed(id), "still running");
        m.clear_command_in_flight(id);
        assert!(m.command_completed(id));
        assert!(!m.command_completed(999));
        m.destroy_session(id);
    }

    #[test]
    fn oldest_closed_agent_terminal_is_evicted_beyond_the_cap() {
        let mut m = TerminalManager::new();
        for id in 0..=(MAX_CLOSED_AGENT_SESSIONS as u64) {
            m.remember_closed_agent(id, format!("out-{id}"), String::new());
        }
        assert_eq!(m.closed_agent.len(), MAX_CLOSED_AGENT_SESSIONS);
        assert!(m.read_output_tail(0, 1024).is_err(), "oldest is gone");
        assert_eq!(m.read_output_tail(1, 1024).unwrap(), "out-1");
        let newest = MAX_CLOSED_AGENT_SESSIONS as u64;
        assert_eq!(
            m.read_output_tail(newest, 1024).unwrap(),
            format!("out-{newest}")
        );
    }
}
