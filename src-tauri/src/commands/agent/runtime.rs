//! Runtime control commands: cost, abort, permission/question responses,
//! sensitive-file approvals, model switching, subagent records.

use super::{AgentModelSwitchedEvent, AgentStatusEvent};
use crate::state::AppState;
use crate::sync_ext::MutexExt;
use rustic_agent::{ContentBlock, Message, NativePermissionDecision, Role, TaskCost, TaskStatus};
use rustic_db::SubagentRecord;
use std::sync::atomic::Ordering;
use tauri::{AppHandle, Emitter, Manager, State};

/// Warm a project's agent state when it becomes active — its file-history
/// handle and MCP connections — so the first send doesn't pay for either.
#[tauri::command]
pub async fn prewarm_agent_project(
    app: AppHandle,
    state: State<'_, AppState>,
    project_id: String,
) -> Result<(), String> {
    let root = {
        let workspace = state.workspace.lock_safe();
        workspace
            .list_projects()
            .into_iter()
            .find(|p| p.id == project_id)
            .ok_or_else(|| format!("Project not found: {}", project_id))?
            .root_path
            .clone()
    };
    let user_mcp_path = crate::app_paths::app_data_dir(&app)
        .ok()
        .map(|d| d.join("mcp.json"));
    let mcp_arc = std::sync::Arc::clone(&state.agent.lock_safe().mcp_manager);
    let mcp_root = root.clone();
    let mcp = tokio::task::spawn_blocking(move || {
        rustic_agent::McpManager::prewarm_project(&mcp_arc, user_mcp_path.as_deref(), &mcp_root);
    });
    let file_history = tokio::task::spawn_blocking(move || {
        let Ok(canon_root) = root.canonicalize() else {
            return;
        };
        let started = std::time::Instant::now();
        let state = app.state::<AppState>();
        if let Err(e) =
            crate::commands::file_history::get_or_create_handle(state.inner(), &app, &canon_root)
        {
            tracing::warn!(%e, "prewarm: file_history handle init failed");
        }
        tracing::info!(target: "rustic::timing", elapsed_ms = started.elapsed().as_millis() as u64, "prewarm: file-history handle init");
    });
    let _ = mcp.await;
    let _ = file_history.await;
    Ok(())
}

#[tauri::command(async)]
pub fn get_task_cost(state: State<'_, AppState>, task_id: String) -> Result<TaskCost, String> {
    let map = state.task_costs.lock().map_err(|e| e.to_string())?;
    Ok(map.get(&task_id).cloned().unwrap_or_default())
}

/// Broadcast that a follow-up message was queued mid-turn so other windows
/// can mirror the queue. `preview` is truncated to avoid leaking full content.
#[tauri::command]
pub fn notify_input_queued(
    app: AppHandle,
    task_id: String,
    preview: String,
    image_count: u32,
    queue_depth: u32,
) -> Result<(), String> {
    let _ = app.emit(
        "agent-input-queued",
        AgentInputQueuedEvent {
            task_id,
            preview,
            image_count,
            queue_depth,
        },
    );
    Ok(())
}

/// Broadcast that the queued follow-ups for `task_id` were just flushed
/// to the running CLI / executor as the next user turn (plan §14, §B.9).
/// `count` is how many queued entries were merged.
#[tauri::command]
pub fn notify_input_delivered(app: AppHandle, task_id: String, count: u32) -> Result<(), String> {
    let _ = app.emit(
        "agent-input-delivered",
        AgentInputDeliveredEvent { task_id, count },
    );
    Ok(())
}

#[derive(Clone, serde::Serialize)]
struct AgentInputQueuedEvent {
    task_id: String,
    preview: String,
    image_count: u32,
    queue_depth: u32,
}

#[derive(Clone, serde::Serialize)]
struct AgentInputDeliveredEvent {
    task_id: String,
    count: u32,
}

