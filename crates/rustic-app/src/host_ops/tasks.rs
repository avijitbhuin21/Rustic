//! Task-list loading shared by both hosts.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};

use rustic_agent::{
    calculate_cost_breakdown, ContentBlock, Message, Role, TaskCost, TaskInfo, TaskStatus,
    TokenUsage,
};

use crate::host_ops::agent_history::{
    archived_history_dtos, merge_archived_history, strip_synthetic_blocks, MessageDto, TurnUsage,
};
use crate::state::{AgentTask, AppState};
use crate::sync_ext::MutexExt;

/// Keep `Some(v)` only for a configured (positive) custom price.
fn custom_price(v: f64) -> Option<f64> {
    (v > 0.0).then_some(v)
}

/// List a project's chats (hydrating DB rows into the in-memory task table), or every in-memory task when `project_id` is `None`.
pub fn list_tasks(state: &AppState, project_id: Option<&str>) -> Result<Vec<TaskInfo>, String> {
    let Some(pid) = project_id else {
        let agent = state.agent.lock_safe();
        return Ok(agent.tasks.values().map(|t| t.info.clone()).collect());
    };
    let pid_root: Option<String> = state
        .workspace
        .lock_safe()
        .list_projects()
        .into_iter()
        .find(|p| p.id == pid)
        .map(|p| p.root_path.to_string_lossy().to_string());
    let rows = state.read_db(|db| -> Result<_, String> {
        let mut rows = db.list_tasks_for_project(pid).map_err(|e| e.to_string())?;
        // First-send persistence maps the task to the DB project that owns
        // this root path, which can have a different id than the workspace
        // project (issue #1). Include those rows so the chat isn't orphaned.
        if let Some(root) = pid_root {
            if let Ok(Some(alias)) = db.get_project_by_path(&root) {
                if alias.id != pid {
                    if let Ok(extra) = db.list_tasks_for_project(&alias.id) {
                        rows.extend(extra);
                    }
                }
            }
        }
        Ok(rows)
    })?;

    // Persisted "Running"/"Waiting" rows are leftovers from a crashed session,
    // unless the task is loaded in this process (then it may really be running).
    let stale: Vec<&String> = {
        let agent = state.agent.lock_safe();
        rows.iter()
            .filter(|r| r.status == "Running" || r.status == "Waiting")
            .filter(|r| !agent.tasks.contains_key(&r.id))
            .map(|r| &r.id)
            .collect()
    };
    if !stale.is_empty() {
        let db = state.db.lock_safe();
        for id in stale {
            tracing::warn!(
                target: "rustic::list_tasks",
                task = %id,
                "found stale Running/Waiting task — defensively marking Completed",
            );
            let _ = db.reset_stale_task_status(id, "Completed");
        }
    }

    let mut agent = state.agent.lock_safe();
    for row in &rows {
        if agent.tasks.contains_key(&row.id) {
            continue;
        }
        let status = match row.status.as_str() {
            "Failed" => TaskStatus::Failed,
            "Cancelled" => TaskStatus::Cancelled,
            _ => TaskStatus::Completed,
        };
        let permissions = agent
            .project_permissions
            .get(&row.project_id)
            .cloned()
            .unwrap_or_default();
        // The DB persists token totals + the rolled-up cost; re-derive the
        // per-category breakdown so the cost popover isn't all $0.00 on reload.
        let usage = TokenUsage {
            input_tokens: row.total_input_tokens as u32,
            output_tokens: row.total_output_tokens as u32,
            cache_read_tokens: row.total_cache_read_tokens as u32,
            cache_write_tokens: 0,
        };
        let (custom_inp, custom_out, custom_cr, custom_cw) = agent
            .ai_config
            .providers
            .iter()
            .find(|p| p.provider_key() == row.provider_type)
            .map(|pe| {
                (
                    custom_price(pe.custom_input_cost),
                    custom_price(pe.custom_output_cost),
                    custom_price(pe.custom_cached_input_cost),
                    custom_price(pe.custom_cached_output_cost),
                )
            })
            .unwrap_or((None, None, None, None));
        let breakdown = calculate_cost_breakdown(
            &row.model, &usage, custom_inp, custom_out, custom_cr, custom_cw,
        );
        let cost = row
            .cost_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<TaskCost>(j).ok())
            .unwrap_or_else(|| TaskCost {
                total_input_tokens: row.total_input_tokens as u64,
                total_output_tokens: row.total_output_tokens as u64,
                total_cache_read_tokens: row.total_cache_read_tokens as u64,
                total_cache_write_tokens: 0,
                estimated_cost_usd: row.estimated_cost_usd,
                turn_count: row.turn_count as u32,
                input_cost_usd: breakdown.input_usd,
                output_cost_usd: breakdown.output_usd,
                cache_read_cost_usd: breakdown.cache_read_usd,
                cache_write_cost_usd: breakdown.cache_write_usd,
                ..Default::default()
            });
        if let Ok(mut cost_map) = state.task_costs.lock() {
            cost_map
                .entry(row.id.clone())
                .or_insert_with(|| cost.clone());
        }
        agent.tasks.insert(
            row.id.clone(),
            AgentTask {
                info: TaskInfo {
                    id: row.id.clone(),
                    project_id: row.project_id.clone(),
                    title: row.title.clone(),
                    status,
                    provider_type: row.provider_type.clone(),
                    model: row.model.clone(),
                    created_at: row.created_at.clone(),
                    updated_at: row.updated_at.clone(),
                    thinking_tier: row.thinking_tier.clone(),
                    pinned: row.pinned,
                    goal: row.goal.clone(),
                    goal_turns: row.goal_turns.max(0) as u32,
                    goal_status: row.goal_status.clone(),
                    goal_reason: row.goal_reason.clone(),
                    origin_task_id: row.origin_task_id.clone(),
                },
                messages: Vec::new(),
                permissions,
                sensitive_files_allowed: false,
                is_plan_mode: false,
                shared_permissions: None,
                goal: Arc::new(Mutex::new(row.goal.clone().map(|condition| {
                    rustic_agent::task::goal::GoalState {
                        condition,
                        turns: row.goal_turns.max(0) as u32,
                    }
                }))),
                last_input_tokens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
            },
        );
    }

    // Keep the frontend-visible goal in sync with the DB — the executor and
    // event forwarder clear tasks.goal on "met" without touching TaskInfo.
    // Same for updated_at: only the DB row is bumped as turns run, so the
    // cached TaskInfo would otherwise report the chat's creation time forever.
    for row in &rows {
        if let Some(t) = agent.tasks.get_mut(&row.id) {
            t.info.goal = row.goal.clone();
            t.info.goal_turns = row.goal_turns.max(0) as u32;
            t.info.goal_status = row.goal_status.clone();
            t.info.goal_reason = row.goal_reason.clone();
            t.info.updated_at = row.updated_at.clone();
        }
    }

    Ok(rows
        .iter()
        .filter_map(|row| agent.tasks.get(&row.id).map(|t| t.info.clone()))
        .collect())
}

