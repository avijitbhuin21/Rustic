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
    *active().lock_safe() = bin.clone().map(|b| (b, headless));
    bin
}

/// The binary + headless flag of the installed browser, for CLI agent launches.
fn active() -> &'static std::sync::Mutex<Option<(PathBuf, bool)>> {
    static A: std::sync::OnceLock<std::sync::Mutex<Option<(PathBuf, bool)>>> =
        std::sync::OnceLock::new();
    A.get_or_init(Default::default)
}

/// medon's command line and env for a CLI agent session labelled `label`
/// (each CLI session is its own browser session), when the browser is
/// installed. `session_key` should stay the same across resumes of that chat.
pub fn cli_browser(
    data_dir: &Path,
    label: &str,
    session_key: &str,
    upload_root: Option<&Path>,
    full_auto: bool,
) -> Option<(String, Vec<String>, Vec<(String, String)>)> {
    let (bin, headless) = active().lock_safe().clone()?;
    let McpTransport::Stdio {
        command, mut args, ..
    } = transport(&bin, data_dir, headless)
    else {
        return None;
    };
    let label: String = label.trim().chars().take(60).collect();
    if !label.is_empty() {
        args.push("--label".into());
        args.push(label);
    }
    let env = rustic_agent::mcp::browser_session_env(session_key, upload_root, full_auto);
    Some((command, args, env))
}

/// A chat was renamed: its tabs show the new title.
pub fn relabel_task(state: &AppState, task_id: &str, title: &str) {
    let mcp = std::sync::Arc::clone(&state.agent.lock_safe().mcp_manager);
    mcp.lock_safe().relabel_task(task_id, title);
}

/// Close a task's browser sessions (and its sub-agents'): its tabs go back to the user.
pub fn release_task(state: &AppState, task_id: &str) {
    let mcp = std::sync::Arc::clone(&state.agent.lock_safe().mcp_manager);
    let task_id = task_id.to_string();
    // Teardown is threaded inside the manager; only the map edit happens here.
    mcp.lock_safe().release_task_clients(&task_id);
}

/// What Settings → Browser shows.
#[derive(Debug, Clone, serde::Serialize)]
pub struct BrowserStatus {
    pub enabled: bool,
    pub binary: Option<String>,
    pub version: Option<String>,
    /// A shared browser is running for this profiles folder.
    pub running: bool,
    pub profiles_root: String,
    /// Chats (task id + title) that currently hold a browser session.
    pub sessions: Vec<SessionInfo>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionInfo {
    pub task_id: String,
    pub title: String,
}

/// One browser profile as stored on disk by medon.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BrowserProfile {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub owner: Option<String>,
    #[serde(default)]
    pub color: Option<String>,
    #[serde(default)]
    pub created: u64,
    #[serde(default)]
    pub last_used: u64,
}

/// Binary, version, running state and chats holding sessions.
pub fn status(state: &AppState, data_dir: &Path) -> BrowserStatus {
    let (disabled, mcp) = {
        let agent = state.agent.lock_safe();
        (
            agent.tool_config.disable_browser,
            std::sync::Arc::clone(&agent.mcp_manager),
        )
    };
    let bin = find_binary();
    let version = bin.as_deref().and_then(|b| {
        let out = std::process::Command::new(b)
            .arg("--version")
            .output()
            .ok()?;
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string()).filter(|s| !s.is_empty())
    });
    let root = profiles_root(data_dir);
    let ids = mcp.lock_safe().tasks_with_sessions();
    let sessions = {
        let agent = state.agent.lock_safe();
        ids.into_iter()
            .map(|id| {
                let (main, sub) = id
                    .split_once('/')
                    .map(|(m, s)| (m, Some(s)))
                    .unwrap_or((id.as_str(), None));
                let title = agent
                    .tasks
                    .get(main)
                    .map(|t| t.info.title.clone())
                    .unwrap_or_default();
                let title = match sub {
                    Some(s) => format!("{title} / {s}"),
                    None => title,
                };
                SessionInfo {
                    task_id: id.clone(),
                    title,
                }
            })
            .collect()
    };
    BrowserStatus {
        enabled: !disabled && bin.is_some(),
        binary: bin.map(|b| b.to_string_lossy().into_owned()),
        version,
        running: is_running(&root),
        profiles_root: root.to_string_lossy().into_owned(),
        sessions,
    }
}

/// True when the browser's discovery file points at a live endpoint.
fn is_running(root: &Path) -> bool {
    let Ok(text) = std::fs::read_to_string(root.join("mcp.json")) else {
        return false;
    };
    let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    let url = v["url"].as_str().unwrap_or_default();
    let host = url
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or_default();
    host.parse::<std::net::SocketAddr>().ok().is_some_and(|a| {
        std::net::TcpStream::connect_timeout(&a, std::time::Duration::from_millis(300)).is_ok()
    })
}

