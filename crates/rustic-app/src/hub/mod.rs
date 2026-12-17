//! The "Rustic-Agent" hub: the project behind the agent panel's "All" entry.
//!
//! The hub is an ordinary project row with a fixed id, rooted at
//! `<data_dir>/rustic-agent/`, so tasks, memory, rules and the file tools work
//! on it unchanged. What makes it special is the tool set its tasks get (see
//! [`broker`]): they can see every project and spawn, watch, nudge and stop
//! tasks inside them.

pub mod broker;
pub mod chat_search;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use rustic_core::workspace::project::{Project, HUB_PROJECT_ID, HUB_PROJECT_NAME};
use rustic_db::models::ProjectRow;

use crate::context::EventEmitter;
use crate::state::AppState;
use crate::sync_ext::MutexExt;

pub use rustic_core::workspace::project::is_hub_project;

const SEED_MEMORY: &str = "# Rustic-Agent Memory Index\n\n\
Memory for the all-projects agent. Record cross-project facts here (which project owns what, \
shared conventions, where things are deployed). Project-specific facts belong in that \
project's own `.rustic/memory/`.\n";

/// `{ total_usd, count }` of the Rustic tasks a hub task started, for the
/// hub's cost dialog (CLI sessions bill their own accounts and aren't counted).
pub fn children_cost(state: &AppState, hub_task_id: &str) -> Result<serde_json::Value, String> {
    let (total, count) = state
        .read_db(|db| db.hub_children_cost(hub_task_id))
        .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({ "total_usd": total, "count": count }))
}

/// Folder the hub project lives in.
pub fn hub_root(data_dir: &Path) -> PathBuf {
    data_dir.join("rustic-agent")
}

/// Create the hub folder, register it in the DB and the in-memory workspace,
/// and watch it. Safe to call repeatedly; re-points the row at this machine's
/// path when a cloud-sync import brought in another machine's.
pub fn ensure_hub_project(
    state: &AppState,
    data_dir: &Path,
    emitter: Arc<dyn EventEmitter>,
) -> Option<Project> {
    let root = hub_root(data_dir);
    let memory_dir = root.join(".rustic").join("memory");
    if let Err(e) = std::fs::create_dir_all(&memory_dir) {
        tracing::warn!(%e, path = %root.display(), "could not create the Rustic-Agent hub folder");
        return None;
    }
    let index = memory_dir.join("MEMORY.md");
    if !index.exists() {
        let _ = rustic_core::io_util::atomic_write(&index, SEED_MEMORY.as_bytes());
    }
    let root_str = root.to_string_lossy().to_string();

    {
        let db = state.db.lock_safe();
        match db.get_project(HUB_PROJECT_ID) {
            Ok(Some(row)) => {
                if row.root_path != root_str {
                    let _ = db.update_project_root(HUB_PROJECT_ID, &root_str);
                }
            }
            _ => {
                let _ = db.insert_project(&ProjectRow {
                    id: HUB_PROJECT_ID.to_string(),
                    name: HUB_PROJECT_NAME.to_string(),
                    root_path: root_str.clone(),
                    created_at: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                    settings_json: None,
                    sort_order: -1,
                });
            }
        }
        let _ = db.set_project_archived(HUB_PROJECT_ID, false);
    }

    let project = {
        let mut workspace = state.workspace.lock_safe();
        match workspace
            .projects
            .iter_mut()
            .find(|p| p.id == HUB_PROJECT_ID)
        {
            Some(p) => {
                p.root_path = root.clone();
                p.name = HUB_PROJECT_NAME.to_string();
                p.clone()
            }
            None => {
                let mut p = Project::new(root.clone());
                p.id = HUB_PROJECT_ID.to_string();
                p.name = HUB_PROJECT_NAME.to_string();
                workspace.projects.insert(0, p.clone());
                p
            }
        }
    };

    state.file_watcher.lock_safe().watch_project(
        &root_str,
        emitter,
        Some(state.workspace_services.clone()),
    );
    Some(project)
}

