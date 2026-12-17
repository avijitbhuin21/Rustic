//! `search_chats` / `read_chat` for the hub: find the chat the user means
//! across every project (removed ones included), CLI chats and sub-agents, and
//! read any transcript a page at a time. Read-only: nothing here loads a chat
//! into the live task table or changes its history bookkeeping.

use std::collections::HashMap;
use std::path::Path;

use rustic_agent::{
    parse_search_terms, peer_status_str, ChatEntry, ChatSearchHit, ChatSearchRequest,
    ChatTranscriptPage, ReadChatRequest,
};
use rustic_db::{ChatMeta, ExternalAgentSessionRow, SubagentRecord};
use serde_json::Value;

use crate::external_agents::activity::{self, ActivityEvent, ActivityKind};
use crate::state::AppState;
use crate::sync_ext::MutexExt;

/// Text blocks the executor injects; never search results or transcript lines.
/// Mirrors `isSyntheticInjection` in `src/state/agent.js` plus condensed summaries.
pub const SYNTHETIC_PREFIXES: &[&str] = &[
    "[Project Memory]",
    "[Sub-agent '",
    "[All sub-agents",
    "[SYSTEM NUDGE",
    "[Messages from orchestrator]",
    "[Todo checklist reminder",
    "[Soft turn ceiling",
    "[Goal loop",
    "[Child task update]",
    "[Model switched after refusal",
    "SYSTEM: background terminal update",
    "SYSTEM: one or more background terminals",
    "<project_structure>",
    "[Context Condensed",
];

/// Activity rows read per CLI chat (prompts, tool calls, replies).
const CLI_ACTIVITY_ROWS: usize = 5_000;
const SNIPPETS_PER_HIT: usize = 3;
const MAX_ENTRY_CHARS: usize = 1_500;
const MAX_TOOL_LINE_CHARS: usize = 200;

fn is_synthetic(text: &str) -> bool {
    SYNTHETIC_PREFIXES.iter().any(|p| text.starts_with(p))
}

/// Cap `s` at `cap` characters, saying how much was cut.
fn cap_chars(s: &str, cap: usize) -> String {
    let n = s.chars().count();
    if n <= cap {
        return s.to_string();
    }
    let cut: String = s.chars().take(cap).collect();
    format!("{}… ({} more chars)", cut.trim_end(), n - cap)
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Terms (lowercase) that occur in `text`.
fn terms_in(text: &str, terms: &[String]) -> Vec<String> {
    let lower = text.to_lowercase();
    terms
        .iter()
        .filter(|t| lower.contains(t.as_str()))
        .cloned()
        .collect()
}

/// About 220 characters of `text` around its first match of any term, on one line.
pub fn snippet(text: &str, terms: &[String]) -> String {
    let flat = one_line(text);
    let chars: Vec<char> = flat.chars().collect();
    let lower: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let hit = terms.iter().filter_map(|t| {
        let needle: Vec<char> = t.chars().collect();
        if needle.is_empty() || needle.len() > lower.len() {
            return None;
        }
        (0..=lower.len() - needle.len()).find(|&i| lower[i..i + needle.len()] == needle[..])
    });
    let at = hit.min().unwrap_or(0);
    let start = at.saturating_sub(70);
    let end = (at + 150).min(chars.len());
    let mut s: String = chars[start..end].iter().collect();
    if start > 0 {
        s = format!("…{}", s);
    }
    if end < chars.len() {
        s.push('…');
    }
    s
}

/// "user" / "agent" label for a stored role.
fn speaker(role: &str) -> &'static str {
    if role == "user" {
        "user"
    } else {
        "agent"
    }
}

