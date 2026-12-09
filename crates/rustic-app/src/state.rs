use crate::watcher::FileWatcherManager;
use rustic_agent::{
    AgentTerminalExit, AiConfig, FileHistory, FileLockRegistry, FileWatcher, McpManager, Message,
    PermissionBroker, PermissionLevel, SharedPermissions, SubagentRegistry, SweepWorker, TaskCost,
    TaskInfo, ToolConfig, WorkspaceRegistry,
};
use rustic_core::buffer::{Buffer, BufferId};
use rustic_core::syntax::SyntaxHighlighter;
use rustic_core::workspace::Workspace;
use rustic_db::Database;
use rustic_terminal::TerminalManager;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64};
use std::sync::{Arc, Mutex};

/// Thread-safe map of task_id → latest TaskCost, updated by the executor thread.
pub type TaskCostMap = Arc<Mutex<HashMap<String, TaskCost>>>;

pub struct AgentTask {
    pub info: TaskInfo,
    pub messages: Vec<Message>,
    pub permissions: PermissionLevel,
    /// Whether the agent is allowed to read sensitive files without prompting (FullAuto only).
    pub sensitive_files_allowed: bool,
    /// P0.3: per-task plan-mode toggle. When true, the executor rejects every
    /// write- / execute-class tool call. Default false. Flipped by the user
    /// via the `set_task_plan_mode` Tauri command and read at the top of
    /// each `send_message` to populate `ToolContext.is_plan_mode`.
    pub is_plan_mode: bool,
    /// Shared permissions — the executor reads from this Arc in real-time.
    /// When the user changes permissions mid-conversation, we update this and the executor sees it.
    pub shared_permissions: Option<SharedPermissions>,
    /// Live /goal slot shared with the executor (ToolContext.goal_state).
    /// `Some(GoalState)` while a goal is active; hosts write it on
    /// set/clear commands and hydrate it from tasks.goal on load.
    pub goal: rustic_agent::task::goal::GoalSlot,
    /// Input-token count of this task's most recent provider request. Shared
    /// with the executor (ToolContext.last_request_input_tokens) so the next
    /// turn's condense check starts from the real provider-reported count
    /// instead of a char-based size estimate.
    pub last_input_tokens: Arc<AtomicU32>,
}

pub struct AgentState {
    pub tasks: HashMap<String, AgentTask>,
    pub ai_config: AiConfig,
    /// Agent-level tool configuration (web_search/web_fetch toggles + backend keys).
    pub tool_config: ToolConfig,
    pub project_permissions: HashMap<String, PermissionLevel>,
    pub mcp_manager: Arc<Mutex<McpManager>>,
    /// Per-task cancellation tokens. Set to true to abort a running task.
    pub cancellation_tokens: HashMap<String, Arc<AtomicBool>>,
    /// Shared permission broker for ManualEdit / AutoEdit approval flow.
    pub permission_broker: Arc<PermissionBroker>,
    /// P0.2: shared broker for the `ask_user` tool. One per AgentState
    /// (shared across all tasks). Tasks construct their own ToolContext
    /// with an Arc-clone of this so sub-agents can call `ask_user` and
    /// land in the same dialog flow as their parent.
    pub ask_user_broker: Arc<rustic_agent::task::ask_user_broker::AskUserBroker>,
    /// P0.4 fix #4: shared broker for the daily-cost-ceiling pause flow.
    /// Sized like `ask_user_broker` — one per AgentState, cloned into
    /// every ToolContext so the executor can park a task on a "raise or
    /// stop" dialog instead of hard-failing on the first breach.
    pub ceiling_broker: Arc<rustic_agent::task::ceiling_broker::CeilingBroker>,
    /// Tasks whose in-memory history was dropped to save memory; their
    /// `messages` is empty but the DB holds the real transcript.
    pub evicted_histories: HashSet<String>,
    /// task_id → logical time of the task's last load / send / view.
    pub history_last_used: HashMap<String, u64>,
    history_clock: u64,
}

/// How many idle chat histories stay loaded in memory.
pub const LOADED_HISTORY_KEEP: usize = 10;

impl Default for AgentState {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentState {
    pub fn new() -> Self {
        Self {
            tasks: HashMap::new(),
            ai_config: AiConfig::new(),
            tool_config: ToolConfig::new(),
            project_permissions: HashMap::new(),
            mcp_manager: Arc::new(Mutex::new(McpManager::new())),
            cancellation_tokens: HashMap::new(),
            permission_broker: Arc::new(PermissionBroker::new()),
            ask_user_broker: Arc::new(rustic_agent::task::ask_user_broker::AskUserBroker::new()),
            ceiling_broker: Arc::new(rustic_agent::task::ceiling_broker::CeilingBroker::new()),
            evicted_histories: HashSet::new(),
            history_last_used: HashMap::new(),
            history_clock: 0,
        }
    }

