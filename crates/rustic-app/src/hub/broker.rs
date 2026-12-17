//! Host-independent implementation of `rustic_agent::HubAgents`.
//!
//! Everything that only needs [`AppState`] lives here; the four things that
//! differ per host (starting a turn, aborting one, registering a new project,
//! emitting an event) go through [`HubHost`].

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use rustic_agent::{
    hub_status_is_active, peer_info_from_history, peer_status_str, ContentBlock, HubAgents,
    HubProject, HubTask, HubTaskDetail, Message, PermissionLevel, Role, SharedPermissions,
    SpawnTaskRequest, TaskInfo, TaskStatus, HUB_CHILD_UPDATE_PREFIX,
};
use rustic_core::workspace::project::Project;

use super::is_hub_project;
use crate::state::{AgentTask, AppState};
use crate::sync_ext::MutexExt;

/// The per-host half of the hub broker.
pub trait HubHost: Send + Sync + 'static {
    /// The shared application state.
    fn state(&self) -> &AppState;
    /// Emit a frontend event.
    fn emit(&self, event: &str, payload: serde_json::Value);
    /// Start a turn on `task_id` with `text` as the user message (async, fire and forget).
    fn deliver(&self, task_id: String, text: String);
    /// Abort `task_id`'s running turn.
    fn abort(&self, task_id: &str) -> Result<(), String>;
    /// Register an existing folder as a workspace project (watcher, index, DB row).
    fn register_project(&self, path: &Path) -> Result<Project, String>;
    /// The file history of a project (created on first use).
    fn file_history(&self, root: &Path) -> Result<Arc<rustic_agent::FileHistory>, String>;
    /// Start a CLI agent in a project with `prompt` as its first turn, and let
    /// the UI adopt its terminal as a chat row. Returns (session row id, PTY id).
    fn spawn_cli(
        &self,
        project_id: &str,
        agent: crate::external_agents::AgentKind,
        prompt: &str,
        permission: crate::external_agents::AgentPermissionMode,
    ) -> Result<(String, u64), String>;
    /// The app-data dir (CLI activity logs live under it).
    fn data_dir(&self) -> PathBuf;
}

/// `HubAgents` over a [`HubHost`].
pub struct SharedHubAgents<H: HubHost> {
    host: Arc<H>,
}

impl<H: HubHost> SharedHubAgents<H> {
    /// Broker for one hub task's turn.
    pub fn new(host: Arc<H>) -> Self {
        Self { host }
    }
}

// ── child-state tracking ────────────────────────────────────────────────────

/// What the hub was last told about one child: (status, needs_input).
type Reported = HashMap<String, (String, bool)>;

/// hub task id → reported child states. Process-wide so a child finishing
/// while its hub is mid-turn is still reported when that turn ends.
fn reported() -> &'static Mutex<HashMap<String, Reported>> {
    static R: OnceLock<Mutex<HashMap<String, Reported>>> = OnceLock::new();
    R.get_or_init(|| Mutex::new(HashMap::new()))
}

// ── direct edits: per-project "Edits by All projects" chats ─────────────────

/// Title prefix of the chat that records a hub's direct edits in a project.
pub const LEDGER_TITLE_PREFIX: &str = "Edits by All projects";

/// (hub task, project) → that project's edits chat for the hub.
fn ledgers() -> &'static Mutex<HashMap<(String, String), String>> {
    static L: OnceLock<Mutex<HashMap<(String, String), String>>> = OnceLock::new();
    L.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Snapshot keys already opened for direct edits.
fn opened_keys() -> &'static Mutex<std::collections::HashSet<String>> {
    static O: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    O.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// hub task id → edits chats written this turn, with their project's history.
type Touched = Vec<(String, Arc<rustic_agent::FileHistory>)>;
fn touched() -> &'static Mutex<HashMap<String, Touched>> {
    static T: OnceLock<Mutex<HashMap<String, Touched>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Call when a hub task's turn ends: stores the final tree of every edits chat
/// it wrote into this turn, so their Changed files show exactly that state.
pub fn finish_hub_turn(hub_task_id: &str) {
    let list = touched()
        .lock_safe()
        .remove(hub_task_id)
        .unwrap_or_default();
    for (ledger, history) in list {
        if let Err(e) = history.record_final_state(&ledger) {
            tracing::warn!(task = %ledger, ?e, "hub edits chat: record_final_state failed");
        }
    }
}

// ── restart: children cut off mid-work ──────────────────────────────────────

/// hub task id → (child id, title, project name) cut off by the last restart.
fn interrupted() -> &'static Mutex<HashMap<String, Vec<(String, String, String)>>> {
    static I: OnceLock<Mutex<HashMap<String, Vec<(String, String, String)>>>> = OnceLock::new();
    I.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Startup: remember which hub children the previous session left mid-work,
/// before the stale-status reset marks them Completed, and re-register the
/// hub's CLI sessions (their terminals died with the app). Nothing is resumed;
/// the hub is told on its next turn (see [`interrupted_note`]).
pub fn note_interrupted_children(state: &AppState, data_dir: &Path) {
    let (rows, cli_rows) = {
        let db = state.db.lock_safe();
        (
            db.list_interrupted_child_tasks().unwrap_or_default(),
            db.list_hub_cli_sessions().unwrap_or_default(),
        )
    };
    let activity_dir = crate::external_agents::hooks::activity_dir(data_dir);
    let mut map = interrupted().lock_safe();
    for r in rows {
        let Some(hub) = r.origin_task_id.clone() else {
            continue;
        };
        let project = project_name(state, &r.project_id);
        map.entry(hub).or_default().push((r.id, r.title, project));
    }
    for r in cli_rows {
        let (Some(hub), Some(agent)) = (
            r.origin_task_id.clone(),
            crate::external_agents::AgentKind::from_str(&r.agent),
        ) else {
            continue;
        };
        let title = r.title.clone().unwrap_or_else(|| agent.label().to_string());
        let events = crate::external_agents::activity::read(&activity_dir, &r.id, 50);
        let mid_turn = events
            .last()
            .is_some_and(|e| e.kind != crate::external_agents::activity::ActivityKind::Stop);
        if mid_turn {
            map.entry(hub.clone()).or_default().push((
                r.id.clone(),
                format!(
                    "{} [{} — the user resumes it from its chat row]",
                    title,
                    agent.as_str()
                ),
                project_name(state, &r.project_id),
            ));
        }
        cli_children().lock_safe().insert(
            r.id.clone(),
            CliChild {
                hub,
                agent,
                project_id: r.project_id.clone(),
                title,
                session: DEAD_SESSION,
                since_ms: 0,
                activity_dir: activity_dir.clone(),
                version: None,
                trust_blocked: false,
                approval_blocked: false,
                hookless: false,
                screen_done: None,
            },
        );
    }
}

/// Lines telling a hub which of its tasks a restart cut off, until it restarts
/// them (message_task) or they run again.
pub fn interrupted_note(hub_task_id: &str) -> Option<String> {
    let map = interrupted().lock_safe();
    let list = map.get(hub_task_id).filter(|l| !l.is_empty())?;
    let lines: Vec<String> = list
        .iter()
        .map(|(id, title, project)| format!("- {} \"{}\" in {}", id, title, project))
        .collect();
    Some(format!(
        "The app restarted while these tasks you started were still working, so they stopped \
         part-way. Their conversations and edits are kept. Tell the user, and if the work \
         should continue, restart a Rustic task with `message_task` (check it first with \
         `check_task`). A CLI session (marked with its agent) can't be restarted by you: the user \
         resumes it from its chat row, after which you can message it:\n{}",
        lines.join("\n")
    ))
}

/// Drop `child` from every hub's interrupted list (it is running again).
fn clear_interrupted(child: &str) {
    for list in interrupted().lock_safe().values_mut() {
        list.retain(|(id, _, _)| id != child);
    }
}

/// Record that `child` is working on the hub's behalf.
fn mark_running(hub_task_id: &str, child: &str) {
    clear_interrupted(child);
    reported()
        .lock_safe()
        .entry(hub_task_id.to_string())
        .or_default()
        .insert(child.to_string(), ("running".to_string(), false));
}

/// hub task id → wake signal for its parked watcher. `notify_one` keeps a
/// permit when nobody is waiting, so a wake between the watcher's check and
/// its `await` is never lost.
fn wakers() -> &'static Mutex<HashMap<String, Arc<tokio::sync::Notify>>> {
    static W: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Notify>>>> = OnceLock::new();
    W.get_or_init(|| Mutex::new(HashMap::new()))
}

/// The wake signal a parked hub watcher awaits.
pub fn hub_waker(hub_task_id: &str) -> Arc<tokio::sync::Notify> {
    wakers()
        .lock_safe()
        .entry(hub_task_id.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
        .clone()
}

// ── CLI children (Claude Code / Codex / Antigravity sessions) ───────────────

/// A CLI session a hub task started.
#[derive(Clone)]
struct CliChild {
    hub: String,
    agent: crate::external_agents::AgentKind,
    project_id: String,
    title: String,
    /// PTY session the CLI runs in.
    session: u64,
    /// Activity events before this time belong to earlier turns.
    since_ms: u64,
    activity_dir: PathBuf,
    version: Option<String>,
    /// The CLI stopped at its folder-trust prompt before the brief ran.
    trust_blocked: bool,
    /// An approval prompt is on screen that the CLI's hooks don't report
    /// (Antigravity has no pre-tool hook).
    approval_blocked: bool,
    /// Antigravity started in an untrusted folder: it never loads project
    /// hooks for this session, so turn ends are read off the screen.
    hookless: bool,
    /// Hookless session whose screen has settled after its turn.
    screen_done: Option<String>,
}

/// PTY id for a CLI child whose terminal is gone (after a restart).
const DEAD_SESSION: u64 = u64::MAX;

/// external_agent_sessions row id → CLI child.
fn cli_children() -> &'static Mutex<HashMap<String, CliChild>> {
    static C: OnceLock<Mutex<HashMap<String, CliChild>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Call after any CLI spawn or resume: if the session is a hub child, point it
/// at its new terminal and start a new turn window (the user resuming a
/// stopped child from its chat row makes it messageable again).
pub fn note_cli_spawn(row_id: &str, session: u64) {
    if let Some(c) = cli_children().lock_safe().get_mut(row_id) {
        c.session = session;
        c.since_ms = crate::external_agents::activity::now_ms();
        c.trust_blocked = false;
        c.approval_blocked = false;
        c.hookless = false;
        c.screen_done = None;
        c.version =
            crate::external_agents::launcher::resolve(c.agent.program()).and_then(|r| r.version);
    }
}

/// Whether a CLI screen is showing a folder-trust prompt.
fn shows_trust_prompt(screen: &str) -> bool {
    let s = screen.to_lowercase();
    s.contains("trust this folder")
        || s.contains("do you trust")
        || s.contains("trust the contents")
}

/// Whether a CLI screen is showing a command/tool approval prompt.
fn shows_approval_prompt(screen: &str) -> bool {
    let s = screen.to_lowercase();
    s.contains("requesting permission")
        || s.contains("run this command?")
        || s.contains("do you want to proceed")
        || s.contains("allow this action")
}

/// Watch a freshly spawned CLI child's screen for prompts its hooks can't
/// report: a folder-trust prompt that blocks the brief (all CLIs, once), and
/// for Antigravity, approval prompts for the rest of the session.
fn watch_for_trust_prompt<H: HubHost>(host: Arc<H>, row_id: String, session: u64) {
    std::thread::spawn(move || {
        let state = host.state();
        let screen_of = |session: u64| {
            state
                .terminal_manager
                .lock_safe()
                .render_screen(session)
                .unwrap_or_default()
        };
        for wait in [4u64, 8, 15] {
            std::thread::sleep(std::time::Duration::from_secs(wait));
            let Some(c) = cli_children().lock_safe().get(&row_id).cloned() else {
                return;
            };
            if c.session != session || !state.terminal_manager.lock_safe().exists(session) {
                return;
            }
            let events = crate::external_agents::activity::read(&c.activity_dir, &row_id, 50);
            if events.iter().any(|e| e.ts >= c.since_ms) {
                break;
            }
            if shows_trust_prompt(&screen_of(session)) {
                if let Some(entry) = cli_children().lock_safe().get_mut(&row_id) {
                    entry.trust_blocked = true;
                    entry.hookless = entry.agent == crate::external_agents::AgentKind::Antigravity;
                }
                crate::external_agents::service::notify_activity(&row_id);
                break;
            }
        }
        let is_agy = cli_children()
            .lock_safe()
            .get(&row_id)
            .is_some_and(|c| c.agent == crate::external_agents::AgentKind::Antigravity);
        if !is_agy {
            return;
        }
        let mut last_screen = String::new();
        let mut same_for = 0u32;
        loop {
            std::thread::sleep(std::time::Duration::from_secs(5));
            let Some(c) = cli_children().lock_safe().get(&row_id).cloned() else {
                return;
            };
            if c.session != session || !state.terminal_manager.lock_safe().exists(session) {
                return;
            }
            let screen = screen_of(session);
            let showing = shows_approval_prompt(&screen);
            if showing != c.approval_blocked {
                if let Some(entry) = cli_children().lock_safe().get_mut(&row_id) {
                    entry.approval_blocked = showing;
                }
                if showing {
                    crate::external_agents::service::notify_activity(&row_id);
                }
            }
            if !c.hookless {
                continue;
            }
            if screen == last_screen {
                same_for += 1;
            } else {
                same_for = 0;
                last_screen = screen.clone();
                if c.screen_done.is_some() {
                    if let Some(entry) = cli_children().lock_safe().get_mut(&row_id) {
                        entry.screen_done = None;
                    }
                }
            }
            let trusted = !shows_trust_prompt(&screen);
            if trusted && c.trust_blocked {
                if let Some(entry) = cli_children().lock_safe().get_mut(&row_id) {
                    entry.trust_blocked = false;
                }
            }
            // User decision: a settled screen alone is not enough (a silent
            // think looks settled); agy's idle footer must be showing too.
            if same_for >= 3
                && !showing
                && trusted
                && c.screen_done.is_none()
                && agy_shows_idle_prompt(&screen)
            {
                if let Some(entry) = cli_children().lock_safe().get_mut(&row_id) {
                    entry.screen_done = Some(screen_reply(&screen));
                }
                crate::external_agents::service::notify_activity(&row_id);
            }
        }
    });
}

/// Whether an Antigravity screen shows its idle input footer. Probed on agy
/// 1.5.26: the footer reads "? for shortcuts" when idle and "esc to cancel"
/// (with a "Working..." spinner) while a turn runs.
fn agy_shows_idle_prompt(screen: &str) -> bool {
    let footer: Vec<String> = screen
        .lines()
        .rev()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .map(str::to_lowercase)
        .collect();
    footer.iter().any(|l| l.contains("? for shortcuts"))
        && !footer.iter().any(|l| l.contains("esc to cancel"))
}

/// Last few content lines of a settled CLI screen, as its "final message".
fn screen_reply(screen: &str) -> String {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim)
        .filter(|l| {
            !l.is_empty() && !l.starts_with('─') && !l.starts_with('?') && !l.starts_with('>')
        })
        .collect();
    let tail = &lines[lines.len().saturating_sub(6)..];
    format!(
        "(read from its screen; this session has no turn-end hook)\n{}",
        tail.join("\n")
    )
}

