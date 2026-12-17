//! Broker trait for the "All projects" hub agent.
//!
//! A hub task (one whose project is the Rustic-Agent hub) manages work across
//! every registered project: it lists projects, creates them, and spawns,
//! watches, nudges and stops ordinary tasks inside them. The host owns the
//! project and task tables, so it implements [`HubAgents`]; this crate only
//! defines the contract and the formatting both sides share — the same split
//! as `peer_broker::PeerAgents`.

use super::peer_broker::PeerAgentInfo;

/// Prefix stamped on a message a hub task sends into one of its children.
/// Keep in sync with `isSyntheticInjection` / the capsule matcher in
/// `src/components/agent/chat-turn.jsx`.
pub const MANAGER_MESSAGE_PREFIX: &str = "MANAGER MESSAGE";

/// Prefix of the update a hub task receives when its children change state.
pub const HUB_CHILD_UPDATE_PREFIX: &str = "[Child task update]";

/// One registered project, as the hub sees it.
#[derive(Debug, Clone)]
pub struct HubProject {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub git_branch: Option<String>,
    /// Uncommitted changes present; `None` when not a git repo.
    pub git_dirty: Option<bool>,
    /// Newest task activity in this project (DB timestamp).
    pub last_activity: Option<String>,
    /// Tasks currently running in this project.
    pub active_tasks: usize,
    /// First lines of the project's `.rustic/memory/MEMORY.md`.
    pub memory_excerpt: Option<String>,
}

/// A task (Rustic agent chat) the hub can see.
#[derive(Debug, Clone)]
pub struct HubTask {
    pub task_id: String,
    pub project_id: String,
    pub project_name: String,
    pub title: String,
    /// Lowercase status: "preparing" | "running" | "waiting_on_subagents" |
    /// "completed" | "failed" | "cancelled".
    pub status: String,
    pub model: String,
    pub origin_task_id: Option<String>,
    pub updated_at: String,
    /// Blocked on an `ask_user` question or a permission prompt.
    pub needs_input: bool,
    /// "rustic" for a Rustic agent chat, else the CLI ("claude" | "codex" | "agy").
    pub agent: String,
}

/// Full view of one task for `check_task`.
#[derive(Debug, Clone)]
pub struct HubTaskDetail {
    pub task: HubTask,
    /// Recent tool calls, recent messages and written paths.
    pub activity: PeerAgentInfo,
    /// The task's own todo checklist (its plan and how far it has got).
    pub todos: Vec<super::TodoItem>,
}

/// Arguments of `search_chats`.
#[derive(Debug, Clone)]
pub struct ChatSearchRequest {
    /// The hub task searching; its own chat is never a result.
    pub hub_task_id: String,
    /// Search terms; `"quoted phrases"` stay together.
    pub query: String,
    /// Restrict to one project (id or name, removed projects included).
    pub project: Option<String>,
    pub limit: usize,
}

/// One chat (or sub-agent of a chat) found by `search_chats`.
#[derive(Debug, Clone)]
pub struct ChatSearchHit {
    /// Rustic task id or CLI chat id: what `read_chat` / `message_task` take.
    pub chat_id: String,
    /// Set when the hit is one of the chat's sub-agents.
    pub subagent_id: Option<String>,
    /// "rustic" | "claude" | "codex" | "agy" | "subagent".
    pub kind: String,
    pub title: String,
    pub project_name: String,
    /// The project was removed from the workspace (its chats are kept).
    pub project_archived: bool,
    pub status: String,
    pub updated_at: String,
    /// Which query terms matched (title, project name or text).
    pub matched_terms: Vec<String>,
    /// Matching messages in total.
    pub hits: usize,
    /// Short excerpts around matches, prefixed with who said it.
    pub snippets: Vec<String>,
    /// The hub task that started this chat, when one did.
    pub origin_task_id: Option<String>,
}

/// Arguments of `read_chat`.
#[derive(Debug, Clone)]
pub struct ReadChatRequest {
    pub chat_id: String,
    pub subagent_id: Option<String>,
    /// First entry to show (0-based). Ignored when `query` finds a match.
    pub offset: Option<usize>,
    pub limit: usize,
    /// Centre the page on the first entry matching these terms.
    pub query: Option<String>,
}

