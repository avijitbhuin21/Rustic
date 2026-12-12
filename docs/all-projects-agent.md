# All-projects agent ("Rustic-Agent")

Status: phases 1–3 built (Nov 2026); phases 4–6 open, see "Built vs open" at the end and `CHECKLIST.md`.

## Goal

An **All** entry in the agent panel's project picker (`ProjectHeaderPicker`, `src/components/agent/chat-view.jsx`). A chat started under All is a *manager* session: it sees every registered project, can create projects, make small cross-project edits directly, and does real work by creating tasks inside individual projects, then watching, nudging and stopping them the way it handles sub-agents today.

## User decisions

| Question | Decision |
|---|---|
| Where child tasks appear | Normal chats in their own project's list, tagged with a link back to the All session |
| Stopping the All agent | Children keep running; the All agent just stops watching |
| Direct edits | Allowed for small cross-project edits; larger work goes through child tasks |
| Child agent kinds | Rustic agent **and** Claude Code / Codex / agy sessions |
| Approval before spawning | Follows the permission mode (Full auto = no prompt), with a concurrency cap |
| Nudging CLI children | Paste the text, then send **Alt+M** to submit (user's choice; see "CLI nudge" below) |

The CLI-nudge decision is a scoped exception to the earlier rule that Rustic never submits input into a CLI session. It applies only to CLI sessions the All agent spawned itself; user-started CLI sessions keep insert-only behaviour.

## Data model

Migration `031_hub_project.sql`:

- `projects.kind TEXT NOT NULL DEFAULT 'normal'`, where `'hub'` marks the one Rustic-Agent project. It is excluded from `list_projects` results shown in normal project lists, from `prune_missing_projects`, and from project-add dedupe UI.
- `tasks.origin_task_id TEXT NULL REFERENCES tasks(id) ON DELETE SET NULL`: the All session that created this task.
- `external_agent_sessions.origin_task_id TEXT NULL`: the same for CLI children.

Hub folder: `<app_data>/rustic-agent/` with its own `.rustic/` (memory, rules, skills, uploads, tmp). It is created and registered on first launch as a real project row with `kind = 'hub'`, so the file tools, memory, chat list and explorer work unchanged. App data is already on the SSD through the `~/Library/Application Support/com.rustic.editor` symlink.

## UI

- **Picker:** an **All** item pinned above "Working in", with a separator. Selecting it sets the hub project as active.
- **Explorer:** a pinned **Rustic-Agent** section at the top of the Explorer, showing the hub folder's files. It is hidden from the normal project sections.
- **Agent panel chat list:** the hub's sessions are listed under Rustic-Agent like any project.
- **Child task rows:** a small "from All: <session title>" link that jumps to the parent. The All session's transcript shows a child-task card per spawn (status, project, last activity, open button), modelled on the sub-agent card.

## Agent context

The hub never injects other projects' file trees. Each turn gets a compact **project roster**: name, root path, git branch + dirty flag, last task activity, running child count, and the first lines of each project's `MEMORY.md`. The roster lives in the user-message tree slot (see `project-tree-injection` memory) and has its own cache. The agent goes deeper with `list_directory` / `read_file` / `grep_search` on any project path.

## Tools (hub tasks only)

Registered only when the task's project is the hub. They go in `SUBAGENT_DENYLIST` (sub-agents of the hub don't get them) and must be added to `is_builtin` (see `builtin-tool-routing-and-grep-filters`).

