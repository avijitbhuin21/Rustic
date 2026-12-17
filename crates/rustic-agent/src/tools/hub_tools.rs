//! Tools for the all-projects ("Rustic-Agent" hub) agent: see every project,
//! create projects, and spawn / watch / nudge / stop tasks inside them.
//!
//! Registered for every task but stripped from the pool unless the context
//! carries a `hub_agents` broker, which hosts set only for hub tasks.

use crate::provider::ToolDef;
use crate::task::hub_broker::{
    ChatSearchHit, ChatSearchRequest, ChatTranscriptPage, HubProject, HubTask, ReadChatRequest,
    SpawnTaskRequest,
};
use crate::task::permissions::PermissionLevel;
use crate::tools::{ToolContext, ToolOutput};
use anyhow::Result;
use serde_json::{json, Value};

/// Every hub tool name; the executor strips these when no broker is wired.
pub const HUB_TOOL_NAMES: &[&str] = &[
    "list_projects",
    "create_project",
    "add_project",
    "remove_project",
    "rename_project",
    "spawn_task",
    "list_tasks",
    "check_task",
    "search_chats",
    "read_chat",
    "message_task",
    "stop_task",
];

const MAX_PROMPT_CHARS: usize = 20_000;
const MAX_MESSAGE_CHARS: usize = 4_000;

/// Whether `name` is a hub tool.
pub fn handles(name: &str) -> bool {
    HUB_TOOL_NAMES.contains(&name)
}

