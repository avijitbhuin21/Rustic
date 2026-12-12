pub mod ask_user_broker;
pub mod ceiling_broker;
pub mod condense;
pub mod cost;
pub mod executor;
pub mod file_lock;
pub mod goal;
pub mod hub_broker;
pub mod peer_broker;
pub mod permission_broker;
pub mod permissions;
pub mod repair;
pub mod retry_now;
pub mod subagent;
pub mod terminal_broker;
pub mod tool_search;
pub mod user_inbox;

use crate::provider::Message;
use crate::task::cost::TaskCost;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::Sender;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Preparing,
    Running,
    Completed,
    Failed,
    Cancelled,
    /// The turn ended while sub-agents are still running. The host parks the
    /// task and auto-resumes it when a child completes, fails, or escalates.
    WaitingOnSubagents,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskInfo {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub status: TaskStatus,
    pub provider_type: String,
    pub model: String,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// Reasoning-effort tier last used with this task ('off'..'max'); None
    /// for tasks that never recorded one.
    #[serde(default)]
    pub thinking_tier: Option<String>,
    /// Sticky-note pin — pinned tasks stay at the top of the task tree.
    #[serde(default)]
    pub pinned: bool,
    /// Active /goal completion condition; `None` when no goal is set.
    #[serde(default)]
    pub goal: Option<String>,
    /// Extra turns the /goal loop has forced so far.
    #[serde(default)]
    pub goal_turns: u32,
    /// `"blocked"` while the worker has reported it cannot go on.
    #[serde(default)]
    pub goal_status: Option<String>,
    /// The reason that came with `goal_status`.
    #[serde(default)]
    pub goal_reason: Option<String>,
    /// Hub ("All projects") task that spawned this one; `None` when user-started.
    #[serde(default)]
    pub origin_task_id: Option<String>,
}

/// An `ask_user` call captured instead of executed because the host asked the
/// executor to *suspend* the turn on user questions (see
/// `ToolContext::ask_user_suspend`). The assistant message ending in this
/// tool_use is already persisted; the host resumes the task later by appending
/// a `tool_result` for `tool_use_id` carrying the user's answer (e.g. a GitHub
/// issue-comment reply) and re-running the executor.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SuspendedAskUser {
    pub tool_use_id: String,
    /// The `questions` array from the tool call, verbatim.
    pub questions: serde_json::Value,
}

/// Describes which operation is requesting user approval.
#[derive(Debug, Clone)]
pub enum PermissionOp {
    WriteFile(String),  // path
    CreateFile(String), // path
    RunCommand(String), // command string
    SensitiveFile {
        path: String,
        tier: u8,
        reason: String,
    },
    /// Agent-initiated extension change (install/uninstall of a skill,
    /// workflow, or MCP server). Always prompts — never session-allowlisted —
    /// and prompts even in FullAuto for external/global installs and MCP
    /// servers (the tool decides when to raise it).
    ExtensionChange {
        /// "install" | "uninstall"
        action: String,
        /// "skill" | "workflow" | "mcp_server"
        kind: String,
        name: String,
        /// Full content / config preview shown untruncated-enough to audit.
        preview: String,
    },
    /// Call to an MCP tool its server does not mark read-only (send a
    /// message, deploy, delete, …). Prompted in every mode but FullAuto.
    McpTool {
        tool: String,
        /// Id of the server the call is routed to, when known.
        server: Option<String>,
        /// The call's arguments as pretty JSON, shown in full.
        arguments: String,
    },
    /// The all-projects agent wants to start a task in a project or create a
    /// project. Prompted in Ask/Auto-edit, skipped in FullAuto, except
    /// remove/rename which always prompt.
    HubAction {
        /// "spawn_task" | "create_project" | "remove_project" | "rename_project"
        action: String,
        /// One-line summary for the card title.
        summary: String,
        /// Full detail (project, prompt) shown untruncated.
        detail: String,
    },
}