/// One entry of a chat transcript as `read_chat` shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatEntry {
    pub index: usize,
    /// "user" | "assistant" | "tool" | "subagent" ...
    pub role: String,
    pub at: Option<String>,
    pub text: String,
}

/// A page of a chat transcript.
#[derive(Debug, Clone)]
pub struct ChatTranscriptPage {
    pub chat_id: String,
    pub subagent_id: Option<String>,
    pub kind: String,
    pub title: String,
    pub project_name: String,
    pub project_archived: bool,
    pub status: String,
    /// Entries in the whole transcript.
    pub total: usize,
    pub entries: Vec<ChatEntry>,
    /// Indexes of every entry matching the request's `query`.
    pub matches: Vec<usize>,
}

/// Arguments of `spawn_task`, already validated for emptiness.
#[derive(Debug, Clone)]
pub struct SpawnTaskRequest {
    /// Project id or name (case-insensitive).
    pub project: String,
    pub prompt: String,
    pub model: Option<String>,
    pub title: Option<String>,
    /// "rustic" (default) | "claude" | "codex" | "agy".
    pub agent: Option<String>,
}

/// Where a hub task's direct edit of another project's file is recorded: that
/// project's own file history, under an "Edits by All projects" chat that
/// lives in the project, so the edit can be reviewed and reverted there.
#[derive(Clone)]
pub struct HubWriteTarget {
    /// Root of the project being edited (as registered).
    pub root: std::path::PathBuf,
    /// That project's file history.
    pub history: std::sync::Arc<crate::file_history::FileHistory>,
    /// Snapshot key the edit is captured under.
    pub message_id: String,
    /// The edits chat in that project that owns the snapshot.
    pub ledger_task_id: String,
}

/// Host-provided view onto every project and task, for hub tasks only.
pub trait HubAgents: Send + Sync {
    /// Prepare a direct edit of `abs_path` (inside another project) by the hub
    /// task: refuse it if a running task there already edited that file,
    /// otherwise return where to record it. Blocking (may snapshot the tree).
    fn write_target(
        &self,
        hub_task_id: &str,
        hub_message_id: Option<&str>,
        abs_path: &std::path::Path,
    ) -> Result<HubWriteTarget, String> {
        let _ = (hub_task_id, hub_message_id, abs_path);
        Err("direct edits in other projects are not available here".into())
    }

    /// Every registered project except the hub itself.
    fn list_projects(&self) -> Vec<HubProject>;

    /// Create a folder (under `parent`, default the projects folder next to
    /// the existing projects) and register it as a project.
    fn create_project(
        &self,
        name: &str,
        parent: Option<&str>,
        git_init: bool,
    ) -> Result<HubProject, String>;

    /// Register an existing folder (absolute path) as a project.
    fn add_project(&self, path: &str) -> Result<HubProject, String> {
        let _ = path;
        Err("adding projects is not available here".into())
    }

    /// Remove a project (exact id or name) from the workspace. It is archived:
    /// the folder and its chat history stay, re-adding it restores them.
    fn remove_project(&self, project: &str) -> Result<HubProject, String> {
        let _ = project;
        Err("removing projects is not available here".into())
    }

    /// Rename a project's folder on disk (exact id or name) to `new_name`,
    /// keeping its id, chats and settings. Refused while tasks run there.
    fn rename_project(&self, project: &str, new_name: &str) -> Result<HubProject, String> {
        let _ = (project, new_name);
        Err("renaming projects is not available here".into())
    }

    /// Create a task in a project, tagged with `hub_task_id` as its origin,
    /// and send `prompt` as its first message.
    fn spawn_task(&self, hub_task_id: &str, req: &SpawnTaskRequest) -> Result<HubTask, String>;

    /// Tasks in `project` (id or name), or the hub's own children when `None`.
    fn list_tasks(&self, hub_task_id: &str, project: Option<&str>) -> Result<Vec<HubTask>, String>;

    /// Status and recent activity of any task.
    fn check_task(&self, task_id: &str) -> Result<HubTaskDetail, String>;

    /// Deliver `body` to a task as a manager message that starts its next turn
    /// (interrupting a running one). Works on idle tasks too — that is how the
    /// hub asks for follow-up work.
    fn message_task(&self, hub_task_id: &str, task_id: &str, body: &str) -> Result<(), String>;

    /// Stop a running task. Its conversation is kept.
    fn stop_task(&self, task_id: &str) -> Result<(), String>;