pub fn definitions() -> Vec<ToolDef> {
    vec![
        ToolDef {
            name: "list_projects".into(),
            description: "List every project registered in Rustic: name, id, absolute root \
                          path, git branch and whether it has uncommitted changes, last task \
                          activity, how many tasks are running there, and the start of its \
                          memory index. Use the root paths with read_file / list_directory / \
                          grep_search / glob to look inside any project (read-only)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "filter": { "type": "string", "description": "Case-insensitive substring of the project name." }
                }
            }),
        },
        ToolDef {
            name: "create_project".into(),
            description: "Create a new project folder and register it in Rustic. By default the \
                          folder goes next to the existing projects. Use this before \
                          `spawn_task` when the work needs a project that doesn't exist yet."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Folder name, no slashes." },
                    "parent": { "type": "string", "description": "Absolute parent folder. Optional." },
                    "git_init": { "type": "boolean", "description": "Run `git init` in the new folder (default true)." }
                },
                "required": ["name"]
            }),
        },
        ToolDef {
            name: "add_project".into(),
            description: "Register an EXISTING folder as a project in Rustic (like the \
                          sidebar's Add project). Use `create_project` for a new folder. A \
                          folder that was removed before comes back with its chat history."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Absolute path of the folder." }
                },
                "required": ["path"]
            }),
        },
        ToolDef {
            name: "remove_project".into(),
            description: "Remove a project from Rustic's workspace. The folder on disk is NOT \
                          touched and its chats are kept: `add_project` with the same path \
                          restores it. Refused while a task is running there. The user is \
                          always asked to approve."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Exact project id or name from `list_projects`." }
                },
                "required": ["project"]
            }),
        },
        ToolDef {
            name: "rename_project".into(),
            description: "Rename a project's folder on disk (same parent folder) and update \
                          Rustic to the new path; the project keeps its id, chats and settings. \
                          Refused while a task is running there. Anything outside Rustic that \
                          points at the old path (scripts, other repos, open terminals) is not \
                          updated. The user is always asked to approve."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Exact project id or name from `list_projects`." },
                    "new_name": { "type": "string", "description": "New folder name, no slashes." }
                },
                "required": ["project", "new_name"]
            }),
        },
        ToolDef {
            name: "spawn_task".into(),
            description:
                "Start a new agent task (a normal chat) inside one project and send it \
                          `prompt` as its first message. The task runs on its own with that \
                          project's memory, rules and file tree, shows up in that project's chat \
                          list with a link back to you, and its edits are undoable there. This is \
                          how you do real work in a project.\n\
                          Write the prompt as a complete brief: the task cannot see your \
                          conversation. Ask it to end with a short summary.\n\
                          You are woken automatically when a child task finishes, fails or needs \
                          the user's input, so end your turn instead of polling. How many of \
                          your children may run at once is capped by a user setting (4 by default)."
                    .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project id or name from `list_projects`." },
                    "prompt": { "type": "string", "description": "Self-contained instructions for the task." },
                    "title": { "type": "string", "description": "Short chat title. Optional." },
                    "model": { "type": "string", "description": "Model id override for a Rustic task. Optional; defaults to the project's default model." },
                    "agent": {
                        "type": "string",
                        "enum": ["rustic", "claude", "codex", "agy"],
                        "description": "Who does the work: a Rustic agent chat (default), or a Claude Code / Codex / Antigravity session in that project. CLI sessions show their terminal in the project's chat list; you see their tool calls and final message, not their todo list."
                    }
                },
                "required": ["project", "prompt"]
            }),
        },
        ToolDef {
            name: "list_tasks".into(),
            description: "List tasks with their status. Without `project`, lists the tasks YOU \
                          spawned; with `project`, lists every task in that project (including \
                          ones the user started)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "project": { "type": "string", "description": "Project id or name. Optional." }
                }
            }),
        },
        ToolDef {
            name: "check_task".into(),
            description: "Check on one task's progress at any time, running or finished: \
                          status, whether it is waiting for the user, its todo checklist (how \
                          many items are done and which one it is on), running sub-agents, files \
                          it has written, its recent tool calls and its latest messages (its \
                          final message once it has finished). Cheap: use it whenever you want \
                          to know how a task is doing, without interrupting it. Pass \
                          `subagent_id` (ids are listed here) to read one of the task's \
                          sub-agents instead: its status and last `tail` activity entries."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "subagent_id": { "type": "string", "description": "One of the task's sub-agents. Optional." },
                    "tail": { "type": "integer", "description": "Activity entries to show for a sub-agent (default 10)." }
                },
                "required": ["task_id"]
            }),
        },
        ToolDef {
            name: "search_chats".into(),
            description: "Find the chat the user is talking about. Searches every chat in every \
                          project, including projects removed from the workspace, Claude Code / \
                          Codex / Antigravity chats and sub-agents: chat titles, project names and \
                          the text of what the user and the agent wrote (not tool output). Returns \
                          the best matches first with excerpts. Pass a few distinctive keywords \
                          from what the user said (names, file names, error text, features); put \
                          exact phrases in \"double quotes\". If nothing fits, try other words or \
                          ask the user. Then use `read_chat` to read a match, and confirm with the \
                          user when more than one chat fits."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Keywords; \"quoted phrases\" match exactly." },
                    "project": { "type": "string", "description": "Only this project (id or name). Optional." },
                    "limit": { "type": "integer", "description": "Most results (default 8, max 20)." }
                },
                "required": ["query"]
            }),
        },
        ToolDef {
            name: "read_chat".into(),
            description: "Read a chat's transcript (read-only), a page of entries at a time: what \
                          the user asked, the agent's replies and the tools it ran. Works on any \
                          chat id from `search_chats` / `list_tasks`, including CLI chats, chats in \
                          removed projects and, with `subagent_id`, a sub-agent's prompt and \
                          output. With `query`, the page centres on the first matching entry and \
                          lists where the other matches are; otherwise use `offset` to page."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "chat_id": { "type": "string" },
                    "subagent_id": { "type": "string", "description": "Read this sub-agent of the chat. Optional." },
                    "query": { "type": "string", "description": "Jump to entries matching these keywords. Optional." },
                    "offset": { "type": "integer", "description": "First entry to show, 0-based (default: the last page)." },
                    "limit": { "type": "integer", "description": "Entries per page (default 30, max 80)." }
                },
                "required": ["chat_id"]
            }),
        },
        ToolDef {
            name: "message_task".into(),
            description: "Send a message to a task: a correction, a follow-up job, or an answer \
                          to what it asked. Any Rustic chat works, including one the user started \
                          that you found with `search_chats`. A running task is interrupted (its in-flight reply is \
                          cancelled, its history kept) and acts on the message next; an idle task \
                          starts a new turn. Send one clear, complete message. With \
                          `subagent_id`, the message goes to that sub-agent of the task instead \
                          (it answers a question the sub-agent escalated, or is read at its next \
                          turn) and the task itself is not interrupted."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "message": { "type": "string" },
                    "subagent_id": { "type": "string", "description": "Send to this sub-agent of the task. Optional." }
                },
                "required": ["task_id", "message"]
            }),
        },
        ToolDef {
            name: "stop_task".into(),
            description: "Stop a running task. Its conversation and edits are kept; \
                          `message_task` can start it again later. With `subagent_id`, stops \
                          only that sub-agent of the task; the task gets its result as usual."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "task_id": { "type": "string" },
                    "subagent_id": { "type": "string", "description": "Stop only this sub-agent of the task. Optional." },
                    "reason": { "type": "string", "description": "Why, shown to the sub-agent. Optional." }
                },
                "required": ["task_id"]
            }),
        },
    ]
}

/// Plain-text tool result.
fn ok(content: String) -> ToolOutput {
    ToolOutput {
        content,
        is_error: false,
        attachments: Vec::new(),
    }
}

/// Error tool result with the `HUB_ERROR` prefix.
fn err(content: impl std::fmt::Display) -> ToolOutput {
    ToolOutput {
        content: format!("HUB_ERROR: {}", content),
        is_error: true,
        attachments: Vec::new(),
    }
}

/// Non-empty trimmed string argument.
fn arg<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params[key]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Whether `name` is a single folder name (no separators, not `.` / `..`).
fn is_plain_folder_name(name: &str) -> bool {
    !name.contains(['/', '\\']) && name != "." && name != ".."
}