/// Register an existing folder as a workspace project: `.rustic/memory`
/// seed, DB row, in-memory workspace entry and watcher. Reuses the DB id when
/// the folder was registered before (archived), like the Add-project flow.
pub fn register_project_folder(
    state: &AppState,
    path: &Path,
    emitter: Arc<dyn EventEmitter>,
) -> Result<Project, String> {
    if !path.is_dir() {
        return Err(format!("{} is not a folder.", path.display()));
    }
    if let Some(p) = state
        .workspace
        .lock_safe()
        .projects
        .iter()
        .find(|p| p.root_path == path)
    {
        return Ok(p.clone());
    }
    let memory = path.join(".rustic").join("memory");
    let _ = std::fs::create_dir_all(&memory);
    if !memory.join("MEMORY.md").exists() {
        let _ = rustic_core::io_util::atomic_write(&memory.join("MEMORY.md"), b"# Memory Index\n");
    }
    let root_str = path.to_string_lossy().to_string();
    let mut project = Project::new(path.to_path_buf());
    {
        let db = state.db.lock_safe();
        if let Ok(Some(existing)) = db.get_project_by_path(&root_str) {
            project.id = existing.id;
        } else {
            let sort_order = db.next_project_sort_order().unwrap_or(0);
            db.insert_project(&ProjectRow {
                id: project.id.clone(),
                name: project.name.clone(),
                root_path: root_str.clone(),
                created_at: chrono::Utc::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                settings_json: None,
                sort_order,
            })
            .map_err(|e| e.to_string())?;
        }
        let _ = db.set_project_archived(&project.id, false);
    }
    state.workspace.lock_safe().projects.push(project.clone());
    state.file_watcher.lock_safe().watch_project(
        &root_str,
        emitter,
        Some(state.workspace_services.clone()),
    );
    Ok(project)
}

/// Remove a project from the workspace as an ARCHIVE (never a delete, which
/// would cascade away its chats): drop it from memory, flag the DB row, stop
/// its watcher and free its index. Returns the removed project, if it was
/// in the workspace. Shared by both hosts' `remove_project` and the hub.
pub fn unregister_project(state: &AppState, project_id: &str) -> Result<Option<Project>, String> {
    if is_hub_project(project_id) {
        return Err("The Rustic-Agent hub cannot be removed.".into());
    }
    let removed = {
        let mut ws = state.workspace.lock_safe();
        let found = ws.projects.iter().find(|p| p.id == project_id).cloned();
        ws.remove_project(project_id);
        found
    };
    state
        .db
        .lock_safe()
        .set_project_archived(project_id, true)
        .map_err(|e| e.to_string())?;
    if let Some(p) = &removed {
        state
            .file_watcher
            .lock_safe()
            .unwatch_project(&p.root_path.to_string_lossy());
        // A task still running there holds its own handle; a later task rebuilds the index.
        state.workspace_services.drop_project(&p.root_path);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct NoEmit;
    impl EventEmitter for NoEmit {
        fn emit_json(&self, _event: &str, _payload: serde_json::Value) {}
    }

    fn state() -> AppState {
        AppState::new(rustic_db::Database::in_memory().expect("db"))
    }

    fn scratch(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("rustic-hub-test-{}-{}", name, uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("tmp");
        dir
    }

    #[test]
    fn hub_is_registered_once_and_repointed() {
        let s = state();
        let dir = scratch("a");
        let p = ensure_hub_project(&s, &dir, Arc::new(NoEmit)).expect("hub");
        assert_eq!(p.id, HUB_PROJECT_ID);
        assert!(hub_root(&dir).join(".rustic/memory/MEMORY.md").is_file());

        let other = scratch("b");
        ensure_hub_project(&s, &other, Arc::new(NoEmit)).expect("hub");
        let hubs: Vec<_> = s
            .workspace
            .lock_safe()
            .projects
            .iter()
            .filter(|p| p.id == HUB_PROJECT_ID)
            .cloned()
            .collect();
        assert_eq!(hubs.len(), 1);
        assert_eq!(hubs[0].root_path, hub_root(&other));
        let row =
            s.db.lock_safe()
                .get_project(HUB_PROJECT_ID)
                .unwrap()
                .unwrap();
        assert_eq!(row.root_path, hub_root(&other).to_string_lossy());
        let _ = std::fs::remove_dir_all(dir);
        let _ = std::fs::remove_dir_all(other);
    }
}
