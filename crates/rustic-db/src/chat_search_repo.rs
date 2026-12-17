//! Full-text lookup across every chat's messages, for the hub's `search_chats`.
//!
//! Only `text` blocks are searched (typed prompts and agent replies), never
//! tool inputs or results: a file the agent once read would otherwise make
//! every chat that touched it a hit. Live and condensed-away messages are
//! both covered. Matching is SQLite `LIKE` (case-insensitive for ASCII).

use crate::connection::Database;
use crate::error::Result;
use crate::models::SubagentRecord;
use rusqlite::types::Value as SqlValue;

/// Per-chat hit counts for a set of terms.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTermStats {
    pub task_id: String,
    /// Newest matching message (`YYYY-MM-DD HH:MM:SS`, UTC).
    pub last_hit_at: String,
    /// Matching text blocks per term, in the order the terms were given.
    pub hits: Vec<i64>,
}

/// One text block of a chat that matched at least one term.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatTextBlock {
    pub role: String,
    pub text: String,
    pub created_at: String,
}

/// A chat and the project it belongs to, including removed (archived) projects.
#[derive(Debug, Clone, PartialEq)]
pub struct ChatMeta {
    pub task_id: String,
    pub project_id: String,
    pub project_name: String,
    pub project_archived: bool,
    pub title: String,
    pub status: String,
    pub updated_at: String,
    pub origin_task_id: Option<String>,
}