    /// Record that `task_id`'s history was just used (loaded, sent to or viewed).
    pub fn touch_history(&mut self, task_id: &str) {
        self.history_clock += 1;
        self.history_last_used
            .insert(task_id.to_string(), self.history_clock);
    }

    /// Whether `task_id`'s history was evicted and must be reloaded before use.
    pub fn is_history_evicted(&self, task_id: &str) -> bool {
        self.evicted_histories.contains(task_id)
    }

    /// Mark `task_id`'s history as loaded (clears eviction) and touch it.
    pub fn mark_history_loaded(&mut self, task_id: &str) {
        self.evicted_histories.remove(task_id);
        self.touch_history(task_id);
    }

    /// True when a persist of `len` messages for `task_id` must be refused:
    /// the history is evicted and the write would replace the DB copy with nothing.
    pub fn refuses_history_write(&self, task_id: &str, len: usize) -> bool {
        len == 0 && self.is_history_evicted(task_id)
    }

    /// Whether `task_id`'s history may be dropped from memory now.
    fn history_evictable(&self, task_id: &str, task: &AgentTask) -> bool {
        !task.messages.is_empty()
            && !rustic_agent::hub_status_is_active(rustic_agent::peer_status_str(&task.info.status))
            && !rustic_core::workspace::project::is_hub_project(&task.info.project_id)
            && task.info.origin_task_id.is_none()
            && !self.permission_broker.has_pending_for_task(task_id)
            && !self.ask_user_broker.has_pending_for_task(task_id)
    }

    /// Drop the histories of idle tasks beyond the `keep` most recently used.
    /// Returns the evicted task ids.
    pub fn evict_idle_histories(&mut self, keep: usize) -> Vec<String> {
        let mut loaded: Vec<(u64, String)> = self
            .tasks
            .iter()
            .filter(|(_, t)| !t.messages.is_empty())
            .map(|(id, _)| {
                (
                    self.history_last_used.get(id).copied().unwrap_or(0),
                    id.clone(),
                )
            })
            .collect();
        if loaded.len() <= keep {
            return Vec::new();
        }
        loaded.sort_by(|a, b| b.0.cmp(&a.0));
        let candidates: Vec<String> = loaded.into_iter().skip(keep).map(|(_, id)| id).collect();
        let mut evicted = Vec::new();
        for id in candidates {
            let ok = self
                .tasks
                .get(&id)
                .is_some_and(|t| self.history_evictable(&id, t));
            if ok {
                if let Some(t) = self.tasks.get_mut(&id) {
                    t.messages = Vec::new();
                }
                self.evicted_histories.insert(id.clone());
                evicted.push(id);
            }
        }
        evicted
    }
}

pub struct AppState {
    pub workspace: Mutex<Workspace>,
    pub buffers: Mutex<HashMap<BufferId, Buffer>>,
    pub highlighters: Mutex<HashMap<BufferId, SyntaxHighlighter>>,
    pub terminal_manager: Mutex<TerminalManager>,
    pub agent: Arc<Mutex<AgentState>>,
    /// Locking discipline: these are `std::sync::Mutex`es (deliberately — many
    /// lock sites live in sync-only contexts: spawn_blocking workers, FS-watcher
    /// callbacks, `lock_safe`). Guards must NEVER be held across an `.await`
    /// point; take the lock in a narrow scope, clone/copy the data out, drop the
    /// guard, then await. Enforced by `clippy::await_holding_lock = "deny"`
    /// (workspace lint in the root Cargo.toml).
    pub db: Arc<Mutex<Database>>,
    /// Read-only WAL connections for hot read paths so reads never queue behind
    /// the writer lock. `None` for in-memory databases (tests). Cleared by
    /// cloud-sync import before the DB file is swapped.
    pub db_read: Option<Arc<rustic_db::ReadPool>>,
    pub git_token: Mutex<Option<String>>,
    /// Latest TaskCost per task_id. Updated by the executor thread via Arc clone.
    pub task_costs: TaskCostMap,
    /// Per-file async mutex registry — shared across all tasks to prevent concurrent file writes.
    pub file_lock: Arc<FileLockRegistry>,
    /// Sub-agent registry — shared across all tasks so sub-agents can report back.
    pub subagent_registry: Arc<SubagentRegistry>,
    /// File system watcher — watches project directories for external changes.
    pub file_watcher: Mutex<FileWatcherManager>,
    /// Per-task queue of pty-exit notifications for agent-owned background
    /// terminals. The pty reader thread pushes on EOF; the executor loop
    /// drains at the top of each iteration so exits become user-visible
    /// messages the model sees on the next turn.
    pub agent_terminal_exits: Arc<Mutex<HashMap<String, Vec<AgentTerminalExit>>>>,
    /// Changed-files tracker handles, keyed by canonicalized project root.
    /// Lazily populated in `send_message` the first time a project takes a
    /// turn; subsequent turns reuse the same `FileHistory` + `SweepWorker`
    /// so the sweep worker's tokio task isn't churned every message.
    pub file_history_registry: Arc<Mutex<HashMap<String, FileHistoryHandle>>>,
    /// Monotonically-increasing search id. `start_search` bumps and stores the
    /// new value; the background walker task only emits events while the
    /// stored id matches its own — incrementing the counter therefore cancels
    /// every in-flight search. Shared across the search command and the
    /// blocking worker via `Arc`.
    pub active_search_id: Arc<AtomicU64>,
    /// P1.3: per-project shared services (tree-sitter parsers, symbol index,
    /// file watcher). The registry hands out one `Arc<WorkspaceServices>` per
    /// canonical project root so concurrent tasks in the same project share
    /// one instance instead of holding 4× copies of the parser state.
    pub workspace_services: Arc<WorkspaceRegistry>,
    /// Long-lived runtime for agent turns. Turn threads `block_on` this shared
    /// runtime instead of a per-turn `Runtime::new()` so tasks spawned during a
    /// turn (sub-agents, event forwarders) survive the end of the turn that
    /// spawned them — required for the host-level sub-agent park/auto-resume.
    pub agent_runtime: Arc<AgentRuntime>,
}

/// The shared agent runtime. Dropping a plain `Runtime` panics inside async
/// code, and the last `AppState` reference can be released there (request
/// handlers, `#[tokio::test]`) — so shut down without blocking instead.
pub struct AgentRuntime(Option<tokio::runtime::Runtime>);

impl AgentRuntime {
    /// Wrap a built runtime.
    pub fn new(rt: tokio::runtime::Runtime) -> Self {
        Self(Some(rt))
    }
}

impl std::ops::Deref for AgentRuntime {
    type Target = tokio::runtime::Runtime;