pub async fn execute(name: &str, params: Value, context: &ToolContext) -> Result<ToolOutput> {
    let Some(hub) = context.hub_agents.clone() else {
        return Ok(err(format!(
            "`{}` is only available to the all-projects agent (the \"All\" entry in the project picker).",
            name
        )));
    };
    let out = match name {
        "list_projects" => {
            let filter = arg(&params, "filter").map(str::to_lowercase);
            let projects: Vec<HubProject> = hub
                .list_projects()
                .into_iter()
                .filter(|p| {
                    filter
                        .as_deref()
                        .map(|f| p.name.to_lowercase().contains(f))
                        .unwrap_or(true)
                })
                .collect();
            if projects.is_empty() {
                ok("No projects match.".into())
            } else {
                ok(render_projects(&projects))
            }
        }
        "create_project" => {
            let Some(pname) = arg(&params, "name") else {
                return Ok(err("`name` is required."));
            };
            if !is_plain_folder_name(pname) {
                return Ok(err("`name` must be a plain folder name."));
            }
            let parent = arg(&params, "parent");
            let git_init = params["git_init"].as_bool().unwrap_or(true);
            let detail = format!(
                "Folder: {}\nParent: {}\ngit init: {}",
                pname,
                parent.unwrap_or("(next to the existing projects)"),
                git_init
            );
            if let Some(denied) = gate(
                context,
                "create_project",
                &format!("Create project {}", pname),
                &detail,
            )
            .await
            {
                return Ok(denied);
            }
            match hub.create_project(pname, parent, git_init) {
                Ok(p) => ok(format!(
                    "Created project \"{}\" (id {}) at {}.",
                    p.name, p.id, p.root_path
                )),
                Err(e) => err(e),
            }
        }
        "add_project" => {
            let Some(path) = arg(&params, "path") else {
                return Ok(err("`path` is required."));
            };
            if !std::path::Path::new(path).is_absolute() {
                return Ok(err("`path` must be absolute."));
            }
            if context.permissions() == PermissionLevel::Chat {
                return Ok(err(
                    "`add_project` is not allowed in Chat mode. Tell the user which folder to add.",
                ));
            }
            match hub.add_project(path) {
                Ok(p) => ok(format!(
                    "Project \"{}\" (id {}) is in the workspace at {}.",
                    p.name, p.id, p.root_path
                )),
                Err(e) => err(e),
            }
        }
        "remove_project" => {
            let Some(project) = arg(&params, "project") else {
                return Ok(err("`project` is required."));
            };
            let detail = format!(
                "Project: {}\n\nThe folder stays on disk and its chats are kept; adding the \
                 folder again restores it.",
                project
            );
            if let Some(denied) = gate_always(
                context,
                "remove_project",
                &format!("Remove project {} from the workspace", project),
                &detail,
            )
            .await
            {
                return Ok(denied);
            }
            match hub.remove_project(project) {
                Ok(p) => ok(format!(
                    "Removed project \"{}\" (id {}) from the workspace. Its folder {} is \
                     untouched; `add_project` with that path restores it.",
                    p.name, p.id, p.root_path
                )),
                Err(e) => err(e),
            }
        }
        "rename_project" => {
            let (Some(project), Some(new_name)) =
                (arg(&params, "project"), arg(&params, "new_name"))
            else {
                return Ok(err("`project` and `new_name` are required."));
            };
            if !is_plain_folder_name(new_name) {
                return Ok(err("`new_name` must be a plain folder name."));
            }
            let detail = format!(
                "Project: {}\nNew folder name: {}\n\nThe folder is renamed on disk. Anything \
                 outside Rustic that uses the old path is not updated.",
                project, new_name
            );
            if let Some(denied) = gate_always(
                context,
                "rename_project",
                &format!("Rename project {} to {}", project, new_name),
                &detail,
            )
            .await
            {
                return Ok(denied);
            }
            match hub.rename_project(project, new_name) {
                Ok(p) => ok(format!(
                    "Renamed the project to \"{}\" (id {}); it now lives at {}.",
                    p.name, p.id, p.root_path
                )),
                Err(e) => err(e),
            }
        }
        "spawn_task" => {
            let (Some(project), Some(prompt)) = (arg(&params, "project"), arg(&params, "prompt"))
            else {
                return Ok(err("`project` and `prompt` are required."));
            };
            if prompt.chars().count() > MAX_PROMPT_CHARS {
                return Ok(err(format!(
                    "prompt is over {} characters.",
                    MAX_PROMPT_CHARS
                )));
            }
            let req = SpawnTaskRequest {
                project: project.to_string(),
                prompt: prompt.to_string(),
                model: arg(&params, "model").map(str::to_string),
                title: arg(&params, "title").map(str::to_string),
                agent: arg(&params, "agent").map(str::to_string),
            };
            let who = req.agent.as_deref().unwrap_or("rustic");
            let detail = format!("Project: {}\nAgent: {}\n\n{}", project, who, prompt);
            if let Some(denied) = gate(
                context,
                "spawn_task",
                &format!("Start a task in {}", project),
                &detail,
            )
            .await
            {
                return Ok(denied);
            }
            match hub.spawn_task(&context.task_id, &req) {
                Ok(t) => ok(format!(
                    "Started task {} \"{}\" in {} ({}). It is working now; you will be woken \
                     when it finishes, fails or needs input, so end your turn unless you have \
                     other work to start.",
                    t.task_id, t.title, t.project_name, t.model
                )),
                Err(e) => err(e),
            }
        }
        "list_tasks" => match hub.list_tasks(&context.task_id, arg(&params, "project")) {
            Ok(tasks) if tasks.is_empty() => ok("No tasks.".into()),
            Ok(tasks) => ok(render_tasks(&tasks)),
            Err(e) => err(e),
        },
        "check_task" => {
            let Some(task_id) = arg(&params, "task_id") else {
                return Ok(err("`task_id` is required."));
            };
            if let Some(agent_id) = arg(&params, "subagent_id") {
                if let Err(e) = hub.check_task(task_id) {
                    return Ok(err(e));
                }
                let tail = params["tail"].as_u64().filter(|n| *n > 0).unwrap_or(10) as usize;
                let out = crate::tools::subagent_tools::render_subagent_check(
                    &context.subagent_registry,
                    task_id,
                    agent_id,
                    tail,
                    &format!(
                        "under task {} (`check_task` lists its sub-agents).",
                        task_id
                    ),
                );
                return Ok(if out.is_error { err(out.content) } else { out });
            }
            match hub.check_task(task_id) {
                Ok(d) => {
                    let mut s = render_task_line(&d.task);
                    let a = &d.activity;
                    if !d.todos.is_empty() {
                        let done = d.todos.iter().filter(|t| t.status == "completed").count();
                        s.push_str(&format!(
                            "\n  progress: {}/{} todo items done",
                            done,
                            d.todos.len()
                        ));
                        for (i, t) in d.todos.iter().enumerate() {
                            s.push_str(&format!("\n    {}", t.line(i)));
                        }
                    } else {
                        s.push_str("\n  progress: (no todo list — judge from the activity below)");
                    }
                    let mut subs = context.subagent_registry.all_for_task(task_id);
                    if !subs.is_empty() {
                        use crate::task::subagent::SubagentStatus;
                        subs.sort_by(|x, y| x.agent_id.cmp(&y.agent_id));
                        s.push_str("\n  sub-agents (`check_task` with `subagent_id` reads one):");
                        for e in &subs {
                            let st = match e.status {
                                SubagentStatus::Running => "running",
                                SubagentStatus::Completed => "completed",
                                SubagentStatus::Failed => "failed",
                            };
                            s.push_str(&format!("\n    · {} [{}]", e.agent_id, st));
                            if let Some(la) = &e.last_action {
                                s.push_str(&format!(" last={}", la));
                            }
                        }
                    } else if a.running_subagents > 0 {
                        s.push_str(&format!("\n  running sub-agents: {}", a.running_subagents));
                    }
                    if let Some(g) = &a.goal {
                        s.push_str(&format!("\n  goal: {}", g));
                    }
                    if a.written_paths.is_empty() {
                        s.push_str("\n  written: (nothing)");
                    } else {
                        s.push_str(&format!("\n  written: {}", a.written_paths.join(", ")));
                    }
                    if !a.recent_tool_calls.is_empty() {
                        s.push_str("\n  recent tool calls:");
                        for c in &a.recent_tool_calls {
                            s.push_str(&format!("\n    · {} {}", c.name, c.summary));
                        }
                    }
                    if !a.recent_messages.is_empty() {
                        s.push_str("\n  latest messages:");
                        for m in &a.recent_messages {
                            s.push_str(&format!("\n    \"{}\"", m));
                        }
                    }
                    ok(s)
                }
                Err(e) => err(e),
            }
        }
        "search_chats" => {
            let Some(query) = arg(&params, "query") else {
                return Ok(err("`query` is required."));
            };
            if crate::task::hub_broker::parse_search_terms(query).is_empty() {
                return Ok(err("`query` has no usable keywords."));
            }
            let limit = params["limit"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
            let req = ChatSearchRequest {
                hub_task_id: context.task_id.clone(),
                query: query.to_string(),
                project: arg(&params, "project").map(str::to_string),
                limit,
            };
            let searcher = hub.clone();
            let found = tokio::task::spawn_blocking(move || searcher.search_chats(&req))
                .await
                .unwrap_or_else(|e| Err(format!("chat search stopped: {e}")));
            match found {
                Ok(hits) => ok(render_chat_hits(query, &hits)),
                Err(e) => err(e),
            }
        }
        "read_chat" => {
            let Some(chat_id) = arg(&params, "chat_id") else {
                return Ok(err("`chat_id` is required."));
            };
            let req = ReadChatRequest {
                chat_id: chat_id.to_string(),
                subagent_id: arg(&params, "subagent_id").map(str::to_string),
                offset: params["offset"].as_u64().map(|n| n as usize),
                limit: params["limit"].as_u64().unwrap_or(30).clamp(1, 80) as usize,
                query: arg(&params, "query").map(str::to_string),
            };
            let reader = hub.clone();
            let query = req.query.clone();
            let page = tokio::task::spawn_blocking(move || reader.read_chat(&req))
                .await
                .unwrap_or_else(|e| Err(format!("reading the chat stopped: {e}")));
            match page {
                Ok(page) => ok(render_chat_page(&page, query.as_deref())),
                Err(e) => err(e),
            }
        }
        "message_task" => {
            let (Some(task_id), Some(message)) = (arg(&params, "task_id"), arg(&params, "message"))
            else {
                return Ok(err("`task_id` and `message` are required."));
            };
            if task_id == context.task_id {
                return Ok(err("that is your own task id."));
            }
            if message.chars().count() > MAX_MESSAGE_CHARS {
                return Ok(err(format!(
                    "message is over {} characters.",
                    MAX_MESSAGE_CHARS
                )));
            }
            if context.permissions() == PermissionLevel::Chat {
                return Ok(err(
                    "this task is in Chat mode, which cannot drive other tasks.",
                ));
            }
            if let Some(agent_id) = arg(&params, "subagent_id") {
                if let Err(e) = hub.check_task(task_id) {
                    return Ok(err(e));
                }
                let out = crate::tools::subagent_tools::deliver_to_subagent(
                    &context.subagent_registry,
                    task_id,
                    agent_id,
                    message,
                );
                return Ok(if out.is_error { err(out.content) } else { out });
            }
            match hub.message_task(&context.task_id, task_id, message) {
                Ok(()) => ok(format!(
                    "Delivered to task {}. It will act on it next; you are woken when it \
                     finishes.",
                    task_id
                )),
                Err(e) => err(e),
            }
        }
        "stop_task" => {
            let Some(task_id) = arg(&params, "task_id") else {
                return Ok(err("`task_id` is required."));
            };
            if let Some(agent_id) = arg(&params, "subagent_id") {
                if let Err(e) = hub.check_task(task_id) {
                    return Ok(err(e));
                }
                let out = crate::tools::subagent_tools::stop_one_subagent(
                    &context.subagent_registry,
                    task_id,
                    agent_id,
                    arg(&params, "reason").unwrap_or(""),
                );
                return Ok(if out.is_error { err(out.content) } else { out });
            }
            match hub.stop_task(task_id) {
                Ok(()) => ok(format!("Stopped task {}.", task_id)),
                Err(e) => err(e),
            }
        }
        _ => err(format!("unknown hub tool `{}`", name)),
    };
    Ok(out)
}

/// Approval gate for actions that start work: refused in Chat, free in
/// FullAuto, prompted otherwise. Returns the refusal, or `None` to proceed.
async fn gate(
    context: &ToolContext,
    action: &str,
    summary: &str,
    detail: &str,
) -> Option<ToolOutput> {
    if context.permissions() == PermissionLevel::FullAuto {
        return None;
    }
    gate_always(context, action, summary, detail).await
}

/// Approval gate that prompts in every mode except Chat, where it refuses.
async fn gate_always(
    context: &ToolContext,
    action: &str,
    summary: &str,
    detail: &str,
) -> Option<ToolOutput> {
    match context.permissions() {
        PermissionLevel::Chat => Some(err(format!(
            "`{}` is not allowed in Chat mode. Tell the user what you want to do so they can \
             switch modes.",
            action
        ))),
        PermissionLevel::FullAuto | PermissionLevel::ManualEdit | PermissionLevel::AutoEdit => {
            let approved = context
                .permission_broker
                .request(
                    &context.event_tx,
                    &context.task_id,
                    crate::task::PermissionOp::HubAction {
                        action: action.to_string(),
                        summary: summary.to_string(),
                        detail: detail.to_string(),
                    },
                )
                .await;
            if approved {
                None
            } else {
                Some(err(format!(
                    "`{}` was not approved by the user. Do not retry it.",
                    action
                )))
            }
        }
    }
}

/// Render the project roster.
pub fn render_projects(projects: &[HubProject]) -> String {
    let mut s = format!("{} project(s):\n", projects.len());
    for p in projects {
        s.push_str(&format!(
            "\n── {} (id {})\n   path: {}\n",
            p.name, p.id, p.root_path
        ));
        match (&p.git_branch, p.git_dirty) {
            (Some(b), Some(true)) => s.push_str(&format!("   git: {} (uncommitted changes)\n", b)),
            (Some(b), _) => s.push_str(&format!("   git: {}\n", b)),
            _ => s.push_str("   git: (not a repository)\n"),
        }
        if let Some(t) = &p.last_activity {
            s.push_str(&format!("   last task activity: {}\n", t));
        }
        if p.active_tasks > 0 {
            s.push_str(&format!("   running tasks: {}\n", p.active_tasks));
        }
        if let Some(m) = &p.memory_excerpt {
            s.push_str(&format!("   memory: {}\n", m));
        }
    }
    s
}

/// One-line task summary.
fn render_task_line(t: &HubTask) -> String {
    let who = if t.agent == "rustic" {
        String::new()
    } else {
        format!(" [{}]", t.agent)
    };
    let mut s = format!(
        "task {}{} — \"{}\" in {} — {}{} — model {} — updated {}",
        t.task_id,
        who,
        t.title,
        t.project_name,
        t.status,
        if t.needs_input {
            " (WAITING FOR THE USER)"
        } else {
            ""
        },
        t.model,
        t.updated_at
    );
    if t.origin_task_id.is_some() {
        s.push_str(" — spawned by the hub");
    }
    s
}

/// Task list rendering.
fn render_tasks(tasks: &[HubTask]) -> String {
    let mut s = format!("{} task(s):\n", tasks.len());
    for t in tasks {
        s.push_str(&format!("\n· {}", render_task_line(t)));
    }
    s
}

/// What to do next with a chat of `kind`, shown under each hit.
fn chat_next_step(kind: &str, archived: bool) -> &'static str {
    match (kind, archived) {
        (_, true) => "its project was removed from the workspace: read it, or `add_project` the folder before continuing it",
        ("rustic", _) => "`read_chat` to read it, `message_task` to continue it",
        ("subagent", _) => "`read_chat` with this subagent_id to read it",
        _ => "`read_chat` to read it; the user continues CLI chats from their chat row",
    }
}