/// Status, needs-input and final message of a CLI child, from its hook
/// activity since its current turn started. A killed PTY counts as cancelled.
fn cli_state(state: &AppState, c: &CliChild, row_id: &str) -> (String, bool, Option<String>) {
    if c.session == DEAD_SESSION || !state.terminal_manager.lock_safe().exists(c.session) {
        return ("cancelled".into(), false, None);
    }
    let events = crate::external_agents::activity::read(&c.activity_dir, row_id, 400);
    if c.approval_blocked {
        return (
            "running".into(),
            true,
            Some(format!(
                "{} is asking for approval to run a command or tool. The user must answer it in \
                 that session's terminal (open its chat row in the project).",
                c.agent.label()
            )),
        );
    }
    if c.trust_blocked && (c.hookless || !events.iter().any(|e| e.ts >= c.since_ms)) {
        return (
            "running".into(),
            true,
            Some(format!(
                "{} stopped at its folder-trust prompt before reading the brief. The user must \
                 answer it in that session's terminal (open its chat row in the project).",
                c.agent.label()
            )),
        );
    }
    if c.hookless {
        return match &c.screen_done {
            Some(reply) => ("completed".into(), false, Some(reply.clone())),
            None => ("running".into(), false, None),
        };
    }
    classify_cli_turn(&events, c.since_ms)
}

/// Status, needs-input and final message of the CLI turn that started at
/// `since_ms`, from the session's activity rows.
fn classify_cli_turn(
    events: &[crate::external_agents::activity::ActivityEvent],
    since_ms: u64,
) -> (String, bool, Option<String>) {
    use crate::external_agents::activity::ActivityKind;
    match events.iter().filter(|e| e.ts >= since_ms).last() {
        Some(e) if e.kind == ActivityKind::Stop => (
            if e.error { "failed" } else { "completed" }.into(),
            false,
            e.text.clone(),
        ),
        Some(e) if e.kind == ActivityKind::Approval => ("running".into(), true, None),
        Some(e)
            if e.kind == ActivityKind::Tool
                && e.phase.as_deref() == Some("start")
                && e.tool.as_deref() == Some("AskUserQuestion") =>
        {
            ("running".into(), true, None)
        }
        _ => ("running".into(), false, None),
    }
}

/// What the hub sees of one child, Rustic task or CLI session.
struct ChildSnapshot {
    title: String,
    project_id: String,
    status: String,
    needs_input: bool,
    final_text: Option<String>,
}

/// Current state of `child`, or `None` when it no longer exists.
fn child_snapshot(state: &AppState, child: &str) -> Option<ChildSnapshot> {
    let task = {
        let agent = state.agent.lock_safe();
        agent.tasks.get(child).map(|t| {
            (
                t.info.title.clone(),
                t.info.project_id.clone(),
                peer_status_str(&t.info.status).to_string(),
                last_assistant_text(&t.messages),
            )
        })
    };
    if let Some((title, project_id, status, final_text)) = task {
        return Some(ChildSnapshot {
            title,
            project_id,
            status,
            needs_input: task_needs_input(state, child),
            final_text,
        });
    }
    let cli = cli_children().lock_safe().get(child).cloned()?;
    let (status, needs_input, final_text) = cli_state(state, &cli, child);
    Some(ChildSnapshot {
        title: cli.title,
        project_id: cli.project_id,
        status,
        needs_input,
        final_text,
    })
}

/// Hub tasks that should hear about `child`: the one that spawned it, plus any
/// hub that has messaged it (and so tracks it).
fn hubs_watching(state: &AppState, child: &str) -> Vec<String> {
    let mut hubs: Vec<String> = state
        .agent
        .lock_safe()
        .tasks
        .get(child)
        .and_then(|t| t.info.origin_task_id.clone())
        .or_else(|| cli_children().lock_safe().get(child).map(|c| c.hub.clone()))
        .into_iter()
        .collect();
    for (hub, tracked) in reported().lock_safe().iter() {
        if tracked.contains_key(child) && !hubs.contains(hub) {
            hubs.push(hub.clone());
        }
    }
    hubs
}

/// Call when a task's turn ends or it starts waiting for the user. Wakes the
/// hub(s) supervising it, the same way a finished sub-agent wakes its parent:
/// a parked hub's watcher is signalled; an idle hub (Completed/Failed) is
/// returned with the update text for the host to deliver as its next message.
/// A hub mid-turn hears about it when that turn ends (it parks on the
/// unreported change); a hub the user stopped (Cancelled) is not woken.
pub fn child_changed(state: &AppState, child: &str) -> Vec<(String, String)> {
    clear_interrupted(child);
    wake_hubs(state, child, hubs_watching(state, child))
}

/// child task id → sub-agent failures/escalations its hub(s) have not been told.
fn subagent_alerts() -> &'static Mutex<HashMap<String, Vec<String>>> {
    static A: OnceLock<Mutex<HashMap<String, Vec<String>>>> = OnceLock::new();
    A.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Call when a sub-agent of `child` fails or escalates. A supervised child's
/// hub is woken like for [`child_changed`] (user decision: failures and
/// questions wake the hub; successes ride along with the child's own report).
pub fn subagent_alert(
    state: &AppState,
    child: &str,
    event: &rustic_agent::task::subagent::SubagentCompletionEvent,
) -> Vec<(String, String)> {
    use rustic_agent::task::subagent::SubagentCompletionEvent as Ev;
    let hubs = hubs_watching(state, child);
    if hubs.is_empty() {
        return Vec::new();
    }
    let line = match event {
        Ev::Failed { agent_id, error } => {
            format!(
                "its sub-agent '{}' FAILED: {}",
                agent_id,
                truncate(error, 600)
            )
        }
        Ev::Escalation { agent_id, question } => format!(
            "its sub-agent '{}' asked its parent a question (the task answers it; step in with \
             `message_task` if it needs you): {}",
            agent_id,
            truncate(question, 600)
        ),
        Ev::Completed(_) => return Vec::new(),
    };
    subagent_alerts()
        .lock_safe()
        .entry(child.to_string())
        .or_default()
        .push(line);
    wake_hubs(state, child, hubs)
}

/// One-line roll-up of `child`'s sub-agents, or None when it never had any.
fn subagent_summary(state: &AppState, child: &str) -> Option<String> {
    use rustic_agent::task::subagent::SubagentStatus;
    let mut all = state.subagent_registry.all_for_task(child);
    if all.is_empty() {
        return None;
    }
    all.sort_by(|a, b| a.agent_id.cmp(&b.agent_id));
    let parts: Vec<String> = all
        .iter()
        .map(|e| {
            let s = match e.status {
                SubagentStatus::Running => "running",
                SubagentStatus::Completed => "completed",
                SubagentStatus::Failed => "failed",
            };
            format!("{} ({})", e.agent_id, s)
        })
        .collect();
    Some(format!("Its sub-agents: {}.", parts.join(", ")))
}

fn wake_hubs(state: &AppState, child: &str, hubs: Vec<String>) -> Vec<(String, String)> {
    let mut resumes = Vec::new();
    for hub in hubs {
        reported()
            .lock_safe()
            .entry(hub.clone())
            .or_default()
            .entry(child.to_string())
            .or_insert_with(|| ("running".to_string(), false));
        let hub_status = state
            .agent
            .lock_safe()
            .tasks
            .get(&hub)
            .map(|t| t.info.status.clone());
        match hub_status {
            Some(TaskStatus::WaitingOnSubagents) => hub_waker(&hub).notify_one(),
            Some(TaskStatus::Completed) | Some(TaskStatus::Failed) => {
                if let Some(text) = take_child_update(state, &hub) {
                    resumes.push((hub, text));
                }
            }
            _ => {}
        }
    }
    resumes
}

/// How a parked hub's wait on its children ended.
pub enum ParkOutcome {
    /// A child changed: resume the hub with this message.
    Resume(String),
    /// Nothing left to watch; the hub was marked Completed (memory + DB).
    Finished,
    /// The hub is no longer parked (the user resumed or stopped it).
    Abandoned,
}

/// Wait, without polling, until one of a parked hub's children finishes,
/// fails, or needs the user. Woken by [`child_changed`].
pub async fn wait_on_children(state: &AppState, hub_task_id: &str) -> ParkOutcome {
    let waker = hub_waker(hub_task_id);
    loop {
        let parked = state
            .agent
            .lock_safe()
            .tasks
            .get(hub_task_id)
            .map(|t| t.info.status == TaskStatus::WaitingOnSubagents)
            .unwrap_or(false);
        if !parked {
            return ParkOutcome::Abandoned;
        }
        if let Some(update) = take_child_update(state, hub_task_id) {
            return ParkOutcome::Resume(update);
        }
        if !needs_watch(state, hub_task_id) {
            {
                let mut agent = state.agent.lock_safe();
                if let Some(t) = agent.tasks.get_mut(hub_task_id) {
                    t.info.status = TaskStatus::Completed;
                }
            }
            if let Ok(db) = state.db.lock() {
                let _ = db.update_task_status(hub_task_id, "Completed");
            }
            return ParkOutcome::Finished;
        }
        waker.notified().await;
    }
}

/// Whether `task_id` is blocked on an ask_user question or a permission prompt.
fn task_needs_input(state: &AppState, task_id: &str) -> bool {
    let (perm, ask) = {
        let agent = state.agent.lock_safe();
        (
            agent.permission_broker.clone(),
            agent.ask_user_broker.clone(),
        )
    };
    perm.has_pending_for_task(task_id) || ask.has_pending_for_task(task_id)
}

/// Whether the hub task must stay parked: a child is still working or has a
/// change the hub has not been told about yet.
pub fn needs_watch(state: &AppState, hub_task_id: &str) -> bool {
    let tracked: Vec<(String, (String, bool))> = match reported().lock_safe().get(hub_task_id) {
        Some(r) => r.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        None => return false,
    };
    let alerted: Vec<String> = subagent_alerts()
        .lock_safe()
        .iter()
        .filter(|(_, a)| !a.is_empty())
        .map(|(k, _)| k.clone())
        .collect();
    tracked.iter().any(|(id, last)| {
        alerted.contains(id)
            || match child_snapshot(state, id) {
                Some(s) => hub_status_is_active(&s.status) || (s.status, s.needs_input) != *last,
                None => false,
            }
    })
}