impl PermissionOp {
    /// Returns (operation_type, human-readable description, short preview).
    pub fn describe(&self) -> (String, String, Option<String>) {
        match self {
            PermissionOp::WriteFile(path) => {
                ("write_file".into(), format!("Write: {}", path), None)
            }
            PermissionOp::CreateFile(path) => {
                ("create_file".into(), format!("Create: {}", path), None)
            }
            PermissionOp::RunCommand(cmd) => {
                // SECURITY: Show the full command, untruncated, in the approval
                // preview. A previous version cut to 80 chars which let prompt
                // injection hide malicious tails after a benign prefix.
                (
                    "run_command".into(),
                    "Run command".into(),
                    Some(cmd.clone()),
                )
            }
            PermissionOp::SensitiveFile { path, tier, reason } => {
                let op_type = format!("sensitive_file_tier{}", tier);
                let description = format!("Sensitive file access: {}", path);
                let preview = Some(reason.clone());
                (op_type, description, preview)
            }
            PermissionOp::ExtensionChange {
                action,
                kind,
                name,
                preview,
            } => (
                format!("{}_{}", action, kind),
                format!(
                    "{} {}: {}",
                    match action.as_str() {
                        "uninstall" => "Uninstall",
                        "download" => "Download",
                        _ => "Install",
                    },
                    kind.replace('_', " "),
                    name
                ),
                Some(preview.clone()),
            ),
            // The operation string is per tool, so "always allow" in the
            // prompt covers that one tool and nothing else.
            PermissionOp::McpTool {
                tool,
                server,
                arguments,
            } => (
                format!("mcp:{tool}"),
                match server {
                    Some(server) => format!("Call MCP tool {tool} on server {server}"),
                    None => format!("Call MCP tool {tool}"),
                },
                Some(arguments.clone()),
            ),
            PermissionOp::HubAction {
                action,
                summary,
                detail,
            } => (
                format!("hub:{action}"),
                summary.clone(),
                Some(detail.clone()),
            ),
        }
    }
}