/// Profiles read from disk (default first), without starting the browser.
pub fn list_profiles(data_dir: &Path) -> Vec<BrowserProfile> {
    let root = profiles_root(data_dir);
    let read = |p: PathBuf| -> Option<BrowserProfile> {
        serde_json::from_str(&std::fs::read_to_string(p).ok()?).ok()
    };
    let mut out = vec![read(root.join("profile.json"))
        .map(|mut p| {
            p.id = "default".into();
            p
        })
        .unwrap_or(BrowserProfile {
            id: "default".into(),
            name: "Default".into(),
            owner: None,
            color: None,
            created: 0,
            last_used: 0,
        })];
    if let Ok(entries) = std::fs::read_dir(root.join("profiles")) {
        let mut extra: Vec<BrowserProfile> = entries
            .flatten()
            .filter_map(|e| {
                let p = read(e.path().join("profile.json"))?;
                (e.file_name().to_string_lossy() == p.id && p.id != "default").then_some(p)
            })
            .collect();
        extra.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
        out.extend(extra);
    }
    out
}

/// Runs one browser tool through a short-lived session labelled "Rustic settings"
/// (starts the shared browser if needed). Returns the tool's text, or its error.
pub fn run_tool(
    data_dir: &Path,
    headless: bool,
    tool: &str,
    args: serde_json::Value,
) -> Result<String, String> {
    use std::io::{BufRead, Write};
    let bin = find_binary().ok_or("the browser (medon) is not installed")?;
    let McpTransport::Stdio {
        command,
        args: mut cmd_args,
        ..
    } = transport(&bin, data_dir, headless)
    else {
        unreachable!()
    };
    cmd_args.extend(["--label".into(), "Rustic settings".into()]);
    let mut child = std::process::Command::new(command)
        .args(cmd_args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("could not start medon: {e}"))?;
    let mut stdin = child.stdin.take().ok_or("no stdin")?;
    let mut lines = std::io::BufReader::new(child.stdout.take().ok_or("no stdout")?).lines();
    let mut rpc = |id: u64,
                   method: &str,
                   params: serde_json::Value|
     -> Result<serde_json::Value, String> {
        let msg =
            serde_json::json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{msg}").map_err(|e| e.to_string())?;
        stdin.flush().map_err(|e| e.to_string())?;
        for line in lines.by_ref() {
            let v: serde_json::Value =
                serde_json::from_str(&line.map_err(|e| e.to_string())?).unwrap_or_default();
            if v["id"] == id {
                return Ok(v);
            }
        }
        Err("the browser closed the connection".into())
    };
    rpc(
        1,
        "initialize",
        serde_json::json!({ "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": { "name": "Rustic", "version": env!("CARGO_PKG_VERSION") } }),
    )?;
    let v = rpc(
        2,
        "tools/call",
        serde_json::json!({ "name": tool, "arguments": args }),
    );
    drop(rpc);
    drop(stdin);
    let _ = child.wait();
    let v = v?;
    if let Some(e) = v["error"]["message"].as_str() {
        return Err(e.to_string());
    }
    let text: String = v["result"]["content"]
        .as_array()
        .map(|c| {
            c.iter()
                .filter_map(|p| p["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    if v["result"]["isError"].as_bool() == Some(true) {
        return Err(text);
    }
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "needs MEDON_BIN (a medon build); run with --ignored"]
    fn profile_round_trip_through_real_medon() {
        if find_binary().is_none() {
            return;
        }
        let dir = std::env::temp_dir().join(format!("rustic-browser-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        assert_eq!(
            list_profiles(&dir).len(),
            1,
            "only the default before anything runs"
        );
        assert!(!is_running(&profiles_root(&dir)));
        run_tool(
            &dir,
            true,
            "create_profile",
            serde_json::json!({ "name": "Work", "owner": "Priya" }),
        )
        .unwrap();
        let after = list_profiles(&dir);
        let work = after
            .iter()
            .find(|p| p.name == "Work")
            .expect("created profile listed from disk");
        assert_eq!(work.owner.as_deref(), Some("Priya"));
        assert!(
            is_running(&profiles_root(&dir)),
            "the browser was started lazily"
        );
        run_tool(
            &dir,
            true,
            "rename_profile",
            serde_json::json!({ "profile": "Priya", "name": "Office" }),
        )
        .unwrap();
        assert!(list_profiles(&dir).iter().any(|p| p.name == "Office"));
        let err = run_tool(
            &dir,
            true,
            "delete_profile",
            serde_json::json!({ "profile": "default" }),
        )
        .unwrap_err();
        assert!(!err.is_empty());
        run_tool(
            &dir,
            true,
            "delete_profile",
            serde_json::json!({ "profile": "Office" }),
        )
        .unwrap();
        assert_eq!(list_profiles(&dir).len(), 1);
        let _ = run_tool(
            &dir,
            true,
            "close_browser",
            serde_json::json!({ "force": true }),
        );
        std::thread::sleep(std::time::Duration::from_secs(1));
        let _ = std::fs::remove_dir_all(dir);
    }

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