/// `search_chats` result rendering.
fn render_chat_hits(query: &str, hits: &[ChatSearchHit]) -> String {
    if hits.is_empty() {
        return format!(
            "No chats match \"{}\". Try other or fewer keywords (names, file names, error text), \
             or ask the user for a detail from that chat.",
            query
        );
    }
    let mut s = format!("{} chat(s) match \"{}\", best first:\n", hits.len(), query);
    for (i, h) in hits.iter().enumerate() {
        let what = match (&h.subagent_id, h.kind.as_str()) {
            (Some(sub), _) => format!(
                "sub-agent \"{}\" — chat_id {}, subagent_id {}",
                h.title, h.chat_id, sub
            ),
            (None, "rustic") => format!("\"{}\" — chat_id {}", h.title, h.chat_id),
            (None, k) => format!("\"{}\" [{}] — chat_id {}", h.title, k, h.chat_id),
        };
        let project = if h.project_archived {
            format!(" — in {} (removed project)", h.project_name)
        } else {
            format!(" — in {}", h.project_name)
        };
        s.push_str(&format!(
            "\n{}. {}{} — {} — last active {}",
            i + 1,
            what,
            project,
            h.status,
            h.updated_at
        ));
        if h.origin_task_id.is_some() {
            s.push_str(" — started by an all-projects chat");
        }
        s.push_str(&format!(
            "\n   matched: {} ({} message(s))",
            h.matched_terms.join(", "),
            h.hits
        ));
        for snip in &h.snippets {
            s.push_str(&format!("\n   > {}", snip));
        }
        s.push_str(&format!(
            "\n   next: {}",
            chat_next_step(&h.kind, h.project_archived)
        ));
    }
    s
}

