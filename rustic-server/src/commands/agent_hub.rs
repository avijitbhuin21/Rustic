//! Server implementation of the hub broker host (`rustic_app::hub::broker::HubHost`).
//! Mirrors `src-tauri/src/commands/agent/hub.rs`.

use std::path::Path;
use std::sync::Arc;

use rustic_agent::TaskStatus;
use rustic_app::context::{AppContext, EventEmitter};
use rustic_app::hub::broker::{HubHost, SharedHubAgents};
use rustic_app::state::AppState;
use rustic_core::workspace::project::Project;

use crate::context::ServerContext;

/// Server `HubHost`: reaches state through a cloned [`ServerContext`].
pub(crate) struct ServerHubHost {
    ctx: ServerContext,
}

impl ServerHubHost {
    /// Hub broker for one turn of a hub task.
    pub(crate) fn agents(ctx: ServerContext) -> Arc<dyn rustic_agent::HubAgents> {
        Arc::new(SharedHubAgents::new(Arc::new(Self { ctx })))
    }
}

/// Wake every hub supervising `task_id` after it finished or began waiting
/// for the user; idle hubs are resumed with the update as their next message.
pub(crate) fn wake_supervising_hubs(ctx: &ServerContext, task_id: &str) {
    let resumes = rustic_app::hub::broker::child_changed(ctx.state(), task_id);
    let host = ServerHubHost { ctx: ctx.clone() };
    for (hub_task_id, text) in resumes {
        host.deliver(hub_task_id, text);
    }
}

impl HubHost for ServerHubHost {
    fn state(&self) -> &AppState {
        self.ctx.state()
    }

    fn emit(&self, event: &str, payload: serde_json::Value) {
        self.ctx.emit_json(event, payload);
    }

    fn deliver(&self, task_id: String, text: String) {
        let ctx = self.ctx.clone();
        // `send_message` parses camelCase args.
        let args = serde_json::json!({ "taskId": task_id, "message": text });
        self.ctx.state().agent_runtime.spawn(async move {
            if let Err(e) = crate::commands::agent_chat::send_message(&ctx, &args).await {
                tracing::warn!(task = %task_id, error = %e.message, "hub message delivery failed");
            }
        });
    }

    fn abort(&self, task_id: &str) -> Result<(), String> {
        crate::commands::agent_chat::abort_task(
            &self.ctx,
            &serde_json::json!({ "taskId": task_id }),
        )
        .map(|_| ())
        .map_err(|e| e.message)
    }

    fn register_project(&self, path: &Path) -> Result<Project, String> {
        rustic_app::hub::register_project_folder(self.state(), path, Arc::new(self.ctx.clone()))
    }

    fn file_history(&self, root: &Path) -> Result<Arc<rustic_agent::FileHistory>, String> {
        let canon = root
            .canonicalize()
            .map_err(|e| format!("{}: {e}", root.display()))?;
        crate::commands::file_history::get_or_create_handle(
            self.ctx.state(),
            &self.ctx.data_dir(),
            &self.ctx.hub,
            &canon,
        )
        .map(|h| h.history)
    }

    fn spawn_cli(
        &self,
        project_id: &str,
        agent: rustic_app::external_agents::AgentKind,
        prompt: &str,
        permission: rustic_app::external_agents::AgentPermissionMode,
    ) -> Result<(String, u64), String> {
        let spawned = crate::commands::external_agents::launch_blocking(
            &self.ctx,
            rustic_app::external_agents::service::SpawnTarget::New {
                agent,
                project_id: project_id.to_string(),
                prompt: Some(prompt.to_string()),
                permission,
            },
        )?;
        self.ctx.emit_json(
            "hub-cli-spawned",
            serde_json::json!({
                "sessionId": spawned.session_id,
                "rowId": spawned.row_id,
                "projectId": project_id,
            }),
        );
        Ok((spawned.row_id, spawned.session_id))
    }

    fn data_dir(&self) -> std::path::PathBuf {
        self.ctx.data_dir()
    }
}

/// Wake hubs when a CLI session they started reports activity. Installed once
/// at server startup.
pub(crate) fn install_cli_observer(ctx: ServerContext) {
    let ctx_for_cli = ctx.clone();
    rustic_app::external_agents::service::set_activity_observer(Arc::new(move |row_id: &str| {
        wake_supervising_hubs(&ctx_for_cli, row_id);
    }));
    // Sub-agent failures/escalations under a hub's child wake that hub. Run on
    // a fresh thread: the registry may call this while its caller holds the
    // agent lock, which the broker takes.
    let registry = ctx.state().subagent_registry.clone();
    registry.set_observer(Arc::new(move |child: &str, event| {
        let ctx = ctx.clone();
        let child = child.to_string();
        let event = event.clone();
        std::thread::spawn(move || {
            let resumes = rustic_app::hub::broker::subagent_alert(ctx.state(), &child, &event);
            let host = ServerHubHost { ctx: ctx.clone() };
            for (hub_task_id, text) in resumes {
                host.deliver(hub_task_id, text);
            }
        });
    }));
}

/// Server twin of the desktop hub watcher: waits (no polling) until a parked
/// hub task's child changes state, then resumes the hub with the update.
pub(crate) async fn watch_hub_children_and_resume(ctx: ServerContext, task_id: String) {
    use rustic_app::hub::broker::{wait_on_children, ParkOutcome};
    let injection = match wait_on_children(ctx.state(), &task_id).await {
        ParkOutcome::Resume(text) => text,
        ParkOutcome::Abandoned => return,
        ParkOutcome::Finished => {
            ctx.emit_json(
                "agent-task-status",
                serde_json::json!({ "task_id": task_id, "status": TaskStatus::Completed }),
            );
            return;
        }
    };

    let args = serde_json::json!({ "taskId": task_id, "message": injection });
    let ctx_for_resume = ctx.clone();
    let resume = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("failed to build resume runtime: {e}"))?;
        rt.block_on(async move {
            crate::commands::agent_chat::send_message(&ctx_for_resume, &args)
                .await
                .map_err(|e| e.message)
        })
    })
    .await
    .unwrap_or_else(|e| Err(format!("hub resume panicked: {e}")));
    if let Err(e) = resume {
        tracing::error!(task = %task_id, error = %e, "hub auto-resume failed");
    }
}