- `list_projects`: the roster, filterable by name.
- `create_project {name, path?, git_init?}`: folder under `projects/` by default, registered like the Add-project flow.
- `add_project {path}`: registers an existing absolute folder (no prompt; refused in Chat mode). An archived folder comes back with its id and chats.
- `remove_project {project}`: archive via the shared `rustic_app::hub::unregister_project` (same path as the sidebar's Remove on both hosts); folder untouched.
- `rename_project {project, new_name}`: renames the folder on disk in place, keeps the id, re-points the DB root + name, rewrites file-history index paths, drops the old file-history handle, keeps the workspace order. Rolls back the registration if `fs::rename` fails.
- remove/rename take an exact id or name (no substring match), are refused while a Rustic task or hub-spawned CLI child runs in the project, ALWAYS prompt (even in FullAuto) and are never covered by "allow for session" (user decision Dec 2026). Not detected: CLI sessions/terminals the user started there, open editor tabs on the old path.
- `spawn_task {project, prompt, agent: rustic|claude|codex|agy, model?, title?}`: creates a normal task (or CLI session) in that project with `origin_task_id` set, and sends the prompt as its first message.
- `list_tasks {project?, status?}`: tasks in a project or the hub's own children.
- `check_task {task_id, tail?}`: status, last tool calls, last assistant messages, written paths (same shape as `check_other_active_agents`, reusing `peer_info_from_history`).
- `message_task {task_id, message}`: nudge (Rustic: interruptive host `send_message`; CLI: see below).
- `stop_task {task_id}`: `abort_task`, or stop the CLI process (the conversation stays resumable).

Child messages arrive with a `MANAGER MESSAGE from "<title>" (<id>)` header. That prefix must be added to `isSyntheticInjection` and rendered as a card, like peer messages (`injected-prompt-conventions`).

## Watching and auto-resume

Reuse the sub-agent park model (`subagent-host-park`). When a hub turn ends with children still running, the host sets `WaitingOnSubagents` and runs a watcher that resumes the hub through `send_message` when a child finishes, fails, or asks for input (`ask_user` / approval pending). The injection lists which child changed and its final message. Both hosts (`src-tauri/src/commands/agent/mod.rs`, `rustic-server/src/commands/agent_chat.rs`) implement it, sharing logic in `rustic_app::host_ops`.

Stopping the hub cancels only the watcher. `abort_task` must **not** cascade to `origin_task_id` children.

## Limits and approval

- Setting `hub_max_concurrent_children` (default 4). `spawn_task` beyond the cap returns a clear error naming the running children.
- Approval follows the permission mode: Ask/Auto-edit prompt per spawn (showing project, agent, prompt); Full auto spawns without asking. Chat mode refuses.
- Cost: children's cost rolls up into a "children" line on the hub's cost indicator.

## Direct cross-project edits

For hub tasks only, `resolve_with_scope` accepts paths under any registered project root (plus the hub folder) without the "Grant access to all files" toggle. Tier-1 sensitive files stay blocked.

The known gap that out-of-project writes aren't snapshotted must close first: route a hub write to **the target project's** file history, attributed to the hub task, so it shows up and reverts in that project. Until that lands, direct edits stay off.

Before a direct edit, the hub checks for active tasks in the target project. If one has written the same file (`fh_list_task_writes`), the edit is refused with a pointer to `message_task`. The concurrent-write guard still applies.

"Small" is guidance in the hub's system prompt (a few files, no builds), not a hard limit.

## CLI children

- **Spawn:** the existing external-agent launch path, with `origin_task_id` set and the prompt passed as the CLI's initial-prompt argument where the CLI supports one. Otherwise it is pasted and submitted as below.
- **Watch:** activity hooks + transcript (`cli-hook-capabilities`). "Finished" = `Stop` hook; "needs input" = approval / AskUserQuestion events. Where hooks are off (Windows, CLI below the version floor), the hub can only check activity by polling PTY output, and that limitation is shown in `check_task`.
- **CLI nudge:** `insertText` (bracketed paste, never submits), then send the **Alt+M** key sequence (`ESC m`) to submit. **Unverified:** each CLI must be probed live to confirm Alt+M submits immediately and doesn't trigger another binding (Claude Code uses Meta+M for a mode toggle on some setups). Keep a per-CLI, per-version submit-key table, and refuse the nudge for any CLI/version that hasn't been verified. Nudges are refused while the CLI is mid-turn (busy) unless the CLI supports queued input.
- `stop_task` kills the process, the same as the row's stop action.

## Phases

1. **Hub project + UI.** Migration 031, hub folder creation, All item in the picker, pinned Rustic-Agent explorer section, hub excluded from normal lists/prune.
2. **Read-only reach.** Project roster injection, `list_projects`, cross-project read/search, `create_project`.
3. **Rustic child tasks.** `spawn_task` / `list_tasks` / `check_task` / `message_task` / `stop_task` for Rustic tasks; watcher + auto-resume; child cards + back-links; cap, approval, cost roll-up; both hosts.
4. **Direct edits.** Per-target-project file-history routing, collision check, scope waiver for hub tasks.
5. **CLI children.** Spawn with origin, hook-based watching, live probe of Alt+M per CLI, verified submit table, nudge.
6. **Hardening.** Server integration tests (sync `run` helper), restart behaviour (watchers re-armed for hubs left in `Waiting`), headless UI check, built-app check.

## Open risks

- A hub that restarts while children run must re-arm its watcher from `origin_task_id` on startup, or it will never resume.
- Fan-out cost: one prompt can fill the cap with expensive models; the default model for children should be the project default, not the hub's model.
- Peer tools inside a child project still work, since children are ordinary tasks there. The hub itself is not a peer of anything.

## Built vs open (as shipped)

Deviations from the plan above:
- No `projects.kind` column. The hub is a project row with the fixed id `__rustic_agent__` (`rustic_core::workspace::project::HUB_PROJECT_ID`). Migration `031_hub_origin` only adds `origin_task_id` to `tasks` and `external_agent_sessions`.
- The roster is a stable `- name — path` list in the system prompt (`rustic_agent::hub_addendum`). Live status (git, running tasks, memory excerpt) comes from the `list_projects` tool, not from per-turn injection.
- Child tasks wake the hub the way sub-agents wake their parent, with no polling. When a supervised task's turn ends, or it raises a permission or ask_user prompt, the host calls `rustic_app::hub::broker::child_changed`. That signals a parked hub's watcher (`wait_on_children`, a per-hub `tokio::sync::Notify`) or, if the hub is idle (Completed/Failed), resumes it with the update as its next message. A hub in the middle of a turn parks at turn end and gets the update straight away. A hub the user stopped (Cancelled) is not woken. A "supervised" task is one with `origin_task_id` = the hub, or any task the hub has messaged.
- `check_task` works on demand at any time without interrupting the task. It shows the task's todo checklist (items done out of total, and which one is in progress), running sub-agents, the goal, files written, recent tool calls and latest messages. Todos are read from `task_todos`, which hosts update on every `todo_write`.
- Spawn approval is `PermissionOp::HubAction` (prompted in Ask/Auto-edit, free in Full auto, refused in Chat). The cap is the constant `HUB_MAX_CONCURRENT_CHILDREN = 4`; there is no setting yet.

Where it lives: `crates/rustic-agent/src/task/hub_broker.rs` (contract), `tools/hub_tools.rs` (tools), `crates/rustic-app/src/hub/` (bootstrap + shared broker), `src-tauri/src/commands/agent/hub.rs`, `rustic-server/src/commands/agent_hub.rs`. Frontend: `hubProject` in `src/state/explorer.js`, plus the picker, pinned sections, "All" back-link chip, and manager/child-update cards.

Built in the second pass (Nov 2026):
- **Direct edits.** Write tools resolve through `resolve_for_write`. For a hub task, an absolute path in another project goes to `HubAgents::write_target`. That refuses the edit if a running task in that project already wrote the file (`fh_list_task_writes`). Otherwise it opens that project's file history under the key `<hub message id>~<project id>`, owned by an "Edits by All projects: <hub title>" chat in that project (`origin_task_id` = hub, plus a note message). `history_route` sends the capture and merge base to that history. `finish_hub_turn` records the final tree at turn end, so Changed files and revert work in that chat. The grant-all toggle no longer lets a hub write another project's file without being recorded.
- **Restart.** At startup, `note_interrupted_children` reads hub children still marked Running/Waiting/Preparing before the stale reset. Nothing auto-resumes (user decision). The hub's next turn gets a "Interrupted by a restart" section listing those tasks; it clears once a task runs again.
- **CLI children.** `spawn_task` with `agent` = claude/codex/agy launches through each host's `launch_blocking`, passing the manager brief as the CLI's spawn-time prompt. The CLI inherits a permission mode from the hub (Full auto → auto, plus grant-all → bypass, otherwise edit). `hub-cli-spawned` makes the UI adopt the PTY as a chat row, and `external_agent_sessions.origin_task_id` is set. State comes from the hook activity log after the turn start: `Stop` means done, `Approval` or an `AskUserQuestion` start means needs input, a missing PTY means cancelled. The drain loop calls `service::set_activity_observer`, which feeds `child_changed`, so CLI children wake the hub like Rustic ones. Spawning is refused where activity hooks are off (Windows, below the version floor), since the hub would never be woken.
- **CLI nudge** (`external_agents/nudge.rs`). The live probe (Nov 2026, macOS) found that Alt+M submits only in Antigravity 1.5.21. Claude Code 2.1.325 and Codex 0.170.0 ignore it, and Enter after the paste submits. User decision: Enter for Claude/Codex, Alt+M for agy. Nudges are allowed only at or above the probed version on the same major (Codex: same 0.170 line), and only into sessions that hub started. They are refused mid-turn and at an approval or question, so a paste can't answer a prompt.

Third pass (Dec 2026), after a live run with real models (Claude for the hub; Claude Code, Codex, Antigravity children) on a copy of the user's data:
- **Configurable cap.** `BudgetSettings.max_hub_children` (default 4) in Settings → Agent → Budget.
- **Cost.** The hub's cost dialog shows a "Child tasks" row (`get_hub_children_cost`, Rustic children only; CLI sessions bill their own accounts).
- **Back-link chip.** CLI rows show the "All" chip (`ExternalAgentSessionRow.origin_task_id`); `src/lib/hub-nav.js` is shared by both row types.
- **CLI children after restart.** `note_interrupted_children` also loads hub CLI sessions from the DB with a dead terminal; mid-turn ones go into the interrupted note ("the user resumes it from its chat row"). Resuming from the row (`note_cli_spawn` in both hosts' launch paths) rebinds the child to its new terminal, after which the hub can message it again.
- **Folder-trust stall.** A screen probe (4/8/15 s after spawn, only while no hook activity has arrived) detects the trust dialog and wakes the hub with "waiting for the user". Observed live: Claude's dialog defaults to "No, exit"; Codex and Antigravity default to trust.
- **Antigravity gaps (found live).** Its hooks have no pre-tool event, so approvals were invisible: a 5 s screen probe now reports "asking for approval". Antigravity started in an untrusted folder never loads project hooks for that session (no activity at all), so such a session is marked hookless and its turn end is taken from a screen that has been unchanged for 15 s **and** shows agy's idle footer (`? for shortcuts`, not `esc to cancel` with a `Working...` spinner; probed on agy 1.5.26, user decision Dec 2026), with the last screen lines as its final message. Verified live: trust wake → approval → completion all reached the hub.
- **CLI titles.** Hub-started sessions get the spawn title instead of the manager brief as their chat title.

- **Hierarchy (user decision Dec 2026).** Sub-agents report to the task that started them as before; tasks report to the hub. A hub parked on its *own* sub-agents is not woken by a child task: the child update is queued and folded into the sub-agent watcher's resume message (also when the sub-agents end with no event). A *child's* sub-agent that fails or escalates wakes the hub (`SubagentRegistry::set_observer` → `broker::subagent_alert`, run on a fresh thread because the registry may call it under the agent lock); successes are not reported separately, the child's finish report ends with `Its sub-agents: id (status), …`. The hub can read, message (answers a pending escalation first) and stop a child's sub-agent via `check_task` / `message_task` / `stop_task` with `subagent_id`, sharing the bodies of `check_subagent` / `send_message` / `stop_subagent` (`subagent_tools::{render_subagent_check, deliver_to_subagent, stop_one_subagent}`). Verified on rustic-server with a scripted mock LLM.

Still open:
- **Windows CLI children:** refused, as before (activity hooks are off on Windows).