/// `read_chat` page rendering.
fn render_chat_page(p: &ChatTranscriptPage, query: Option<&str>) -> String {
    let who = match &p.subagent_id {
        Some(sub) => format!("sub-agent {} of chat {}", sub, p.chat_id),
        None if p.kind == "rustic" => format!("chat {}", p.chat_id),
        None => format!("{} chat {}", p.kind, p.chat_id),
    };
    let mut s = format!(
        "{} — \"{}\" in {}{} — {}",
        who,
        p.title,
        p.project_name,
        if p.project_archived {
            " (removed project)"
        } else {
            ""
        },
        p.status
    );
    if p.total == 0 {
        s.push_str("\n(no messages)");
        return s;
    }
    let (first, last) = match (p.entries.first(), p.entries.last()) {
        (Some(a), Some(b)) => (a.index, b.index),
        _ => (0, 0),
    };
    s.push_str(&format!(
        "\nentries {}-{} of {} (0-based)",
        first, last, p.total
    ));
    if let Some(q) = query {
        if p.matches.is_empty() {
            s.push_str(&format!(
                "\nno entry matches \"{}\"; showing the last page instead",
                q
            ));
        } else {
            let shown: Vec<String> = p.matches.iter().take(40).map(|i| i.to_string()).collect();
            s.push_str(&format!(
                "\nentries matching \"{}\": {}{}",
                q,
                shown.join(", "),
                if p.matches.len() > 40 { ", …" } else { "" }
            ));
        }
    }
    for e in &p.entries {
        let mark = if p.matches.contains(&e.index) {
            "*"
        } else {
            " "
        };
        let at =
            e.at.as_deref()
                .map(|a| format!(" {}", a))
                .unwrap_or_default();
        s.push_str(&format!(
            "\n\n{}[{}] {}{}:\n{}",
            mark, e.index, e.role, at, e.text
        ));
    }
    if last + 1 < p.total {
        s.push_str(&format!("\n\n(more: `read_chat` with offset {})", last + 1));
    }
    if first > 0 {
        s.push_str(&format!(
            "\n(earlier: offset {})",
            first.saturating_sub(p.entries.len())
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::hub_broker::{HubAgents, HubTaskDetail};
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Fake {
        spawned: Mutex<Vec<(String, String)>>,
        project_ops: Mutex<Vec<String>>,
    }

    fn task(id: &str) -> HubTask {
        HubTask {
            task_id: id.into(),
            project_id: "p".into(),
            project_name: "Proj".into(),
            title: "T".into(),
            status: "running".into(),
            model: "m".into(),
            origin_task_id: Some("hub".into()),
            updated_at: "now".into(),
            needs_input: false,
            agent: "rustic".into(),
        }
    }

    impl HubAgents for Fake {
        fn list_projects(&self) -> Vec<HubProject> {
            vec![HubProject {
                id: "p".into(),
                name: "Proj".into(),
                root_path: "/x/Proj".into(),
                git_branch: Some("main".into()),
                git_dirty: Some(true),
                last_activity: None,
                active_tasks: 1,
                memory_excerpt: None,
            }]
        }
        fn create_project(&self, _: &str, _: Option<&str>, _: bool) -> Result<HubProject, String> {
            Err("nope".into())
        }
        fn add_project(&self, path: &str) -> Result<HubProject, String> {
            self.project_ops.lock().unwrap().push(format!("add {path}"));
            Ok(self.list_projects().remove(0))
        }
        fn remove_project(&self, project: &str) -> Result<HubProject, String> {
            self.project_ops
                .lock()
                .unwrap()
                .push(format!("remove {project}"));
            Ok(self.list_projects().remove(0))
        }
        fn rename_project(&self, project: &str, to: &str) -> Result<HubProject, String> {
            self.project_ops
                .lock()
                .unwrap()
                .push(format!("rename {project} {to}"));
            Ok(self.list_projects().remove(0))
        }
        fn spawn_task(&self, hub: &str, req: &SpawnTaskRequest) -> Result<HubTask, String> {
            self.spawned
                .lock()
                .unwrap()
                .push((hub.into(), req.prompt.clone()));
            Ok(task("child"))
        }
        fn list_tasks(&self, _: &str, _: Option<&str>) -> Result<Vec<HubTask>, String> {
            Ok(vec![task("child")])
        }
        fn check_task(&self, id: &str) -> Result<HubTaskDetail, String> {
            if id != "child" {
                return Err(format!("no task {}", id));
            }
            Ok(HubTaskDetail {
                task: task("child"),
                activity: crate::task::peer_broker::PeerAgentInfo {
                    task_id: "child".into(),
                    title: "T".into(),
                    status: "running".into(),
                    model: "m".into(),
                    provider_type: "Claude".into(),
                    goal: None,
                    running_subagents: 0,
                    recent_tool_calls: Vec::new(),
                    recent_messages: Vec::new(),
                    written_paths: Vec::new(),
                },
                todos: Vec::new(),
            })
        }
        fn message_task(&self, _: &str, _: &str, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn stop_task(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
        fn search_chats(&self, req: &ChatSearchRequest) -> Result<Vec<ChatSearchHit>, String> {
            if req.query.contains("nothing") {
                return Ok(Vec::new());
            }
            Ok(vec![ChatSearchHit {
                chat_id: "c1".into(),
                subagent_id: None,
                kind: "rustic".into(),
                title: "Auth fixes".into(),
                project_name: "Proj".into(),
                project_archived: true,
                status: "completed".into(),
                updated_at: "2026-12-02 09:00:00".into(),
                matched_terms: vec!["login".into()],
                hits: 2,
                snippets: vec!["user: the login loops".into()],
                origin_task_id: None,
            }])
        }
        fn read_chat(&self, req: &ReadChatRequest) -> Result<ChatTranscriptPage, String> {
            let entries = (0..50)
                .map(|i| crate::task::hub_broker::ChatEntry {
                    index: i,
                    role: "user".into(),
                    at: None,
                    text: format!("entry {i}"),
                })
                .skip(req.offset.unwrap_or(10))
                .take(req.limit)
                .collect();
            Ok(ChatTranscriptPage {
                chat_id: req.chat_id.clone(),
                subagent_id: None,
                kind: "rustic".into(),
                title: "Auth fixes".into(),
                project_name: "Proj".into(),
                project_archived: false,
                status: "completed".into(),
                total: 50,
                entries,
                matches: vec![12],
            })
        }
    }

    fn ctx(fake: Option<Arc<Fake>>) -> ToolContext {
        let (mut c, rx) = ToolContext::new_test(std::env::temp_dir());
        std::mem::forget(rx);
        c.task_id = "hub".into();
        c.hub_agents = fake.map(|f| f as Arc<dyn HubAgents>);
        c
    }

    #[tokio::test]
    async fn chat_search_and_read_render_next_steps_and_paging() {
        let c = ctx(Some(Arc::default()));
        let out = execute("search_chats", json!({ "query": "login loop" }), &c)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert!(out.content.contains("chat_id c1"));
        assert!(out.content.contains("(removed project)"));
        assert!(out.content.contains("> user: the login loops"));
        assert!(out.content.contains("`add_project`"), "{}", out.content);
        let none = execute("search_chats", json!({ "query": "nothing here" }), &c)
            .await
            .unwrap();
        assert!(none.content.starts_with("No chats match"));
        let bad = execute("search_chats", json!({ "query": "  " }), &c)
            .await
            .unwrap();
        assert!(bad.is_error);

        let page = execute(
            "read_chat",
            json!({ "chat_id": "c1", "query": "entry 12", "limit": 5 }),
            &c,
        )
        .await
        .unwrap();
        assert!(
            page.content.contains("entries 10-14 of 50"),
            "{}",
            page.content
        );
        assert!(page.content.contains("*[12] user"));
        assert!(page.content.contains("offset 15"));
    }

    #[tokio::test]
    async fn without_broker_tools_refuse() {
        let out = execute("list_projects", json!({}), &ctx(None))
            .await
            .unwrap();
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn roster_renders_git_state() {
        let out = execute("list_projects", json!({}), &ctx(Some(Arc::default())))
            .await
            .unwrap();
        assert!(out.content.contains("/x/Proj"));
        assert!(out.content.contains("uncommitted"));
    }

    #[tokio::test]
    async fn spawn_passes_hub_id_in_full_auto() {
        let fake = Arc::new(Fake::default());
        let out = execute(
            "spawn_task",
            json!({ "project": "Proj", "prompt": "do it" }),
            &ctx(Some(fake.clone())),
        )
        .await
        .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            fake.spawned.lock().unwrap()[0],
            ("hub".into(), "do it".into())
        );
    }

    #[tokio::test]
    async fn spawn_is_refused_in_chat_mode() {
        let fake = Arc::new(Fake::default());
        let c = ctx(Some(fake.clone()));
        c.shared_permissions.set_level(PermissionLevel::Chat);
        let out = execute(
            "spawn_task",
            json!({ "project": "Proj", "prompt": "x" }),
            &c,
        )
        .await
        .unwrap();
        assert!(out.is_error);
        assert!(fake.spawned.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn hub_reaches_a_childs_subagents() {
        let fake = Arc::new(Fake::default());
        let c = ctx(Some(fake));
        let tok = Arc::new(std::sync::atomic::AtomicBool::new(false));
        c.subagent_registry
            .register("child", "sa1", "m", vec![], Some(tok.clone()));

        let list = execute("check_task", json!({ "task_id": "child" }), &c)
            .await
            .unwrap();
        assert!(list.content.contains("sa1 [running]"), "{}", list.content);
        let one = execute(
            "check_task",
            json!({ "task_id": "child", "subagent_id": "sa1" }),
            &c,
        )
        .await
        .unwrap();
        assert!(
            !one.is_error && one.content.contains("Sub-agent `sa1` [running]"),
            "{}",
            one.content
        );
        let missing = execute(
            "check_task",
            json!({ "task_id": "child", "subagent_id": "zz" }),
            &c,
        )
        .await
        .unwrap();
        assert!(missing.is_error && missing.content.starts_with("HUB_ERROR"));
        let unknown = execute(
            "check_task",
            json!({ "task_id": "nope", "subagent_id": "sa1" }),
            &c,
        )
        .await
        .unwrap();
        assert!(unknown.is_error);

        let sent = execute(
            "message_task",
            json!({ "task_id": "child", "subagent_id": "sa1", "message": "use v2" }),
            &c,
        )
        .await
        .unwrap();
        assert!(!sent.is_error, "{}", sent.content);
        let inbox = c.subagent_registry.drain_inbox("child", "sa1");
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].content, "use v2");

        let stopped = execute(
            "stop_task",
            json!({ "task_id": "child", "subagent_id": "sa1" }),
            &c,
        )
        .await
        .unwrap();
        assert!(!stopped.is_error, "{}", stopped.content);
        assert!(tok.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn messaging_self_is_rejected() {
        let out = execute(
            "message_task",
            json!({ "task_id": "hub", "message": "hi" }),
            &ctx(Some(Arc::default())),
        )
        .await
        .unwrap();
        assert!(out.is_error);
    }

    #[tokio::test]
    async fn add_project_needs_no_prompt_and_an_absolute_path() {
        let fake = Arc::new(Fake::default());
        let c = ctx(Some(fake.clone()));
        let rel = execute("add_project", json!({ "path": "rel/dir" }), &c)
            .await
            .unwrap();
        assert!(rel.is_error);
        let abs = std::env::temp_dir().to_string_lossy().to_string();
        let out = execute("add_project", json!({ "path": abs }), &c)
            .await
            .unwrap();
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            *fake.project_ops.lock().unwrap(),
            vec![format!("add {abs}")]
        );
    }

    #[tokio::test]
    async fn project_changes_are_refused_in_chat_mode() {
        let fake = Arc::new(Fake::default());
        let c = ctx(Some(fake.clone()));
        c.shared_permissions.set_level(PermissionLevel::Chat);
        let abs = std::env::temp_dir().to_string_lossy().to_string();
        for (tool, args) in [
            ("add_project", json!({ "path": abs })),
            ("remove_project", json!({ "project": "Proj" })),
            (
                "rename_project",
                json!({ "project": "Proj", "new_name": "New" }),
            ),
        ] {
            let out = execute(tool, args, &c).await.unwrap();
            assert!(out.is_error, "{tool}: {}", out.content);
        }
        assert!(fake.project_ops.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn rename_rejects_paths_before_asking() {
        let fake = Arc::new(Fake::default());
        for bad in ["a/b", "..", "x\\y"] {
            let out = execute(
                "rename_project",
                json!({ "project": "Proj", "new_name": bad }),
                &ctx(Some(fake.clone())),
            )
            .await
            .unwrap();
            assert!(out.is_error && out.content.contains("plain folder name"));
        }
        assert!(fake.project_ops.lock().unwrap().is_empty());
    }

    #[test]
    fn remove_and_rename_are_never_session_approved() {
        use crate::task::permission_broker::signature_for_op;
        let op = |a: &str| crate::task::PermissionOp::HubAction {
            action: a.into(),
            summary: String::new(),
            detail: String::new(),
        };
        assert!(signature_for_op(&op("remove_project")).is_none());
        assert!(signature_for_op(&op("rename_project")).is_none());
        assert!(signature_for_op(&op("spawn_task")).is_some());
    }
}