/// Events emitted during task execution for real-time UI updates.
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)] // public event API matched across hosts; boxing would ripple everywhere
pub enum TaskEvent {
    /// The provider stream has been silent for `silent_ms` (well below the
    /// hard stall abort). Purely informational — lets the UI say "provider is
    /// slow to respond" instead of looking frozen.
    StreamSlow {
        task_id: String,
        silent_ms: u64,
    },
    /// The provider rejected a request parameter with a deterministic 400 and
    /// the executor retried without it. Hosts persist `overrides` as the
    /// model's `request_params` so the next run never hits the error again.
    /// Mid-run user messages (from `user_inbox`) were appended to history.
    /// `ids` are the frontend queue ids so the UI can turn its queued chips
    /// into real user messages.
    UserMessagesInjected {
        task_id: String,
        ids: Vec<String>,
    },
    ModelParamLearned {
        task_id: String,
        model: String,
        param: String,
        action: String,
        overrides: crate::config::RequestParamOverrides,
    },
    TextDelta {
        task_id: String,
        text: String,
    },
    ThinkingDelta {
        task_id: String,
        text: String,
    },
    /// Name + id known, args pending. Frontend shows spinner; followed by
    /// `ToolUseInputDelta*`, `ToolUseStop`, then `ToolUse` before execution.
    ToolUseStart {
        task_id: String,
        tool_use_id: String,
        tool_name: String,
    },
    /// A fragment of the tool's input JSON. Concatenate raw on the frontend.
    ToolUseInputDelta {
        task_id: String,
        tool_use_id: String,
        partial_json: String,
    },
    /// Input finalized; execution starts shortly after via `ToolUse`.
    ToolUseStop {
        task_id: String,
        tool_use_id: String,
    },
    ToolUse {
        task_id: String,
        tool_use_id: String,
        tool_name: String,
        tool_input: serde_json::Value,
    },
    ToolResult {
        task_id: String,
        tool_use_id: String,
        output: String,
        is_error: bool,
    },
    StatusChange {
        task_id: String,
        status: TaskStatus,
    },
    MessageComplete {
        task_id: String,
        message: Message,
    },
    TaskComplete {
        task_id: String,
        /// Always `None`; kept for persisted-history compat with old `complete_task` summaries.
        summary: Option<String>,
    },
    /// Emitted when a tool needs user approval (ManualEdit mode).
    PermissionRequest {
        task_id: String,
        request_id: String,
        operation: String,       // e.g. "write_file"
        description: String,     // e.g. "Write: src/auth.rs"
        preview: Option<String>, // e.g. first line of command
    },
    /// Emitted after every provider call with accumulated cost for this task.
    CostUpdate {
        task_id: String,
        cost: TaskCost,
    },
    /// Emitted when the agent writes to .rustic/memory.md.
    MemoryUpdated {
        task_id: String,
    },
    /// Emitted when the main model spawns a sub-agent.
    SubagentSpawned {
        task_id: String,
        agent_id: String,
        model: String,
        prompt: String,
        name: String,
    },
    /// Emitted when a sub-agent completes successfully. `model` carries the
    /// resolved model the sub-agent actually ran on (intelligent / fast tier),
    /// so the completion card stays correctly labelled even if the original
    /// `SubagentSpawned` event was missed (race with first paint, task
    /// reload, etc.).
    SubagentCompleted {
        task_id: String,
        agent_id: String,
        model: String,
        summary: String,
    },
    /// Emitted when a sub-agent fails.
    SubagentFailed {
        task_id: String,
        agent_id: String,
        error: String,
    },
    /// Text streaming from a sub-agent (agent_id identifies which one).
    SubagentTextDelta {
        task_id: String,
        agent_id: String,
        text: String,
    },
    /// Extended-thinking streaming from a sub-agent. Carried on a separate
    /// channel from `SubagentTextDelta` because the coalescer concatenates
    /// per-event strings — interleaving `[thinking]`-prefixed deltas with
    /// plain text deltas would lose the boundary markers entirely.
    SubagentThinkingDelta {
        task_id: String,
        agent_id: String,
        text: String,
    },
    /// Cost update from a sub-agent (forwarded from child executor).
    SubagentCostUpdate {
        task_id: String,
        agent_id: String,
        cost: TaskCost,
    },
    /// Tool use emitted by a sub-agent (forwarded so the frontend can render a tool card).
    SubagentToolUse {
        task_id: String,
        agent_id: String,
        tool_name: String,
        tool_use_id: String,
        input: serde_json::Value,
    },
    /// Tool result emitted by a sub-agent (forwarded so the frontend can show the result card).
    SubagentToolResult {
        task_id: String,
        agent_id: String,
        tool_use_id: String,
        content: String,
        is_error: bool,
    },
    /// Emitted when the agent updates its todo list.
    TodoUpdated {
        task_id: String,
        todos: Vec<TodoItem>,
    },
    /// Emitted by the /goal loop at turn boundaries. `status` is one of
    /// "continuing" (no completion claim — re-arming another turn),
    /// "evaluating" (claim found, evaluator running), "unmet" (claim
    /// rejected; `reason` says what's missing), "met" (goal confirmed — the
    /// loop ends and the goal clears), or "error" (evaluator failed; the
    /// loop stops with the goal left active for a manual retry).
    GoalUpdate {
        task_id: String,
        status: String,
        condition: String,
        turns: u32,
        reason: Option<String>,
    },
    /// Emitted during tool execution to report intermediate progress.
    ToolProgress {
        task_id: String,
        tool_use_id: String,
        progress_text: String,
    },
    /// Emitted when context condensing starts (an API call to summarize the conversation).
    /// Carries the token estimate that tripped the threshold so the UI can
    /// show WHY compaction fired (and sync its context meter to it).
    ContextCondenseStarted {
        task_id: String,
        estimated_tokens: u32,
        threshold: u32,
    },
    /// Emitted when context condensing completes.
    ContextCondenseCompleted {
        task_id: String,
        original_messages: u32,
        condensed_to: u32,
    },
    /// Emitted by the changed-files tracker when one or more paths are
    /// recorded into the snapshot for the current user message. `paths` are
    /// project-relative (forward slashes). `kind` distinguishes the tool that
    /// produced the change so the UI can icon it differently.
    FileTracked {
        task_id: String,
        message_id: String,
        kind: FileTrackedKind,
        paths: Vec<String>,
    },
    /// Emitted after every provider call with the raw token counts for THIS request.
    /// Separate from CostUpdate (which is cumulative). Used for per-request visibility
    /// and for accumulating per-user-turn cost in the UI.
    RequestUsage {
        task_id: String,
        input_tokens: u32,
        output_tokens: u32,
        cache_read_tokens: u32,
        cache_write_tokens: u32,
        /// USD cost of this single request (computed with the current model's prices).
        cost_usd: f64,
        /// The active model's total context window in tokens (0 when unknown).
        context_window: u32,
        /// Input-token count at which auto-condense will trigger (0 when unknown).
        condense_threshold: u32,
    },
    /// P0.1: the provider call failed with a transient/stream error and we
    /// are about to retry. Fires before the backoff sleep so the UI can show
    /// "retrying in <waiting_ms>" instead of leaving the user staring at a
    /// frozen spinner. `attempt` is 1-indexed (so attempt=2 means "first
    /// retry"); after `attempt = max_attempts` fails, the executor surfaces
    /// the underlying error instead of firing another StreamRetry.
    ///
    /// `error` carries a short human-readable cause so the UI can render
    /// "Rate limit exceeded, retrying in 60s" instead of just a spinner.
    /// `None` is reserved for non-error retries (e.g. stream stalled with
    /// no upstream HTTP status).
    StreamRetry {
        task_id: String,
        attempt: u32,
        max_attempts: u32,
        waiting_ms: u32,
        error: Option<String>,
    },
    /// P0.2: the `ask_user` tool fired and is waiting on the user's
    /// answers. `questions` is the JSON array the agent passed to the
    /// tool (each entry has `id`, `text`, `kind`, optional `options`).
    /// The frontend renders a tabbed dialog and replies via the
    /// `respond_to_ask_user` Tauri command, which routes back to the
    /// `AskUserBroker` to unblock the awaiting tool.
    AskUserRequest {
        task_id: String,
        request_id: String,
        questions: serde_json::Value,
    },
    /// A pending `ask_user` request stopped waiting without an answer (the
    /// run was cancelled / interrupted). The UI closes that question card.
    AskUserCancelled {
        task_id: String,
        request_id: String,
    },
    /// P0.4 fix #4: the daily-cost ceiling has been hit at the top of a new
    /// turn. The task is parked on the [`CeilingBroker`]; the frontend
    /// renders a modal with "Raise ceiling to …" + "Stop task" and replies
    /// via `respond_to_ceiling_breach`. Without this, the executor's only
    /// option was to hard-fail the task — the user had to dig into Settings
    /// and re-send the message to retry.
    CeilingBreached {
        task_id: String,
        request_id: String,
        ceiling_cents: u64,
        spent_cents: u64,
    },
    /// A Claude Fable 5-class safety classifier declined the request
    /// (`stop_reason: "refusal"`). The task is left idle at its current turn;
    /// the frontend renders a dialog offering to retry on a fallback model
    /// (e.g. Claude Opus 4.8). `category` is the classifier that fired when the
    /// API reports it (e.g. "cyber", "bio"), otherwise `None`.
    Refusal {
        task_id: String,
        model: String,
        category: Option<String>,
        fallback_model: Option<String>,
    },
}