/// A chat project filter: id, exact name or unique name substring, removed projects included.
fn resolve_project_filter(meta: &[ChatMeta], key: &str) -> Result<String, String> {
    let k = key.trim().to_lowercase();
    let mut projects: Vec<(&str, &str)> = meta
        .iter()
        .map(|m| (m.project_id.as_str(), m.project_name.as_str()))
        .collect();
    projects.sort();
    projects.dedup();
    if let Some((id, _)) = projects
        .iter()
        .find(|(id, name)| *id == key || name.to_lowercase() == k)
    {
        return Ok(id.to_string());
    }
    let partial: Vec<&(&str, &str)> = projects
        .iter()
        .filter(|(_, name)| name.to_lowercase().contains(&k))
        .collect();
    match partial.as_slice() {
        [one] => Ok(one.0.to_string()),
        [] => Err(format!("no project with chats matches \"{}\".", key)),
        many => Err(format!(
            "\"{}\" matches several projects ({}); use the exact name or id.",
            key,
            many.iter().map(|p| p.1).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// Live status of a loaded Rustic chat, else its stored status.
fn rustic_status(state: &AppState, task_id: &str, stored: &str) -> String {
    state
        .agent
        .lock_safe()
        .tasks
        .get(task_id)
        .map(|t| peer_status_str(&t.info.status).to_string())
        .unwrap_or_else(|| stored.to_lowercase())
}

/// Name and archived flag of every project that has a row, keyed by id.
fn project_index(meta: &[ChatMeta]) -> HashMap<String, (String, bool)> {
    meta.iter()
        .map(|m| {
            (
                m.project_id.clone(),
                (m.project_name.clone(), m.project_archived),
            )
        })
        .collect()
}

fn cli_title(row: &ExternalAgentSessionRow) -> String {
    row.title
        .clone()
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(|| {
            crate::external_agents::AgentKind::from_str(&row.agent)
                .map(|a| format!("{} session", a.label()))
                .unwrap_or_else(|| format!("{} session", row.agent))
        })
}

fn subagent_title(r: &SubagentRecord) -> String {
    if !r.name.trim().is_empty() {
        return r.name.trim().to_string();
    }
    let first = r
        .prompt
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    cap_chars(first.trim(), 60)
}

/// Candidate under construction while scoring.
struct Candidate {
    hit: ChatSearchHit,
    text_terms: Vec<String>,
    title_terms: Vec<String>,
}

impl Candidate {
    fn score(&self, n_terms: usize) -> (usize, i64, String) {
        let mut all: Vec<&String> = self.text_terms.iter().chain(&self.title_terms).collect();
        all.sort();
        all.dedup();
        let distinct = all.len().min(n_terms);
        let weight =
            (self.title_terms.len() as i64) * 4 + ((self.hit.hits as f64 + 1.0).ln() * 3.0) as i64;
        (distinct, weight, self.hit.updated_at.clone())
    }
}

/// Run `search_chats`.
pub fn search_chats(
    state: &AppState,
    activity_dir: &Path,
    req: &ChatSearchRequest,
) -> Result<Vec<ChatSearchHit>, String> {
    let terms = parse_search_terms(&req.query);
    if terms.is_empty() {
        return Err("`query` has no usable keywords.".into());
    }
    let (meta, stats, subs, clis) = state.read_db(|db| {
        (
            db.list_chat_meta().unwrap_or_default(),
            db.chat_term_stats(&terms, SYNTHETIC_PREFIXES),
            db.subagents_matching(&terms).unwrap_or_default(),
            db.list_all_external_agent_sessions().unwrap_or_default(),
        )
    });
    let stats = stats.map_err(|e| format!("chat search failed: {e}"))?;
    let only_project = match req.project.as_deref() {
        Some(p) => Some(resolve_project_filter(&meta, p)?),
        None => None,
    };
    let projects = project_index(&meta);
    let in_scope = |project_id: &str| only_project.as_deref().is_none_or(|p| p == project_id);
    let stats_by_id: HashMap<&str, &rustic_db::ChatTermStats> =
        stats.iter().map(|s| (s.task_id.as_str(), s)).collect();
    let meta_by_id: HashMap<&str, &ChatMeta> =
        meta.iter().map(|m| (m.task_id.as_str(), m)).collect();

    let mut cands: Vec<Candidate> = Vec::new();
    for m in &meta {
        if m.task_id == req.hub_task_id || !in_scope(&m.project_id) {
            continue;
        }
        let title_terms = terms_in(&format!("{} {}", m.title, m.project_name), &terms);
        let st = stats_by_id.get(m.task_id.as_str());
        if title_terms.is_empty() && st.is_none() {
            continue;
        }
        let text_terms: Vec<String> = st
            .map(|s| {
                terms
                    .iter()
                    .zip(&s.hits)
                    .filter(|(_, n)| **n > 0)
                    .map(|(t, _)| t.clone())
                    .collect()
            })
            .unwrap_or_default();
        let hits = st
            .map(|s| s.hits.iter().sum::<i64>().max(0) as usize)
            .unwrap_or(0);
        let mut matched = title_terms.clone();
        for t in &text_terms {
            if !matched.contains(t) {
                matched.push(t.clone());
            }
        }
        cands.push(Candidate {
            hit: ChatSearchHit {
                chat_id: m.task_id.clone(),
                subagent_id: None,
                kind: "rustic".into(),
                title: m.title.clone(),
                project_name: m.project_name.clone(),
                project_archived: m.project_archived,
                status: rustic_status(state, &m.task_id, &m.status),
                updated_at: st
                    .map(|s| s.last_hit_at.clone())
                    .filter(|t| t > &m.updated_at)
                    .unwrap_or_else(|| m.updated_at.clone()),
                matched_terms: matched,
                hits,
                snippets: Vec::new(),
                origin_task_id: m.origin_task_id.clone(),
            },
            text_terms,
            title_terms,
        });
    }

    for row in &clis {
        if !in_scope(&row.project_id) {
            continue;
        }
        let (project_name, archived) =
            projects.get(&row.project_id).cloned().unwrap_or_else(|| {
                (
                    crate::hub::broker::workspace_project_name(state, &row.project_id),
                    false,
                )
            });
        let title = cli_title(row);
        let title_terms = terms_in(&format!("{} {}", title, project_name), &terms);
        let events = activity::read(activity_dir, &row.id, CLI_ACTIVITY_ROWS);
        let mut text_terms: Vec<String> = Vec::new();
        let mut hits = 0usize;
        let mut snippets: Vec<String> = Vec::new();
        for e in &events {
            let Some(text) = cli_event_text(e) else {
                continue;
            };
            let found = terms_in(&text, &terms);
            if found.is_empty() {
                continue;
            }
            hits += 1;
            if snippets.len() < SNIPPETS_PER_HIT {
                let who = if e.kind == ActivityKind::Prompt {
                    "user"
                } else {
                    "agent"
                };
                snippets.push(format!("{}: {}", who, snippet(&text, &terms)));
            }
            for t in found {
                if !text_terms.contains(&t) {
                    text_terms.push(t);
                }
            }
        }
        if title_terms.is_empty() && text_terms.is_empty() {
            continue;
        }
        let mut matched = title_terms.clone();
        matched.extend(
            text_terms
                .iter()
                .filter(|t| !title_terms.contains(t))
                .cloned(),
        );
        cands.push(Candidate {
            hit: ChatSearchHit {
                chat_id: row.id.clone(),
                subagent_id: None,
                kind: row.agent.clone(),
                title,
                project_name,
                project_archived: archived,
                status: cli_status(&events),
                updated_at: row
                    .last_active_at
                    .clone()
                    .unwrap_or_else(|| row.updated_at.clone()),
                matched_terms: matched,
                hits,
                snippets,
                origin_task_id: row.origin_task_id.clone(),
            },
            text_terms,
            title_terms,
        });
    }

    for r in &subs {
        let Some(parent) = meta_by_id.get(r.task_id.as_str()) else {
            continue;
        };
        if parent.task_id == req.hub_task_id || !in_scope(&parent.project_id) {
            continue;
        }
        let title = subagent_title(r);
        let fields = [
            ("brief", r.prompt.as_str()),
            ("summary", r.summary.as_str()),
            ("output", r.output_text.as_str()),
        ];
        let mut text_terms: Vec<String> = Vec::new();
        let mut snippets: Vec<String> = Vec::new();
        let mut hits = 0usize;
        for (label, text) in fields {
            let found = terms_in(text, &terms);
            if found.is_empty() {
                continue;
            }
            hits += 1;
            snippets.push(format!("{}: {}", label, snippet(text, &terms)));
            for t in found {
                if !text_terms.contains(&t) {
                    text_terms.push(t);
                }
            }
        }
        let title_terms = terms_in(&r.name, &terms);
        let mut matched = title_terms.clone();
        matched.extend(
            text_terms
                .iter()
                .filter(|t| !title_terms.contains(t))
                .cloned(),
        );
        if matched.is_empty() {
            continue;
        }
        cands.push(Candidate {
            hit: ChatSearchHit {
                chat_id: r.task_id.clone(),
                subagent_id: Some(r.agent_id.clone()),
                kind: "subagent".into(),
                title: format!("{} (in chat \"{}\")", title, parent.title),
                project_name: parent.project_name.clone(),
                project_archived: parent.project_archived,
                status: r.status.to_lowercase(),
                updated_at: r.updated_at.clone(),
                matched_terms: matched,
                hits,
                snippets,
                origin_task_id: None,
            },
            text_terms,
            title_terms,
        });
    }

    let n = terms.len();
    cands.sort_by_key(|c| std::cmp::Reverse(c.score(n)));
    cands.truncate(req.limit.max(1));

    for c in cands.iter_mut().filter(|c| c.hit.kind == "rustic") {
        let blocks = state
            .read_db(|db| {
                db.chat_matching_blocks(
                    &c.hit.chat_id,
                    &terms,
                    SYNTHETIC_PREFIXES,
                    SNIPPETS_PER_HIT,
                )
            })
            .unwrap_or_default();
        c.hit.snippets = blocks
            .iter()
            .map(|b| format!("{}: {}", speaker(&b.role), snippet(&b.text, &terms)))
            .collect();
    }
    Ok(cands.into_iter().map(|c| c.hit).collect())
}

/// Searchable / readable text of one CLI activity row.
fn cli_event_text(e: &ActivityEvent) -> Option<String> {
    match e.kind {
        ActivityKind::Prompt | ActivityKind::Stop => e.text.clone(),
        ActivityKind::Tool if e.phase.as_deref() == Some("start") => e.text.clone(),
        _ => None,
    }
}

/// Coarse status of a CLI chat from its last activity row.
fn cli_status(events: &[ActivityEvent]) -> String {
    match events.last().map(|e| e.kind) {
        Some(ActivityKind::Stop) | None => "idle".into(),
        Some(ActivityKind::Approval) => "waiting for approval".into(),
        _ => "mid-turn (or interrupted)".into(),
    }
}

/// One-line summary of a tool call's input.
fn tool_input_summary(input: &Value) -> String {
    const KEYS: [&str; 10] = [
        "command",
        "path",
        "file_path",
        "query",
        "pattern",
        "url",
        "task_id",
        "chat_id",
        "description",
        "prompt",
    ];
    let line = KEYS
        .iter()
        .find_map(|k| input.get(k).and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| input.to_string());
    cap_chars(&one_line(&line), MAX_TOOL_LINE_CHARS)
}

/// Text of a tool_result block's `content` (string or block list).
fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        other => other.to_string(),
    }
}

/// A stored message as a transcript entry, or `None` when nothing readable is left.
pub fn message_entry(role: &str, blocks: &[Value], at: Option<String>) -> Option<ChatEntry> {
    let mut parts: Vec<String> = Vec::new();
    let mut only_results = true;
    for b in blocks {
        match b.get("type").and_then(Value::as_str).unwrap_or("") {
            "text" => {
                let t = b.get("text").and_then(Value::as_str).unwrap_or("");
                if t.trim().is_empty() || is_synthetic(t) {
                    continue;
                }
                only_results = false;
                parts.push(t.trim().to_string());
            }
            "tool_use" => {
                only_results = false;
                let name = b.get("name").and_then(Value::as_str).unwrap_or("tool");
                parts.push(format!(
                    "→ {} {}",
                    name,
                    tool_input_summary(b.get("input").unwrap_or(&Value::Null))
                ));
            }
            "tool_result" => {
                let err = b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let text = tool_result_text(b.get("content").unwrap_or(&Value::Null));
                parts.push(format!(
                    "← {}{}",
                    if err { "error: " } else { "" },
                    cap_chars(&one_line(&text), MAX_TOOL_LINE_CHARS)
                ));
            }
            "image" => {
                only_results = false;
                parts.push("[image]".into());
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        return None;
    }
    let role = match (role, only_results) {
        ("user", true) => "tool results",
        ("user", false) => "user",
        _ => "assistant",
    };
    Some(ChatEntry {
        index: 0,
        role: role.into(),
        at,
        text: cap_chars(&parts.join("\n"), MAX_ENTRY_CHARS),
    })
}

/// Number the entries and cut the requested page.
pub fn page_entries(
    mut entries: Vec<ChatEntry>,
    req: &ReadChatRequest,
) -> (usize, Vec<ChatEntry>, Vec<usize>) {
    for (i, e) in entries.iter_mut().enumerate() {
        e.index = i;
    }
    let total = entries.len();
    let limit = req.limit.max(1);
    let matches: Vec<usize> = match req.query.as_deref() {
        Some(q) => {
            let terms = parse_search_terms(q);
            entries
                .iter()
                .filter(|e| !terms_in(&e.text, &terms).is_empty())
                .map(|e| e.index)
                .collect()
        }
        None => Vec::new(),
    };
    let start = match (matches.first(), req.offset) {
        (Some(m), _) => m.saturating_sub(limit / 3),
        (None, Some(o)) => o.min(total.saturating_sub(1)),
        (None, None) => total.saturating_sub(limit),
    };
    let page: Vec<ChatEntry> = entries.into_iter().skip(start).take(limit).collect();
    (total, page, matches)
}

/// Run `read_chat`.
pub fn read_chat(
    state: &AppState,
    activity_dir: &Path,
    req: &ReadChatRequest,
) -> Result<ChatTranscriptPage, String> {
    let id = req.chat_id.trim();
    let meta = state.read_db(|db| db.list_chat_meta().unwrap_or_default());
    if let Some(m) = meta.iter().find(|m| m.task_id == id) {
        let (entries, status, title, kind) = match req.subagent_id.as_deref() {
            Some(sub) => {
                let (entries, status, name) = subagent_entries(state, id, sub)?;
                (
                    entries,
                    status,
                    format!("{} (in chat \"{}\")", name, m.title),
                    "subagent",
                )
            }
            None => (
                rustic_entries(state, id),
                rustic_status(state, id, &m.status),
                m.title.clone(),
                "rustic",
            ),
        };
        let (total, entries, matches) = page_entries(entries, req);
        return Ok(ChatTranscriptPage {
            chat_id: id.to_string(),
            subagent_id: req.subagent_id.clone(),
            kind: kind.into(),
            title,
            project_name: m.project_name.clone(),
            project_archived: m.project_archived,
            status,
            total,
            entries,
            matches,
        });
    }
    let row = state
        .read_db(|db| db.get_external_agent_session(id))
        .ok()
        .flatten()
        .ok_or_else(|| {
            format!(
                "no chat \"{}\". Use a chat_id from `search_chats` or `list_tasks`.",
                id
            )
        })?;
    if req.subagent_id.is_some() {
        return Err("CLI chats have no Rustic sub-agents; drop `subagent_id`.".into());
    }
    let projects = project_index(&meta);
    let (project_name, archived) = projects.get(&row.project_id).cloned().unwrap_or_else(|| {
        (
            crate::hub::broker::workspace_project_name(state, &row.project_id),
            false,
        )
    });
    let events = activity::read(activity_dir, &row.id, CLI_ACTIVITY_ROWS);
    let entries: Vec<ChatEntry> = events
        .iter()
        .filter_map(|e| {
            let at = Some(format_ms(e.ts));
            let (role, text) = match e.kind {
                ActivityKind::Prompt => ("user", e.text.clone()?),
                ActivityKind::Stop => (
                    "assistant",
                    e.text.clone().unwrap_or_else(|| "(turn ended)".into()),
                ),
                ActivityKind::Tool if e.phase.as_deref() == Some("start") => (
                    "tool",
                    format!(
                        "→ {} {}",
                        e.tool.as_deref().unwrap_or("tool"),
                        e.text.as_deref().unwrap_or("")
                    ),
                ),
                ActivityKind::Tool if e.error => (
                    "tool",
                    format!("← {} failed", e.tool.as_deref().unwrap_or("tool")),
                ),
                ActivityKind::Approval => (
                    "approval",
                    format!("asked to approve {}", e.tool.as_deref().unwrap_or("a tool")),
                ),
                _ => return None,
            };
            Some(ChatEntry {
                index: 0,
                role: role.into(),
                at,
                text,
            })
        })
        .collect();
    let (total, entries, matches) = page_entries(entries, req);
    Ok(ChatTranscriptPage {
        chat_id: row.id.clone(),
        subagent_id: None,
        kind: row.agent.clone(),
        title: cli_title(&row),
        project_name,
        project_archived: archived,
        status: format!(
            "{} (from Rustic's activity log: prompts and replies are shortened to 600 characters)",
            cli_status(&events)
        ),
        total,
        entries,
        matches,
    })
}

/// Unix milliseconds as `YYYY-MM-DD HH:MM:SS` UTC.
fn format_ms(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|d| d.format("%Y-%m-%d %H:%M:%S").to_string())
        .unwrap_or_default()
}

/// A Rustic chat's entries: condensed-away history first, then the live
/// history when it is loaded (it can be ahead of the DB mid-turn), else the DB.
fn rustic_entries(state: &AppState, task_id: &str) -> Vec<ChatEntry> {
    let (archived, rows) = state.read_db(|db| {
        (
            db.get_archived_messages(task_id).unwrap_or_default(),
            db.get_messages_for_task(task_id).unwrap_or_default(),
        )
    });
    let mut out: Vec<ChatEntry> = archived
        .iter()
        .filter_map(|r| {
            let blocks: Vec<Value> = serde_json::from_str(&r.content_json).unwrap_or_default();
            message_entry(&r.role, &blocks, Some(r.created_at.clone()))
        })
        .collect();
    let live: Option<Vec<(String, Vec<Value>)>> = {
        let agent = state.agent.lock_safe();
        agent
            .tasks
            .get(task_id)
            .filter(|t| t.messages.len() > rows.len())
            .map(|t| {
                t.messages
                    .iter()
                    .map(|m| {
                        let role = if matches!(m.role, rustic_agent::Role::User) {
                            "user"
                        } else {
                            "assistant"
                        };
                        (
                            role.to_string(),
                            serde_json::to_value(&m.content)
                                .ok()
                                .and_then(|v| v.as_array().cloned())
                                .unwrap_or_default(),
                        )
                    })
                    .collect()
            })
    };
    match live {
        Some(msgs) => {
            let times: HashMap<usize, String> = rows
                .iter()
                .map(|r| (r.sort_order as usize, r.created_at.clone()))
                .collect();
            out.extend(msgs.iter().enumerate().filter_map(|(i, (role, blocks))| {
                message_entry(role, blocks, times.get(&i).cloned())
            }));
        }
        None => out.extend(rows.iter().filter_map(|r| {
            let blocks: Vec<Value> = serde_json::from_str(&r.content_json).unwrap_or_default();
            message_entry(&r.role, &blocks, Some(r.created_at.clone()))
        })),
    }
    out
}

/// A sub-agent's brief, tool calls and output as entries, with its status and name.
fn subagent_entries(
    state: &AppState,
    task_id: &str,
    agent_id: &str,
) -> Result<(Vec<ChatEntry>, String, String), String> {
    let (records, replay) = state.read_db(|db| {
        (
            db.get_subagent_records_for_task(task_id)
                .unwrap_or_default(),
            db.get_subagent_replay(task_id, agent_id).ok().flatten(),
        )
    });
    let r = records
        .iter()
        .find(|r| r.agent_id == agent_id)
        .ok_or_else(|| {
            let ids: Vec<&str> = records.iter().map(|r| r.agent_id.as_str()).collect();
            if ids.is_empty() {
                format!("chat {} has no sub-agents.", task_id)
            } else {
                format!(
                    "no sub-agent \"{}\" in chat {} (it has: {}).",
                    agent_id,
                    task_id,
                    ids.join(", ")
                )
            }
        })?;
    let (output, calls_json) = replay.unwrap_or_else(|| (r.output_text.clone(), "[]".into()));
    let mut entries = vec![ChatEntry {
        index: 0,
        role: "brief".into(),
        at: Some(r.created_at.clone()),
        text: cap_chars(r.prompt.trim(), MAX_ENTRY_CHARS * 2),
    }];
    let calls: Vec<Value> = serde_json::from_str(&calls_json).unwrap_or_default();
    for c in &calls {
        let name = c.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
        let mut text = format!(
            "→ {} {}",
            name,
            tool_input_summary(c.get("input").unwrap_or(&Value::Null))
        );
        if let Some(res) = c.get("result").and_then(Value::as_str) {
            let err = c.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            text.push_str(&format!(
                "\n← {}{}",
                if err { "error: " } else { "" },
                cap_chars(&one_line(res), MAX_TOOL_LINE_CHARS)
            ));
        }
        entries.push(ChatEntry {
            index: 0,
            role: "tool".into(),
            at: None,
            text,
        });
    }
    if !output.trim().is_empty() {
        entries.push(ChatEntry {
            index: 0,
            role: "sub-agent output".into(),
            at: Some(r.updated_at.clone()),
            text: cap_chars(output.trim(), MAX_ENTRY_CHARS * 2),
        });
    }
    if !r.summary.trim().is_empty() && r.summary.trim() != output.trim() {
        entries.push(ChatEntry {
            index: 0,
            role: "final report".into(),
            at: Some(r.updated_at.clone()),
            text: cap_chars(r.summary.trim(), MAX_ENTRY_CHARS * 2),
        });
    }
    if !r.error.trim().is_empty() {
        entries.push(ChatEntry {
            index: 0,
            role: "error".into(),
            at: Some(r.updated_at.clone()),
            text: cap_chars(r.error.trim(), MAX_ENTRY_CHARS),
        });
    }
    Ok((entries, r.status.to_lowercase(), subagent_title(r)))
}