const MESSAGE_DTO_CACHE_CAP: usize = 32;

/// Parse persisted message rows into history, as the send path does.
pub fn messages_from_rows(rows: &[rustic_db::models::MessageRow]) -> Vec<Message> {
    rows.iter()
        .map(|row| {
            let role = match row.role.as_str() {
                "user" => Role::User,
                _ => Role::Assistant,
            };
            let content: Vec<ContentBlock> = serde_json::from_str(&row.content_json)
                .unwrap_or_else(|_| {
                    vec![ContentBlock::Text {
                        text: row.content_json.clone(),
                    }]
                });
            Message { role, content }
        })
        .collect()
}

/// Reload `task_id`'s history from the DB if it was evicted (or is cold and
/// empty), so commands that read or mutate history in place see the real
/// transcript. Takes the agent lock itself; call it before locking.
pub fn ensure_messages_loaded(state: &AppState, task_id: &str) {
    let needs = {
        let mut agent = state.agent.lock_safe();
        let evicted = agent.is_history_evicted(task_id);
        let empty = agent
            .tasks
            .get(task_id)
            .is_some_and(|t| t.messages.is_empty());
        if !(evicted || empty) {
            agent.touch_history(task_id);
        }
        evicted || empty
    };
    if !needs {
        return;
    }
    let rows = state
        .db
        .lock_safe()
        .get_messages_for_task(task_id)
        .unwrap_or_default();
    let restored = messages_from_rows(&rows);
    let mut agent = state.agent.lock_safe();
    if let Some(task) = agent.tasks.get_mut(task_id) {
        if task.messages.is_empty() && !restored.is_empty() {
            task.messages = restored;
        }
    }
    agent.mark_history_loaded(task_id);
}