/// Diff the hub's children against what it was last told and, when something
/// changed (finished, failed, stopped, or started waiting for the user),
/// return the update message to resume the hub with. Records the new state.
pub fn take_child_update(state: &AppState, hub_task_id: &str) -> Option<String> {
    let tracked: Reported = reported().lock_safe().get(hub_task_id).cloned()?;
    let mut changes: Vec<String> = Vec::new();
    let mut still_running: Vec<String> = Vec::new();
    let mut next = tracked.clone();
    for (child, last) in &tracked {
        let Some(ChildSnapshot {
            title,
            project_id,
            status,
            needs_input: needs,
            final_text,
        }) = child_snapshot(state, child)
        else {
            next.remove(child);
            subagent_alerts().lock_safe().remove(child);
            continue;
        };
        let alerts = subagent_alerts()
            .lock_safe()
            .remove(child)
            .unwrap_or_default();
        let project = project_name(state, &project_id);
        let now = (status.clone(), needs);
        if now == *last {
            if hub_status_is_active(&status) {
                still_running.push(format!("{} \"{}\"", child, title));
            }
            for a in &alerts {
                changes.push(format!(
                    "- Task {} \"{}\" in {}: {}",
                    child, title, project, a
                ));
            }
            continue;
        }
        for a in &alerts {
            changes.push(format!(
                "- Task {} \"{}\" in {}: {}",
                child, title, project, a
            ));
        }
        let line = if needs && hub_status_is_active(&status) {
            still_running.push(format!("{} \"{}\"", child, title));
            match &final_text {
                Some(reason) => format!(
                    "- Task {} \"{}\" in {} is WAITING FOR THE USER: {}",
                    child, title, project, reason
                ),
                None => format!(
                    "- Task {} \"{}\" in {} is WAITING FOR THE USER (a question or an approval). \
                     Tell the user which task needs them; `check_task` shows what it was doing.",
                    child, title, project
                ),
            }
        } else if hub_status_is_active(&status) {
            still_running.push(format!("{} \"{}\"", child, title));
            next.insert(child.clone(), now);
            continue;
        } else {
            let summary = final_text
                .map(|t| truncate(&t, 1500))
                .unwrap_or_else(|| "(no final message)".to_string());
            let subs = subagent_summary(state, child)
                .map(|s| format!("\n{s}"))
                .unwrap_or_default();
            format!(
                "- Task {} \"{}\" in {} is {}. Its final message:\n{}{}",
                child, title, project, status, summary, subs
            )
        };
        changes.push(line);
        if hub_status_is_active(&status) {
            next.insert(child.clone(), now);
        } else {
            next.remove(child);
        }
    }
    reported().lock_safe().insert(hub_task_id.to_string(), next);
    if changes.is_empty() {
        return None;
    }
    let mut text = format!("{}\n\n{}", HUB_CHILD_UPDATE_PREFIX, changes.join("\n\n"));
    if still_running.is_empty() {
        text.push_str("\n\nNone of your child tasks are running now.");
    } else {
        text.push_str(&format!("\n\nStill running: {}.", still_running.join(", ")));
    }
    Some(text)
}

/// Text of the newest assistant message that has any.
fn last_assistant_text(messages: &[Message]) -> Option<String> {
    messages
        .iter()
        .rev()
        .filter(|m| matches!(m.role, Role::Assistant))
        .find_map(|m| {
            let text: Vec<&str> = m
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } if !text.trim().is_empty() => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (!text.is_empty()).then(|| text.join("\n"))
        })
}

/// At most `cap` chars, with an ellipsis when cut.
fn truncate(s: &str, cap: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= cap {
        return s.to_string();
    }
    format!("{}…", s.chars().take(cap).collect::<String>())
}

/// Workspace name of a project, else its id.
pub(crate) fn workspace_project_name(state: &AppState, project_id: &str) -> String {
    project_name(state, project_id)
}

fn project_name(state: &AppState, project_id: &str) -> String {
    state
        .workspace
        .lock_safe()
        .projects
        .iter()
        .find(|p| p.id == project_id)
        .map(|p| p.name.clone())
        .unwrap_or_else(|| project_id.to_string())
}