#[tauri::command(async)]
pub fn get_subagent_records(
    state: State<'_, AppState>,
    task_id: String,
) -> Result<Vec<SubagentRecord>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    let mut records = db
        .get_subagent_records_for_task(&task_id)
        .map_err(|e| e.to_string())?;
    // Ship a trimmed replay: this runs on every task open, and a child's full
    // tool outputs are only needed once the user opens that child's view
    // (`get_subagent_replay`).
    for r in records.iter_mut() {
        let slim =
            rustic_agent::history_dto::slim_subagent_replay(&r.output_text, &r.tool_calls_json);
        r.output_text = slim.output_text;
        r.tool_calls_json = slim.tool_calls_json;
    }
    Ok(records)
}

/// One sub-agent's untrimmed text + tool calls, fetched when its view is opened.
#[tauri::command(async)]
pub fn get_subagent_replay(
    state: State<'_, AppState>,
    task_id: String,
    agent_id: String,
) -> Result<Option<(String, String)>, String> {
    let db = state.db.lock().map_err(|e| e.to_string())?;
    db.get_subagent_replay(&task_id, &agent_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn abort_task(
    app: AppHandle,
    state: State<'_, AppState>,
    task_id: String,
) -> Result<(), String> {
    // Children no longer share the parent run's cancel token (they must
    // survive turn boundaries for the park/auto-resume flow), so an explicit
    // user abort has to signal each of them directly.
    let children_signalled = state.subagent_registry.cancel_all_for_task(&task_id);
    rustic_app::browser::release_task(state.inner(), &task_id);
    if children_signalled > 0 {
        tracing::info!(
            task = %task_id,
            children_signalled,
            "abort_task: signalled running sub-agents"
        );
    }

    let (token, was_waiting) = {
        let mut agent = state.agent.lock_safe();
        let was_waiting = agent
            .tasks
            .get(&task_id)
            .map(|t| t.info.status == TaskStatus::WaitingOnSubagents)
            .unwrap_or(false);
        if was_waiting {
            // No live run owns this task — transition the status here.
            if let Some(t) = agent.tasks.get_mut(&task_id) {
                t.info.status = TaskStatus::Cancelled;
            }
        }
        (
            agent.cancellation_tokens.get(&task_id).cloned(),
            was_waiting,
        )
    };

    match token {
        Some(token) => token.store(true, Ordering::SeqCst),
        None if was_waiting => {}
        None => return Err(format!("No running task found: {}", task_id)),
    }

    if was_waiting {
        let db = state.db.lock_safe();
        let _ = db.update_task_status(&task_id, "Cancelled");
    }

    let _ = app.emit(
        "agent-task-status",
        AgentStatusEvent {
            task_id: task_id.clone(),
            status: TaskStatus::Cancelled,
        },
    );

    Ok(())
}

/// Handle permission card response. `decision` ("accept"/"acceptForSession"/"deny")
/// wins over the legacy `approved` bool.
#[tauri::command]
pub fn respond_to_permission(
    _app: AppHandle,
    state: State<'_, AppState>,
    _task_id: String,
    request_id: String,
    approved: Option<bool>,
    decision: Option<String>,
) -> Result<(), String> {
    let parsed_decision = match decision.as_deref() {
        Some("accept") => Some(NativePermissionDecision::Accept),
        Some("acceptForSession") => Some(NativePermissionDecision::AcceptForSession),
        Some("deny") => Some(NativePermissionDecision::Deny),
        Some(other) => return Err(format!("Unknown permission decision: {other}")),
        None => None,
    };

    let native_decision = match (parsed_decision, approved) {
        (Some(d), _) => d,
        (None, Some(true)) => NativePermissionDecision::Accept,
        (None, Some(false)) => NativePermissionDecision::Deny,
        (None, None) => return Err("Either `approved` or `decision` is required".into()),
    };

    let agent = state.agent.lock_safe();
    agent
        .permission_broker
        .respond_with_decision(&request_id, native_decision);
    Ok(())
}

#[tauri::command]
pub fn set_task_sensitive_access(
    state: State<'_, AppState>,
    task_id: String,
    allowed: bool,
) -> Result<(), String> {
    let mut agent = state.agent.lock_safe();
    let task = agent
        .tasks
        .get_mut(&task_id)
        .ok_or_else(|| format!("Task not found: {}", task_id))?;
    task.sensitive_files_allowed = allowed;
    // Update shared permissions so the running executor sees the change immediately
    if let Some(ref shared) = task.shared_permissions {
        shared.set_sensitive_files_allowed(allowed);
    }
    Ok(())
}

/// Cut short the executor's stream-retry backoff for `task_id` and retry
/// the provider call immediately ("Retry now" button on the retry banner).
#[tauri::command]
pub fn retry_stream_now(task_id: String) -> Result<(), String> {
    rustic_agent::task::retry_now::request(&task_id);
    Ok(())
}

/// P0.3: flip the per-task plan-mode flag. The flag is read at the top of
/// the next `send_message` and snapshot-captured into `ToolContext` for
/// the duration of that turn — mid-turn toggling is intentionally not
/// honoured (the running executor already holds its `is_plan_mode` view).
/// The UI should disable the toggle while the task is `Running` to keep
/// behaviour predictable; the backend doesn't enforce that gate (it just
/// won't take effect until the next user message).
#[tauri::command]
pub fn set_task_plan_mode(
    state: State<'_, AppState>,
    task_id: String,
    enabled: bool,
) -> Result<(), String> {
    let mut agent = state.agent.lock_safe();
    let task = agent
        .tasks
        .get_mut(&task_id)
        .ok_or_else(|| format!("Task not found: {}", task_id))?;
    task.is_plan_mode = enabled;
    Ok(())
}

/// Decode base64 image attachments (the `{ media_type, data }` shape the prompt
/// box already uses) into the agent's `ToolAttachment::Image` carrier. Images
/// that fail to decode are dropped rather than failing the whole response.
pub(crate) fn decode_ask_user_images(
    images: Option<Vec<super::ImageAttachment>>,
) -> Vec<rustic_agent::tools::ToolAttachment> {
    use base64::Engine as _;
    images
        .unwrap_or_default()
        .into_iter()
        .filter_map(|img| {
            base64::engine::general_purpose::STANDARD
                .decode(img.data.as_bytes())
                .ok()
                .map(|bytes| rustic_agent::tools::ToolAttachment::Image {
                    media_type: img.media_type,
                    data: bytes,
                })
        })
        .collect()
}

/// Queue a user message for a running task; the executor delivers it after the
/// current tool call. Errors when the task isn't running so the UI can fall
/// back to sending it normally.
#[tauri::command]
pub fn queue_mid_run_message(
    state: State<'_, AppState>,
    task_id: String,
    id: String,
    text: String,
    images: Option<Vec<super::ImageAttachment>>,
) -> Result<(), String> {
    let running = state
        .agent
        .lock()
        .map_err(|e| e.to_string())?
        .cancellation_tokens
        .contains_key(&task_id);
    if !running {
        return Err("Task is not running".into());
    }
    let images = decode_ask_user_images(images)
        .into_iter()
        .filter_map(|a| match a {
            rustic_agent::tools::ToolAttachment::Image { media_type, data } => {
                Some((media_type, data))
            }
            #[allow(unreachable_patterns)]
            _ => None,
        })
        .collect();
    rustic_agent::task::user_inbox::push(
        &task_id,
        rustic_agent::task::user_inbox::InboxMessage { id, text, images },
    );
    Ok(())
}

/// Withdraw a queued mid-run message. Returns true if it had not been delivered yet.
#[tauri::command]
pub fn cancel_mid_run_message(task_id: String, id: String) -> bool {
    rustic_agent::task::user_inbox::remove(&task_id, &id)
}

/// Forward user answers to the parked `ask_user` tool. `cancelled` when user
/// dismissed. `images` are any pictures the user attached to their answer.
#[tauri::command]
pub fn respond_to_ask_user(
    state: State<'_, AppState>,
    request_id: String,
    answers: serde_json::Value,
    cancelled: bool,
    images: Option<Vec<super::ImageAttachment>>,
) -> Result<(), String> {
    let agent = state.agent.lock().map_err(|e| e.to_string())?;
    let delivered = agent.ask_user_broker.respond(
        &request_id,
        rustic_agent::task::ask_user_broker::AskUserResponse {
            answers,
            cancelled,
            images: decode_ask_user_images(images),
        },
    );
    if !delivered {
        return Err(ASK_USER_STALE_MSG.to_string());
    }
    Ok(())
}

/// Error shown when an answer arrives for a question that is no longer waiting.
pub const ASK_USER_STALE_MSG: &str =
    "This question is no longer active (the run was interrupted). Answer the newest question instead.";

/// Resolve a parked ceiling-breach. `action`: "raise" (persists new ceiling) or "stop".
#[tauri::command]
pub fn respond_to_ceiling_breach(
    state: State<'_, AppState>,
    request_id: String,
    action: String,
    new_ceiling_cents: Option<u64>,
) -> Result<(), String> {
    let mut agent = state.agent.lock().map_err(|e| e.to_string())?;
    let resolution = match action.as_str() {
        "raise" => {
            let new_cents = new_ceiling_cents
                .ok_or_else(|| "raise action requires new_ceiling_cents".to_string())?;
            if new_cents == 0 {
                return Err("new_ceiling_cents must be > 0".to_string());
            }
            // Persist so subsequent send_message calls (which rebuild the
            // Budget from this snapshot) see the new value too. The
            // executor's in-memory Budget is updated via the broker
            // resolution path on the receiving end.
            agent.ai_config.budget.daily_cost_ceiling_cents = Some(new_cents);
            rustic_agent::task::ceiling_broker::CeilingResolution::RaiseTo(new_cents)
        }
        "stop" => rustic_agent::task::ceiling_broker::CeilingResolution::Stop,
        other => return Err(format!("unknown ceiling-breach action: {}", other)),
    };
    agent.ceiling_broker.respond(&request_id, resolution);
    Ok(())
}

/// Persist the reasoning tier the user picked for a task (per-task model memory).
#[tauri::command]
pub fn set_task_thinking_tier(
    state: State<'_, AppState>,
    task_id: String,
    tier: String,
) -> Result<(), String> {
    {
        let mut agent = state.agent.lock_safe();
        if let Some(task) = agent.tasks.get_mut(&task_id) {
            task.info.thinking_tier = Some(tier.clone());
        }
    }
    let db = state.db.lock_safe();
    db.update_task_thinking_tier(&task_id, &tier)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn switch_model(
    app: AppHandle,
    state: State<'_, AppState>,
    task_id: String,
    provider_type: String,
    model: String,
) -> Result<(), String> {
    rustic_app::host_ops::tasks::ensure_messages_loaded(state.inner(), &task_id);
    let mut agent = state.agent.lock_safe();
    let task = agent
        .tasks
        .get_mut(&task_id)
        .ok_or_else(|| format!("Task not found: {}", task_id))?;

    let from_model = task.info.model.clone();
    let from_provider = task.info.provider_type.clone();

    // No-op if selecting the same model already in use
    if from_model == model && from_provider == provider_type {
        return Ok(());
    }

    task.info.model = model.clone();
    task.info.provider_type = provider_type.clone();

    // A switch on an EMPTY transcript is just the task's initial model
    // assignment — the send path syncs the user's picked model before the very
    // first message — not a mid-chat switch. Don't insert a "switched to X"
    // marker or emit the event for it; both would otherwise render a bogus
    // `openrouter/auto → openrouter/free` rule above the user's first message.
    let is_initial = task.messages.is_empty();

    // Push a UI-only marker into the message history (persisted to DB, never sent to API)
    if !is_initial {
        task.messages.push(Message {
            role: Role::User,
            content: vec![ContentBlock::ModelSwitch {
                from_model: from_model.clone(),
                to_model: model.clone(),
            }],
        });
    }
    drop(agent);

    // Persist the new model to DB
    let db = state.db.lock_safe();
    let _ = db.update_task_model(&task_id, &provider_type, &model);
    drop(db);

    if !is_initial {
        let _ = app.emit(
            "agent-model-switched",
            AgentModelSwitchedEvent {
                task_id,
                from_model,
                to_model: model,
                provider_type,
            },
        );
    }
    Ok(())
}