/// `%term%` with LIKE wildcards in the term escaped (`\` is the escape char).
fn like_pattern(term: &str) -> String {
    let mut out = String::with_capacity(term.len() + 2);
    out.push('%');
    for c in term.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// `(<expr> LIKE ?a ESCAPE '\' OR ...)` over parameters `first..first+n`.
fn any_like(expr: &str, first: usize, n: usize) -> String {
    let parts: Vec<String> = (first..first + n)
        .map(|i| format!("{expr} LIKE ?{i} ESCAPE '\\'"))
        .collect();
    format!("({})", parts.join(" OR "))
}

/// `NOT (substr(t,1,length(?p)) = ?p) AND ...` over parameters `first..first+n`.
fn no_prefix(expr: &str, first: usize, n: usize) -> String {
    if n == 0 {
        return "1".into();
    }
    (first..first + n)
        .map(|i| format!("substr({expr}, 1, length(?{i})) <> ?{i}"))
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// The text blocks of live and archived messages, restricted by `where_row` (applied to the raw row first).
fn text_blocks_cte(where_row: &str) -> String {
    format!(
        "WITH blocks AS (
            SELECT m.task_id AS task_id, m.role AS role, m.created_at AS at,
                   json_extract(j.value, '$.text') AS t
              FROM messages m, json_each(m.content_json) j
             WHERE {w_m} AND json_extract(j.value, '$.type') = 'text'
            UNION ALL
            SELECT a.task_id, a.role, a.created_at, json_extract(j.value, '$.text')
              FROM archived_messages a, json_each(a.content_json) j
             WHERE {w_a} AND json_extract(j.value, '$.type') = 'text'
        )",
        w_m = where_row.replace("{row}", "m"),
        w_a = where_row.replace("{row}", "a"),
    )
}

impl Database {
    /// Hit counts per chat for `terms` (a chat is listed when any term matches one of its text blocks), skipping blocks that start with one of `skip_prefixes`.
    pub fn chat_term_stats(
        &self,
        terms: &[String],
        skip_prefixes: &[&str],
    ) -> Result<Vec<ChatTermStats>> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let n = terms.len();
        let p0 = n + 1;
        let row_filter = any_like("{row}.content_json", 1, n);
        let counts: Vec<String> = (1..=n)
            .map(|i| format!("SUM(t LIKE ?{i} ESCAPE '\\')"))
            .collect();
        let sql = format!(
            "{cte}
             SELECT task_id, MAX(at), {counts}
               FROM blocks
              WHERE t IS NOT NULL AND {text_hit} AND {skip}
              GROUP BY task_id",
            cte = text_blocks_cte(&row_filter),
            counts = counts.join(", "),
            text_hit = any_like("t", 1, n),
            skip = no_prefix("t", p0, skip_prefixes.len()),
        );
        let mut params: Vec<SqlValue> = terms
            .iter()
            .map(|t| SqlValue::Text(like_pattern(t)))
            .collect();
        params.extend(skip_prefixes.iter().map(|p| SqlValue::Text(p.to_string())));
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            let mut hits = Vec::with_capacity(n);
            for i in 0..n {
                hits.push(r.get::<_, Option<i64>>(2 + i)?.unwrap_or(0));
            }
            Ok(ChatTermStats {
                task_id: r.get(0)?,
                last_hit_at: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                hits,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Up to `limit` text blocks of one chat matching any of `terms`, oldest first, skipping `skip_prefixes`.
    pub fn chat_matching_blocks(
        &self,
        task_id: &str,
        terms: &[String],
        skip_prefixes: &[&str],
        limit: usize,
    ) -> Result<Vec<ChatTextBlock>> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let n = terms.len();
        let id_param = n + 1;
        let p0 = n + 2;
        let row_filter = format!(
            "{{row}}.task_id = ?{id_param} AND {}",
            any_like("{row}.content_json", 1, n)
        );
        let sql = format!(
            "{cte}
             SELECT role, t, at FROM blocks
              WHERE t IS NOT NULL AND {text_hit} AND {skip}
              ORDER BY at ASC
              LIMIT {limit}",
            cte = text_blocks_cte(&row_filter),
            text_hit = any_like("t", 1, n),
            skip = no_prefix("t", p0, skip_prefixes.len()),
            limit = limit.max(1),
        );
        let mut params: Vec<SqlValue> = terms
            .iter()
            .map(|t| SqlValue::Text(like_pattern(t)))
            .collect();
        params.push(SqlValue::Text(task_id.to_string()));
        params.extend(skip_prefixes.iter().map(|p| SqlValue::Text(p.to_string())));
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |r| {
            Ok(ChatTextBlock {
                role: r.get(0)?,
                text: r.get(1)?,
                created_at: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Every chat with its project (removed projects included), newest activity first.
    pub fn list_chat_meta(&self) -> Result<Vec<ChatMeta>> {
        let mut stmt = self.conn().prepare_cached(
            "SELECT t.id, t.project_id, COALESCE(p.name, ''), COALESCE(p.archived, 0),
                    t.title, t.status, t.updated_at, t.origin_task_id
               FROM tasks t LEFT JOIN projects p ON p.id = t.project_id
              ORDER BY t.updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ChatMeta {
                task_id: r.get(0)?,
                project_id: r.get(1)?,
                project_name: r.get(2)?,
                project_archived: r.get::<_, i64>(3)? != 0,
                title: r.get(4)?,
                status: r.get(5)?,
                updated_at: r.get(6)?,
                origin_task_id: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }

    /// Sub-agent records whose name, prompt, summary or streamed text contains any of `terms`.
    pub fn subagents_matching(&self, terms: &[String]) -> Result<Vec<SubagentRecord>> {
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        let n = terms.len();
        let hay = "(name || char(10) || prompt || char(10) || summary || char(10) || output_text)";
        let sql = format!(
            "SELECT task_id, agent_id, model, prompt, summary, status,
                    input_tokens, output_tokens, cache_read_tokens, cost_usd,
                    error, created_at, updated_at, output_text, '[]', name
               FROM subagent_records
              WHERE {}
              ORDER BY updated_at DESC
              LIMIT 200",
            any_like(hay, 1, n)
        );
        let params: Vec<SqlValue> = terms
            .iter()
            .map(|t| SqlValue::Text(like_pattern(t)))
            .collect();
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok(SubagentRecord {
                task_id: row.get(0)?,
                agent_id: row.get(1)?,
                model: row.get(2)?,
                prompt: row.get(3)?,
                summary: row.get(4)?,
                status: row.get(5)?,
                input_tokens: row.get(6)?,
                output_tokens: row.get(7)?,
                cache_read_tokens: row.get(8)?,
                cost_usd: row.get(9)?,
                error: row.get(10)?,
                created_at: row.get(11)?,
                updated_at: row.get(12)?,
                output_text: row.get(13)?,
                tool_calls_json: row.get(14)?,
                name: row.get(15)?,
            })
        })?;
        Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{MessageRow, ProjectRow, TaskRow};
    use serde_json::json;

    fn task(db: &Database, id: &str, project: &str, title: &str) {
        db.insert_task(&TaskRow {
            id: id.into(),
            project_id: project.into(),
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
    }

    fn msg(db: &Database, task_id: &str, n: i64, role: &str, content: serde_json::Value) {
        db.insert_message(&MessageRow {
            id: format!("{task_id}-{n}"),
            task_id: task_id.into(),
            role: role.into(),
            content_json: content.to_string(),
            created_at: format!("2026-12-0{} 10:00:00", n + 1),
            sort_order: n,
            turn_usage_json: None,
        })
        .unwrap();
    }

    fn setup() -> Database {
        let db = Database::in_memory().unwrap();
        for (id, name) in [("p1", "Shop"), ("p2", "Old")] {
            db.insert_project(&ProjectRow {
                id: id.into(),
                name: name.into(),
                root_path: format!("/tmp/{id}"),
                created_at: "2026-01-01 00:00:00".into(),
                settings_json: None,
                sort_order: 0,
            })
            .unwrap();
        }
        db.set_project_archived("p2", true).unwrap();
        task(&db, "login", "p1", "Fix auth");
        task(&db, "tree", "p1", "Unrelated");
        task(&db, "old", "p2", "Archived chat");
        msg(
            &db,
            "login",
            0,
            "user",
            json!([{"type":"text","text":"The LOGIN button 100% breaks"}]),
        );
        msg(
            &db,
            "login",
            1,
            "assistant",
            json!([{"type":"text","text":"Fixed the login redirect."},{"type":"tool_use","id":"a","name":"read_file","input":{"path":"login.rs"}}]),
        );
        // Only an injected file tree and a tool result mention it here.
        msg(
            &db,
            "tree",
            0,
            "user",
            json!([{"type":"text","text":"<project_structure>\nsrc/login.rs\n</project_structure>"},{"type":"text","text":"rename the header"}]),
        );
        msg(
            &db,
            "tree",
            1,
            "user",
            json!([{"type":"tool_result","tool_use_id":"a","content":"fn login() {}"}]),
        );
        db.append_archived_messages(
            "old",
            &[(
                "user".into(),
                json!([{"type":"text","text":"old login flow notes"}]).to_string(),
            )],
        )
        .unwrap();
        db
    }

    #[test]
    fn counts_text_hits_per_chat_and_skips_injections_and_tool_output() {
        let db = setup();
        let terms = vec!["login".to_string(), "100%".to_string()];
        let mut stats = db
            .chat_term_stats(&terms, &["<project_structure>"])
            .unwrap();
        stats.sort_by(|a, b| a.task_id.cmp(&b.task_id));
        let ids: Vec<&str> = stats.iter().map(|s| s.task_id.as_str()).collect();
        assert_eq!(ids, vec!["login", "old"], "{stats:?}");
        assert_eq!(stats[0].hits, vec![2, 1], "case-insensitive, % escaped");
        assert_eq!(stats[1].hits, vec![1, 0], "archived history searched");
        assert_eq!(stats[0].last_hit_at, "2026-12-02 10:00:00");

        let blocks = db.chat_matching_blocks("login", &terms, &[], 10).unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0].role, "user");
        assert!(blocks[1].text.starts_with("Fixed"));
        assert!(db
            .chat_term_stats(&["100_".into()], &[])
            .unwrap()
            .is_empty());
    }

    /// Timing on a real database copy: `CHAT_BENCH_DB=<path> cargo test -p rustic-db chat_bench -- --ignored --nocapture`. Prints counts only.
    #[test]
    #[ignore]
    fn chat_bench() {
        let Ok(path) = std::env::var("CHAT_BENCH_DB") else {
            return;
        };
        let db = Database::new(std::path::Path::new(&path)).unwrap();
        for q in [
            vec!["login"],
            vec!["worktree", "merge"],
            vec!["release", "signing", "key"],
        ] {
            let terms: Vec<String> = q.iter().map(|s| s.to_string()).collect();
            let t = std::time::Instant::now();
            let stats = db
                .chat_term_stats(&terms, &["<project_structure>", "[Project Memory]"])
                .unwrap();
            let scan = t.elapsed();
            let t = std::time::Instant::now();
            for s in stats.iter().take(8) {
                db.chat_matching_blocks(&s.task_id, &terms, &[], 3).unwrap();
            }
            let snips = t.elapsed();
            let t = std::time::Instant::now();
            let subs = db.subagents_matching(&terms).unwrap().len();
            let meta = db.list_chat_meta().unwrap().len();
            println!(
                "{:?}: {} chats in {:?}, snippets(8) {:?}, subagents {} + meta {} in {:?}",
                q,
                stats.len(),
                scan,
                snips,
                subs,
                meta,
                t.elapsed()
            );
        }
    }

    #[test]
    fn meta_includes_removed_projects_and_subagents_are_searched() {
        let db = setup();
        let meta = db.list_chat_meta().unwrap();
        let old = meta.iter().find(|m| m.task_id == "old").unwrap();
        assert!(old.project_archived);
        assert_eq!(old.project_name, "Old");
        db.upsert_subagent_spawn("login", "sa1", "m", "Audit the Stripe webhook", "auditor")
            .unwrap();
        let subs = db.subagents_matching(&["stripe".into()]).unwrap();
        assert_eq!(subs.len(), 1);
        assert_eq!(subs[0].agent_id, "sa1");
        assert!(db
            .subagents_matching(&["paypal".into()])
            .unwrap()
            .is_empty());
    }
}
