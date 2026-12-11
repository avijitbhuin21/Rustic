//! The bundled Automedon browser (`medon`): finding the binary and installing
//! it as the MCP manager's built-in server. Each task gets its own session
//! through `medon attach --launch --label <chat title>`; the shared browser
//! starts on the first real browser call and is reused after.

use std::path::{Path, PathBuf};

use rustic_agent::mcp::McpTransport;

use crate::state::AppState;
use crate::sync_ext::MutexExt;

/// File name of the sidecar next to Rustic's executable.
fn sidecar_name() -> &'static str {
    if cfg!(windows) {
        "medon.exe"
    } else {
        "medon"
    }
}

/// The `medon` binary: `MEDON_BIN`, else the sidecar next to Rustic's executable.
pub fn find_binary() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("MEDON_BIN").map(PathBuf::from) {
        return p.is_file().then_some(p);
    }
    let exe = std::env::current_exe().ok()?;
    let p = exe.parent()?.join(sidecar_name());
    p.is_file().then_some(p)
}

/// Where browser profiles (logins, saved tabs) live. Never cloud-synced.
pub fn profiles_root(data_dir: &Path) -> PathBuf {
    data_dir.join("browser-profiles")
}

/// The bundled server's transport (per-task `--label` is added at connect time).
pub fn transport(bin: &Path, data_dir: &Path, headless: bool) -> McpTransport {
    let mut args = vec![
        "attach".to_string(),
        "--launch".to_string(),
        "--profiles-root".to_string(),
        profiles_root(data_dir).to_string_lossy().into_owned(),
    ];
    if headless {
        args.push("--headless".into());
    }
    McpTransport::Stdio {
        command: bin.to_string_lossy().into_owned(),
        args,
        env: Default::default(),
    }
}

/// Install or remove the bundled browser to match the settings. `headless` is
/// for hosts without a display (the server build). Returns the binary in use.
pub fn apply(state: &AppState, data_dir: &Path, headless: bool) -> Option<PathBuf> {
    let (disabled, mcp) = {
        let agent = state.agent.lock_safe();
        (
            agent.tool_config.disable_browser,
            std::sync::Arc::clone(&agent.mcp_manager),
        )
    };
    let bin = if disabled { None } else { find_binary() };
    let t = bin.as_deref().map(|b| transport(b, data_dir, headless));
    mcp.lock_safe().set_bundled_browser(t);
    bin
}

/// Close a task's browser sessions (and its sub-agents'): its tabs go back to the user.
pub fn release_task(state: &AppState, task_id: &str) {
    let mcp = std::sync::Arc::clone(&state.agent.lock_safe().mcp_manager);
    let task_id = task_id.to_string();
    // Teardown is threaded inside the manager; only the map edit happens here.
    mcp.lock_safe().release_task_clients(&task_id);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_uses_lazy_attach_and_profiles_root() {
        let t = transport(Path::new("/opt/medon"), Path::new("/data"), true);
        let McpTransport::Stdio { command, args, .. } = t else {
            panic!("stdio")
        };
        assert_eq!(command, "/opt/medon");
        assert_eq!(args[..2], ["attach", "--launch"]);
        assert!(args
            .windows(2)
            .any(|w| w[0] == "--profiles-root" && w[1].ends_with("browser-profiles")));
        assert!(args.contains(&"--headless".to_string()));
    }
}
