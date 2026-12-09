use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use uuid::Uuid;

/// Stable id of the "Rustic-Agent" hub project behind the "All" picker entry.
/// It is a real project row (so tasks, memory and file tools work unchanged)
/// rooted in the app-data dir; UI lists filter it out of the normal projects.
pub const HUB_PROJECT_ID: &str = "__rustic_agent__";
/// Display name of the hub project.
pub const HUB_PROJECT_NAME: &str = "Rustic-Agent";

/// Whether `id` is the hub project.
pub fn is_hub_project(id: &str) -> bool {
    id == HUB_PROJECT_ID
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub root_path: PathBuf,
    pub is_expanded: bool,
}

impl Project {
    pub fn new(root_path: PathBuf) -> Self {
        let name = root_path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_else(|| root_path.to_string_lossy().to_string());

        Self {
            id: Uuid::new_v4().to_string(),
            name,
            root_path,
            is_expanded: true,
        }
    }
}
