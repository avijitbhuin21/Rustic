//! Desktop implementation of the hub broker host (`rustic_app::hub::broker::HubHost`).

use std::path::Path;
use std::sync::Arc;

use rustic_app::hub::broker::{HubHost, SharedHubAgents};
use rustic_core::workspace::project::Project;
use tauri::{AppHandle, Emitter, Manager};

use super::send_message;
use crate::state::AppState;

/// Desktop `HubHost`: reaches state through the `AppHandle`.
pub struct TauriHubHost {
    app: AppHandle,
}

impl TauriHubHost {
    /// Hub broker for one turn of a hub task.
    pub fn agents(app: AppHandle) -> Arc<dyn rustic_agent::HubAgents> {
        Arc::new(SharedHubAgents::new(Arc::new(Self { app })))
    }
}

/// Wake every hub supervising `task_id` after it finished or began waiting
/// for the user; idle hubs are resumed with the update as their next message.
pub(super) fn wake_supervising_hubs(app: &AppHandle, task_id: &str) {
    let resumes = rustic_app::hub::broker::child_changed(app.state::<AppState>().inner(), task_id);
    let host = TauriHubHost { app: app.clone() };
    for (hub_task_id, text) in resumes {
        host.deliver(hub_task_id, text);
    }
}

impl HubHost for TauriHubHost {
    fn state(&self) -> &AppState {
        self.app.state::<AppState>().inner()
    }

    fn emit(&self, event: &str, payload: serde_json::Value) {
        let _ = self.app.emit(event, payload);
    }

    fn deliver(&self, task_id: String, text: String) {
        let app = self.app.clone();
        let runtime = self.state().agent_runtime.clone();
        runtime.spawn(async move {
            let inner = app.clone();
            if let Err(e) = send_message(
                app,
                inner.state::<AppState>(),
                task_id.clone(),
                text,
                None,
                None,
                None,
                None,
            )
            .await
            {
                tracing::warn!(task = %task_id, %e, "hub message delivery failed");
            }
        });
    }

    fn abort(&self, task_id: &str) -> Result<(), String> {
        super::runtime::abort_task(
            self.app.clone(),
            self.app.state::<AppState>(),
            task_id.to_string(),
        )
    }

    fn register_project(&self, path: &Path) -> Result<Project, String> {
        rustic_app::hub::register_project_folder(
            self.state(),
            path,
            Arc::new(crate::transport::TauriEmitter::new(self.app.clone())),
        )
    }

    fn file_history(&self, root: &Path) -> Result<Arc<rustic_agent::FileHistory>, String> {
        let canon = root
            .canonicalize()
            .map_err(|e| format!("{}: {e}", root.display()))?;
        crate::commands::file_history::get_or_create_handle(self.state(), &self.app, &canon)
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
            self.app.clone(),
            self.data_dir(),
            rustic_app::external_agents::service::SpawnTarget::New {
                agent,
                project_id: project_id.to_string(),
                prompt: Some(prompt.to_string()),
                permission,
            },
        )?;
        let _ = self.app.emit(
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
        crate::app_paths::app_data_dir(&self.app).unwrap_or_default()
    }
}

/// Wake hubs when a CLI session they started reports activity (turn end,
/// approval, question). Installed once at startup.
pub fn install_cli_observer(app: AppHandle) {
    let app_for_cli = app.clone();
    rustic_app::external_agents::service::set_activity_observer(Arc::new(move |row_id: &str| {
        wake_supervising_hubs(&app_for_cli, row_id);
    }));
    // Sub-agent failures/escalations under a hub's child wake that hub. Run on
    // a fresh thread: the registry may call this while its caller holds the
    // agent lock, which the broker takes.
    let registry = app.state::<AppState>().subagent_registry.clone();
    registry.set_observer(Arc::new(move |child: &str, event| {
        let app = app.clone();
        let child = child.to_string();
        let event = event.clone();
        std::thread::spawn(move || {
            let resumes = rustic_app::hub::broker::subagent_alert(
                app.state::<AppState>().inner(),
                &child,
                &event,
            );
            let host = TauriHubHost { app: app.clone() };
            for (hub_task_id, text) in resumes {
                host.deliver(hub_task_id, text);
            }
        });
    }));
}