/// `- name — path` lines for the hub system prompt.
pub fn roster_lines(state: &AppState) -> String {
    state
        .workspace
        .lock_safe()
        .projects
        .iter()
        .filter(|p| !is_hub_project(&p.id))
        .map(|p| format!("- {} — {}", p.name, p.root_path.display()))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Roots of every non-hub project (the hub task's read-only reach).
pub fn other_project_roots(state: &AppState) -> Vec<PathBuf> {
    state
        .workspace
        .lock_safe()
        .projects
        .iter()
        .filter(|p| !is_hub_project(&p.id))
        .map(|p| p.root_path.clone())
        .collect()
}

/// First meaningful line(s) of a project's memory index.
fn memory_excerpt(root: &Path) -> Option<String> {
    let text = std::fs::read_to_string(root.join(".rustic/memory/MEMORY.md")).ok()?;
    let body: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .take(3)
        .collect();
    (!body.is_empty()).then(|| truncate(&body.join(" "), 240))
}

/// DB row for a task that exists only in memory so far.
fn task_row_from_info(info: &TaskInfo) -> rustic_db::models::TaskRow {
    rustic_db::models::TaskRow {
        id: info.id.clone(),
        project_id: info.project_id.clone(),
        title: info.title.clone(),
        status: format!("{:?}", info.status),
        provider_type: info.provider_type.clone(),
        model: info.model.clone(),
        created_at: info.created_at.clone(),
        updated_at: info.updated_at.clone(),
        total_input_tokens: 0,
        total_output_tokens: 0,
        total_cache_read_tokens: 0,
        estimated_cost_usd: 0.0,
        turn_count: 0,
        harness_session_id: None,
        cost_json: None,
        thinking_tier: None,
        pinned: false,
        goal: None,
        goal_turns: 0,
        goal_status: None,
        goal_reason: None,
        origin_task_id: info.origin_task_id.clone(),
    }
}

fn parse_level(s: &str) -> Option<PermissionLevel> {
    match s {
        "Chat" => Some(PermissionLevel::Chat),
        "ManualEdit" => Some(PermissionLevel::ManualEdit),
        "AutoEdit" => Some(PermissionLevel::AutoEdit),
        "FullAuto" => Some(PermissionLevel::FullAuto),
        _ => None,
    }
}

impl<H: HubHost> SharedHubAgents<H> {
    /// Resolve a project by id or exact (case-insensitive) name only, for
    /// actions where a substring guess would be dangerous.
    fn resolve_project_exact(&self, key: &str) -> Result<Project, String> {
        let k = key.trim().to_lowercase();
        let ws = self.host.state().workspace.lock_safe();
        let matches: Vec<&Project> = ws
            .projects
            .iter()
            .filter(|p| !is_hub_project(&p.id))
            .filter(|p| p.id == key.trim() || p.name.to_lowercase() == k)
            .collect();
        match matches.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!(
                "no project has the id or exact name \"{}\". Call `list_projects`.",
                key
            )),
            _ => Err(format!(
                "several projects are named \"{}\"; pass the project id.",
                key
            )),
        }
    }

    /// Error listing the tasks still running in `project`, if any.
    fn refuse_if_busy(&self, project: &Project) -> Result<(), String> {
        let mut busy: Vec<String> = self
            .host
            .state()
            .agent
            .lock_safe()
            .tasks
            .values()
            .filter(|t| {
                t.info.project_id == project.id
                    && hub_status_is_active(peer_status_str(&t.info.status))
            })
            .map(|t| format!("{} \"{}\"", t.info.id, t.info.title))
            .collect();
        let clis: Vec<(String, CliChild)> = cli_children()
            .lock_safe()
            .iter()
            .filter(|(_, c)| c.project_id == project.id)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        for (id, c) in &clis {
            let t = self.cli_hub_task(id, c);
            if hub_status_is_active(&t.status) {
                busy.push(format!("{} \"{}\" [{}]", t.task_id, t.title, t.agent));
            }
        }
        if busy.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "tasks are still running in \"{}\": {}. Wait for them to finish or stop them first.",
                project.name,
                busy.join(", ")
            ))
        }
    }

    /// Put `project_id` back at `index` in the in-memory workspace order.
    fn move_project_to(&self, project_id: &str, index: usize) {
        let mut ws = self.host.state().workspace.lock_safe();
        if let Some(pos) = ws.projects.iter().position(|p| p.id == project_id) {
            let p = ws.projects.remove(pos);
            let at = index.min(ws.projects.len());
            ws.projects.insert(at, p);
        }
    }

    /// Resolve a project by id, exact name, or unique name substring (never the hub).
    fn resolve_project(&self, key: &str) -> Result<Project, String> {
        let projects: Vec<Project> = self
            .host
            .state()
            .workspace
            .lock_safe()
            .projects
            .iter()
            .filter(|p| !is_hub_project(&p.id))
            .cloned()
            .collect();
        let k = key.trim().to_lowercase();
        if let Some(p) = projects
            .iter()
            .find(|p| p.id == key || p.name.to_lowercase() == k)
        {
            return Ok(p.clone());
        }
        let partial: Vec<&Project> = projects
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&k))
            .collect();
        match partial.as_slice() {
            [one] => Ok((*one).clone()),
            [] => Err(format!(
                "no project matches \"{}\". Call `list_projects`.",
                key
            )),
            many => Err(format!(
                "\"{}\" matches several projects ({}); use the exact name or id.",
                key,
                many.iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        }
    }

    /// Make a Rustic chat found by `search_chats` addressable: load its
    /// project's chats into the task table if they aren't yet. Explains why
    /// when it can't be (removed project, a CLI chat the user started).
    fn ensure_chat_loaded(&self, task_id: &str) -> Result<(), String> {
        let state = self.host.state();
        if state.agent.lock_safe().tasks.contains_key(task_id) {
            return Ok(());
        }
        let meta = state.read_db(|db| {
            db.list_chat_meta()
                .unwrap_or_default()
                .into_iter()
                .find(|m| m.task_id == task_id)
        });
        let Some(m) = meta else {
            let cli = state
                .read_db(|db| db.get_external_agent_session(task_id))
                .ok()
                .flatten();
            return Err(match cli {
                Some(row) => format!(
                    "{} is a {} chat the user started; you can `read_chat` it, but only the user \
                     continues it, from its chat row in {}.",
                    task_id,
                    row.agent,
                    project_name(state, &row.project_id)
                ),
                None => format!(
                    "no task \"{}\" (find it with `list_tasks` or `search_chats`).",
                    task_id
                ),
            });
        };
        if m.project_archived {
            return Err(format!(
                "chat {} is in \"{}\", which was removed from the workspace. `add_project` its \
                 folder to bring it back, then try again.",
                task_id, m.project_name
            ));
        }
        crate::host_ops::tasks::list_tasks(state, Some(&m.project_id))?;
        if state.agent.lock_safe().tasks.contains_key(task_id) {
            Ok(())
        } else {
            Err(format!(
                "chat {} could not be loaded from project \"{}\".",
                task_id, m.project_name
            ))
        }
    }

    fn to_hub_task(&self, info: &TaskInfo) -> HubTask {
        let state = self.host.state();
        HubTask {
            task_id: info.id.clone(),
            project_id: info.project_id.clone(),
            project_name: project_name(state, &info.project_id),
            title: info.title.clone(),
            status: peer_status_str(&info.status).to_string(),
            model: info.model.clone(),
            origin_task_id: info.origin_task_id.clone(),
            updated_at: info.updated_at.clone(),
            needs_input: task_needs_input(state, &info.id),
            agent: "rustic".to_string(),
        }
    }

    /// HubTask view of a CLI child.
    fn cli_hub_task(&self, row_id: &str, c: &CliChild) -> HubTask {
        let state = self.host.state();
        let (status, needs_input, _) = cli_state(state, c, row_id);
        HubTask {
            task_id: row_id.to_string(),
            project_id: c.project_id.clone(),
            project_name: project_name(state, &c.project_id),
            title: c.title.clone(),
            status,
            model: c.agent.label().to_string(),
            origin_task_id: Some(c.hub.clone()),
            updated_at: String::new(),
            needs_input,
            agent: c.agent.as_str().to_string(),
        }
    }

    /// Start a CLI child for `req` and register it for watching.
    fn spawn_cli_child(
        &self,
        hub_task_id: &str,
        project: &Project,
        agent: crate::external_agents::AgentKind,
        req: &SpawnTaskRequest,
    ) -> Result<HubTask, String> {
        use crate::external_agents::{hooks, launcher, AgentPermissionMode};
        let version = launcher::resolve(agent.program()).and_then(|r| r.version);
        if version.is_none() && launcher::resolve(agent.program()).is_none() {
            return Err(format!(
                "{} is not installed on this machine.",
                agent.label()
            ));
        }
        if !hooks::supports_activity_hooks(agent, version.as_deref()) {
            return Err(format!(
                "Rustic can't follow {} {} here (its turn-end hooks need a newer version, and are \
                 off on Windows), so it would never wake you. Use agent \"rustic\" instead.",
                agent.label(),
                version.as_deref().unwrap_or("(unknown version)")
            ));
        }
        let permission = {
            let agent_state = self.host.state().agent.lock_safe();
            match agent_state.tasks.get(hub_task_id) {
                Some(t)
                    if t.permissions == PermissionLevel::FullAuto && t.sensitive_files_allowed =>
                {
                    AgentPermissionMode::Bypass
                }
                Some(t) if t.permissions == PermissionLevel::FullAuto => AgentPermissionMode::Auto,
                _ => AgentPermissionMode::Edit,
            }
        };
        let prompt = rustic_agent::format_manager_message(
            hub_task_id,
            &self.hub_title(hub_task_id),
            &req.prompt,
        );
        let since_ms = crate::external_agents::activity::now_ms();
        let (row_id, session) = self
            .host
            .spawn_cli(&project.id, agent, &prompt, permission)?;
        let title = req
            .title
            .clone()
            .unwrap_or_else(|| truncate(req.prompt.lines().next().unwrap_or("Task"), 60));
        {
            let db = self.host.state().db.lock_safe();
            let _ = db.set_external_agent_session_origin(&row_id, hub_task_id);
            let _ = db.set_external_agent_session_title_by_id(&row_id, &title);
        }
        let child = CliChild {
            hub: hub_task_id.to_string(),
            agent,
            project_id: project.id.clone(),
            title,
            session,
            since_ms,
            activity_dir: hooks::activity_dir(&self.host.data_dir()),
            version,
            trust_blocked: false,
            approval_blocked: false,
            hookless: false,
            screen_done: None,
        };
        cli_children()
            .lock_safe()
            .insert(row_id.clone(), child.clone());
        mark_running(hub_task_id, &row_id);
        watch_for_trust_prompt(self.host.clone(), row_id.clone(), session);
        let mut task = self.cli_hub_task(&row_id, &child);
        task.status = "running".into();
        Ok(task)
    }

    /// Paste `body` into a CLI child the hub started and submit it with that
    /// CLI's verified key. Refused while the CLI is mid-turn or at a prompt.
    fn message_cli(
        &self,
        hub_task_id: &str,
        row_id: &str,
        c: &CliChild,
        body: &str,
    ) -> Result<(), String> {
        use crate::external_agents::nudge;
        if c.hub != hub_task_id {
            return Err(format!(
                "{} session {} was started by another all-projects chat; only that chat can message it.",
                c.agent.label(),
                row_id
            ));
        }
        nudge::nudge_supported(c.agent, c.version.as_deref())?;
        let state = self.host.state();
        let (status, needs_input, _) = cli_state(state, c, row_id);
        if status == "cancelled" {
            return Err(format!(
                "{} session {} is not running (stopped, or its terminal closed with an app \
                 restart). Ask the user to resume it from its chat row in {}; then you can \
                 message it.",
                c.agent.label(),
                row_id,
                project_name(state, &c.project_id)
            ));
        }
        if needs_input {
            return Err(format!(
                "{} session {} is waiting for the user at an approval or question in its terminal; \
                 typing into it now would answer that prompt. Tell the user instead.",
                c.agent.label(),
                row_id
            ));
        }
        if hub_status_is_active(&status) {
            return Err(format!(
                "{} session {} is in the middle of a turn. Wait until it finishes (you are woken), \
                 then message it.",
                c.agent.label(),
                row_id
            ));
        }
        let text =
            rustic_agent::format_manager_message(hub_task_id, &self.hub_title(hub_task_id), body);
        let (paste, submit) = nudge::nudge_writes(c.agent, &text);
        {
            let mut tm = state.terminal_manager.lock_safe();
            tm.write_session(c.session, &paste)
                .map_err(|e| e.to_string())?;
        }
        std::thread::sleep(std::time::Duration::from_millis(400));
        state
            .terminal_manager
            .lock_safe()
            .write_session(c.session, &submit)
            .map_err(|e| e.to_string())?;
        if let Some(entry) = cli_children().lock_safe().get_mut(row_id) {
            entry.since_ms = crate::external_agents::activity::now_ms();
            entry.screen_done = None;
        }
        mark_running(hub_task_id, row_id);
        Ok(())
    }

    /// `check_task` for a CLI child: activity rows stand in for the transcript.
    fn check_cli(&self, row_id: &str, c: &CliChild) -> HubTaskDetail {
        use crate::external_agents::activity::{read, ActivityKind};
        let events = read(&c.activity_dir, row_id, 400);
        let task = self.cli_hub_task(row_id, c);
        let mut written: Vec<String> = Vec::new();
        let mut calls = Vec::new();
        let mut messages = Vec::new();
        for e in &events {
            match e.kind {
                ActivityKind::Tool if e.phase.as_deref() != Some("end") => {
                    calls.push(rustic_agent::PeerToolCall {
                        name: e.tool.clone().unwrap_or_else(|| "tool".into()),
                        summary: e.text.clone().unwrap_or_default(),
                    });
                }
                ActivityKind::Stop => {
                    if let Some(t) = &e.text {
                        messages.push(truncate(t, 2000));
                    }
                }
                _ => {}
            }
            for p in &e.paths {
                if !written.contains(p) {
                    written.push(p.clone());
                }
            }
        }
        let keep = calls.len().saturating_sub(10);
        let keep_msgs = messages.len().saturating_sub(2);
        HubTaskDetail {
            activity: rustic_agent::PeerAgentInfo {
                task_id: row_id.to_string(),
                title: c.title.clone(),
                status: task.status.clone(),
                model: c.agent.label().to_string(),
                provider_type: c.agent.as_str().to_string(),
                goal: None,
                running_subagents: 0,
                recent_tool_calls: calls.split_off(keep),
                recent_messages: messages.split_off(keep_msgs),
                written_paths: written,
            },
            task,
            todos: Vec::new(),
        }
    }

    /// Create the in-memory task the first `send_message` will persist.
    fn create_child(
        &self,
        hub_task_id: &str,
        project: &Project,
        title: String,
        model: Option<&str>,
    ) -> TaskInfo {
        let state = self.host.state();
        let defaults: serde_json::Value = state
            .db
            .lock_safe()
            .get_project(&project.id)
            .ok()
            .flatten()
            .and_then(|p| p.settings_json)
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default();
        let mut agent = state.agent.lock_safe();
        let (mut provider_key, mut chosen_model) = match (
            defaults["provider_type"].as_str(),
            defaults["model"].as_str(),
        ) {
            (Some(pt), Some(m)) => (pt.to_string(), m.to_string()),
            _ => {
                let pt = agent
                    .ai_config
                    .default_provider
                    .clone()
                    .unwrap_or(rustic_agent::ProviderType::Claude);
                let entry = agent
                    .ai_config
                    .providers
                    .iter()
                    .find(|p| p.provider_type == pt);
                (
                    entry
                        .map(|e| e.provider_key())
                        .unwrap_or_else(|| format!("{:?}", pt)),
                    entry
                        .map(|e| e.default_model.clone())
                        .unwrap_or_else(|| "claude-sonnet-4-6".to_string()),
                )
            }
        };
        if let Some(m) = model {
            chosen_model = m.to_string();
            if let Some(entry) = agent
                .ai_config
                .providers
                .iter()
                .find(|p| p.enabled && p.default_model == m)
            {
                provider_key = entry.provider_key();
            }
        }
        let permissions = defaults["permission_level"]
            .as_str()
            .and_then(parse_level)
            .or_else(|| agent.project_permissions.get(&project.id).cloned())
            .unwrap_or_default();
        let now = chrono::Utc::now().to_rfc3339();
        let info = TaskInfo {
            id: uuid::Uuid::new_v4().to_string(),
            project_id: project.id.clone(),
            title,
            status: TaskStatus::Completed,
            provider_type: provider_key,
            model: chosen_model,
            created_at: now.clone(),
            updated_at: now,
            thinking_tier: None,
            pinned: false,
            goal: None,
            goal_turns: 0,
            goal_status: None,
            goal_reason: None,
            origin_task_id: Some(hub_task_id.to_string()),
        };
        agent.tasks.insert(
            info.id.clone(),
            AgentTask {
                info: info.clone(),
                messages: Vec::new(),
                permissions: permissions.clone(),
                sensitive_files_allowed: false,
                is_plan_mode: false,
                shared_permissions: Some(SharedPermissions::new(permissions, false)),
                goal: rustic_agent::task::goal::new_goal_slot(),
                last_input_tokens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            },
        );
        info
    }

    fn active_children(&self, hub_task_id: &str) -> Vec<String> {
        let agent = self.host.state().agent.lock_safe();
        agent
            .tasks
            .values()
            .filter(|t| {
                t.info.origin_task_id.as_deref() == Some(hub_task_id)
                    && hub_status_is_active(peer_status_str(&t.info.status))
            })
            .map(|t| format!("{} \"{}\"", t.info.id, t.info.title))
            .collect::<Vec<_>>()
            .into_iter()
            .chain(self.running_cli_children(hub_task_id))
            .collect()
    }

    /// Running CLI children of a hub, rendered for the cap message.
    fn running_cli_children(&self, hub_task_id: &str) -> Vec<String> {
        let mine: Vec<(String, CliChild)> = cli_children()
            .lock_safe()
            .iter()
            .filter(|(_, c)| c.hub == hub_task_id)
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        mine.into_iter()
            .filter(|(id, c)| hub_status_is_active(&cli_state(self.host.state(), c, id).0))
            .map(|(id, c)| format!("{} \"{}\" [{}]", id, c.title, c.agent.as_str()))
            .collect()
    }

    fn hub_title(&self, hub_task_id: &str) -> String {
        self.host
            .state()
            .agent
            .lock_safe()
            .tasks
            .get(hub_task_id)
            .map(|t| t.info.title.clone())
            .unwrap_or_else(|| "All projects".to_string())
    }

    /// The project whose root contains `abs` (never the hub), with `abs`
    /// relative to it in forward-slash form.
    fn project_for_path(&self, abs: &Path) -> Option<(Project, String)> {
        let projects: Vec<Project> = self
            .host
            .state()
            .workspace
            .lock_safe()
            .projects
            .iter()
            .filter(|p| !is_hub_project(&p.id))
            .cloned()
            .collect();
        projects.into_iter().find_map(|p| {
            let canon = p.root_path.canonicalize().ok();
            let rel = abs
                .strip_prefix(&p.root_path)
                .ok()
                .or_else(|| canon.as_ref().and_then(|c| abs.strip_prefix(c).ok()))?
                .to_string_lossy()
                .replace('\\', "/");
            Some((p, rel))
        })
    }

    /// The edits chat recording `hub_task_id`'s direct edits in `project`,
    /// created (in memory and DB, linked back to the hub) on first use.
    fn ensure_ledger(&self, hub_task_id: &str, project: &Project) -> Result<String, String> {
        let key = (hub_task_id.to_string(), project.id.clone());
        if let Some(id) = ledgers().lock_safe().get(&key) {
            return Ok(id.clone());
        }
        let state = self.host.state();
        let existing = state
            .read_db(|db| db.list_child_tasks(hub_task_id))
            .unwrap_or_default()
            .into_iter()
            .find(|r| r.project_id == project.id && r.title.starts_with(LEDGER_TITLE_PREFIX));
        let id = match existing {
            Some(row) => {
                let loaded = state.agent.lock_safe().tasks.contains_key(&row.id);
                if !loaded {
                    let _ = crate::host_ops::tasks::list_tasks(state, Some(&project.id));
                }
                row.id
            }
            None => {
                let title = format!("{}: {}", LEDGER_TITLE_PREFIX, self.hub_title(hub_task_id));
                let info = self.create_child(hub_task_id, project, truncate(&title, 80), None);
                state
                    .db
                    .lock_safe()
                    .insert_task(&task_row_from_info(&info))
                    .map_err(|e| format!("could not record the edits chat: {e}"))?;
                self.host.emit(
                    "hub-task-created",
                    serde_json::to_value(&info).unwrap_or_default(),
                );
                info.id
            }
        };
        ledgers().lock_safe().insert(key, id.clone());
        Ok(id)
    }

    /// Add the note that opens a new batch of hub edits to the edits chat.
    fn append_ledger_note(&self, hub_task_id: &str, ledger: &str) {
        let state = self.host.state();
        let note = rustic_agent::format_manager_message(
            hub_task_id,
            &self.hub_title(hub_task_id),
            "The all-projects agent edited files in this project directly. They are listed \
             under Changed files for this chat, where you can review or revert them.",
        );
        let reply = "Recorded. Changed files lists every file the all-projects agent edited \
                     here; revert any of them from there.";
        let messages = vec![
            Message {
                role: Role::User,
                content: vec![ContentBlock::Text { text: note }],
            },
            Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text {
                    text: reply.to_string(),
                }],
            },
        ];
        let start = {
            let mut agent = state.agent.lock_safe();
            let Some(t) = agent.tasks.get_mut(ledger) else {
                return;
            };
            let start = t.messages.len();
            t.messages.extend(messages.clone());
            start
        };
        let now = chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string();
        let db = state.db.lock_safe();
        for (i, m) in messages.iter().enumerate() {
            let idx = start + i;
            let _ = db.upsert_message(&rustic_db::models::MessageRow {
                id: format!("{}-{}", ledger, idx),
                task_id: ledger.to_string(),
                role: if matches!(m.role, Role::User) {
                    "user"
                } else {
                    "assistant"
                }
                .into(),
                content_json: serde_json::to_string(&m.content).unwrap_or_default(),
                created_at: now.clone(),
                sort_order: idx as i64,
                turn_usage_json: None,
            });
        }
    }

    /// History for `task_id`: in memory if loaded, else parsed from the DB.
    fn history(&self, task_id: &str) -> Vec<Message> {
        let state = self.host.state();
        if let Some(t) = state.agent.lock_safe().tasks.get(task_id) {
            if !t.messages.is_empty() {
                return t.messages.clone();
            }
        }
        let rows = state
            .read_db(|db| db.get_messages_for_task(task_id))
            .unwrap_or_default();
        rows.iter()
            .filter_map(|row| {
                let content: Vec<ContentBlock> = serde_json::from_str(&row.content_json).ok()?;
                Some(Message {
                    role: if row.role == "user" {
                        Role::User
                    } else {
                        Role::Assistant
                    },
                    content,
                })
            })
            .collect()
    }
}