    #[allow(clippy::expect_used)] // only None after Drop
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("agent runtime used after shutdown")
    }
}

impl Drop for AgentRuntime {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

/// Per-project pair: the synchronous tracker API + its background sweep worker.
/// Both are `Arc`-cloned into the `ToolContext` for each turn.
///
/// `_watcher` is held here purely to keep the OS-level FS watch alive for
/// the lifetime of the project — dropping it stops the watcher and cuts
/// off events to the accumulator. The field is intentionally unread; the
/// accumulator owns the connection to the file history. `None` when watcher
/// registration failed (e.g. Linux inotify limit exceeded) — the sweep
/// transparently falls back to full walks in that case.
#[derive(Clone)]
pub struct FileHistoryHandle {
    pub history: Arc<FileHistory>,
    pub sweep: Arc<SweepWorker>,
    pub _watcher: Option<Arc<FileWatcher>>,
}

impl AppState {
    #[allow(clippy::expect_used)] // no agent runtime = app cannot start
    pub fn new(db: Database) -> Self {
        let agent = Arc::new(Mutex::new(AgentState::new()));
        let db_read = (db.path() != std::path::Path::new(":memory:"))
            .then(|| Arc::new(rustic_db::ReadPool::new(db.path(), 4)));
        Self {
            workspace: Mutex::new(Workspace::new()),
            buffers: Mutex::new(HashMap::new()),
            highlighters: Mutex::new(HashMap::new()),
            terminal_manager: Mutex::new(TerminalManager::new()),
            agent,
            db: Arc::new(Mutex::new(db)),
            db_read,
            git_token: Mutex::new(None),
            task_costs: Arc::new(Mutex::new(HashMap::new())),
            file_lock: FileLockRegistry::new(),
            subagent_registry: SubagentRegistry::new(),
            file_watcher: Mutex::new(FileWatcherManager::new()),
            agent_terminal_exits: Arc::new(Mutex::new(HashMap::new())),
            file_history_registry: Arc::new(Mutex::new(HashMap::new())),
            active_search_id: Arc::new(AtomicU64::new(0)),
            workspace_services: Arc::new(WorkspaceRegistry::new()),
            agent_runtime: Arc::new(AgentRuntime::new(
                tokio::runtime::Builder::new_multi_thread()
                    .enable_all()
                    .thread_name("agent-runtime")
                    .build()
                    .expect("failed to build shared agent runtime"),
            )),
        }
    }

    /// Run a read-only DB closure on a pooled reader, falling back to the writer lock when no pool is available.
    pub fn read_db<R>(&self, f: impl FnOnce(&Database) -> R) -> R {
        if let Some(pool) = &self.db_read {
            if let Ok(reader) = pool.checkout() {
                return f(&reader);
            }
        }
        let db = crate::sync_ext::MutexExt::lock_safe(&*self.db);
        f(&db)
    }
}