/// Drop idle chat histories beyond the most recent `LOADED_HISTORY_KEEP`.
/// Cheap to call after every turn; logs what it evicted.
pub fn evict_idle_histories(state: &AppState) {
    let evicted = state
        .agent
        .lock_safe()
        .evict_idle_histories(crate::state::LOADED_HISTORY_KEEP);
    if !evicted.is_empty() {
        let mut cache = message_dto_cache().lock_safe();
        for id in &evicted {
            cache.remove(id);
        }
        tracing::info!(target: "rustic::history", count = evicted.len(), "evicted idle chat histories from memory");
    }
}

/// Per-task cache of slimmed in-memory transcripts, keyed by an exact history fingerprint.
type DtoCache = Mutex<HashMap<String, (u64, Vec<MessageDto>)>>;

fn message_dto_cache() -> &'static DtoCache {
    static CACHE: OnceLock<DtoCache> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Load a chat's transcript as DTOs (live in-memory history first, else the DB), with synthetic injections stripped and archived history merged in.
pub fn get_task_messages(state: &AppState, task_id: &str) -> Result<Vec<MessageDto>, String> {
    let times: HashMap<i64, String> = state
        .read_db(|db| db.get_message_times(task_id).unwrap_or_default())
        .into_iter()
        .collect();
    let mem_dtos: Option<Vec<MessageDto>> = {
        let mut agent = state.agent.lock_safe();
        if agent
            .tasks
            .get(task_id)
            .is_some_and(|t| !t.messages.is_empty())
        {
            agent.touch_history(task_id);
        }
        agent
            .tasks
            .get(task_id)
            .filter(|task| !task.messages.is_empty())
            .map(|task| {
                let fingerprint = rustic_agent::history_dto::history_fingerprint(&task.messages);
                let mut cache = message_dto_cache().lock_safe();
                if let Some((cached_fp, cached)) = cache.get(task_id) {
                    if *cached_fp == fingerprint {
                        return cached.clone();
                    }
                }
                let built: Vec<MessageDto> = task
                    .messages
                    .iter()
                    .enumerate()
                    .filter_map(|(i, m)| {
                        let clean = strip_synthetic_blocks(m)?;
                        Some(MessageDto {
                            role: match m.role {
                                Role::User => "user".to_string(),
                                Role::Assistant => "assistant".to_string(),
                                Role::System => "system".to_string(),
                            },
                            content: rustic_agent::history_dto::slim_content(&clean),
                            turn_usage: None,
                            sort_order: Some(i as i64),
                            created_at: None,
                        })
                    })
                    .collect();
                if cache.len() >= MESSAGE_DTO_CACHE_CAP {
                    cache.clear();
                }
                cache.insert(task_id.to_string(), (fingerprint, built.clone()));
                built
            })
    };
    if let Some(mut dtos) = mem_dtos {
        for dto in dtos.iter_mut() {
            dto.created_at = dto.sort_order.and_then(|i| times.get(&i).cloned());
        }
        let archived = state.read_db(|db| archived_history_dtos(db, task_id));
        return Ok(merge_archived_history(archived, dtos));
    }

    let rows = state
        .read_db(|db| db.get_messages_for_task(task_id))
        .map_err(|e| e.to_string())?;

    let mut dtos = Vec::new();
    let mut messages_for_cache = Vec::new();
    for row in &rows {
        let role = match row.role.as_str() {
            "user" => Role::User,
            _ => Role::Assistant,
        };
        let content: Vec<ContentBlock> =
            serde_json::from_str(&row.content_json).unwrap_or_else(|e| {
                tracing::warn!(
                    "[get_task_messages] Failed to deserialize content_json for message {}: {}. Falling back to raw text.",
                    row.id,
                    e
                );
                vec![ContentBlock::Text {
                    text: row.content_json.clone(),
                }]
            });
        let turn_usage: Option<TurnUsage> = row
            .turn_usage_json
            .as_deref()
            .and_then(|j| serde_json::from_str(j).ok());
        let msg_for_cache = Message { role, content };
        if let Some(clean_content) = strip_synthetic_blocks(&msg_for_cache) {
            dtos.push(MessageDto {
                role: row.role.clone(),
                content: rustic_agent::history_dto::slim_content(&clean_content),
                turn_usage,
                sort_order: Some(row.sort_order),
                created_at: Some(row.created_at.clone()),
            });
        }
        messages_for_cache.push(msg_for_cache);
    }

    if !rows.is_empty() {
        let mut agent = state.agent.lock_safe();
        if let Some(task) = agent.tasks.get_mut(task_id) {
            task.messages = messages_for_cache;
        }
        agent.mark_history_loaded(task_id);
    }

    let archived = state.read_db(|db| archived_history_dtos(db, task_id));
    Ok(merge_archived_history(archived, dtos))
}