/// Source of a `FileTracked` event — drives the UI icon for the changed-files panel.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FileTrackedKind {
    /// File captured by an edit tool BEFORE its mutation (create / edit / patch).
    EditTool,
    /// File detected post-bash by the sweep worker.
    BashSweep,
}

/// A single item in the agent's todo list.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: String, // "pending", "in_progress", "completed"
    /// Items sharing a label are independent of each other and may be worked on together.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

impl TodoItem {
    /// Render this item as one numbered checklist line (`index` is 0-based).
    pub fn line(&self, index: usize) -> String {
        match &self.group {
            Some(g) => format!(
                "{}. [{}] {} (group: {})",
                index + 1,
                self.status,
                self.content,
                g
            ),
            None => format!("{}. [{}] {}", index + 1, self.status, self.content),
        }
    }

    /// Normalise a model-supplied group label: trimmed, `None` when blank.
    pub fn parse_group(value: Option<&serde_json::Value>) -> Option<String> {
        value
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .map(str::to_string)
    }
}

/// Bounded sender for TaskEvent. Used to be `UnboundedSender`, but that let
/// the queue grow without limit when the consumer (Tauri event emitter →
/// frontend) was slower than the producer (streaming token deltas, parallel
/// tool results). A 16K capacity cap is generous enough that overflow only
/// occurs when the frontend is genuinely stalled; sites use `try_send` and
/// drop the event in that case (better than OOM).
///
/// Recommended capacity when constructing the channel: `EVENT_CHANNEL_CAP`.
pub type EventTx = Sender<TaskEvent>;

pub const EVENT_CHANNEL_CAP: usize = 16384;