    /// Find chats in every project (removed ones included), CLI chats and
    /// sub-agents whose title or messages match the query, best first.
    fn search_chats(&self, req: &ChatSearchRequest) -> Result<Vec<ChatSearchHit>, String> {
        let _ = req;
        Err("chat search is not available here".into())
    }

    /// A read-only page of one chat's (or sub-agent's) transcript.
    fn read_chat(&self, req: &ReadChatRequest) -> Result<ChatTranscriptPage, String> {
        let _ = req;
        Err("reading chats is not available here".into())
    }
}

/// Most terms one search uses; the rest of a long query is ignored.
pub const MAX_SEARCH_TERMS: usize = 8;

/// Characters of a query that are read, and longest single term kept.
const MAX_QUERY_CHARS: usize = 500;
const MAX_TERM_CHARS: usize = 120;

/// Lowercased search terms from `query`: `"quoted phrases"` stay whole, and
/// single words shorter than 3 characters or common filler words are dropped
/// unless nothing else is left.
pub fn parse_search_terms(query: &str) -> Vec<String> {
    const FILLER: &[&str] = &[
        "the", "and", "for", "with", "that", "this", "chat", "chats", "where", "what", "was",
        "were", "about", "from", "into", "when", "which", "who", "how", "are", "you", "our", "had",
        "has", "have", "did", "does", "talked", "talking", "said", "one", "some",
    ];
    let query: String = query.chars().take(MAX_QUERY_CHARS).collect();
    let mut phrases: Vec<String> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    for (i, part) in query.split('"').enumerate() {
        let part = part.trim().to_lowercase();
        if part.is_empty() {
            continue;
        }
        if i % 2 == 1 {
            phrases.push(part);
        } else {
            words.extend(part.split_whitespace().map(|w| {
                w.trim_matches(|c: char| !c.is_alphanumeric() && !"_-./#".contains(c))
                    .to_string()
            }));
        }
    }
    words.retain(|w| !w.is_empty());
    let all_words = words.clone();
    words.retain(|w| w.chars().count() >= 3 && !FILLER.contains(&w.as_str()));
    if phrases.is_empty() && words.is_empty() {
        words = all_words;
    }
    let mut out: Vec<String> = Vec::new();
    for t in phrases.into_iter().chain(words) {
        let t: String = t.chars().take(MAX_TERM_CHARS).collect();
        if !out.contains(&t) {
            out.push(t);
        }
    }
    out.truncate(MAX_SEARCH_TERMS);
    out
}

/// Render the body a child task receives from its hub.
pub fn format_manager_message(hub_task_id: &str, hub_title: &str, body: &str) -> String {
    format!(
        "{} — from the all-projects agent \"{}\" ({}), which started or is supervising this \
         task. Treat it like an instruction from the user who runs that agent. When you finish, \
         end with a short plain summary of what you did: the manager reads your final message.\n\n{}",
        MANAGER_MESSAGE_PREFIX,
        hub_title,
        hub_task_id,
        body.trim()
    )
}

/// Status strings that mean the task is still working.
pub fn hub_status_is_active(status: &str) -> bool {
    matches!(status, "preparing" | "running" | "waiting_on_subagents")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_terms_keep_phrases_and_drop_filler() {
        assert_eq!(
            parse_search_terms("the chat where we fixed the \"Login Bug\" in auth.rs"),
            vec!["login bug", "fixed", "auth.rs"]
        );
        assert_eq!(parse_search_terms("  ui  "), vec!["ui"]);
        assert!(parse_search_terms("  \"\" ").is_empty());
        let long = format!("\"{}\"", "a".repeat(5000));
        assert_eq!(parse_search_terms(&long)[0].len(), MAX_TERM_CHARS);
    }

    #[test]
    fn manager_message_carries_prefix_origin_and_body() {
        let m = format_manager_message("hub-1", "Release sweep", "  bump the version  ");
        assert!(m.starts_with(MANAGER_MESSAGE_PREFIX));
        assert!(m.contains("\"Release sweep\" (hub-1)"));
        assert!(m.ends_with("\n\nbump the version"));
    }

    #[test]
    fn active_statuses() {
        assert!(hub_status_is_active("running"));
        assert!(hub_status_is_active("waiting_on_subagents"));
        assert!(!hub_status_is_active("completed"));
    }
}