#[cfg(test)]
mod eviction_tests {
    use super::*;
    use rustic_db::models::{MessageRow, ProjectRow, TaskRow};

    fn text(role: Role, s: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text { text: s.into() }],
        }
    }

    /// A state with `n` idle tasks t0..tn, each with two persisted and loaded messages, used in that order.
    fn seeded(n: usize) -> AppState {
        let state = AppState::new(rustic_db::Database::in_memory().unwrap());
        state
            .db
            .lock_safe()
            .insert_project(&ProjectRow {
                id: "p".into(),
                name: "p".into(),
                root_path: "/tmp/p".into(),
                created_at: "2026-01-01 00:00:00".into(),
                settings_json: None,
                sort_order: 0,
            })
            .unwrap();
        for i in 0..n {
            let id = format!("t{i}");
            let msgs = vec![
                text(Role::User, &format!("q{i}")),
                text(Role::Assistant, &format!("a{i}")),
            ];
            {
                let db = state.db.lock_safe();
                db.insert_task(&TaskRow {
                    id: id.clone(),
                    project_id: "p".into(),
                    title: id.clone(),
                    status: "Completed".into(),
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
                    origin_task_id: None,
                })
                .unwrap();
                for (j, m) in msgs.iter().enumerate() {
                    db.upsert_message(&MessageRow {
                        id: format!("{id}-{j}"),
                        task_id: id.clone(),
                        role: if j == 0 { "user" } else { "assistant" }.into(),
                        content_json: serde_json::to_string(&m.content).unwrap(),
                        created_at: "2026-01-01 00:00:00".into(),
                        sort_order: j as i64,
                        turn_usage_json: None,
                    })
                    .unwrap();
                }
            }
            let mut agent = state.agent.lock_safe();
            agent.tasks.insert(
                id.clone(),
                AgentTask {
                    info: TaskInfo {
                        id: id.clone(),
                        project_id: "p".into(),
                        title: id.clone(),
                        status: TaskStatus::Completed,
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
                    },
                    messages: msgs,
                    permissions: rustic_agent::PermissionLevel::FullAuto,
                    sensitive_files_allowed: false,
                    is_plan_mode: false,
                    shared_permissions: None,
                    goal: rustic_agent::task::goal::new_goal_slot(),
                    last_input_tokens: Arc::new(std::sync::atomic::AtomicU32::new(0)),
                },
            );
            agent.mark_history_loaded(&id);
        }
        state
    }

    fn db_rows(state: &AppState, id: &str) -> Vec<String> {
        state
            .db
            .lock_safe()
            .get_messages_for_task(id)
            .unwrap()
            .into_iter()
            .map(|r| r.content_json)
            .collect()
    }

    #[test]
    fn lru_keeps_the_ten_most_recent() {
        let state = seeded(13);
        state.agent.lock_safe().touch_history("t0");
        evict_idle_histories(&state);
        let agent = state.agent.lock_safe();
        let loaded = agent
            .tasks
            .values()
            .filter(|t| !t.messages.is_empty())
            .count();
        assert_eq!(loaded, crate::state::LOADED_HISTORY_KEEP);
        assert_eq!(
            agent.tasks["t0"].messages.len(),
            2,
            "recently touched t0 stays"
        );
        for id in ["t1", "t2", "t3"] {
            assert!(agent.is_history_evicted(id), "{id} is among the oldest");
        }
    }

    #[test]
    fn active_and_parked_tasks_are_never_evicted() {
        let state = seeded(12);
        {
            let mut agent = state.agent.lock_safe();
            agent.tasks.get_mut("t0").unwrap().info.status = TaskStatus::Running;
            agent.tasks.get_mut("t1").unwrap().info.status = TaskStatus::WaitingOnSubagents;
            agent.tasks.get_mut("t2").unwrap().info.project_id =
                rustic_core::workspace::project::HUB_PROJECT_ID.into();
        }
        assert_eq!(state.agent.lock_safe().evict_idle_histories(0).len(), 9);
        let agent = state.agent.lock_safe();
        for id in ["t0", "t1", "t2"] {
            assert_eq!(agent.tasks[id].messages.len(), 2, "{id} kept");
            assert!(!agent.is_history_evicted(id));
        }
    }

    #[test]
    fn evicted_history_reloads_before_mutation_and_db_is_untouched() {
        let state = seeded(1);
        let before = db_rows(&state, "t0");
        assert_eq!(
            state.agent.lock_safe().evict_idle_histories(0),
            vec!["t0".to_string()]
        );
        assert!(state.agent.lock_safe().tasks["t0"].messages.is_empty());
        assert!(state.agent.lock_safe().refuses_history_write("t0", 0));

        // switch_model, truncate, repair and send all call this before touching history.
        ensure_messages_loaded(&state, "t0");
        {
            let agent = state.agent.lock_safe();
            assert!(!agent.is_history_evicted("t0"));
            assert_eq!(
                agent.tasks["t0"].messages.len(),
                2,
                "switch_model sees a non-initial chat"
            );
            assert!(!agent.refuses_history_write("t0", 0));
        }
        assert_eq!(db_rows(&state, "t0"), before, "reload never writes the DB");

        state
            .agent
            .lock_safe()
            .tasks
            .get_mut("t0")
            .unwrap()
            .messages
            .push(text(Role::User, "next"));
        assert_eq!(
            state.agent.lock_safe().tasks["t0"].messages.len(),
            3,
            "send appends after restored history"
        );
    }

    #[test]
    fn view_after_eviction_restores_and_clears_the_flag() {
        let state = seeded(1);
        state.agent.lock_safe().evict_idle_histories(0);
        assert_eq!(get_task_messages(&state, "t0").unwrap().len(), 2);
        let agent = state.agent.lock_safe();
        assert!(!agent.is_history_evicted("t0"));
        assert_eq!(agent.tasks["t0"].messages.len(), 2);
    }
}