/// Roster entry for a project without the git / activity lookups.
fn basic_hub_project(p: &Project) -> HubProject {
    HubProject {
        id: p.id.clone(),
        name: p.name.clone(),
        root_path: p.root_path.to_string_lossy().to_string(),
        git_branch: None,
        git_dirty: None,
        last_activity: None,
        active_tasks: 0,
        memory_excerpt: None,
    }
}

impl<H: HubHost> HubAgents for SharedHubAgents<H> {
    fn write_target(
        &self,
        hub_task_id: &str,
        hub_message_id: Option<&str>,
        abs_path: &Path,
    ) -> Result<rustic_agent::HubWriteTarget, String> {
        let state = self.host.state();
        let (project, rel) = self
            .project_for_path(abs_path)
            .ok_or("that path is not inside a registered project.")?;

        // A running task in that project that already edited this file owns it.
        let active: Vec<(String, String)> = state
            .agent
            .lock_safe()
            .tasks
            .values()
            .filter(|t| {
                t.info.project_id == project.id
                    && t.info.id != hub_task_id
                    && hub_status_is_active(peer_status_str(&t.info.status))
            })
            .map(|t| (t.info.id.clone(), t.info.title.clone()))
            .collect();
        for (id, title) in active {
            let writes = state
                .read_db(|db| db.fh_list_task_writes(&id))
                .unwrap_or_default();
            if writes.iter().any(|w| w == &rel) {
                return Err(format!(
                    "task {} \"{}\" is running in {} and has already edited {}. Ask it with \
                     `message_task`, or wait until it finishes.",
                    id, title, project.name, rel
                ));
            }
        }

        let history = self.host.file_history(&project.root_path)?;
        let ledger = self.ensure_ledger(hub_task_id, &project)?;
        let message_id = format!("{}~{}", hub_message_id.unwrap_or(hub_task_id), project.id);
        let first_use = opened_keys().lock_safe().insert(message_id.clone());
        if first_use {
            if let Err(e) = history.open_snapshot(&message_id, &ledger) {
                opened_keys().lock_safe().remove(&message_id);
                return Err(format!(
                    "could not snapshot {} before editing: {e}",
                    project.name
                ));
            }
            self.append_ledger_note(hub_task_id, &ledger);
            touched()
                .lock_safe()
                .entry(hub_task_id.to_string())
                .or_default()
                .push((ledger.clone(), history.clone()));
        }
        Ok(rustic_agent::HubWriteTarget {
            root: project.root_path.clone(),
            history,
            message_id,
            ledger_task_id: ledger,
        })
    }
    fn list_projects(&self) -> Vec<HubProject> {
        let state = self.host.state();
        let projects: Vec<Project> = state
            .workspace
            .lock_safe()
            .projects
            .iter()
            .filter(|p| !is_hub_project(&p.id))
            .cloned()
            .collect();
        let last = state
            .read_db(|db| db.project_last_activity())
            .unwrap_or_default();
        let active: HashMap<String, usize> = {
            let agent = state.agent.lock_safe();
            let mut m = HashMap::new();
            for t in agent.tasks.values() {
                if hub_status_is_active(peer_status_str(&t.info.status)) {
                    *m.entry(t.info.project_id.clone()).or_insert(0) += 1;
                }
            }
            m
        };
        // `git status` per project is the slow part; run them side by side.
        let git: Vec<(Option<String>, Option<bool>)> = std::thread::scope(|s| {
            let handles: Vec<_> = projects
                .iter()
                .map(|p| {
                    s.spawn(move || match rustic_git::GitRepo::open(&p.root_path) {
                        Ok(repo) => {
                            let branch = repo.head_branch().ok();
                            let dirty = repo.status_limited(Some(1)).ok().map(|st| {
                                st.staged_count + st.unstaged_count + st.untracked_count > 0
                            });
                            (branch, dirty)
                        }
                        Err(_) => (None, None),
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().unwrap_or((None, None)))
                .collect()
        });
        projects
            .iter()
            .zip(git)
            .map(|(p, (git_branch, git_dirty))| HubProject {
                id: p.id.clone(),
                name: p.name.clone(),
                root_path: p.root_path.to_string_lossy().to_string(),
                git_branch,
                git_dirty,
                last_activity: last.get(&p.id).cloned(),
                active_tasks: active.get(&p.id).copied().unwrap_or(0),
                memory_excerpt: memory_excerpt(&p.root_path),
            })
            .collect()
    }

    fn create_project(
        &self,
        name: &str,
        parent: Option<&str>,
        git_init: bool,
    ) -> Result<HubProject, String> {
        let parent: PathBuf = match parent {
            Some(p) => PathBuf::from(p),
            None => other_project_roots(self.host.state())
                .first()
                .and_then(|r| r.parent().map(Path::to_path_buf))
                .ok_or("no existing project to place it next to; pass `parent`.")?,
        };
        if !parent.is_dir() {
            return Err(format!(
                "parent folder {} does not exist.",
                parent.display()
            ));
        }
        let path = parent.join(name);
        if path.exists() {
            return Err(format!(
                "{} already exists. To use an existing folder, ask the user to add it as a project.",
                path.display()
            ));
        }
        std::fs::create_dir(&path)
            .map_err(|e| format!("could not create {}: {}", path.display(), e))?;
        if git_init {
            let status = std::process::Command::new("git")
                .arg("init")
                .arg("-q")
                .current_dir(&path)
                .status();
            if !matches!(status, Ok(s) if s.success()) {
                tracing::warn!(path = %path.display(), "git init failed for hub-created project");
            }
        }
        let project = self.host.register_project(&path)?;
        self.host.emit(
            "hub-projects-changed",
            serde_json::json!({ "project_id": project.id }),
        );
        Ok(basic_hub_project(&project))
    }

    fn add_project(&self, path: &str) -> Result<HubProject, String> {
        let path: PathBuf = Path::new(path.trim()).components().collect();
        if !path.is_dir() {
            return Err(format!("{} is not an existing folder.", path.display()));
        }
        crate::path_scope::validate_writable_path(&path)
            .map_err(|e| format!("cannot add a project at this location: {e}"))?;
        let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
        let known = self
            .host
            .state()
            .workspace
            .lock_safe()
            .projects
            .iter()
            .find(|p| {
                p.root_path
                    .canonicalize()
                    .unwrap_or_else(|_| p.root_path.clone())
                    == canon
            })
            .cloned();
        if let Some(p) = known {
            if is_hub_project(&p.id) {
                return Err("that folder is the all-projects agent's own folder.".into());
            }
            return Err(format!(
                "{} is already in the workspace as \"{}\" (id {}).",
                path.display(),
                p.name,
                p.id
            ));
        }
        let project = self.host.register_project(&path)?;
        self.host.emit(
            "hub-projects-changed",
            serde_json::json!({ "project_id": project.id }),
        );
        Ok(basic_hub_project(&project))
    }

    fn remove_project(&self, project: &str) -> Result<HubProject, String> {
        let p = self.resolve_project_exact(project)?;
        self.refuse_if_busy(&p)?;
        super::unregister_project(self.host.state(), &p.id)?;
        self.host.emit(
            "hub-projects-changed",
            serde_json::json!({ "project_id": p.id }),
        );
        Ok(basic_hub_project(&p))
    }

    fn rename_project(&self, project: &str, new_name: &str) -> Result<HubProject, String> {
        let p = self.resolve_project_exact(project)?;
        self.refuse_if_busy(&p)?;
        let old = p.root_path.clone();
        let parent = old
            .parent()
            .ok_or_else(|| format!("{} has no parent folder.", old.display()))?;
        let new = parent.join(new_name);
        let old_name = old
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        if old_name == new_name {
            return Err(format!("the folder is already named \"{}\".", new_name));
        }
        // On a case-insensitive volume a case-only rename "exists" already.
        let case_only = old_name.to_lowercase() == new_name.to_lowercase();
        if new.exists() && !case_only {
            return Err(format!("{} already exists.", new.display()));
        }
        let state = self.host.state();
        let index = state
            .workspace
            .lock_safe()
            .projects
            .iter()
            .position(|x| x.id == p.id)
            .unwrap_or(usize::MAX);
        let old_canon = old.canonicalize().unwrap_or_else(|_| old.clone());

        // Take the project out of the workspace without archiving it, and
        // release the watcher (Windows refuses to rename a watched folder).
        state.workspace.lock_safe().remove_project(&p.id);
        state
            .file_watcher
            .lock_safe()
            .unwatch_project(&old.to_string_lossy());
        state.workspace_services.drop_project(&old);

        if let Err(e) = std::fs::rename(&old, &new) {
            let restored = self.host.register_project(&old);
            self.move_project_to(&p.id, index);
            if let Err(re) = restored {
                tracing::warn!(%re, path = %old.display(), "could not re-register project after a failed rename");
            }
            return Err(format!(
                "could not rename {} to {}: {}",
                old.display(),
                new.display(),
                e
            ));
        }

        let old_str = old.to_string_lossy().to_string();
        let new_str = new.to_string_lossy().to_string();
        {
            let db = state.db.lock_safe();
            db.update_project_root(&p.id, &new_str)
                .map_err(|e| e.to_string())?;
            let _ = db.update_project_name(&p.id, new_name);
            let _ = db.rewrite_file_history_prefix(&old_str, &new_str);
            let old_canon_str = old_canon.to_string_lossy().to_string();
            if old_canon_str != old_str {
                let new_canon = new.canonicalize().unwrap_or_else(|_| new.clone());
                let _ =
                    db.rewrite_file_history_prefix(&old_canon_str, &new_canon.to_string_lossy());
            }
        }
        {
            let mut registry = state.file_history_registry.lock_safe();
            registry.remove(&old_str);
            registry.remove(&old_canon.to_string_lossy().to_string());
        }
        let renamed = self.host.register_project(&new)?;
        self.move_project_to(&renamed.id, index);
        self.host.emit(
            "hub-projects-changed",
            serde_json::json!({ "project_id": renamed.id }),
        );
        Ok(basic_hub_project(&renamed))
    }

    fn spawn_task(&self, hub_task_id: &str, req: &SpawnTaskRequest) -> Result<HubTask, String> {
        let project = self.resolve_project(&req.project)?;
        let running = self.active_children(hub_task_id);
        let cap = self
            .host
            .state()
            .agent
            .lock_safe()
            .ai_config
            .budget
            .hub_child_cap();
        if running.len() >= cap {
            return Err(format!(
                "you already have {} child tasks running ({}), the limit (Settings → Agent → \
                 Budget). Wait for one to finish (you are woken automatically) or stop one.",
                running.len(),
                running.join(", ")
            ));
        }
        match req
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            None | Some("rustic") => {}
            Some(other) => {
                let kind = crate::external_agents::AgentKind::from_str(other).ok_or_else(|| {
                    format!("unknown agent \"{other}\"; use rustic, claude, codex or agy.")
                })?;
                return self.spawn_cli_child(hub_task_id, &project, kind, req);
            }
        }
        let title = req
            .title
            .clone()
            .unwrap_or_else(|| truncate(req.prompt.lines().next().unwrap_or("Task"), 60));
        let info = self.create_child(hub_task_id, &project, title, req.model.as_deref());
        mark_running(hub_task_id, &info.id);
        self.host.emit(
            "hub-task-created",
            serde_json::to_value(&info).unwrap_or_default(),
        );
        let text = rustic_agent::format_manager_message(
            hub_task_id,
            &self.hub_title(hub_task_id),
            &req.prompt,
        );
        self.host.deliver(info.id.clone(), text);
        let mut task = self.to_hub_task(&info);
        task.status = "running".to_string();
        Ok(task)
    }

    fn list_tasks(&self, hub_task_id: &str, project: Option<&str>) -> Result<Vec<HubTask>, String> {
        let state = self.host.state();
        let infos: Vec<TaskInfo> = match project {
            Some(key) => {
                let p = self.resolve_project(key)?;
                crate::host_ops::tasks::list_tasks(state, Some(&p.id))?
            }
            None => {
                let rows = state
                    .read_db(|db| db.list_child_tasks(hub_task_id))
                    .unwrap_or_default();
                let agent = state.agent.lock_safe();
                let mut out: Vec<TaskInfo> = agent
                    .tasks
                    .values()
                    .filter(|t| t.info.origin_task_id.as_deref() == Some(hub_task_id))
                    .map(|t| t.info.clone())
                    .collect();
                for r in rows {
                    if !out.iter().any(|t| t.id == r.id) {
                        out.push(TaskInfo {
                            id: r.id,
                            project_id: r.project_id,
                            title: r.title,
                            status: match r.status.as_str() {
                                "Failed" => TaskStatus::Failed,
                                "Cancelled" => TaskStatus::Cancelled,
                                _ => TaskStatus::Completed,
                            },
                            provider_type: r.provider_type,
                            model: r.model,
                            created_at: r.created_at,
                            updated_at: r.updated_at,
                            thinking_tier: None,
                            pinned: false,
                            goal: None,
                            goal_turns: 0,
                            goal_status: None,
                            goal_reason: None,
                            origin_task_id: r.origin_task_id,
                        });
                    }
                }
                out
            }
        };
        let mut tasks: Vec<HubTask> = infos.iter().map(|i| self.to_hub_task(i)).collect();
        let clis: Vec<(String, CliChild)> = cli_children()
            .lock_safe()
            .iter()
            .filter(|(_, c)| match project {
                None => c.hub == hub_task_id,
                Some(_) => tasks
                    .first()
                    .map(|t| t.project_id == c.project_id)
                    .unwrap_or(false),
            })
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        tasks.extend(clis.iter().map(|(id, c)| self.cli_hub_task(id, c)));
        tasks.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        tasks.truncate(50);
        Ok(tasks)
    }

    fn check_task(&self, task_id: &str) -> Result<HubTaskDetail, String> {
        let state = self.host.state();
        if let Some(c) = cli_children().lock_safe().get(task_id).cloned() {
            return Ok(self.check_cli(task_id, &c));
        }
        self.ensure_chat_loaded(task_id)?;
        let info = state
            .agent
            .lock_safe()
            .tasks
            .get(task_id)
            .map(|t| t.info.clone())
            .ok_or_else(|| format!("no task \"{}\" (list it with `list_tasks` first).", task_id))?;
        let messages = self.history(task_id);
        let mut activity = peer_info_from_history(&info, &messages);
        activity.written_paths = state
            .read_db(|db| db.fh_list_task_writes(task_id))
            .unwrap_or_default();
        if !hub_status_is_active(&activity.status) {
            if let Some(last) = last_assistant_text(&messages) {
                activity.recent_messages = vec![truncate(&last, 2000)];
            }
        }
        activity.running_subagents = state.subagent_registry.active_for_task(task_id).len();
        let todos: Vec<rustic_agent::task::TodoItem> = state
            .read_db(|db| db.get_task_todos(task_id))
            .ok()
            .flatten()
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default();
        Ok(HubTaskDetail {
            task: self.to_hub_task(&info),
            activity,
            todos,
        })
    }

    fn search_chats(
        &self,
        req: &rustic_agent::ChatSearchRequest,
    ) -> Result<Vec<rustic_agent::ChatSearchHit>, String> {
        let dir = crate::external_agents::hooks::activity_dir(&self.host.data_dir());
        super::chat_search::search_chats(self.host.state(), &dir, req)
    }

    fn read_chat(
        &self,
        req: &rustic_agent::ReadChatRequest,
    ) -> Result<rustic_agent::ChatTranscriptPage, String> {
        let dir = crate::external_agents::hooks::activity_dir(&self.host.data_dir());
        super::chat_search::read_chat(self.host.state(), &dir, req)
    }

    fn message_task(&self, hub_task_id: &str, task_id: &str, body: &str) -> Result<(), String> {
        let state = self.host.state();
        if let Some(c) = cli_children().lock_safe().get(task_id).cloned() {
            return self.message_cli(hub_task_id, task_id, &c, body);
        }
        self.ensure_chat_loaded(task_id)?;
        let known = state.agent.lock_safe().tasks.contains_key(task_id);
        if !known {
            return Err(format!(
                "no task \"{}\" (list it with `list_tasks` first).",
                task_id
            ));
        }
        let text =
            rustic_agent::format_manager_message(hub_task_id, &self.hub_title(hub_task_id), body);
        mark_running(hub_task_id, task_id);
        self.host.emit(
            "agent-peer-message",
            serde_json::json!({ "task_id": task_id, "from_task_id": hub_task_id, "text": text }),
        );
        self.host.deliver(task_id.to_string(), text);
        Ok(())
    }

    fn stop_task(&self, task_id: &str) -> Result<(), String> {
        if let Some(c) = cli_children().lock_safe().get(task_id).cloned() {
            let state = self.host.state();
            if !state.terminal_manager.lock_safe().exists(c.session) {
                return Err(format!(
                    "{} session {} is not running.",
                    c.agent.label(),
                    task_id
                ));
            }
            state
                .terminal_manager
                .lock_safe()
                .destroy_session(c.session);
            self.host
                .emit("terminal-list-changed", serde_json::Value::Null);
            return Ok(());
        }
        let status = self
            .host
            .state()
            .agent
            .lock_safe()
            .tasks
            .get(task_id)
            .map(|t| peer_status_str(&t.info.status))
            .ok_or_else(|| format!("no task \"{}\".", task_id))?;
        if !hub_status_is_active(status) {
            return Err(format!(
                "task {} is not running (status: {}).",
                task_id, status
            ));
        }
        self.host.abort(task_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestHost {
        state: AppState,
        delivered: Mutex<Vec<(String, String)>>,
    }

    struct NoEmit;
    impl crate::context::EventEmitter for NoEmit {
        fn emit_json(&self, _: &str, _: serde_json::Value) {}
    }

    impl HubHost for TestHost {
        fn state(&self) -> &AppState {
            &self.state
        }
        fn emit(&self, _: &str, _: serde_json::Value) {}
        fn deliver(&self, task_id: String, text: String) {
            self.delivered.lock_safe().push((task_id, text));
        }
        fn abort(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn register_project(&self, path: &Path) -> Result<Project, String> {
            super::super::register_project_folder(&self.state, path, Arc::new(NoEmit))
        }
        fn file_history(&self, root: &Path) -> Result<Arc<rustic_agent::FileHistory>, String> {
            static CACHE: OnceLock<Mutex<HashMap<PathBuf, Arc<rustic_agent::FileHistory>>>> =
                OnceLock::new();
            let mut cache = CACHE.get_or_init(Default::default).lock_safe();
            if let Some(h) = cache.get(root) {
                return Ok(h.clone());
            }
            let cfg = std::env::temp_dir().join(format!("hub-fh-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&cfg).map_err(|e| e.to_string())?;
            let h = Arc::new(
                rustic_agent::FileHistory::new(self.state.db.clone(), root.to_path_buf(), &cfg)
                    .map_err(|e| e.to_string())?,
            );
            cache.insert(root.to_path_buf(), h.clone());
            Ok(h)
        }
        fn spawn_cli(
            &self,
            project_id: &str,
            agent: crate::external_agents::AgentKind,
            _prompt: &str,
            _permission: crate::external_agents::AgentPermissionMode,
        ) -> Result<(String, u64), String> {
            let row = uuid::Uuid::new_v4().to_string();
            let _ = (project_id, agent);
            Ok((row, u64::MAX))
        }
        fn data_dir(&self) -> PathBuf {
            std::env::temp_dir().join("hub-test-data")
        }
    }

    fn host_with_project() -> (Arc<TestHost>, Project) {
        let state = AppState::new(rustic_db::Database::in_memory().expect("db"));
        let project = Project::new(std::env::temp_dir().join("hub-broker-proj"));
        state.workspace.lock_safe().projects.push(project.clone());
        (
            Arc::new(TestHost {
                state,
                delivered: Mutex::new(Vec::new()),
            }),
            project,
        )
    }

    fn req(project: &str) -> SpawnTaskRequest {
        SpawnTaskRequest {
            project: project.into(),
            prompt: "Fix the build".into(),
            model: None,
            title: None,
            agent: None,
        }
    }

    fn set_status(host: &TestHost, id: &str, status: TaskStatus, reply: Option<&str>) {
        let mut agent = host.state.agent.lock_safe();
        let t = agent.tasks.get_mut(id).unwrap();
        t.info.status = status;
        if let Some(r) = reply {
            t.messages.push(Message {
                role: Role::Assistant,
                content: vec![ContentBlock::Text { text: r.into() }],
            });
        }
    }

    /// Insert a stored chat (not loaded in memory) with one user and one agent message.
    fn stored_chat(
        host: &TestHost,
        id: &str,
        project_id: &str,
        title: &str,
        user: &str,
        reply: &str,
    ) {
        let db = host.state.db.lock_safe();
        db.insert_task(&rustic_db::TaskRow {
            id: id.into(),
            project_id: project_id.into(),
            title: title.into(),
            status: "Completed".into(),
            provider_type: "Claude".into(),
            model: "m".into(),
            created_at: "2026-12-01 00:00:00".into(),
            updated_at: "2026-12-01 00:00:00".into(),
            total_input_tokens: 0,
            total_output_tokens: 0,
            total_cache_read_tokens: 0,
            estimated_cost_usd: 0.0,
            turn_count: 0,
            harness_session_id: None,
            cost_json: None,
            thinking_tier: None,
            pinned: false,
            goal: None,
            goal_turns: 0,
            goal_status: None,
            goal_reason: None,
            origin_task_id: None,
        })
        .unwrap();
        for (n, (role, text)) in [("user", user), ("assistant", reply)].iter().enumerate() {
            db.insert_message(&rustic_db::MessageRow {
                id: format!("{id}-{n}"),
                task_id: id.into(),
                role: role.to_string(),
                content_json: serde_json::json!([{ "type": "text", "text": text }]).to_string(),
                created_at: format!("2026-12-0{} 09:00:00", n + 1),
                sort_order: n as i64,
                turn_usage_json: None,
            })
            .unwrap();
        }
    }

    #[test]
    fn search_finds_chats_everywhere_and_message_task_reaches_found_chats() {
        let (host, project) = host_with_project();
        {
            let db = host.state.db.lock_safe();
            for (id, name, root) in [
                (
                    project.id.as_str(),
                    project.name.as_str(),
                    "/tmp/hub-broker-proj",
                ),
                ("gone", "Legacy", "/tmp/legacy"),
            ] {
                db.insert_project(&rustic_db::ProjectRow {
                    id: id.into(),
                    name: name.into(),
                    root_path: root.into(),
                    created_at: "2026-01-01 00:00:00".into(),
                    settings_json: None,
                    sort_order: 0,
                })
                .unwrap();
            }
            db.set_project_archived("gone", true).unwrap();
        }
        stored_chat(
            &host,
            "c-login",
            &project.id,
            "Auth fixes",
            "the login redirect loops on Safari",
            "Fixed the login redirect in auth.rs.",
        );
        stored_chat(
            &host,
            "c-other",
            &project.id,
            "Header tweaks",
            "make the header sticky",
            "Done.",
        );
        stored_chat(
            &host,
            "c-old",
            "gone",
            "Old login work",
            "login page copy",
            "Updated.",
        );
        stored_chat(
            &host,
            "hub-me",
            &project.id,
            "me",
            "login redirect",
            "searching",
        );
        host.state
            .db
            .lock_safe()
            .upsert_subagent_spawn(
                "c-other",
                "sa1",
                "m",
                "Audit the Safari redirect handling",
                "auditor",
            )
            .unwrap();
        let dir = crate::external_agents::hooks::activity_dir(&host.data_dir());
        let cli_id = format!("cli-{}", uuid::Uuid::new_v4().simple());
        host.state
            .db
            .lock_safe()
            .create_external_agent_session(
                &cli_id,
                &project.id,
                "codex",
                &format!("k-{cli_id}"),
                "/tmp",
            )
            .unwrap();
        for (kind, text) in [
            (
                crate::external_agents::activity::ActivityKind::Prompt,
                "why does the safari redirect loop?",
            ),
            (
                crate::external_agents::activity::ActivityKind::Stop,
                "A stale cookie.",
            ),
        ] {
            crate::external_agents::activity::append(
                &dir,
                &cli_id,
                &crate::external_agents::activity::ActivityEvent {
                    ts: 1_765_000_000_000,
                    kind,
                    tool: None,
                    call_id: None,
                    phase: None,
                    text: Some(text.into()),
                    paths: Vec::new(),
                    error: false,
                },
            )
            .unwrap();
        }
        let hub = SharedHubAgents::new(host.clone());

        let hits = hub
            .search_chats(&rustic_agent::ChatSearchRequest {
                hub_task_id: "hub-me".into(),
                query: "the chat about the Safari login redirect".into(),
                project: None,
                limit: 10,
            })
            .unwrap();
        let ids: Vec<(String, Option<String>)> = hits
            .iter()
            .map(|h| (h.chat_id.clone(), h.subagent_id.clone()))
            .collect();
        assert_eq!(
            hits[0].chat_id, "c-login",
            "all three terms rank first: {ids:?}"
        );
        assert!(hits[0]
            .snippets
            .iter()
            .any(|s| s.starts_with("user:") && s.contains("Safari")));
        assert!(
            ids.contains(&(cli_id.clone(), None)),
            "CLI chat found: {ids:?}"
        );
        assert!(
            ids.contains(&("c-other".into(), Some("sa1".into()))),
            "sub-agent found: {ids:?}"
        );
        let old = hits
            .iter()
            .find(|h| h.chat_id == "c-old")
            .expect("removed project searched");
        assert!(old.project_archived);
        assert!(
            !ids.iter().any(|(id, _)| id == "hub-me"),
            "own chat excluded"
        );

        let page = hub
            .read_chat(&rustic_agent::ReadChatRequest {
                chat_id: "c-login".into(),
                subagent_id: None,
                offset: None,
                limit: 30,
                query: Some("auth.rs".into()),
            })
            .unwrap();
        assert_eq!((page.total, page.matches.clone()), (2, vec![1]));
        assert_eq!(page.entries[1].role, "assistant");
        let cli_page = hub
            .read_chat(&rustic_agent::ReadChatRequest {
                chat_id: cli_id.clone(),
                subagent_id: None,
                offset: None,
                limit: 30,
                query: None,
            })
            .unwrap();
        assert_eq!(cli_page.entries.len(), 2);
        assert_eq!(cli_page.entries[1].text, "A stale cookie.");
        let sub = hub
            .read_chat(&rustic_agent::ReadChatRequest {
                chat_id: "c-other".into(),
                subagent_id: Some("sa1".into()),
                offset: None,
                limit: 30,
                query: None,
            })
            .unwrap();
        assert_eq!(sub.entries[0].role, "brief");

        assert!(!host.state.agent.lock_safe().tasks.contains_key("c-login"));
        hub.message_task("hub-me", "c-login", "please also cover Firefox")
            .unwrap();
        assert_eq!(host.delivered.lock_safe().last().unwrap().0, "c-login");
        let e = hub.message_task("hub-me", "c-old", "x").unwrap_err();
        assert!(e.contains("removed from the workspace"), "{e}");
        let e = hub.message_task("hub-me", &cli_id, "x").unwrap_err();
        assert!(e.contains("the user started"), "{e}");
        crate::external_agents::activity::remove(&dir, &cli_id);
    }

    #[test]
    fn spawn_creates_tagged_child_and_delivers_manager_message() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-a", &req(&project.name)).expect("spawn");
        let agent = host.state.agent.lock_safe();
        let child = agent.tasks.get(&t.task_id).expect("child");
        assert_eq!(child.info.origin_task_id.as_deref(), Some("hub-a"));
        assert_eq!(child.info.project_id, project.id);
        let sent = host.delivered.lock_safe();
        assert_eq!(sent[0].0, t.task_id);
        assert!(sent[0].1.starts_with(rustic_agent::MANAGER_MESSAGE_PREFIX));
    }

    #[test]
    fn concurrency_cap_is_enforced() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        for _ in 0..rustic_agent::budget::DEFAULT_MAX_HUB_CHILDREN {
            let t = hub.spawn_task("hub-b", &req(&project.id)).unwrap();
            set_status(&host, &t.task_id, TaskStatus::Running, None);
        }
        let err = hub.spawn_task("hub-b", &req(&project.id)).unwrap_err();
        assert!(err.contains("limit"), "{err}");
    }

    #[test]
    fn unknown_project_is_a_clear_error() {
        let (host, _) = host_with_project();
        let hub = SharedHubAgents::new(host);
        assert!(hub
            .spawn_task("hub-c", &req("nope"))
            .unwrap_err()
            .contains("list_projects"));
    }

    #[test]
    fn child_subagent_failure_is_reported_and_success_rides_along() {
        use rustic_agent::task::subagent::SubagentCompletionEvent as Ev;
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-sa", &req(&project.id)).unwrap();
        set_status(&host, &t.task_id, TaskStatus::Running, None);
        let reg = host.state.subagent_registry.clone();
        reg.register(&t.task_id, "a1", "m", vec![], None);
        reg.register(&t.task_id, "a2", "m", vec![], None);
        assert!(take_child_update(&host.state, "hub-sa").is_none());

        let ev = Ev::Failed {
            agent_id: "a2".into(),
            error: "boom".into(),
        };
        assert!(subagent_alert(&host.state, "unsupervised", &ev).is_empty());
        subagent_alert(&host.state, &t.task_id, &ev);
        assert!(needs_watch(&host.state, "hub-sa"));
        let update = take_child_update(&host.state, "hub-sa").expect("alert reported");
        assert!(update.contains("'a2' FAILED: boom"), "{update}");
        assert!(take_child_update(&host.state, "hub-sa").is_none());

        reg.fail(&t.task_id, "a2", "boom".into());
        let _ = take_child_update(&host.state, "hub-sa");
        set_status(&host, &t.task_id, TaskStatus::Completed, Some("All done."));
        let done = take_child_update(&host.state, "hub-sa").expect("finish reported");
        assert!(
            done.contains("Its sub-agents: a1 (running), a2 (failed)."),
            "{done}"
        );
    }

    #[test]
    fn agy_idle_footer_is_read_off_the_screen() {
        let busy = "> what is 37 * 43 - 19?\n  1572\n⣯  Working...\n────\n>\n────\n\
                    esc to cancel          auto · Gemini 4 Hydrogen · high\n";
        let idle = "> what is 37 * 43 - 19?\n  1572\n────\n>\n────\n\
                    ? for shortcuts        auto · Gemini 4 Hydrogen · high\n\n";
        let banner = " ┃ esc to dismiss\n────\n>\n────\n                   adrogen · high\n";
        assert!(!agy_shows_idle_prompt(busy));
        assert!(agy_shows_idle_prompt(idle));
        assert!(!agy_shows_idle_prompt(banner));
    }

    #[test]
    fn finished_child_is_reported_once_with_its_final_message() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-d", &req(&project.id)).unwrap();
        set_status(&host, &t.task_id, TaskStatus::Running, None);
        assert!(needs_watch(&host.state, "hub-d"));
        assert!(take_child_update(&host.state, "hub-d").is_none());

        set_status(
            &host,
            &t.task_id,
            TaskStatus::Completed,
            Some("Build fixed."),
        );
        assert!(needs_watch(&host.state, "hub-d"));
        let update = take_child_update(&host.state, "hub-d").expect("update");
        assert!(update.starts_with(HUB_CHILD_UPDATE_PREFIX));
        assert!(update.contains("Build fixed."));
        assert!(!needs_watch(&host.state, "hub-d"));
        assert!(take_child_update(&host.state, "hub-d").is_none());
    }

    #[test]
    fn check_task_reports_todo_progress() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-p", &req(&project.id)).unwrap();
        {
            let db = host.state.db.lock_safe();
            db.insert_project(&rustic_db::models::ProjectRow {
                id: project.id.clone(),
                name: project.name.clone(),
                root_path: project.root_path.to_string_lossy().to_string(),
                created_at: "2026-01-01 00:00:00".into(),
                settings_json: None,
                sort_order: 0,
            })
            .unwrap();
            db.insert_task(&rustic_db::models::TaskRow {
                id: t.task_id.clone(),
                project_id: project.id.clone(),
                title: "T".into(),
                status: "Running".into(),
                provider_type: "Claude".into(),
                model: "m".into(),
                created_at: "2026-01-01 00:00:00".into(),
                updated_at: "2026-01-01 00:00:00".into(),
                total_input_tokens: 0,
                total_output_tokens: 0,
                total_cache_read_tokens: 0,
                estimated_cost_usd: 0.0,
                turn_count: 0,
                harness_session_id: None,
                cost_json: None,
                thinking_tier: None,
                pinned: false,
                goal: None,
                goal_turns: 0,
                goal_status: None,
                goal_reason: None,
                origin_task_id: Some("hub-p".into()),
            })
            .unwrap();
        }
        host.state
            .db
            .lock_safe()
            .set_task_todos(
                &t.task_id,
                r#"[{"content":"Read code","status":"completed"},{"content":"Fix","status":"in_progress"}]"#,
            )
            .unwrap();
        let d = hub.check_task(&t.task_id).unwrap();
        assert_eq!(d.todos.len(), 2);
        assert_eq!(d.todos[1].status, "in_progress");
    }

    /// A real project folder (with `a.txt`) registered in memory and the DB.
    fn host_with_disk_project() -> (Arc<TestHost>, Project) {
        let state = AppState::new(rustic_db::Database::in_memory().expect("db"));
        let dir = std::env::temp_dir().join(format!("hub-disk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::write(dir.join("a.txt"), "one\n").unwrap();
        let project = Project::new(dir.canonicalize().unwrap());
        state.workspace.lock_safe().projects.push(project.clone());
        state
            .db
            .lock_safe()
            .insert_project(&rustic_db::models::ProjectRow {
                id: project.id.clone(),
                name: project.name.clone(),
                root_path: project.root_path.to_string_lossy().to_string(),
                created_at: "2026-01-01 00:00:00".into(),
                settings_json: None,
                sort_order: 0,
            })
            .unwrap();
        (
            Arc::new(TestHost {
                state,
                delivered: Mutex::new(Vec::new()),
            }),
            project,
        )
    }

    #[test]
    fn direct_edit_opens_a_linked_edits_chat_in_the_project() {
        let (host, project) = host_with_disk_project();
        add_hub_task(&host, "hub-e1", TaskStatus::Running);
        let hub = SharedHubAgents::new(host.clone());
        let abs = project.root_path.join("a.txt");
        let t = hub
            .write_target("hub-e1", Some("m1"), &abs)
            .expect("target");
        assert_eq!(t.message_id, format!("m1~{}", project.id));

        let agent = host.state.agent.lock_safe();
        let ledger = agent.tasks.get(&t.ledger_task_id).expect("edits chat");
        assert_eq!(ledger.info.project_id, project.id);
        assert_eq!(ledger.info.origin_task_id.as_deref(), Some("hub-e1"));
        assert!(ledger.info.title.starts_with(LEDGER_TITLE_PREFIX));
        assert_eq!(ledger.messages.len(), 2);
        drop(agent);

        // Same turn, same project: the same chat and snapshot, no new note.
        let again = hub.write_target("hub-e1", Some("m1"), &abs).unwrap();
        assert_eq!(again.ledger_task_id, t.ledger_task_id);
        let n = host.state.agent.lock_safe().tasks[&t.ledger_task_id]
            .messages
            .len();
        assert_eq!(n, 2);
        let rows = host
            .state
            .db
            .lock_safe()
            .get_messages_for_task(&t.ledger_task_id)
            .unwrap();
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn direct_edit_is_refused_when_a_running_task_edited_the_file() {
        let (host, project) = host_with_disk_project();
        add_hub_task(&host, "hub-e2", TaskStatus::Running);
        let hub = SharedHubAgents::new(host.clone());
        let other = hub.spawn_task("someone", &req(&project.id)).unwrap();
        set_status(&host, &other.task_id, TaskStatus::Running, None);
        {
            let info = host.state.agent.lock_safe().tasks[&other.task_id]
                .info
                .clone();
            let db = host.state.db.lock_safe();
            db.insert_task(&task_row_from_info(&info)).unwrap();
            db.fh_record_task_writes(&other.task_id, &["a.txt".to_string()])
                .unwrap();
        }
        let err = hub
            .write_target("hub-e2", Some("m2"), &project.root_path.join("a.txt"))
            .err()
            .expect("refused");
        assert!(err.contains("already edited a.txt"), "{err}");
    }

    #[test]
    fn restart_note_lists_cut_off_children_until_restarted() {
        let (host, project) = host_with_disk_project();
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-r", &req(&project.id)).unwrap();
        let mut info = host.state.agent.lock_safe().tasks[&t.task_id].info.clone();
        info.status = TaskStatus::Running;
        host.state
            .db
            .lock_safe()
            .insert_task(&task_row_from_info(&info))
            .unwrap();

        note_interrupted_children(&host.state, &std::env::temp_dir());
        let note = interrupted_note("hub-r").expect("note");
        assert!(note.contains(&t.task_id), "{note}");

        mark_running("hub-r", &t.task_id);
        assert!(interrupted_note("hub-r").is_none());
    }

    #[test]
    fn cli_turn_classification() {
        use crate::external_agents::activity::{ActivityEvent, ActivityKind};
        let ev =
            |ts, kind, tool: Option<&str>, phase: Option<&str>, text: Option<&str>| ActivityEvent {
                ts,
                kind,
                tool: tool.map(str::to_string),
                call_id: None,
                phase: phase.map(str::to_string),
                text: text.map(str::to_string),
                paths: Vec::new(),
                error: false,
            };
        let old_stop = ev(5, ActivityKind::Stop, None, None, Some("old"));
        assert_eq!(classify_cli_turn(&[old_stop.clone()], 10).0, "running");
        let tool = ev(11, ActivityKind::Tool, Some("Bash"), Some("start"), None);
        assert_eq!(
            classify_cli_turn(&[old_stop.clone(), tool.clone()], 10).0,
            "running"
        );
        let ask = ev(
            12,
            ActivityKind::Tool,
            Some("AskUserQuestion"),
            Some("start"),
            None,
        );
        assert!(classify_cli_turn(&[tool.clone(), ask], 10).1);
        let approval = ev(13, ActivityKind::Approval, Some("Bash"), None, None);
        assert!(classify_cli_turn(&[approval], 10).1);
        let stop = ev(14, ActivityKind::Stop, None, None, Some("Fixed it."));
        let (status, needs, text) = classify_cli_turn(&[old_stop, tool, stop], 10);
        assert_eq!(
            (status.as_str(), needs, text.as_deref()),
            ("completed", false, Some("Fixed it."))
        );
    }

    #[test]
    fn stopped_cli_child_is_cancelled_and_cannot_be_messaged() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host.clone());
        let row = "cli-row-1".to_string();
        cli_children().lock_safe().insert(
            row.clone(),
            CliChild {
                hub: "hub-c1".into(),
                agent: crate::external_agents::AgentKind::Claude,
                project_id: project.id.clone(),
                title: "Fix".into(),
                session: u64::MAX,
                since_ms: 0,
                activity_dir: std::env::temp_dir(),
                version: Some("2.1.337".into()),
                trust_blocked: false,
                approval_blocked: false,
                hookless: false,
                screen_done: None,
            },
        );
        mark_running("hub-c1", &row);
        let snap = child_snapshot(&host.state, &row).expect("snapshot");
        assert_eq!(snap.status, "cancelled");
        let err = hub.message_task("hub-c1", &row, "more").unwrap_err();
        assert!(err.contains("stopped"), "{err}");
        let other = hub.message_task("hub-other", &row, "more").unwrap_err();
        assert!(other.contains("another all-projects chat"), "{other}");
        let update = take_child_update(&host.state, "hub-c1").expect("reported");
        assert!(update.contains("cancelled"), "{update}");
    }

    #[test]
    fn unknown_agent_is_rejected() {
        let (host, project) = host_with_project();
        let hub = SharedHubAgents::new(host);
        let mut r = req(&project.id);
        r.agent = Some("gpt".into());
        assert!(hub
            .spawn_task("hub-u", &r)
            .unwrap_err()
            .contains("unknown agent"));
    }

    #[test]
    fn screen_reply_keeps_the_last_content_lines() {
        let r = screen_reply(
            "● Edited README.md\n\n  done\n────────\n> Accept-edits mode\n? for shortcuts",
        );
        assert!(r.ends_with("● Edited README.md\ndone"), "{r}");
    }

    #[test]
    fn approval_prompt_detection_matches_antigravity() {
        assert!(shows_approval_prompt(
            "Requesting permission for:\n   pwd && ls -la\n\nRun this command?"
        ));
        assert!(!shows_approval_prompt(
            "● Ran (pwd && ls -la)\n> type your message"
        ));
    }

    #[test]
    fn trust_prompt_detection_matches_the_three_clis() {
        assert!(shows_trust_prompt(
            "Quick safety check: ❯ No, exit\n  Yes, I trust this folder"
        ));
        assert!(shows_trust_prompt(
            "Do you trust the contents of this project?"
        ));
        assert!(shows_trust_prompt(
            "> You are in /x\n Do you trust the contents of this directory?"
        ));
        assert!(!shows_trust_prompt("Ready. Type your prompt"));
    }

    #[test]
    fn resumed_cli_child_gets_its_new_terminal() {
        let row = "cli-row-rebind".to_string();
        cli_children().lock_safe().insert(
            row.clone(),
            CliChild {
                hub: "hub-rb".into(),
                agent: crate::external_agents::AgentKind::Codex,
                project_id: "p".into(),
                title: "T".into(),
                session: DEAD_SESSION,
                since_ms: 0,
                activity_dir: std::env::temp_dir(),
                version: None,
                trust_blocked: true,
                approval_blocked: false,
                hookless: false,
                screen_done: None,
            },
        );
        note_cli_spawn(&row, 42);
        let c = cli_children().lock_safe().get(&row).cloned().unwrap();
        assert_eq!(c.session, 42);
        assert!(c.since_ms > 0 && !c.trust_blocked);
        note_cli_spawn("not-a-hub-child", 7);
    }

    #[test]
    fn hub_project_is_never_a_target() {
        let (host, _) = host_with_project();
        let mut hubp = Project::new(std::env::temp_dir().join("hub-root"));
        hubp.id = rustic_core::workspace::project::HUB_PROJECT_ID.into();
        hubp.name = "Rustic-Agent".into();
        host.state.workspace.lock_safe().projects.push(hubp);
        let hub = SharedHubAgents::new(host);
        assert!(hub.spawn_task("hub-e", &req("Rustic-Agent")).is_err());
        assert!(hub.list_projects().iter().all(|p| !is_hub_project(&p.id)));
    }

    /// Insert a hub task row with `status` into the in-memory table.
    fn add_hub_task(host: &TestHost, id: &str, status: TaskStatus) {
        let info = TaskInfo {
            id: id.into(),
            project_id: rustic_core::workspace::project::HUB_PROJECT_ID.into(),
            title: "Hub".into(),
            status,
            provider_type: "Claude".into(),
            model: "m".into(),
            created_at: String::new(),
            updated_at: String::new(),
            thinking_tier: None,
            pinned: false,
            goal: None,
            goal_turns: 0,
            goal_status: None,
            goal_reason: None,
            origin_task_id: None,
        };
        host.state.agent.lock_safe().tasks.insert(
            id.into(),
            AgentTask {
                info,
                messages: Vec::new(),
                permissions: PermissionLevel::FullAuto,
                sensitive_files_allowed: false,
                is_plan_mode: false,
                shared_permissions: None,
                goal: rustic_agent::task::goal::new_goal_slot(),
                last_input_tokens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            },
        );
    }

    #[tokio::test]
    async fn finished_child_wakes_parked_hub_without_polling() {
        let (host, project) = host_with_project();
        add_hub_task(&host, "hub-w", TaskStatus::WaitingOnSubagents);
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-w", &req(&project.id)).unwrap();
        set_status(&host, &t.task_id, TaskStatus::Running, None);

        let state_host = host.clone();
        let waiter =
            tokio::spawn(async move { wait_on_children(&state_host.state, "hub-w").await });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !waiter.is_finished(),
            "watcher must block while the child runs"
        );

        set_status(&host, &t.task_id, TaskStatus::Completed, Some("Done."));
        assert!(child_changed(&host.state, &t.task_id).is_empty());
        let out = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("woken")
            .unwrap();
        match out {
            ParkOutcome::Resume(text) => assert!(text.contains("Done.")),
            _ => panic!("expected a resume"),
        }
    }

    #[test]
    fn finished_child_resumes_idle_hub() {
        let (host, project) = host_with_project();
        add_hub_task(&host, "hub-i", TaskStatus::Running);
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-i", &req(&project.id)).unwrap();
        set_status(&host, &t.task_id, TaskStatus::Running, None);
        set_status(&host, "hub-i", TaskStatus::Completed, None);
        set_status(&host, &t.task_id, TaskStatus::Completed, Some("All green."));
        let resumes = child_changed(&host.state, &t.task_id);
        assert_eq!(resumes.len(), 1);
        assert_eq!(resumes[0].0, "hub-i");
        assert!(resumes[0].1.contains("All green."));
    }

    #[test]
    fn rename_moves_the_folder_and_keeps_id_and_order() {
        let (host, project) = host_with_disk_project();
        let other = Project::new(std::env::temp_dir().join("hub-rename-other"));
        host.state
            .workspace
            .lock_safe()
            .projects
            .push(other.clone());
        let hub = SharedHubAgents::new(host.clone());
        let new_name = format!("renamed-{}", uuid::Uuid::new_v4());
        let p = hub
            .rename_project(&project.name, &new_name)
            .expect("rename");
        let new_root = project.root_path.parent().unwrap().join(&new_name);
        assert_eq!(p.id, project.id);
        assert_eq!(p.name, new_name);
        assert!(new_root.join("a.txt").is_file() && !project.root_path.exists());
        let ws = host.state.workspace.lock_safe();
        assert_eq!(ws.projects[0].id, project.id, "order kept");
        assert_eq!(ws.projects[0].root_path, new_root);
        assert_eq!(ws.projects.len(), 2);
        drop(ws);
        let row = host
            .state
            .db
            .lock_safe()
            .get_project(&project.id)
            .unwrap()
            .unwrap();
        assert_eq!(row.root_path, new_root.to_string_lossy());
        assert_eq!(row.name, new_name);
        let _ = std::fs::remove_dir_all(new_root);
    }

    #[test]
    fn rename_refuses_taken_names_busy_projects_and_fuzzy_matches() {
        let (host, project) = host_with_disk_project();
        let hub = SharedHubAgents::new(host.clone());
        let sibling = project
            .root_path
            .parent()
            .unwrap()
            .join(format!("taken-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&sibling).unwrap();
        let taken = sibling.file_name().unwrap().to_string_lossy().to_string();
        assert!(hub
            .rename_project(&project.id, &taken)
            .unwrap_err()
            .contains("already exists"));
        assert!(
            project.root_path.is_dir(),
            "failed rename leaves the folder"
        );
        assert_eq!(host.state.workspace.lock_safe().projects.len(), 1);

        let partial = &project.name[..project.name.len() - 3];
        assert!(hub
            .rename_project(partial, "x")
            .unwrap_err()
            .contains("exact name"));

        let child = hub.spawn_task("hub-busy", &req(&project.id)).unwrap();
        set_status(&host, &child.task_id, TaskStatus::Running, None);
        let err = hub.rename_project(&project.id, "x").unwrap_err();
        assert!(err.contains("still running"), "{err}");
        assert!(hub
            .remove_project(&project.id)
            .unwrap_err()
            .contains("still running"));
        let _ = std::fs::remove_dir_all(sibling);
        let _ = std::fs::remove_dir_all(&project.root_path);
    }

    #[test]
    fn remove_archives_and_add_restores_the_same_project() {
        let (host, project) = host_with_disk_project();
        let hub = SharedHubAgents::new(host.clone());
        hub.remove_project(&project.name).expect("remove");
        assert!(host.state.workspace.lock_safe().projects.is_empty());
        assert!(project.root_path.is_dir(), "folder untouched");
        assert!(host
            .state
            .db
            .lock_safe()
            .list_projects()
            .unwrap()
            .is_empty());

        let back = hub
            .add_project(&project.root_path.to_string_lossy())
            .expect("add");
        assert_eq!(back.id, project.id, "history kept via the same id");
        let again = hub
            .add_project(&format!("{}/", project.root_path.display()))
            .unwrap_err();
        assert!(again.contains("already in the workspace"), "{again}");
        assert!(hub.add_project("/definitely/not/here").is_err());
        let _ = std::fs::remove_dir_all(&project.root_path);
    }

    #[test]
    fn stopped_hub_is_not_woken() {
        let (host, project) = host_with_project();
        add_hub_task(&host, "hub-x", TaskStatus::Cancelled);
        let hub = SharedHubAgents::new(host.clone());
        let t = hub.spawn_task("hub-x", &req(&project.id)).unwrap();
        set_status(&host, &t.task_id, TaskStatus::Completed, Some("x"));
        assert!(child_changed(&host.state, &t.task_id).is_empty());
    }
}
