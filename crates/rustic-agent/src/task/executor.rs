use crate::config::WebSearchPlan;
use crate::provider::{
    AiProvider, ContentBlock, Message, ProviderConfig, ProviderStreamEvent, Role, StopReason,
    StreamCallback, ToolDef,
};
use crate::task::condense;
use crate::task::cost::TaskCost;
use crate::task::{TaskEvent, TaskStatus};
use crate::tools::{BuiltinTools, ToolContext, ToolExecutor, ToolOutput};
use anyhow::Result;
use futures::future::join_all;
use std::sync::atomic::Ordering;
use std::sync::Arc;

/// Whether this provider adapter can run `web_search` server-side.
fn provider_has_native_web_search(provider_name: &str) -> bool {
    matches!(provider_name, "Claude" | "Gemini" | "OpenAI")
}

/// Await `fut`, but bail out early the moment the task's cancel token flips to
/// `true`. Returns `Some(output)` when the future finished normally and `None`
/// when it was cancelled mid-flight.
///
/// This is what makes "Stop" interrupt a *running* tool call instead of hanging
/// until the tool returns: the cancel token is only checked between turns
/// otherwise, so a long tool (`run_command`, an MCP call, a slow read) would
/// keep the executor blocked on its `.await`. Polling every 50 ms is
/// dependency-free and imperceptible; dropping `fut` on cancel abandons any
/// still-pending async work so the executor unwinds at once (an orphaned
/// spawn_blocking finishes harmlessly in the background).
async fn await_or_cancel<T>(
    cancel: Option<&Arc<std::sync::atomic::AtomicBool>>,
    fut: impl std::future::Future<Output = T>,
) -> Option<T> {
    let Some(token) = cancel else {
        return Some(fut.await);
    };
    if token.load(Ordering::SeqCst) {
        return None;
    }
    tokio::pin!(fut);
    loop {
        tokio::select! {
            biased;
            out = &mut fut => return Some(out),
            _ = tokio::time::sleep(std::time::Duration::from_millis(50)) => {
                if token.load(Ordering::SeqCst) {
                    return None;
                }
            }
        }
    }
}

/// Circuit breaker: max consecutive condensing failures before giving up.
/// After this many failures, the executor stops attempting to condense and
/// relies solely on sliding window fallback. Prevents infinite retry loops
/// when condensing is fundamentally broken (bad model, prompt issues, etc).
const MAX_CONSECUTIVE_CONDENSE_FAILURES: u32 = 3;

/// Outer safety net on any single MCP tool call. The per-request deadline
/// lives INSIDE `McpClient` (5.4/8.1: stdio waits on an id-matched channel
/// with a timeout and marks the client broken on expiry; remote POSTs carry a
/// reqwest per-request timeout), so this only has to catch transports that
/// can hang without their own deadline (the legacy-SSE stream read — blocking
/// reqwest exposes no read_timeout). Sized ABOVE the in-client deadline so
/// the client's own timeout — which leaves it in a known, reconnectable
/// state — always fires first when both apply.
const MCP_CALL_TIMEOUT_SECS: u64 = crate::mcp::client::MCP_REQUEST_TIMEOUT_SECS + 30;

/// Add a required one-line `description` input to a builtin tool's schema so the
/// model explains each call; the chat UI shows it next to the tool name. No-op
/// if the schema isn't an object or already declares a `description` property.
fn inject_action_description(def: &mut ToolDef) {
    let Some(obj) = def.parameters.as_object_mut() else {
        return;
    };
    let props = obj
        .entry("properties")
        .or_insert_with(|| serde_json::json!({}));
    let Some(props_obj) = props.as_object_mut() else {
        return;
    };
    if props_obj.contains_key("description") {
        return;
    }
    props_obj.insert(
        "description".to_string(),
        serde_json::json!({
            "type": "string",
            "description": "One short present-tense line (≤ ~10 words) describing what THIS call does and why, shown to the user beside the tool name — e.g. \"Reading config to find the dev-server port\"."
        }),
    );
    let req = obj
        .entry("required")
        .or_insert_with(|| serde_json::json!([]));
    if let Some(arr) = req.as_array_mut() {
        if !arr.iter().any(|v| v.as_str() == Some("description")) {
            arr.push(serde_json::json!("description"));
        }
    }
}

/// F-18: enforce strict additional-properties checking on the model's tool
/// arguments before forwarding to an MCP server.
///
/// MCP servers advertise an `inputSchema` for each tool in their
/// `tools/list` response, but a hostile or prompt-injected server can accept
/// fields it didn't advertise. Conversely, a prompt-injected model can be
/// induced to slip extra fields past the schema. We block both by rejecting
/// any top-level key in `arguments` that isn't declared in
/// `properties` of the advertised schema.
///
/// `arguments` is expected to be a JSON object (per MCP spec); a non-object
/// is also rejected. If we have no schema for the tool, we allow the call —
/// this happens for tools we discovered after spawn but haven't re-listed
/// yet, and the trust assumption there is the same as the call itself.
pub(crate) fn validate_mcp_arguments(
    tool_name: &str,
    arguments: &serde_json::Value,
    tool_defs: &[ToolDef],
) -> std::result::Result<(), String> {
    let Some(def) = tool_defs.iter().find(|d| d.name == tool_name) else {
        return Ok(());
    };
    let Some(props) = def.parameters.get("properties").and_then(|v| v.as_object()) else {
        return Ok(());
    };
    let args_obj = match arguments.as_object() {
        Some(obj) => obj,
        None => {
            // MCP `arguments` is spec'd to be an object; empty value is fine
            // (null / no params), anything else is suspect.
            if arguments.is_null() {
                return Ok(());
            }
            return Err(format!(
                "tool `{}` expected object arguments, got {}",
                tool_name,
                short_kind(arguments)
            ));
        }
    };
    let mut unknown: Vec<&str> = args_obj
        .keys()
        .filter(|k| !props.contains_key(*k))
        .map(|s| s.as_str())
        .collect();
    if !unknown.is_empty() {
        unknown.sort();
        return Err(format!(
            "tool `{}` got argument(s) not declared in its schema: {}",
            tool_name,
            unknown.join(", ")
        ));
    }
    if let Some(req) = def.parameters.get("required").and_then(|v| v.as_array()) {
        for name in req {
            if let Some(name) = name.as_str() {
                if !args_obj.contains_key(name) {
                    return Err(format!(
                        "tool `{}` is missing required argument `{}`",
                        tool_name, name
                    ));
                }
            }
        }
    }
    Ok(())
}

fn short_kind(v: &serde_json::Value) -> &'static str {
    match v {
        serde_json::Value::Null => "null",
        serde_json::Value::Bool(_) => "boolean",
        serde_json::Value::Number(_) => "number",
        serde_json::Value::String(_) => "string",
        serde_json::Value::Array(_) => "array",
        serde_json::Value::Object(_) => "object",
    }
}

/// JSON types a property schema accepts, read from `type` and from `anyOf` / `oneOf` variants.
fn schema_types(schema: &serde_json::Value) -> Vec<&str> {
    let mut out: Vec<&str> = Vec::new();
    match schema.get("type") {
        Some(serde_json::Value::String(s)) => out.push(s.as_str()),
        Some(serde_json::Value::Array(a)) => out.extend(a.iter().filter_map(|v| v.as_str())),
        _ => {}
    }
    for key in ["anyOf", "oneOf"] {
        if let Some(variants) = schema.get(key).and_then(|v| v.as_array()) {
            for variant in variants {
                out.extend(schema_types(variant));
            }
        }
    }
    out
}

/// Parse a string argument as the first of `types` it is a valid value of.
fn parse_string_as(text: &str, types: &[&str]) -> Option<serde_json::Value> {
    let t = text.trim();
    for ty in types {
        let parsed = match *ty {
            "integer" => t.parse::<i64>().ok().map(serde_json::Value::from),
            "number" => t
                .parse::<i64>()
                .ok()
                .map(serde_json::Value::from)
                .or_else(|| {
                    t.parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .map(serde_json::Value::Number)
                }),
            "boolean" => match t {
                "true" => Some(serde_json::Value::Bool(true)),
                "false" => Some(serde_json::Value::Bool(false)),
                _ => None,
            },
            "null" => (t == "null").then_some(serde_json::Value::Null),
            "array" => serde_json::from_str::<serde_json::Value>(t)
                .ok()
                .filter(|v| v.is_array()),
            "object" => serde_json::from_str::<serde_json::Value>(t)
                .ok()
                .filter(|v| v.is_object()),
            _ => None,
        };
        if parsed.is_some() {
            return parsed;
        }
    }
    None
}

/// Convert string-valued top-level arguments to the JSON type the tool's
/// schema declares. Models regularly send `"4"` or `"[\"a\"]"` for integer and
/// array parameters, and strict MCP servers reject those outright.
pub(crate) fn coerce_mcp_arguments(
    tool_name: &str,
    arguments: serde_json::Value,
    tool_defs: &[ToolDef],
) -> serde_json::Value {
    match tool_defs
        .iter()
        .find(|d| d.name == tool_name)
        .and_then(|d| d.parameters.get("properties"))
        .and_then(|v| v.as_object())
    {
        Some(props) => coerce_to_properties(arguments, props),
        None => arguments,
    }
}

/// Coerce top-level `arguments` to the types in a JSON-schema `properties` map:
/// strings are parsed as the declared non-string type, and a whole float sent
/// for an `integer` (`660.0`, as providers that carry numbers as doubles send
/// it) becomes an integer.
fn coerce_to_properties(
    mut arguments: serde_json::Value,
    props: &serde_json::Map<String, serde_json::Value>,
) -> serde_json::Value {
    let Some(args) = arguments.as_object_mut() else {
        return arguments;
    };
    for (key, value) in args.iter_mut() {
        let Some(schema) = props.get(key) else {
            continue;
        };
        let types = schema_types(schema);
        if types.is_empty() {
            continue;
        }
        if let Some(text) = value.as_str() {
            // Strings are acceptable: the value is fine as sent.
            if types.contains(&"string") {
                continue;
            }
            if let Some(typed) = parse_string_as(text, &types) {
                *value = typed;
            }
        } else if types.contains(&"integer") && !types.contains(&"number") {
            if let Some(f) = value.as_f64().filter(|_| value.is_f64()) {
                if f.fract() == 0.0 && f.abs() < 9.0e15 {
                    *value = serde_json::Value::from(f as i64);
                }
            }
        }
    }
    arguments
}

/// Coerce a built-in tool's arguments to its own schema (tracker #56: models
/// send `"660"` or `660.0` for integer parameters, which `as_i64` rejects).
pub(crate) fn coerce_builtin_arguments(
    tool_name: &str,
    arguments: serde_json::Value,
) -> serde_json::Value {
    static SCHEMAS: std::sync::OnceLock<
        std::collections::HashMap<String, serde_json::Map<String, serde_json::Value>>,
    > = std::sync::OnceLock::new();
    let schemas = SCHEMAS.get_or_init(|| {
        BuiltinTools::new()
            .definitions_for_host(&[], Some("fast"))
            .into_iter()
            .filter_map(|d| {
                let props = d.parameters.get("properties")?.as_object()?.clone();
                Some((d.name, props))
            })
            .collect()
    });
    match schemas.get(tool_name) {
        Some(props) => coerce_to_properties(arguments, props),
        None => arguments,
    }
}

/// Decide whether a call to MCP tool `tool_name` may run. Tools their server
/// marks read-only always may; the rest are refused in Chat mode, run unasked
/// in FullAuto, and otherwise wait for the user's approval. Returns the
/// refusal to hand back to the model, or `None` when the call may proceed.
pub(crate) async fn gate_mcp_call(
    context: &ToolContext,
    tool_name: &str,
    tool_input: &serde_json::Value,
) -> Option<ToolOutput> {
    use crate::task::permissions::PermissionLevel;

    if context.mcp_read_only_tools.contains_key(tool_name) {
        return None;
    }
    let denied = |why: &str| ToolOutput {
        content: format!("PERMISSION_DENIED: MCP tool `{tool_name}` {why}"),
        is_error: true,
        attachments: Vec::new(),
    };
    match context.permissions() {
        PermissionLevel::FullAuto => return None,
        PermissionLevel::Chat => {
            return Some(denied(
                "is not marked read-only by its server, and this task is in Chat mode, \
                 which allows read-only tools only. Do not retry; tell the user what you \
                 wanted to do so they can switch modes.",
            ))
        }
        PermissionLevel::ManualEdit | PermissionLevel::AutoEdit => {}
    }

    let server = match &context.mcp_manager {
        Some(mcp) => {
            let (mcp, root, name) = (
                Arc::clone(mcp),
                context.project_root.clone(),
                tool_name.to_string(),
            );
            tokio::task::spawn_blocking(move || {
                let mgr = mcp.lock().unwrap_or_else(|p| p.into_inner());
                mgr.server_for_tool(Some(&root), &name)
            })
            .await
            .ok()
            .flatten()
        }
        None => None,
    };
    let approved = context
        .permission_broker
        .request(
            &context.event_tx,
            &context.task_id,
            crate::task::PermissionOp::McpTool {
                tool: tool_name.to_string(),
                server,
                arguments: serde_json::to_string_pretty(tool_input)
                    .unwrap_or_else(|_| tool_input.to_string()),
            },
        )
        .await;
    if approved {
        None
    } else {
        Some(denied("was not approved by the user. Do not retry it."))
    }
}

/// Dispatch one MCP tool call. Single implementation shared by the parallel
/// read-only phase and the sequential write phase (6.9 — previously
/// copy-pasted at both sites).
///
/// - Validates model-supplied arguments against the server's advertised
///   `inputSchema` (F-18).
/// - Resolves the owning client under the manager lock, then calls with only
///   the per-client lock held, so different servers in the same read batch
///   run in parallel. `reconnect_for_tool` transparently re-establishes a
///   connection dropped after an earlier broken/timed-out call.
/// - 5.4/8.1: the per-request deadline lives inside `McpClient` and is
///   derived per call (tool's own `timeout_s` + grace; longer base for the
///   bundled browser). A first stdio timeout cancels the request and keeps
///   the client (late replies are discarded by id-matching); repeated
///   timeouts or a desync mark it broken and we drop it here so the next
///   call reconnects. The outer tokio timeout is only a safety net for transports
///   without their own read deadline; when it fires, the abandoned
///   spawn_blocking closure may still hold the per-client mutex, so the
///   client is dropped from the manager WITHOUT touching that mutex.
pub(crate) async fn call_mcp_tool(
    mcp: &Arc<std::sync::Mutex<crate::mcp::McpManager>>,
    tool_name: &str,
    tool_input: serde_json::Value,
    mcp_tool_defs: &[ToolDef],
    project_root: &std::path::Path,
    session: Option<(&str, &str, bool)>,
) -> ToolOutput {
    // Tracker #25: a server added mid-run (add_mcp_server) is missing from the
    // run's captured defs, so its numeric args went out as strings. The routed
    // server's cached schema is the authority; the captured list is a fallback.
    let (live, is_bundled) = {
        let (mcp, root, name) = (
            Arc::clone(mcp),
            project_root.to_path_buf(),
            tool_name.to_string(),
        );
        tokio::task::spawn_blocking(move || {
            let mgr = mcp.lock().unwrap_or_else(|p| p.into_inner());
            (
                mgr.routed_tool_def(Some(&root), &name),
                mgr.bundled_config_for_tool(Some(&root), &name).is_some(),
            )
        })
        .await
        .unwrap_or((None, false))
    };
    let live_defs;
    let mcp_tool_defs = match live {
        Some(def) => {
            live_defs = [def];
            &live_defs[..]
        }
        None => mcp_tool_defs,
    };
    let tool_input = coerce_mcp_arguments(tool_name, tool_input, mcp_tool_defs);
    if let Err(e) = validate_mcp_arguments(tool_name, &tool_input, mcp_tool_defs) {
        return ToolOutput {
            content: format!("MCP tool error: argument validation failed: {}", e),
            is_error: true,
            attachments: Vec::new(),
        };
    }
    // Tracker #46: long-waiting tools (the browser's wait_for_user defaults to
    // 900s) must not hit the generic 300s deadline.
    let request_timeout_secs = crate::mcp::client::tool_call_timeout_secs(
        mcp_tool_defs
            .iter()
            .find(|d| d.name == tool_name)
            .map(|d| &d.parameters),
        &tool_input,
        if is_bundled {
            crate::mcp::client::BUNDLED_BROWSER_TIMEOUT_SECS
        } else {
            crate::mcp::client::MCP_REQUEST_TIMEOUT_SECS
        },
        is_bundled,
    );
    let outer_timeout_secs = request_timeout_secs
        + (MCP_CALL_TIMEOUT_SECS - crate::mcp::client::MCP_REQUEST_TIMEOUT_SECS);
    let mcp_call = Arc::clone(mcp);
    let name = tool_name.to_string();
    let root = project_root.to_path_buf();
    let session = session.map(|(t, l, full_auto)| {
        (
            t.to_string(),
            if l.trim().is_empty() {
                t.to_string()
            } else {
                l.to_string()
            },
            full_auto,
        )
    });
    // Set when the call went through a task's own session, so a timeout drops that one.
    let task_key: Arc<std::sync::Mutex<Option<(String, String)>>> = Arc::default();
    let task_key_in = Arc::clone(&task_key);
    let call_result = tokio::time::timeout(
        std::time::Duration::from_secs(outer_timeout_secs),
        tokio::task::spawn_blocking(move || {
            // The bundled browser gets one client per task (its own session
            // and tabs); everything else shares the server's client.
            let bundled = session.as_ref().and_then(|_| {
                let mgr = mcp_call.lock().unwrap_or_else(|p| p.into_inner());
                mgr.bundled_config_for_tool(Some(&root), &name)
            });
            if let (Some(cfg), Some((task_id, label, full_auto))) = (bundled, session) {
                let existing = {
                    let mut mgr = mcp_call.lock().unwrap_or_else(|p| p.into_inner());
                    mgr.task_client_in_mode(&cfg.id, &task_id, full_auto)
                };
                let client = match existing {
                    Some(c) => c,
                    None => {
                        // Connect off the manager lock: spawning the bridge
                        // must never stall other tasks' tool calls.
                        // Sub-agent ids are "<task>/<child>"; a child may run under a
                        // project_root the model chose, so its uploads always ask.
                        let upload_root = (!task_id.contains('/')).then_some(root.as_path());
                        let fresh = crate::mcp::client::McpClient::connect(
                            crate::mcp::task_session_config(
                                &cfg,
                                &label,
                                &task_id,
                                upload_root,
                                full_auto,
                            ),
                        )?;
                        let mut mgr = mcp_call.lock().unwrap_or_else(|p| p.into_inner());
                        mgr.insert_task_client_in_mode(
                            &cfg.id,
                            &task_id,
                            Arc::new(std::sync::Mutex::new(fresh)),
                            full_auto,
                        )
                    }
                };
                *task_key_in.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some((cfg.id.clone(), task_id.clone()));
                let (result, broken) = {
                    let mut guard = client.lock().unwrap_or_else(|p| p.into_inner());
                    let r = guard.call_tool_with_timeout(&name, tool_input, request_timeout_secs);
                    (r, guard.is_broken())
                };
                if broken {
                    if let Ok(mut mgr) = mcp_call.lock() {
                        mgr.drop_task_client(&cfg.id, &task_id);
                    }
                }
                return result;
            }
            // Resolve the owning client under the manager lock, then call
            // with only the per-client lock held.
            let client = {
                let mut mgr = mcp_call.lock().unwrap_or_else(|p| p.into_inner());
                mgr.client_providing(Some(&root), &name)
                    .or_else(|| mgr.reconnect_for_tool(Some(&root), &name))
            };
            let result = match client {
                Some(c) => {
                    let mut guard = c.lock().unwrap_or_else(|p| p.into_inner());
                    guard.call_tool_with_timeout(&name, tool_input, request_timeout_secs)
                }
                None => Err(anyhow::anyhow!("No MCP server provides tool: {}", name)),
            };
            if result.is_err() {
                // If the client flagged itself broken (in-client timeout /
                // stream desync), drop it so the next call reconnects instead
                // of reusing a desynced stream (8.1). Non-transport tool
                // errors leave the client untouched.
                if let Ok(mut mgr) = mcp_call.lock() {
                    mgr.drop_client_if_broken(Some(&root), &name);
                }
            }
            result
        }),
    )
    .await;
    match call_result {
        Err(_elapsed) => {
            // Outer safety net fired — the abandoned closure may still be
            // blocked inside the call, holding the per-client mutex. Drop the
            // client from the manager (never touching that mutex) so the late
            // reply can't become the NEXT request's response.
            let mcp_drop = Arc::clone(mcp);
            let name_drop = tool_name.to_string();
            let root_drop = project_root.to_path_buf();
            let task_drop = task_key.lock().unwrap_or_else(|p| p.into_inner()).take();
            tokio::task::spawn_blocking(move || {
                if let Ok(mut mgr) = mcp_drop.lock() {
                    match task_drop {
                        Some((server, task)) => mgr.drop_task_client(&server, &task),
                        None => mgr.drop_client_for_tool(Some(&root_drop), &name_drop),
                    }
                }
            });
            ToolOutput {
                content: format!(
                    "MCP tool call timed out after {}s — the server stopped responding mid-request. The connection was dropped and will be re-established on the next call (or toggle the server in Settings → Tools & MCP).",
                    outer_timeout_secs
                ),
                is_error: true,
                attachments: Vec::new(),
            }
        }
        Ok(Ok(Ok(val))) => mcp_result_to_output(&val),
        Ok(Ok(Err(e))) => ToolOutput {
            content: format!("MCP tool error: {}", e),
            is_error: true,
            attachments: Vec::new(),
        },
        Ok(Err(e)) => ToolOutput {
            content: format!("MCP call panicked: {}", e),
            is_error: true,
            attachments: Vec::new(),
        },
    }
}

/// Most images one MCP result may attach; the rest are dropped with a note.
const MAX_MCP_IMAGES: usize = 8;

/// Turn an MCP `tools/call` result into tool output: text blocks become the
/// text, image blocks become image attachments instead of base64 in the text
/// (tracker #54), and the server's `isError` is kept. A result without a
/// `content` list falls back to its JSON.
pub(crate) fn mcp_result_to_output(val: &serde_json::Value) -> ToolOutput {
    use base64::Engine as _;
    let Some(blocks) = val.get("content").and_then(|c| c.as_array()) else {
        return ToolOutput {
            content: val.to_string(),
            is_error: false,
            attachments: Vec::new(),
        };
    };
    let mut texts: Vec<String> = Vec::new();
    let mut attachments = Vec::new();
    for b in blocks {
        match b.get("type").and_then(|t| t.as_str()).unwrap_or("") {
            "text" => {
                if let Some(t) = b.get("text").and_then(|t| t.as_str()) {
                    texts.push(t.to_string());
                }
            }
            "image" => {
                let decoded = b.get("data").and_then(|d| d.as_str()).and_then(|d| {
                    base64::engine::general_purpose::STANDARD
                        .decode(d.trim())
                        .ok()
                });
                match decoded.and_then(|bytes| {
                    crate::tools::sniff_image_media_type(&bytes).map(|m| (m, bytes))
                }) {
                    Some(_) if attachments.len() >= MAX_MCP_IMAGES => {
                        texts.push("[further image omitted]".into());
                    }
                    Some((media_type, data)) => {
                        // Same limits as other images sent to the provider.
                        let (data, media_type) =
                            match crate::media_store::normalize_for_providers(&data) {
                                Some((small, mt)) => (small, mt),
                                None => (data, media_type),
                            };
                        attachments.push(crate::tools::ToolAttachment::Image {
                            media_type: media_type.to_string(),
                            data,
                        });
                        texts.push("[image attached]".into());
                    }
                    None => texts.push("[image block could not be decoded]".into()),
                }
            }
            "resource" => {
                let r = b.get("resource").unwrap_or(&serde_json::Value::Null);
                match r.get("text").and_then(|t| t.as_str()) {
                    Some(t) => texts.push(t.to_string()),
                    None => texts.push(format!(
                        "[resource {}]",
                        r.get("uri").and_then(|u| u.as_str()).unwrap_or("")
                    )),
                }
            }
            _ => texts.push(b.to_string()),
        }
    }
    if let Some(s) = val.get("structuredContent").filter(|_| texts.is_empty()) {
        texts.push(s.to_string());
    }
    ToolOutput {
        content: texts.join("\n"),
        is_error: val
            .get("isError")
            .and_then(|e| e.as_bool())
            .unwrap_or(false),
        attachments,
    }
}

pub struct TaskExecutor {
    provider: Arc<dyn AiProvider>,
    tools: BuiltinTools,
    config: ProviderConfig,
    /// Circuit breaker: consecutive condensing failures. After 3 failures,
    /// stop trying to condense and rely on sliding window fallback instead.
    consecutive_condense_failures: std::sync::atomic::AtomicU32,
    /// Project-tree block injected into every request. Rebuilt when a tool
    /// mutated the layout or the copy aged out, so the model never navigates
    /// from a tree that is many turns old.
    tree_cache: std::sync::Mutex<TreeCache>,
    /// Request bookkeeping for sub-agents (top-level agents use
    /// `TASK_REQUEST_STATE`, which survives across per-turn executors).
    local_request_state: std::sync::Mutex<RequestState>,
}

/// Cached render of the project tree plus the freshness bookkeeping used to
/// decide whether to walk the filesystem again.
#[derive(Default)]
struct TreeCache {
    rendered: String,
    fingerprint: u64,
    built_at: Option<std::time::Instant>,
    dirty: bool,
}

/// How long a tree render stays trusted without a mutating tool call. Covers
/// changes made outside the agent (editor saves, git checkout, sibling agents).
const TREE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(45);

/// Provider prompt caches (Anthropic's default TTL) expire after ~5 minutes.
/// Past this gap since the previous request, rewriting older history bytes
/// costs nothing extra — the next request re-writes the cache anyway.
const CACHE_COLD_AFTER: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// Max `+`/`-` lines in a tree delta block before the full tree is re-anchored
/// on the latest user message instead.
const TREE_DELTA_MAX_LINES: usize = 40;

/// Age-based tool-result clearing: newest results kept verbatim. A result
/// stays while EITHER fewer than `keep_count` results have been kept OR the
/// kept bodies total under `AGE_KEEP_BYTES` (~40K tokens).
const AGE_KEEP_RESULTS_MAIN: usize = 8;
const AGE_KEEP_RESULTS_SUBAGENT: usize = 12;
const AGE_KEEP_BYTES: usize = 160_000;
/// With a warm cache, aged results are only cleared once at least this much
/// (~30K tokens) has accumulated, so the one-off cache rewrite is batched
/// instead of happening on every iteration as each result ages out.
const AGE_CLEAR_BATCH_BYTES: usize = 120_000;
/// Tools whose results stay verbatim forever: user answers, loaded
/// instructions and sub-agent reports are not re-derivable by re-running.
const AGE_EXEMPT_TOOLS: &[&str] = &[
    "ask_user",
    "read_skill",
    "read_workflow",
    "tool_search",
    "todo_write",
    "spawn_subagent",
    "check_subagent",
];

/// Where the full project tree was last attached in the conversation, so it
/// can stay at that spot (inside the cached prefix) instead of riding the
/// last message uncached on every request.
#[derive(Clone)]
struct TreeAnchor {
    /// Index into the task's `messages` history.
    msg_index: usize,
    /// [`message_anchor_sig`] of that message, to detect condense / rewrites.
    msg_sig: u64,
    rendered: String,
    fingerprint: u64,
}

/// Request bookkeeping that must outlive one `TaskExecutor` (hosts build a
/// fresh executor per turn). Keyed by task id for top-level agents only;
/// sub-agents keep theirs on the executor, which lives for the child's run.
#[derive(Default, Clone)]
struct RequestState {
    last_request_at: Option<std::time::Instant>,
    anchor: Option<TreeAnchor>,
}

static TASK_REQUEST_STATE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, RequestState>>,
> = std::sync::LazyLock::new(Default::default);

/// Signature of a message that is stable under tool-result shrinking (it
/// hashes tool_use ids, not result bodies) but changes when condense or a
/// rewrite replaces the message.
fn message_anchor_sig(msg: &Message) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    matches!(msg.role, Role::User).hash(&mut h);
    for b in &msg.content {
        match b {
            ContentBlock::ToolResult { tool_use_id, .. } => {
                1u8.hash(&mut h);
                tool_use_id.hash(&mut h);
            }
            ContentBlock::Text { text } => {
                2u8.hash(&mut h);
                text.hash(&mut h);
            }
            ContentBlock::ToolUse { id, .. } => {
                3u8.hash(&mut h);
                id.hash(&mut h);
            }
            _ => 4u8.hash(&mut h),
        }
    }
    h.finish()
}

/// Reconstruct full relative paths from a rendered tree block (indentation =
/// depth, dirs end in `/`, summaries in trailing parens are dropped).
fn tree_block_paths(block: &str) -> Vec<String> {
    let inner = block.split("```").nth(1).unwrap_or("");
    let mut stack: Vec<String> = Vec::new();
    let mut out = Vec::new();
    for line in inner.lines() {
        let t = line.trim_start();
        if t.is_empty() || t.starts_with("...") || t.starts_with('(') {
            continue;
        }
        let depth = (line.len() - t.len()) / 2;
        let name = t.split(" (").next().unwrap_or(t);
        stack.truncate(depth);
        let path = format!("{}{}", stack.concat(), name);
        if name.ends_with('/') {
            stack.push(name.to_string());
        }
        out.push(path);
    }
    out
}

/// Paths added to / removed from the tree between two renders. Removed
/// entries are only reported when they are really gone from disk — a path can
/// also drop out of a render because the entry budget shifted.
fn tree_delta(
    project_root: &std::path::Path,
    old_block: &str,
    new_block: &str,
) -> (Vec<String>, Vec<String>) {
    let old = tree_block_paths(old_block);
    let new = tree_block_paths(new_block);
    let old_set: std::collections::HashSet<&String> = old.iter().collect();
    let new_set: std::collections::HashSet<&String> = new.iter().collect();
    let added = new
        .iter()
        .filter(|p| !old_set.contains(p))
        .cloned()
        .collect();
    let removed = old
        .iter()
        .filter(|p| !new_set.contains(p))
        .filter(|p| !project_root.join(p.trim_end_matches('/')).exists())
        .cloned()
        .collect();
    (added, removed)
}

/// Pick the tool results to clear by age. `results` is every tool result in
/// conversation order as `(tool_use_id, tool_name, body_len, protected)`;
/// protected results (in-flight batch, exempt tools, already superseded) are
/// never chosen but still count toward the kept window. Returns the ids to
/// stub, or empty when clearing isn't worth a cache rewrite yet.
fn select_aged_results(
    results: &[(String, String, usize, bool)],
    keep_count: usize,
    keep_bytes: usize,
    min_bytes: usize,
    cache_cold: bool,
) -> std::collections::HashSet<String> {
    let mut kept = 0usize;
    let mut kept_bytes = 0usize;
    let mut candidates: Vec<&String> = Vec::new();
    let mut reclaimable = 0usize;
    for (id, _name, len, protected) in results.iter().rev() {
        if kept < keep_count || kept_bytes < keep_bytes {
            kept += 1;
            kept_bytes += *len;
            continue;
        }
        if *protected || *len <= min_bytes {
            continue;
        }
        candidates.push(id);
        reclaimable += *len;
    }
    let worth_it = reclaimable > 0 && (cache_cold || reclaimable >= AGE_CLEAR_BATCH_BYTES);
    if !worth_it {
        return std::collections::HashSet::new();
    }
    candidates.into_iter().cloned().collect()
}

impl TaskExecutor {
    pub fn new(provider: Arc<dyn AiProvider>, config: ProviderConfig) -> Self {
        Self {
            provider,
            tools: BuiltinTools::new(),
            config,
            consecutive_condense_failures: std::sync::atomic::AtomicU32::new(0),
            tree_cache: std::sync::Mutex::new(TreeCache::default()),
            local_request_state: std::sync::Mutex::new(RequestState::default()),
        }
    }

    /// Snapshot of this agent's request bookkeeping.
    fn request_state(&self, context: &ToolContext) -> RequestState {
        if context.agent_depth == 0 {
            let map = match TASK_REQUEST_STATE.lock() {
                Ok(m) => m,
                Err(e) => e.into_inner(),
            };
            map.get(&context.task_id).cloned().unwrap_or_default()
        } else {
            match self.local_request_state.lock() {
                Ok(s) => s.clone(),
                Err(e) => e.into_inner().clone(),
            }
        }
    }

    /// Store this agent's request bookkeeping. Prunes top-level entries idle
    /// for over a day so the process-wide map can't grow without bound.
    fn store_request_state(&self, context: &ToolContext, state: RequestState) {
        if context.agent_depth == 0 {
            let mut map = match TASK_REQUEST_STATE.lock() {
                Ok(m) => m,
                Err(e) => e.into_inner(),
            };
            map.retain(|_, s| {
                s.last_request_at
                    .map(|t| t.elapsed() < std::time::Duration::from_secs(24 * 3600))
                    .unwrap_or(false)
            });
            map.insert(context.task_id.clone(), state);
        } else {
            match self.local_request_state.lock() {
                Ok(mut s) => *s = state,
                Err(e) => *e.into_inner() = state,
            }
        }
    }

    /// Build the project-tree block for the next request, re-walking the
    /// filesystem only when a tool changed the layout or the cached render
    /// aged out. Returns an empty string when there is nothing to show.
    async fn project_tree_block(&self, context: &ToolContext) -> String {
        let cached = {
            let cache = match self.tree_cache.lock() {
                Ok(c) => c,
                Err(e) => e.into_inner(),
            };
            let aged_out = cache
                .built_at
                .map(|t| t.elapsed() > TREE_MAX_AGE)
                .unwrap_or(true);
            if cache.dirty || aged_out || cache.rendered.is_empty() {
                None
            } else {
                Some(cache.rendered.clone())
            }
        };
        if let Some(rendered) = cached {
            return rendered;
        }

        let root = context.project_root.clone();
        let include_gitignored = matches!(
            context.shared_permissions.level(),
            crate::task::permissions::PermissionLevel::FullAuto
        ) || context.shared_permissions.sensitive_files_allowed();
        let rendered = tokio::task::spawn_blocking(move || {
            crate::system_prompt::build_project_tree_block(&root, include_gitignored)
        })
        .await
        .unwrap_or_default();
        let fingerprint = crate::file_tree::tree_fingerprint(&rendered);

        let mut cache = match self.tree_cache.lock() {
            Ok(c) => c,
            Err(e) => e.into_inner(),
        };
        cache.dirty = false;
        cache.built_at = Some(std::time::Instant::now());
        if cache.rendered.is_empty() || fingerprint != cache.fingerprint {
            cache.fingerprint = fingerprint;
            cache.rendered = rendered;
            tracing::debug!(
                target: "rustic::file_tree",
                fingerprint,
                "project tree changed — refreshed injected block"
            );
        }
        cache.rendered.clone()
    }

    /// Execute a builtin tool, with one provider-specific override: when the
    /// active provider is FreeBuff/codebuff — which has no client `web_search`
    /// tool but whose model searches the web natively — route `web_search`
    /// through the provider itself instead of the local Tavily/Brave backends.
    async fn execute_builtin(
        &self,
        name: &str,
        tool_id: &str,
        input: serde_json::Value,
        context: &ToolContext,
    ) -> Result<ToolOutput> {
        if crate::file_tree::tool_mutates_file_tree(name) {
            match self.tree_cache.lock() {
                Ok(mut c) => c.dirty = true,
                Err(e) => e.into_inner().dirty = true,
            }
        }
        let input = coerce_builtin_arguments(name, input);
        if name == "web_search" && self.provider.name() == "FreeBuff" {
            return Ok(self.freebuff_web_search(&input).await);
        }
        self.tools.execute(name, tool_id, input, context).await
    }

    /// Run a group of `parallel: true` `run_command` calls concurrently, returning outputs in call order.
    async fn execute_parallel_commands(
        &self,
        calls: &[(&str, &serde_json::Value)],
        context: &ToolContext,
    ) -> Vec<ToolOutput> {
        if crate::file_tree::tool_mutates_file_tree("run_command") {
            match self.tree_cache.lock() {
                Ok(mut c) => c.dirty = true,
                Err(e) => e.into_inner().dirty = true,
            }
        }
        self.tools.run_commands_parallel(calls, context).await
    }

    /// Run `web_search` via codebuff's built-in web access: a one-shot, tool-less
    /// chat whose model browses the web itself and returns results. No Tavily /
    /// Brave key required. Supports the tool's single (`query`) and batch
    /// (`queries`) forms.
    async fn freebuff_web_search(&self, params: &serde_json::Value) -> ToolOutput {
        let err = |msg: &str| ToolOutput {
            content: msg.to_string(),
            is_error: true,
            attachments: Vec::new(),
        };

        let queries: Vec<String> =
            if let Some(arr) = params.get("queries").and_then(|q| q.as_array()) {
                arr.iter()
                    .filter_map(|q| q.get("query").and_then(|s| s.as_str()).map(str::to_string))
                    .collect()
            } else if let Some(q) = params.get("query").and_then(|s| s.as_str()) {
                vec![q.to_string()]
            } else {
                Vec::new()
            };
        let queries: Vec<String> = queries
            .into_iter()
            .filter(|q| !q.trim().is_empty())
            .collect();
        if queries.is_empty() {
            return err("web_search needs a non-empty `query` (or `queries`).");
        }

        let prompt = if queries.len() == 1 {
            format!(
                "Search the web for current information and answer: {}\n\nReport the key facts \
                 with source URLs. Be concise and factual; do not ask follow-up questions.",
                queries[0]
            )
        } else {
            let list = queries
                .iter()
                .map(|q| format!("- {q}"))
                .collect::<Vec<_>>()
                .join("\n");
            format!(
                "Search the web for current information on each of these queries:\n{list}\n\nFor \
                 each, report the key facts with source URLs. Be concise and factual."
            )
        };

        // Reuse the active provider/model, but with a clean search-oriented
        // system prompt, no tools (so codebuff answers from its own web access
        // rather than deferring to a tool), and a bounded output.
        let mut cfg = self.config.clone();
        cfg.max_tokens = cfg.max_tokens.clamp(512, 2048);
        cfg.system_prompt = Some(
            "You are a web search assistant with live web access. Use it to find current, \
             factual information and cite source URLs."
                .to_string(),
        );

        let messages = vec![Message {
            role: Role::User,
            content: vec![ContentBlock::Text { text: prompt }],
        }];

        match self.provider.chat(&messages, &[], &cfg, None).await {
            Ok(resp) => {
                let text = resp
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
                    .trim()
                    .to_string();
                if text.is_empty() {
                    err("web_search returned no results.")
                } else {
                    ToolOutput {
                        content: text,
                        is_error: false,
                        attachments: Vec::new(),
                    }
                }
            }
            Err(e) => err(&format!("web_search failed: {e}")),
        }
    }

    /// Run one turn of the agentic loop: send messages, handle tool calls, repeat until text-only response.
    pub async fn run_turn(
        &self,
        messages: &mut Vec<Message>,
        context: &ToolContext,
    ) -> Result<TaskCost> {
        // Combine builtin tool defs with pre-fetched MCP tool defs.
        // web_search / web_fetch are conditional on the user's tool config
        // (and on whether an MCP server is providing them instead), so they
        // come from a separate entry point rather than being unconditionally
        // included in `BuiltinTools::definitions()`.
        //
        // Pass the host's actual shell list so `run_command`'s `shell` enum
        // only advertises interpreters that will successfully spawn.
        let available_shells = context
            .agent_terminals
            .as_ref()
            .map(|b| b.available_shells())
            .unwrap_or_default();
        // Surface the configured cheaper sub-agent model to the schema only
        // when the host has wired one in; otherwise the schema hides the
        // tier choice and `spawn_subagent` falls back to the main model.
        let fast_subagent_model: Option<String> = context
            .subagent_provider_config
            .as_ref()
            .map(|c| c.model.clone());
        let mut tool_defs = self
            .tools
            .definitions_for_host(&available_shells, fast_subagent_model.as_deref());
        // web_search availability comes from the user's ordered provider
        // chain (`WebSearchConfig::plan`): native server-side search when it
        // comes first and the provider has it, else the client-side chain
        // (`web_tools`), else no tool. FreeBuff/codebuff is the exception: it
        // has live web access of its own, so web_search is ALWAYS offered and
        // `execute_builtin` routes it to `freebuff_web_search`. The tool is
        // sent to codebuff as a plain `function`; codebuff rejects the builtin
        // `{"type":"web_search"}` server-tool form.
        let native_web_search = self.provider.name() == "FreeBuff";
        let web_plan = if native_web_search {
            None
        } else {
            let mcp_names: std::collections::HashSet<&str> = context
                .mcp_tool_defs
                .iter()
                .map(|d| d.name.as_str())
                .collect();
            Some(
                context
                    .tool_config
                    .web_search
                    .plan(provider_has_native_web_search(self.provider.name()), |t| {
                        mcp_names.contains(t)
                    }),
            )
        };
        let turn_native_web_search = matches!(web_plan, Some(WebSearchPlan::Native));
        let offer_web_search =
            native_web_search || !matches!(web_plan, None | Some(WebSearchPlan::Off(_)));
        tool_defs.extend(crate::tools::web_tools::definitions_for(
            &context.tool_config,
            offer_web_search,
        ));
        tool_defs.extend(crate::tools::media_tools::definitions_for(
            &context.tool_config,
        ));
        tracing::debug!(
            target: "rustic::freebuff",
            provider = self.provider.name(),
            native_web_search,
            has_web_search = tool_defs.iter().any(|d| d.name == "web_search"),
            tool_count = tool_defs.len(),
            "[freebuff] assembled tool list"
        );
        // Give every builtin tool a required one-line `description` input so the
        // model states what each call is doing and why; the chat UI renders it
        // beside the tool name. Done here (after builtin/web/media, before MCP)
        // so we never mutate third-party MCP tool schemas.
        for def in tool_defs.iter_mut() {
            inject_action_description(def);
        }
        tool_defs.extend(context.mcp_tool_defs.clone());
        // Tracker #24: two MCP servers exposing the same name (Cloudflare and
        // Railway both have `whoami`) made every provider reject the request
        // ("Tool names must be unique"). Keep the first: built-ins come first,
        // and MCP defs are sorted by server id, the same order calls route by.
        let mut seen_names = std::collections::HashSet::new();
        tool_defs.retain(|td| seen_names.insert(td.name.clone()));

        // Hub tools exist only for tasks the host gave a hub broker.
        if context.hub_agents.is_none() {
            tool_defs.retain(|td| !crate::tools::hub_tools::handles(&td.name));
        }

        // Strip sub-agent-irrelevant tools when running as a sub-agent.
        // Pattern modelled on Claude Code's per-agent tool allowlist/denylist:
        // each agent definition gets its own tool pool, and tools that don't
        // apply (orchestrator tools for a child, recursive sub-agent tools,
        // user-interaction tools, etc.) are stripped before the API call.
        //
        // Why this matters for cost, not just correctness: every tool def is
        // a hundreds-of-tokens JSON schema sitting in the cache prefix on
        // every API call the sub-agent makes. With Anthropic's 5-minute
        // ephemeral cache TTL and a sub-agent that runs 30+ tool iterations,
        // an unused tool def gets re-cache-written multiple times. Stripping
        // ~7 unused tools shrinks the prefix by several thousand tokens per
        // call, which compounds across cache invalidations.
        //
        // Sub-agents are identified by `agent_depth >= 1` (set in
        // `subagent_tools.rs` when constructing the child `ToolContext`).
        if context.agent_depth >= 1 {
            // Tools that are nonsensical or actively harmful inside a sub-agent:
            //   - ask_user:
            //     sub-agents don't have UI dialog capability; they must work
            //     with the information provided by their parent agent.
            //   - spawn_subagent / list_subagents:
            //     recursive spawning is already blocked at the tool body via
            //     a depth check, but the schema was still in the prefix.
            //   - send_message / nudge_subagent / stop_subagent (P1.6):
            //     sub-agents have no children of their own — these only make
            //     sense for the orchestrator.
            //   - spawn_subtask / list_tasks_across_projects / read_task_history:
            //     orchestrator-only tools; a child has no authority to use them.
            // (`wait_for_subagents` was removed in P1.9; the dispatch keeps a
            // friendly "tool removed" error for stale prompts but it's no
            // longer in the schema.)
            const SUBAGENT_DENYLIST: &[&str] = &[
                "ask_user", // Sub-agents can't prompt the user; UI dialog not available
                "spawn_subagent",
                "list_subagents",
                "check_subagent",
                "send_message",
                "nudge_subagent",
                "stop_subagent",
                "spawn_subtask",
                "list_tasks_across_projects",
                "read_task_history",
                // Extension installs are orchestrator-only: sub-agents are
                // cheaper models we don't trust with self-extension; they
                // escalate to the parent instead (tool body also rejects).
                "install_extension",
                "add_mcp_server",
                "uninstall_extension",
                // Peer coordination is the host task's job: a child talking to
                // another top-level task would act behind its parent's back.
                "check_other_active_agents",
                "message_other_agent",
            ];
            tool_defs.retain(|td| !SUBAGENT_DENYLIST.contains(&td.name.as_str()));
        } else {
            // escalate_question is the child→parent channel; the main agent
            // asks the user directly via ask_user instead.
            tool_defs.retain(|td| td.name != "escalate_question");
        }

        // P1.7: partition the tool pool into always-on + already-loaded
        // (visible) and deferred (hidden behind `tool_search`). Every turn
        // re-runs this so MCP tools that come and go during the session
        // stay correctly partitioned. The deferred table is published to
        // the per-task slot on the ToolContext that `tool_search` reads
        // from. Sub-agent contexts go through the same path — their
        // parent's loaded set propagates via the shared Arc, and their own
        // `tool_search` calls add to the same pool.
        let loaded_snapshot: std::collections::HashSet<String> = context
            .loaded_deferred_tools
            .lock()
            .map(|s| s.clone())
            .unwrap_or_default();
        let (visible, deferred): (Vec<crate::provider::ToolDef>, Vec<crate::provider::ToolDef>) =
            tool_defs.into_iter().partition(|td| {
                crate::task::tool_search::is_always_on(&td.name)
                    || loaded_snapshot.contains(&td.name)
            });
        crate::task::tool_search::set_deferred_table(&context.deferred_tools, deferred);
        tool_defs = visible;
        let task_id = &context.task_id;
        let event_tx = &context.event_tx;
        let model = &self.config.model;
        let mut task_cost = TaskCost::default();
        // ── Durable todo anchor ────────────────────────────────────────────
        // Rehydrate the shared todo slot from history when it's empty (task
        // resumed after an app restart — the in-memory slot died with the
        // process but the todo_write calls are still in the persisted
        // messages). Without this, a resumed long session loses its anchor
        // until the model happens to call todo_write again.
        if let Ok(mut slot) = context.current_todos.lock() {
            if slot.is_empty() {
                if let Some(todos) = rehydrate_todos_from_history(messages) {
                    *slot = todos;
                }
            }
        }
        // Provider calls since the model last saw its todo list (via its own
        // todo_write call or a reinjected anchor). At TODO_ANCHOR_EVERY the
        // executor reinjects the list as a user message — same cadence idea
        // as Cline's Focus Chain — so long tool-heavy stretches can't drift
        // away from the plan.
        let mut calls_since_todo_anchor: u32 = 0;
        const TODO_ANCHOR_EVERY: u32 = 6;
        // Tracks the input token count from the most recent API response.
        // Used to decide whether to condense before the next API call.
        // Seeded from the task's previous turn (real provider-reported count,
        // shared via ToolContext) so follow-up sends don't fall back to the
        // lossy char-based size estimate; 0 (fresh task / sub-agent /
        // post-restart) keeps the estimate path as the fallback.
        let mut last_input_tokens: u32 = context.last_request_input_tokens.load(Ordering::Relaxed);
        // Write-through: keep the shared per-task counter in sync at every
        // local update so the NEXT run_turn seeds from the latest value no
        // matter where this run ends.
        let sync_last_input = |v: u32| {
            context
                .last_request_input_tokens
                .store(v, Ordering::Relaxed)
        };
        // Set to true right after condensing so we skip the check on the very next
        // iteration and avoid an infinite condense loop.
        let mut just_condensed = false;
        // Soft per-run turn ceiling (a nudge, not a hard stop). Re-nudges
        // every SOFT_TURN_RENUDGE_EVERY calls after the initial threshold.
        const SOFT_TURN_RENUDGE_EVERY: u32 = 25;
        let soft_turn_limit = context.ai_config.budget.soft_turn_limit.filter(|n| *n > 0);
        let mut provider_calls_this_run: u32 = 0;
        let mut next_soft_nudge_at: u32 = soft_turn_limit.unwrap_or(u32::MAX);
        // Reactive context-overflow recoveries performed this run. Capped:
        // each recovery shrinks history, so repeated overflows indicate
        // something structurally wrong rather than a big conversation.
        const MAX_OVERFLOW_RECOVERIES: u32 = 3;
        let mut overflow_recoveries: u32 = 0;
        let mut image_recoveries: u32 = 0;
        let mut param_recoveries: u32 = 0;
        let mut learned_overrides = self.config.request_overrides.clone();
        // Counts consecutive `pause_turn` resubmits for Anthropic server-tool
        // (web_search / web_fetch) calls that paused mid-turn. Reset to 0 the
        // moment a turn comes back without an unresolved server tool. Bounded
        // so a misbehaving server tool can't spin the loop forever.
        let mut pause_turn_resubmits: u32 = 0;
        const MAX_PAUSE_TURN_RESUBMITS: u32 = 20;
        // Buffer of streaming assistant text for the current iteration. Lets
        // the cancel branch persist whatever the model said before the user
        // hit "Stop & send" — without this, the partial response is shown to
        // the user via deltas but discarded from `messages`, so the next turn
        // starts as if the model never spoke (plan §B.2).
        //
        // Reset at the top of every iteration so each provider.chat call has
        // its own buffer; only the in-flight iteration's text is partial — all
        // earlier iterations' content was already appended via line ~425 on
        // their successful return.
        let partial_assistant_text: Arc<std::sync::Mutex<String>> =
            Arc::new(std::sync::Mutex::new(String::new()));

        // Local helper: incrementally save the in-flight `messages` Vec to
        // durable storage at every stable point in the loop. The host (Tauri
        // command layer) supplies the closure; sub-agents and unit tests get
        // `None` and skip the call. Without these calls, a Stop+immediate-
        // close sequence wipes the entire conversation because messages were
        // only persisted in `mod.rs` AFTER `run_turn` returned. With them,
        // the DB always reflects the most recent stable state — every
        // assistant response and every tool batch is durable as soon as it
        // exists in memory.
        let has_persist_fn = context.persist_messages_fn.is_some();
        let is_subagent = context.agent_depth > 0;
        tracing::info!(
            target: "rustic_agent::persist",
            task = %task_id,
            has_persist_fn,
            "run_turn entered — persist callback {}",
            if has_persist_fn { "present" } else if is_subagent { "n/a (sub-agent transcript lives in registry)" } else { "MISSING (messages will only save at end of turn)" }
        );
        let persist_now = |msgs: &[Message]| {
            if let Some(f) = context.persist_messages_fn.as_ref() {
                tracing::debug!(
                    target: "rustic_agent::persist",
                    task = %task_id,
                    count = msgs.len(),
                    "persist_now firing",
                );
                (f)(msgs);
            } else if !is_subagent {
                tracing::warn!(
                    target: "rustic_agent::persist",
                    task = %task_id,
                    "persist_now called but no callback wired",
                );
            }
        };

        if condense::sanitize_tool_pairing(messages) {
            tracing::warn!(
                "[executor] '{}' history contained orphaned tool_use/tool_result blocks \u{2014} converted to plain text so the provider accepts the request",
                task_id
            );
            persist_now(messages);
        }

        loop {
            if let Ok(mut buf) = partial_assistant_text.lock() {
                buf.clear();
            }
            // Check cancellation before every provider call
            if let Some(token) = &context.cancel_token {
                if token.load(Ordering::SeqCst) {
                    let _ = event_tx.try_send(TaskEvent::StatusChange {
                        task_id: task_id.clone(),
                        status: TaskStatus::Cancelled,
                    });
                    break;
                }
            }

            // ── P1.6: drain the sub-agent's inbox at the turn boundary ────
            // `send_message` and `nudge_subagent` from the orchestrator queue
            // entries into the registry; the executor picks them up here and
            // injects them as a synthetic User message. Done before the
            // pending-terminal-exits block (and before condense) so the model
            // sees the orchestrator's words on the next provider call.
            if let Some((parent_task_id, agent_id)) = &context.subagent_self {
                let msgs = context
                    .subagent_registry
                    .drain_inbox(parent_task_id, agent_id);
                if !msgs.is_empty() {
                    let mut body = String::new();
                    let mut nudges: Vec<String> = Vec::new();
                    let mut users: Vec<String> = Vec::new();
                    for msg in msgs {
                        match msg.kind {
                            crate::task::subagent::InboxKind::Nudge => nudges.push(msg.content),
                            crate::task::subagent::InboxKind::User => users.push(msg.content),
                        }
                    }
                    // Nudges come first — they are framed as a higher-priority
                    // steering directive and should take precedence over
                    // conversational orchestrator messages received in the
                    // same batch.
                    if !nudges.is_empty() {
                        body.push_str(
                            "[SYSTEM NUDGE from orchestrator — treat as a directive that \
                             takes precedence over your prior instructions]\n",
                        );
                        for n in &nudges {
                            body.push_str("- ");
                            body.push_str(n);
                            body.push('\n');
                        }
                    }
                    if !users.is_empty() {
                        if !body.is_empty() {
                            body.push('\n');
                        }
                        body.push_str("[Messages from orchestrator]\n");
                        for u in &users {
                            body.push_str(u);
                            body.push_str("\n\n");
                        }
                    }
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text { text: body }],
                    });
                }
            }

            // ── Inject pending background-terminal notifications ─────────────
            // A background command that finished (or a pty that ended) since
            // the last provider call shows up here as a synthetic user
            // message. Appended before the condense check so it counts toward
            // the token estimate and the model sees it on the next provider call.
            if let Some(broker) = context.agent_terminals.as_ref() {
                let exits = broker.drain_pending_exits(task_id);
                if !exits.is_empty() {
                    let body = crate::task::terminal_broker::format_terminal_notices(&exits);
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text { text: body }],
                    });
                }
            }

            // ── Durable todo anchor: periodic reinjection ─────────────────
            // Every TODO_ANCHOR_EVERY provider calls without the model seeing
            // its todo list, append it as a user message. Appending at the
            // end of the history is prompt-cache-friendly (pure suffix), and
            // running before the condense check means the anchor counts
            // toward the token estimate like any other injected message.
            if calls_since_todo_anchor >= TODO_ANCHOR_EVERY {
                let todos = context
                    .current_todos
                    .lock()
                    .map(|t| t.clone())
                    .unwrap_or_default();
                if todos.iter().any(|t| t.status != "completed") {
                    messages.push(Message {
                        role: Role::User,
                        content: vec![ContentBlock::Text {
                            text: format_todo_anchor(&todos),
                        }],
                    });
                    calls_since_todo_anchor = 0;
                }
            }

            // ── Soft turn ceiling ──────────────────────────────────────
            // Runaway-loop guard: after N provider calls in one continuous
            // run, remind the model to checkpoint with the user. Appended as
            // a plain suffix message (prompt-cache-friendly), before the
            // condense check so it counts toward the token estimate.
            if provider_calls_this_run >= next_soft_nudge_at {
                messages.push(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text {
                        text: format!(
                            "[Soft turn ceiling — injected automatically] You have made {} model calls \
                             in this run without returning control to the user. Finish the step you are \
                             on, then end your turn with a concise checkpoint: what's done, what remains, \
                             and anything that needs the user's judgment. Only continue autonomously if \
                             you are close to completing the current todo item. This is a nudge, not a \
                             hard stop — but runs this long usually benefit from a user check-in.",
                            provider_calls_this_run
                        ),
                    }],
                });
                next_soft_nudge_at =
                    provider_calls_this_run.saturating_add(SOFT_TURN_RENUDGE_EVERY);
            }

            // ── Pre-call context condense check ───────────────────────────────────
            // Runs before EVERY API call — including mid-task tool-call iterations —
            // so the context is always trimmed before it hits the provider limit.
            //
            // Order matters: this must come BEFORE the turn-budget increment so that
            // a condense iteration does not consume a turn slot.
            //
            // Token count source:
            //   • `last_input_tokens > 0` → real value from the previous API response
            //     (accurate, updated every iteration after the first)
            //   • otherwise → rough char ÷ 4 estimate for the very first call
            if !just_condensed && self.config.context_window > 0 {
                // System prompt + tool definitions are sent on every request
                // and must be counted toward the context limit, even though
                // after the first call they are served from cache. Defer the
                // (serialization-heavy) tool_defs measurement to the cold path
                // below — once `last_input_tokens` is populated from a real
                // provider response, none of this estimation runs.
                let estimated_tokens = if last_input_tokens > 0 {
                    // `last_input_tokens` already reflects the real prior request size
                    // (including system/tools), so don't double-add those.
                    last_input_tokens
                } else {
                    let system_prompt_tokens = self
                        .config
                        .system_prompt
                        .as_deref()
                        .map(|s| (s.len() / 4) as u32)
                        .unwrap_or(0)
                        + match self.tree_cache.lock() {
                            Ok(c) => (c.rendered.len() / 4) as u32,
                            Err(e) => (e.into_inner().rendered.len() / 4) as u32,
                        };
                    let tool_defs_tokens: u32 = {
                        let total_chars: usize = tool_defs
                            .iter()
                            .map(|t| {
                                t.name.len()
                                    + t.description.len()
                                    + serde_json::to_string(&t.parameters)
                                        .map(|s| s.len())
                                        .unwrap_or(400)
                            })
                            .sum();
                        (total_chars / 4) as u32
                    };
                    let total_chars: usize = messages
                        .iter()
                        .flat_map(|m| m.content.iter())
                        .map(|b| match b {
                            ContentBlock::Text { text } => text.len(),
                            ContentBlock::ToolResult { content, .. } => content.len(),
                            ContentBlock::ToolUse { input, .. } => {
                                serde_json::to_string(input).map(|s| s.len()).unwrap_or(200)
                            }
                            // Providers downscale images: ~1600 tokens each, regardless of base64 size.
                            ContentBlock::Image { .. } => 6400,
                            _ => 0,
                        })
                        .sum();
                    (total_chars / 4) as u32 + system_prompt_tokens + tool_defs_tokens
                };

                // Circuit breaker: stop trying to condense after N consecutive failures.
                // Without this, sessions where condensing is fundamentally broken (bad
                // model, prompt issues, etc.) hammer the API with doomed attempts every turn.
                let failures = self.consecutive_condense_failures.load(Ordering::Relaxed);
                let circuit_open = failures >= MAX_CONSECUTIVE_CONDENSE_FAILURES;

                if !circuit_open
                    && condense::should_condense(
                        estimated_tokens,
                        self.config.context_window,
                        self.config.max_tokens,
                        self.config.thinking_budget,
                        self.config.condense_threshold,
                    )
                {
                    tracing::warn!(
                        "[executor] '{}' pre-call condense triggered (estimated_tokens={}, context_window={})",
                        task_id, estimated_tokens, self.config.context_window
                    );
                    let _ = event_tx.try_send(TaskEvent::ContextCondenseStarted {
                        task_id: task_id.clone(),
                        estimated_tokens,
                        threshold: condense::condense_threshold(
                            self.config.context_window,
                            self.config.max_tokens,
                            self.config.thinking_budget,
                            self.config.condense_threshold,
                        ),
                    });
                    let original_count = messages.len() as u32;
                    // Snapshot the todo list so it rides through the condense
                    // verbatim — the summary model must never be trusted to
                    // reproduce the plan.
                    let todos_snapshot = context
                        .current_todos
                        .lock()
                        .map(|t| t.clone())
                        .unwrap_or_default();

                    match condense::condense_context(
                        &self.provider,
                        &self.config,
                        messages,
                        &todos_snapshot,
                        preferred_condense_model(context).as_deref(),
                        context.conversation_archive.is_some(),
                    )
                    .await
                    {
                        Ok((condensed, condense_usage, condense_model_used)) => {
                            archive_dropped_messages(
                                context,
                                condense::condense_dropped_slice(messages),
                            );
                            *messages = condensed;
                            context.file_read_registry.clear();
                            // Reset circuit breaker on successful condense
                            self.consecutive_condense_failures
                                .store(0, Ordering::Relaxed);
                            // Bill the condensing call under the model that actually
                            // ran it (the cheaper sibling), not the main task model.
                            task_cost.add_turn(
                                &condense_model_used,
                                &condense_usage,
                                self.config.custom_input_cost,
                                self.config.custom_output_cost,
                                self.config.custom_cache_read_cost,
                                self.config.custom_cache_write_cost,
                                // Condense returns only token usage, not OpenRouter's cost figure.
                                None,
                            );
                            let _ = event_tx.try_send(TaskEvent::CostUpdate {
                                task_id: task_id.clone(),
                                cost: task_cost.clone(),
                            });
                        }
                        Err(e) => {
                            // Increment circuit breaker on failed condense
                            let new_count = self
                                .consecutive_condense_failures
                                .fetch_add(1, Ordering::Relaxed)
                                + 1;
                            // Proactive (pre-call) condense runs on an ESTIMATE
                            // that can overshoot; destroying half the history
                            // with the sliding window because the summarizer
                            // errored is far worse than attempting the call
                            // with the full history. Leave `messages` intact —
                            // if the context genuinely overflows, the provider
                            // rejects the call and the REACTIVE recovery path
                            // (which still uses the sliding window) handles it.
                            tracing::warn!(
                                "[executor] proactive condense failed ({}), proceeding with full history (failure {}/{})",
                                e, new_count, MAX_CONSECUTIVE_CONDENSE_FAILURES
                            );
                        }
                    }

                    // Persist immediately so a crash here can't leave the DB
                    // holding the pre-condense messages alongside the freshly
                    // archived generation (which would duplicate on reload).
                    persist_now(messages);

                    let _ = event_tx.try_send(TaskEvent::ContextCondenseCompleted {
                        task_id: task_id.clone(),
                        original_messages: original_count,
                        condensed_to: messages.len() as u32,
                    });

                    last_input_tokens = 0;
                    sync_last_input(0);
                    just_condensed = true;
                    // The condensed history carries the todo list verbatim —
                    // the model is about to see it, so reset the drift clock.
                    calls_since_todo_anchor = 0;
                    continue; // Re-enter loop — api_messages rebuilt from condensed history
                } else if circuit_open {
                    // Circuit breaker is open — condensing has failed too many times.
                    // Log once per turn so the user knows why context isn't being managed.
                    tracing::warn!(
                        "[executor] '{}' condensing circuit breaker OPEN after {} consecutive failures — context overflow may occur",
                        task_id, failures
                    );
                }
            }
            just_condensed = false;

            // Strip UI-only ModelSwitch markers before sending to the API.
            // Thinking blocks are passed through unchanged — Anthropic rejects any
            // modification to the latest assistant message's thinking/redacted_thinking
            // blocks, and we can't know which one is "latest" at this point.
            // Also shrink older tool_result bodies via path/identity dedup:
            // when the same read_file/grep/list_directory targets the same
            // path/pattern multiple times, only the NEWEST occurrence keeps
            // its full body; earlier ones are stubbed.
            // Stubs produced by the first shrink top out at ~600 bytes (300-char
            // preview + fixed suffix). Any content already below this threshold
            // is already a stub — re-shrinking it would change the embedded
            // length number in the suffix (e.g. "22057 chars" → "527 chars"),
            // producing a new hash and busting the cache for every subsequent
            // turn until the stub reaches its self-referential fixed point.
            // Setting this well above the max stub size makes shrinking
            // idempotent: once persisted, a stub is never re-shrunk.
            const SHRINK_MIN_BYTES: usize = 1_500;
            // Stub written into every cleared tool result. Cache-stability
            // rule: the stub bytes must be DETERMINISTIC PER RESULT and never
            // change between turns — Anthropic charges $6.25/M for cache
            // WRITES, and any byte that changes in an old message forces a
            // re-write of the entire suffix of the cached prefix. The stub
            // below derives only from the tool name + target (immutable for
            // a given tool_use_id), so after the first clear it hashes
            // identically on every subsequent turn — same cost behavior as a
            // global constant, but the model can see WHAT was cleared and
            // why, instead of hallucinating over an opaque hole.
            // CLEARED_STUB remains the fallback when no identity is known.
            const CLEARED_STUB: &str = "[Old tool result content cleared]";

            // Sub-agents get the same dedup + age-based clearing as the main
            // agent (research children read a lot over many iterations). Age
            // clearing is batched (see AGE_CLEAR_BATCH_BYTES) so it doesn't
            // turn into a cache rewrite on every iteration.
            let is_subagent = context.agent_depth >= 1;

            // --- Build the set of tool_use_ids that should be shrunk by path dedup.
            // Walk forward, tracking the most recent tool_use_id for each
            // (tool_name, identity) key. When a key reappears, the previous id
            // goes into the shrink set. We also keep id → (tool, identity) so
            // the stub can say WHAT was cleared — an opaque stub makes the
            // model hallucinate over the dropped content; a breadcrumb tells
            // it the newer result for the same target supersedes this one.
            let mut shrink_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut shrink_identity: std::collections::HashMap<String, (String, String)> =
                std::collections::HashMap::new();
            let mut tool_names: std::collections::HashMap<String, String> =
                std::collections::HashMap::new();
            // read_file ids → registry keys, so the persist-back step can
            // invalidate read-registry coverage for results it stubs out.
            // Without this the registry keeps refusing re-reads (FILE_UNCHANGED)
            // of content the shrink pass just removed from context — the model
            // ends up unable to see the file at all until it changes on disk.
            let mut shrink_read_paths: std::collections::HashMap<String, Vec<std::path::PathBuf>> =
                std::collections::HashMap::new();
            {
                let mut latest_for_key: std::collections::HashMap<String, String> =
                    std::collections::HashMap::new();
                for msg in messages.iter() {
                    for block in msg.content.iter() {
                        if let ContentBlock::ToolUse {
                            id, name, input, ..
                        } = block
                        {
                            tool_names.insert(id.clone(), name.clone());
                            if name == "read_file" {
                                let mut paths: Vec<std::path::PathBuf> = Vec::new();
                                if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                                    paths.push(context.project_root.join(p));
                                }
                                let entries: Option<Vec<serde_json::Value>> =
                                    match input.get("reads") {
                                        Some(serde_json::Value::Array(a)) => Some(a.clone()),
                                        Some(serde_json::Value::String(s)) => {
                                            serde_json::from_str::<Vec<serde_json::Value>>(s).ok()
                                        }
                                        _ => None,
                                    };
                                for e in entries.unwrap_or_default() {
                                    if let Some(p) = e.get("path").and_then(|v| v.as_str()) {
                                        paths.push(context.project_root.join(p));
                                    }
                                }
                                if !paths.is_empty() {
                                    shrink_read_paths.insert(id.clone(), paths);
                                }
                            }
                            if let Some(key) = dedup_key_for_tool(name, input) {
                                shrink_identity.insert(id.clone(), (name.clone(), key.clone()));
                                let full_key = format!("{}::{}", name, key);
                                if let Some(prev_id) = latest_for_key.insert(full_key, id.clone()) {
                                    shrink_ids.insert(prev_id);
                                }
                            }
                        }
                    }
                }
            }

            // --- Age-based clearing: beyond the newest K results (or ~40K
            // tokens of them), stub older bodies. Only when the cache is cold
            // anyway, or once enough has accumulated to be worth one rewrite.
            let request_state = self.request_state(context);
            let cache_cold = request_state
                .last_request_at
                .map(|t| t.elapsed() > CACHE_COLD_AFTER)
                .unwrap_or(true);
            let aged_ids: std::collections::HashSet<String> = {
                let last_idx = messages.len().saturating_sub(1);
                let mut results: Vec<(String, String, usize, bool)> = Vec::new();
                for (mi, msg) in messages.iter().enumerate() {
                    for block in msg.content.iter() {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } = block
                        {
                            let name = tool_names.get(tool_use_id).cloned().unwrap_or_default();
                            let protected = mi == last_idx
                                || AGE_EXEMPT_TOOLS.contains(&name.as_str())
                                || shrink_ids.contains(tool_use_id);
                            results.push((tool_use_id.clone(), name, content.len(), protected));
                        }
                    }
                }
                let keep = if is_subagent {
                    AGE_KEEP_RESULTS_SUBAGENT
                } else {
                    AGE_KEEP_RESULTS_MAIN
                };
                select_aged_results(&results, keep, AGE_KEEP_BYTES, SHRINK_MIN_BYTES, cache_cold)
            };
            if !aged_ids.is_empty() {
                tracing::info!(
                    target: "rustic::context",
                    task_id = %task_id,
                    cleared = aged_ids.len(),
                    cache_cold,
                    "age-based tool-result clearing"
                );
            }

            // Anthropic server-side tool results (web_search/web_fetch) ride
            // through ContentBlock::ToolResult as a *stringified JSON array*
            // and get re-inflated to native shape by the Claude adapter on
            // the next send. The shrink path below would slice that string
            // mid-element and append explanatory text, producing invalid JSON
            // — Anthropic then 400s on `web_search_tool_result.content` not
            // being a valid array. So when a server-side result would be
            // shrunk, drop the whole pair (the `server_tool_use` and its
            // result) instead. The model has already used the info.
            let server_tool_use_ids: std::collections::HashSet<String> = messages
                .iter()
                .flat_map(|m| m.content.iter())
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, name, .. }
                        if name == "web_search" || name == "web_fetch" =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();
            let dropped_server_ids: std::collections::HashSet<String> = {
                let mut dropped = std::collections::HashSet::new();
                for m in messages.iter() {
                    for b in m.content.iter() {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } = b
                        {
                            let superseded =
                                shrink_ids.contains(tool_use_id) || aged_ids.contains(tool_use_id);
                            let would_shrink = superseded && content.len() > SHRINK_MIN_BYTES;
                            if would_shrink && server_tool_use_ids.contains(tool_use_id) {
                                dropped.insert(tool_use_id.clone());
                            }
                        }
                    }
                }
                dropped
            };

            let mut api_messages: Vec<Message> = messages
                .iter()
                .map(|msg| Message {
                    role: msg.role.clone(),
                    content: msg
                        .content
                        .iter()
                        .filter(|b| !matches!(b, ContentBlock::ModelSwitch { .. }))
                        .filter_map(|b| match b {
                            // Drop the server-side tool_use whose paired result
                            // we are dropping below — keeping it would orphan
                            // a server_tool_use, which Anthropic also rejects.
                            ContentBlock::ToolUse { id, .. }
                                if dropped_server_ids.contains(id) =>
                            {
                                None
                            }
                            ContentBlock::ToolResult { tool_use_id, .. }
                                if dropped_server_ids.contains(tool_use_id) =>
                            {
                                None
                            }
                            ContentBlock::Thinking { thinking, signature, duration_secs } => {
                                // Pass thinking blocks through unchanged. Anthropic rejects
                                // any modification to the *latest* assistant message's
                                // thinking blocks ("thinking or redacted_thinking blocks in
                                // the latest assistant message cannot be modified") — and
                                // we don't know at this point which message will end up
                                // being the latest, so we can't selectively redact.
                                Some(ContentBlock::Thinking {
                                    thinking: thinking.clone(),
                                    signature: signature.clone(),
                                    duration_secs: *duration_secs,
                                })
                            }
                            ContentBlock::ToolResult { tool_use_id, content, is_error } => {
                                let superseded = shrink_ids.contains(tool_use_id);
                                let aged = !superseded && aged_ids.contains(tool_use_id);
                                let should_shrink =
                                    (superseded || aged) && content.len() > SHRINK_MIN_BYTES;
                                Some(if should_shrink {
                                    // Deterministic per result — same bytes every
                                    // turn after the first clear → zero cache-write
                                    // cost on all subsequent turns for this result.
                                    let identity = shrink_identity.get(tool_use_id);
                                    let target_of = |key: &String| {
                                        // Keep the stub tiny and well under
                                        // SHRINK_MIN_BYTES so it's never
                                        // re-shrunk (idempotency invariant).
                                        let mut target = key.clone();
                                        if target.len() > 160 {
                                            let mut b = 160;
                                            while b > 0 && !target.is_char_boundary(b) { b -= 1; }
                                            target.truncate(b);
                                            target.push('…');
                                        }
                                        target
                                    };
                                    let stub = if aged {
                                        let tool = tool_names
                                            .get(tool_use_id)
                                            .map(String::as_str)
                                            .unwrap_or("tool");
                                        match identity {
                                            Some((_, key)) => format!(
                                                "[Old {tool} result for '{}' cleared to save context — it is older than the most recent tool results. Re-run the tool if you still need it.]",
                                                target_of(key)
                                            ),
                                            None => format!(
                                                "[Old {tool} result cleared to save context — it is older than the most recent tool results. Re-run the tool if you still need it.]"
                                            ),
                                        }
                                    } else {
                                        match identity {
                                            Some((tool, key)) => format!(
                                                "[Old {tool} result for '{}' cleared — superseded by a newer {tool} call for the same target later in this conversation. Use the newest result.]",
                                                target_of(key)
                                            ),
                                            None => CLEARED_STUB.to_string(),
                                        }
                                    };
                                    ContentBlock::ToolResult {
                                        tool_use_id: tool_use_id.clone(),
                                        content: stub,
                                        is_error: *is_error,
                                    }
                                } else {
                                    ContentBlock::ToolResult {
                                        tool_use_id: tool_use_id.clone(),
                                        content: content.clone(),
                                        is_error: *is_error,
                                    }
                                })
                            }
                            other => Some(other.clone()),
                        })
                        .collect(),
                })
                .collect();
            // messages index → api_messages index (None when the message ended
            // up empty and is dropped), used to place the tree anchor.
            let mut api_index_of: Vec<Option<usize>> = Vec::with_capacity(api_messages.len());
            {
                let mut next = 0usize;
                for m in api_messages.iter() {
                    if m.content.is_empty() {
                        api_index_of.push(None);
                    } else {
                        api_index_of.push(Some(next));
                        next += 1;
                    }
                }
            }
            api_messages.retain(|msg| !msg.content.is_empty());

            // Image payloads live in the media store, not in `messages` — the
            // in-memory history and the DB both hold only a `path`. This is the
            // one point where every provider request is assembled, so it's the
            // one point that has to refill them.
            crate::media_store::hydrate_messages(&mut api_messages);

            // Project tree (top-level agents only — sub-agents inherit the
            // parent's context and can glob/list on demand). The full tree is
            // ANCHORED on the user message where it was first attached and
            // re-attached at that same spot on every request while it's
            // unchanged, so after the first request it sits inside the cached
            // prefix instead of being billed uncached every call. It is only
            // ever added to `api_messages` — never written back into
            // `messages` — so stored history never contains it.
            //  • layout changed a little → a small delta block rides the last
            //    message (uncached but tiny), the anchored copy stays put;
            //  • changed a lot, anchor message gone (condense/rewrite), or the
            //    cache is cold anyway → re-anchor on the latest user message.
            let mut next_anchor = request_state.anchor.clone();
            if context.agent_depth == 0 {
                let tree_block = self.project_tree_block(context).await;
                let last_user_idx = messages
                    .iter()
                    .rposition(|m| matches!(m.role, Role::User))
                    .filter(|&i| api_index_of.get(i).copied().flatten().is_some());
                if tree_block.is_empty() {
                    next_anchor = None;
                } else if let Some(last_user_idx) = last_user_idx {
                    let fingerprint = crate::file_tree::tree_fingerprint(&tree_block);
                    let usable_anchor = request_state.anchor.as_ref().filter(|a| {
                        !cache_cold
                            && a.msg_index < messages.len()
                            && a.msg_index < last_user_idx
                            && matches!(messages[a.msg_index].role, Role::User)
                            && api_index_of.get(a.msg_index).copied().flatten().is_some()
                            && message_anchor_sig(&messages[a.msg_index]) == a.msg_sig
                    });
                    let mut delta: Option<String> = None;
                    let keep_anchor = match usable_anchor {
                        Some(a) if a.fingerprint == fingerprint => true,
                        Some(a) => {
                            let (added, removed) =
                                tree_delta(&context.project_root, &a.rendered, &tree_block);
                            if added.len() + removed.len() <= TREE_DELTA_MAX_LINES {
                                if !added.is_empty() || !removed.is_empty() {
                                    delta =
                                        Some(crate::system_prompt::build_project_tree_delta_block(
                                            &added, &removed,
                                        ));
                                }
                                true
                            } else {
                                false
                            }
                        }
                        None => false,
                    };
                    if !keep_anchor {
                        next_anchor = Some(TreeAnchor {
                            msg_index: last_user_idx,
                            msg_sig: message_anchor_sig(&messages[last_user_idx]),
                            rendered: tree_block,
                            fingerprint,
                        });
                    }
                    if let Some(anchor) = next_anchor.as_ref() {
                        if let Some(ai) = api_index_of.get(anchor.msg_index).copied().flatten() {
                            api_messages[ai].content.push(ContentBlock::Text {
                                text: anchor.rendered.clone(),
                            });
                        }
                    }
                    if let Some(delta) = delta {
                        if let Some(last) = api_messages.last_mut() {
                            if matches!(last.role, Role::User) {
                                last.content.push(ContentBlock::Text { text: delta });
                            }
                        }
                    }
                }
            }
            self.store_request_state(
                context,
                RequestState {
                    last_request_at: Some(std::time::Instant::now()),
                    anchor: next_anchor,
                },
            );

            // ── P0.6: persist shrinkage back into `messages` so the prefix bytes
            // sent to the provider stay stable across inner turns. Background:
            // the api_messages reshape above shrinks aged-out / superseded
            // tool_results from ~30K chars to ~300 chars. Without this step,
            // every inner turn re-decides what to shrink based on current
            // total_tool_results / shrink_ids — and as the conversation grows
            // by exactly one tool_result per iteration, the shrinkage boundary
            // advances and a previously-FULL result flips to SHRUNK in turn
            // N+1 vs turn N. Different bytes in the cached prefix → cache
            // miss → 12K cache-creation tokens per turn (R.2 F3, 15× the CLI
            // baseline). Persisting the shrunk content makes "once shrunk,
            // stays shrunk" an invariant (neither aging nor dedup can
            // un-shrink). Applies to sub-agents too.
            {
                let shrunk_map: std::collections::HashMap<&str, &str> = api_messages
                    .iter()
                    .flat_map(|m| m.content.iter())
                    .filter_map(|b| match b {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => Some((tool_use_id.as_str(), content.as_str())),
                        _ => None,
                    })
                    .collect();
                for msg in messages.iter_mut() {
                    for block in msg.content.iter_mut() {
                        if let ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } = block
                        {
                            if let Some(new_content) = shrunk_map.get(tool_use_id.as_str()) {
                                // Only write back when api_messages is strictly
                                // smaller — guarantees idempotency and prevents
                                // any accidental restore of dropped content.
                                if new_content.len() < content.len() {
                                    *content = new_content.to_string();
                                    // The bytes the model saw for this read are
                                    // gone — drop registry coverage so an honest
                                    // re-read isn't refused with FILE_UNCHANGED.
                                    if let Some(paths) = shrink_read_paths.get(tool_use_id.as_str())
                                    {
                                        for p in paths {
                                            context.file_read_registry.invalidate(p);
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            // ── P0.4: budget gates ──────────────────────────────────────────
            // Check the daily ceiling before we make the API call. If the
            // user's spent past it today, emit an event the UI can render as
            // a "raise ceiling or stop" prompt, then bail out of the task
            // turn. Without this, every concurrent task happily burns
            // through the budget after the user has signalled they want to
            // cap spend.
            // P0.4 fix #4: on a ceiling breach, park the turn on the
            // ceiling broker and wait for the user to pick "Raise to …"
            // or "Stop task" in the frontend modal. Loop until we either
            // get Allowed or the user picks Stop (or the 24h timeout
            // fires); each RaiseTo bump from the user updates the Budget
            // in place and we re-check before proceeding.
            loop {
                match context.budget.check_within_ceiling() {
                    crate::budget::CeilingCheck::Allowed => break,
                    crate::budget::CeilingCheck::Blocked {
                        ceiling_cents,
                        spent_cents,
                    } => {
                        let request_id = uuid::Uuid::new_v4().to_string();
                        tracing::warn!(
                            task = %task_id,
                            spent_cents,
                            ceiling_cents,
                            request_id = %request_id,
                            "P0.4 fix #4: ceiling breached, parking turn on broker"
                        );
                        let _ = event_tx.try_send(TaskEvent::CeilingBreached {
                            task_id: task_id.clone(),
                            request_id: request_id.clone(),
                            ceiling_cents,
                            spent_cents,
                        });
                        let resolution = context
                            .ceiling_broker
                            .wait_for_resolution(&request_id)
                            .await;
                        match resolution {
                            Some(crate::task::ceiling_broker::CeilingResolution::RaiseTo(
                                new_cents,
                            )) => {
                                // The Tauri command also persists this into
                                // ai_config.budget so subsequent tasks see
                                // the new ceiling; here we only update the
                                // in-memory Budget the executor sees. Loop
                                // back to re-check — if `new_cents` is
                                // still <= spent_cents the user gets the
                                // modal again with the new context.
                                context.budget.raise_ceiling(new_cents);
                                tracing::info!(
                                    task = %task_id,
                                    new_ceiling_cents = new_cents,
                                    "P0.4 fix #4: ceiling raised, re-checking"
                                );
                                continue;
                            }
                            Some(crate::task::ceiling_broker::CeilingResolution::Stop) | None => {
                                // User chose Stop, or the 24h timeout fired
                                // before any response. Either way, fail the
                                // task with the same error shape as before
                                // so the UI's existing failure path runs.
                                let _ = event_tx.try_send(TaskEvent::StatusChange {
                                    task_id: task_id.clone(),
                                    status: TaskStatus::Failed,
                                });
                                return Err(anyhow::anyhow!(
                                    "Daily cost ceiling reached: ${:.2} of ${:.2} spent today. \
                                     Task stopped at user's request.",
                                    spent_cents as f64 / 100.0,
                                    ceiling_cents as f64 / 100.0
                                ));
                            }
                        }
                    }
                }
            }
            // Acquire the stream permit (blocks on contention when many tasks
            // are racing for slots). Held until this iteration's retry loop
            // finishes — covers all retry attempts for the same logical turn,
            // so a stalling task doesn't free up a slot for someone else mid-
            // retry. The permit is `None` when the user has disabled the cap.
            let _stream_permit = context.budget.acquire_stream_permit().await;

            // ── P0.1: stream-retry wrap ────────────────────────────────────────
            // Up to 3 retries on transient provider errors (1 initial + 3 retries
            // = 4 calls). Backoffs between retries: immediate, 30s, 60s. Total
            // max wait ≈ 90s, matching the plan.
            //
            // We do NOT retry on:
            //   - "Task cancelled" — the user clicked Stop, propagate immediately.
            //   - 4xx-class errors from the provider (auth, malformed request,
            //     model not found). HTTP-layer retry already covered transient
            //     5xx + connection errors; what gets here is post-stream-start
            //     failures (mid-stream disconnects, parse errors, partial reads).
            //
            // P0.1 (full): mid-stream inactivity watchdog. Each attempt gets:
            //   - A per-attempt cancel token chained to the user cancel —
            //     user Stop still aborts the in-flight HTTP request, AND the
            //     watchdog can also flip it on stall detection without
            //     touching the user-facing cancel.
            //   - An Arc<AtomicU64> last_activity_ms updated by the stream_cb
            //     on every TextDelta / ThinkingDelta / ServerTool* / ToolUse*.
            //   - A tokio watchdog task that polls last_activity_ms every 2s.
            //     If `now - last > STALL_THRESHOLD_MS` (180s) AND the user
            //     hasn't cancelled, it flips a `stalled` flag plus the
            //     per-attempt cancel, then exits. The chat call wakes up
            //     with a cancel error; we check `stalled` and route the
            //     error through the retry path (with the same backoff).
            const MAX_STREAM_ATTEMPTS: u32 = 4; // 1 + 3 retries
                                                // Backoffs: immediate first retry, then 60s, then 90s. The
                                                // longer waits give Anthropic's server more recovery time between
                                                // attempts — the old 0/30s/60s schedule was too tight for
                                                // transient server-load stalls and all 4 attempts would stall.
            const STREAM_RETRY_BACKOFFS_MS: [u64; 3] = [2_000, 8_000, 20_000];
            // 180s threshold: Anthropic's SSE stream is bursty during large
            // tool_use / thinking generations — it buffers internally and
            // flushes 200–300 chunks at a time, with 15–25s pauses between
            // bursts. Diagnostic logs (rolling logs, target `rustic::stream`)
            // captured legitimate gaps of up to ~25s on multi-thousand-token
            // outputs. The earlier 30s and 60s thresholds false-positived on
            // those bursts and cancelled mid-generation, forcing a full
            // re-stream (wasted tokens and the retry often hit the same
            // pattern). 180s gives ~7× headroom over the worst observed
            // legitimate gap. Genuinely dead TCP connections surface as
            // reqwest errors well before this threshold anyway.
            const STALL_THRESHOLD_MS: u64 = 180_000;
            const STALL_POLL_INTERVAL_MS: u64 = 2_000;
            // Informational "provider is slow" notice — far below the hard abort.
            const SLOW_NOTICE_MS: u64 = 30_000;
            let mut stream_attempt: u32 = 0;
            let response = 'attempt_loop: loop {
                stream_attempt += 1;
                // ── P0.1: per-attempt watchdog state ──────────────────────
                // last_activity_ms updated on every stream event (below);
                // watchdog reads it. now_ms() is wall-clock — adequate for
                // a coarse 180s threshold; we don't need monotonic precision.
                let last_activity_ms =
                    Arc::new(std::sync::atomic::AtomicU64::new(now_ms_for_watchdog()));
                // Last event label seen before a potential stall. Stored as a
                // u8 index into a fixed table so we can share it across threads
                // without a Mutex. 0=none, 1=TextDelta, 2=ThinkingDelta,
                // 3=ToolUseStart, 4=ToolUseInputDelta, 5=ToolUseStop,
                // 6=ToolUse, 7=ServerToolUse, 8=ServerToolResult
                let last_event_kind = Arc::new(std::sync::atomic::AtomicU8::new(0u8));
                // Latest cumulative output_tokens reported by the provider
                // mid-stream via `PartialUsage`. Read by the watchdog so the
                // stall log says whether the model produced anything before
                // the silence — distinguishes "Anthropic hung at byte 0"
                // (output_tokens=0) from "Anthropic buffering after producing
                // N tokens" (output_tokens > 0).
                let output_tokens_so_far = Arc::new(std::sync::atomic::AtomicU32::new(0u32));
                let stalled = Arc::new(std::sync::atomic::AtomicBool::new(false));
                // Per-attempt cancel token routed into config. Set by EITHER
                // the watchdog (on stall) OR the user-cancel propagator below.
                let per_attempt_cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
                // Re-build the streaming callback each attempt — the prior
                // closure was consumed by `chat()`. Same Arc handles inside,
                // so this is cheap (the per-task partial-text buffer and
                // event channel are shared across attempts).
                let stream_task_id_a = task_id.clone();
                let stream_event_tx_a = event_tx.clone();
                let partial_for_cb_a = Arc::clone(&partial_assistant_text);
                let last_activity_for_cb = Arc::clone(&last_activity_ms);
                let last_event_kind_for_cb = Arc::clone(&last_event_kind);
                let output_tokens_for_cb = Arc::clone(&output_tokens_so_far);
                let stream_cb_attempt: StreamCallback = Arc::new(move |event| {
                    // P0.1: bump the activity timestamp on EVERY event type —
                    // not just text deltas — so a stream actively producing
                    // tool_use blocks or thinking deltas isn't mistaken for
                    // a stall.
                    last_activity_for_cb.store(now_ms_for_watchdog(), Ordering::Relaxed);
                    match event {
                        ProviderStreamEvent::TextDelta(text) => {
                            last_event_kind_for_cb.store(1, Ordering::Relaxed);
                            if let Ok(mut buf) = partial_for_cb_a.lock() {
                                buf.push_str(&text);
                            }
                            let _ = stream_event_tx_a.try_send(TaskEvent::TextDelta {
                                task_id: stream_task_id_a.clone(),
                                text,
                            });
                        }
                        ProviderStreamEvent::ThinkingDelta(text) => {
                            last_event_kind_for_cb.store(2, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ThinkingDelta {
                                task_id: stream_task_id_a.clone(),
                                text,
                            });
                        }
                        ProviderStreamEvent::ServerToolUse { id, name, input } => {
                            last_event_kind_for_cb.store(7, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ToolUse {
                                task_id: stream_task_id_a.clone(),
                                tool_use_id: id,
                                tool_name: name,
                                tool_input: input,
                            });
                        }
                        ProviderStreamEvent::ServerToolResult {
                            tool_use_id,
                            content,
                            is_error,
                        } => {
                            last_event_kind_for_cb.store(8, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ToolResult {
                                task_id: stream_task_id_a.clone(),
                                tool_use_id,
                                output: content,
                                is_error,
                            });
                        }
                        ProviderStreamEvent::ToolUseStart { id, name } => {
                            last_event_kind_for_cb.store(3, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ToolUseStart {
                                task_id: stream_task_id_a.clone(),
                                tool_use_id: id,
                                tool_name: name,
                            });
                        }
                        ProviderStreamEvent::ToolUseInputDelta { id, partial_json } => {
                            last_event_kind_for_cb.store(4, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ToolUseInputDelta {
                                task_id: stream_task_id_a.clone(),
                                tool_use_id: id,
                                partial_json,
                            });
                        }
                        ProviderStreamEvent::ToolUseStop { id } => {
                            last_event_kind_for_cb.store(5, Ordering::Relaxed);
                            let _ = stream_event_tx_a.try_send(TaskEvent::ToolUseStop {
                                task_id: stream_task_id_a.clone(),
                                tool_use_id: id,
                            });
                        }
                        ProviderStreamEvent::PartialUsage { output_tokens } => {
                            // Diagnostic-only: record the latest output_tokens count
                            // so a stall log can show whether the model produced
                            // anything before silence. Does NOT bump the activity
                            // timestamp or last_event_kind — those track "did the
                            // model emit a content event?", and PartialUsage is
                            // metadata, not content.
                            output_tokens_for_cb.store(output_tokens, Ordering::Relaxed);
                        }
                    }
                });

                // ── P0.1: spawn watchdog + user-cancel propagator ─────────
                // The watchdog polls last_activity_ms; if no event for
                // STALL_THRESHOLD_MS it flips the stall flag and the
                // per-attempt cancel (which the provider polls on).
                let last_activity_w = Arc::clone(&last_activity_ms);
                let last_event_kind_w = Arc::clone(&last_event_kind);
                let output_tokens_w = Arc::clone(&output_tokens_so_far);
                let stalled_w = Arc::clone(&stalled);
                let per_attempt_cancel_w = Arc::clone(&per_attempt_cancel);
                let task_id_w = task_id.clone();
                let event_tx_w = event_tx.clone();
                let watchdog = tokio::spawn(async move {
                    let mut slow_notified = false;
                    loop {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            STALL_POLL_INTERVAL_MS,
                        ))
                        .await;
                        if per_attempt_cancel_w.load(Ordering::SeqCst) {
                            return;
                        }
                        let last = last_activity_w.load(Ordering::Relaxed);
                        let now = now_ms_for_watchdog();
                        let silent_ms = now.saturating_sub(last);
                        if !slow_notified && silent_ms >= SLOW_NOTICE_MS {
                            slow_notified = true;
                            let _ = event_tx_w.try_send(TaskEvent::StreamSlow {
                                task_id: task_id_w.clone(),
                                silent_ms,
                            });
                        }
                        if now.saturating_sub(last) > STALL_THRESHOLD_MS {
                            let kind_code = last_event_kind_w.load(Ordering::Relaxed);
                            let kind_name = match kind_code {
                                0 => "none (stalled before first event)",
                                1 => "TextDelta",
                                2 => "ThinkingDelta",
                                3 => "ToolUseStart",
                                4 => "ToolUseInputDelta",
                                5 => "ToolUseStop",
                                6 => "ToolUse",
                                7 => "ServerToolUse",
                                8 => "ServerToolResult",
                                _ => "unknown",
                            };
                            let output_tokens_so_far_val = output_tokens_w.load(Ordering::Relaxed);
                            tracing::warn!(
                                task = %task_id_w,
                                last_activity_age_ms = now - last,
                                last_event = kind_name,
                                output_tokens_so_far = output_tokens_so_far_val,
                                "P0.1: stream stalled (>{}ms with no events, last event: {}, output_tokens_so_far: {}) — flipping per-attempt cancel",
                                STALL_THRESHOLD_MS,
                                kind_name,
                                output_tokens_so_far_val,
                            );
                            stalled_w.store(true, Ordering::SeqCst);
                            per_attempt_cancel_w.store(true, Ordering::SeqCst);
                            return;
                        }
                    }
                });
                // Propagator: copy user_cancel → per_attempt_cancel so a
                // user-initiated Stop still aborts the in-flight HTTP. The
                // chat call only checks per_attempt_cancel via its config;
                // without this bridge the user's Stop would do nothing
                // mid-stream. Exits when per_attempt_cancel flips for ANY
                // reason (user or watchdog).
                let user_cancel_for_prop = context.cancel_token.clone();
                let per_attempt_cancel_prop = Arc::clone(&per_attempt_cancel);
                let cancel_propagator = tokio::spawn(async move {
                    loop {
                        if let Some(ut) = &user_cancel_for_prop {
                            if ut.load(Ordering::SeqCst) {
                                per_attempt_cancel_prop.store(true, Ordering::SeqCst);
                                return;
                            }
                        }
                        if per_attempt_cancel_prop.load(Ordering::SeqCst) {
                            return;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                    }
                });

                // Clone config and override its cancel_token to point at our
                // per-attempt token. The user's cancel is propagated above.
                let mut attempt_config = self.config.clone();
                attempt_config.cancel_token = Some(Arc::clone(&per_attempt_cancel));
                attempt_config.request_overrides = learned_overrides.clone();
                if !native_web_search {
                    attempt_config.web_search_enabled = turn_native_web_search;
                }

                let attempt_result = self
                    .provider
                    .chat(
                        &api_messages,
                        &tool_defs,
                        &attempt_config,
                        Some(stream_cb_attempt),
                    )
                    .await;
                // Stop the background tasks. Aborting an already-finished
                // task is a no-op; aborting a running one drops its future
                // immediately (we don't await the join handles).
                watchdog.abort();
                cancel_propagator.abort();
                let did_stall = stalled.load(Ordering::SeqCst);
                let user_cancelled = context
                    .cancel_token
                    .as_ref()
                    .map(|t| t.load(Ordering::SeqCst))
                    .unwrap_or(false);
                match attempt_result {
                    Ok(resp) => break 'attempt_loop Ok(resp),
                    Err(e) if e.to_string().contains("Task cancelled") && user_cancelled => {
                        // The user actually clicked Stop — propagate as-is.
                        // (If the per-attempt cancel fired due to a stall,
                        // the chat call will also return "Task cancelled",
                        // but user_cancelled is false in that case and we
                        // fall through to the retry branch below.)
                        break 'attempt_loop Err(e);
                    }
                    Err(_e) if did_stall && stream_attempt >= MAX_STREAM_ATTEMPTS => {
                        // Stalled out and no retries left — surface a clear
                        // stall-specific error instead of the bare cancel
                        // message so the UI can show something useful.
                        tracing::warn!(
                            task = %task_id,
                            attempts = stream_attempt,
                            "P0.1: stream stalled and retries exhausted"
                        );
                        break 'attempt_loop Err(anyhow::anyhow!(
                            "STREAM_STALLED: The provider stopped sending tokens for over {} seconds \
                             and {} retry attempts also stalled. Check your network connection and try again.",
                            STALL_THRESHOLD_MS / 1000,
                            MAX_STREAM_ATTEMPTS
                        ));
                    }
                    Err(e) if stream_attempt >= MAX_STREAM_ATTEMPTS => {
                        // Out of retries — give up with the last error.
                        tracing::warn!(
                            task = %task_id,
                            error = %e,
                            attempts = stream_attempt,
                            "P0.1: stream retries exhausted, surfacing error to user"
                        );
                        break 'attempt_loop Err(e);
                    }
                    Err(e) if did_stall => {
                        // Stall detected mid-stream — retry with the standard
                        // backoff schedule. Log the stall explicitly so
                        // operators can correlate with provider incidents.
                        tracing::warn!(
                            task = %task_id,
                            attempt = stream_attempt,
                            "P0.1: stream stalled, retrying after backoff"
                        );
                        let backoff_idx = (stream_attempt - 1) as usize;
                        let waiting_ms = STREAM_RETRY_BACKOFFS_MS
                            .get(backoff_idx)
                            .copied()
                            .unwrap_or(60_000);
                        let _ = event_tx.try_send(TaskEvent::StreamRetry {
                            task_id: task_id.clone(),
                            attempt: stream_attempt + 1,
                            max_attempts: MAX_STREAM_ATTEMPTS,
                            waiting_ms: waiting_ms as u32,
                            error: Some("Stream stalled — no data from provider".to_string()),
                        });
                        if let Ok(mut buf) = partial_assistant_text.lock() {
                            buf.clear();
                        }
                        if waiting_ms > 0 {
                            // Same cancellable-sleep dance as the generic
                            // retry branch below. Bail to the cancel handler
                            // if the user clicks Stop during the backoff.
                            let _ = crate::task::retry_now::take(task_id);
                            let sleep_fut =
                                tokio::time::sleep(std::time::Duration::from_millis(waiting_ms));
                            tokio::pin!(sleep_fut);
                            let cancel_check = async {
                                loop {
                                    if let Some(token) = &context.cancel_token {
                                        if token.load(Ordering::SeqCst) {
                                            return;
                                        }
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                            };
                            tokio::pin!(cancel_check);
                            let retry_now_check = async {
                                loop {
                                    if crate::task::retry_now::take(task_id) {
                                        return;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                            };
                            tokio::pin!(retry_now_check);
                            tokio::select! {
                                _ = &mut sleep_fut => {}
                                _ = &mut retry_now_check => {
                                    tracing::info!(task = %task_id, "user requested retry-now during stall backoff");
                                }
                                _ = &mut cancel_check => {
                                    break 'attempt_loop Err(anyhow::anyhow!("Task cancelled"));
                                }
                            }
                        }
                        let _ = e; // discard the stall-as-cancel error
                                   // Loop and try again.
                    }
                    Err(e)
                        if param_recoveries < 4
                            && crate::provider::is_provider_client_error(&e)
                            && crate::provider::unsupported_param_from_error(&e.to_string())
                                .is_some() =>
                    {
                        let err_str = e.to_string();
                        let param = crate::provider::unsupported_param_from_error(&err_str)
                            .unwrap_or_default();
                        let Some(action) = learn_unsupported_param(
                            &mut learned_overrides,
                            &param,
                            crate::provider::suggested_replacement_param(&err_str).as_deref(),
                        ) else {
                            // Already learned and still rejected — nothing left to try.
                            break 'attempt_loop Err(e);
                        };
                        param_recoveries += 1;
                        tracing::warn!(
                            task = %task_id,
                            model = %self.config.model,
                            param = %param,
                            action = %action,
                            "provider rejected a request parameter — learned override, retrying"
                        );
                        let _ = event_tx.try_send(TaskEvent::ModelParamLearned {
                            task_id: task_id.clone(),
                            model: self.config.model.clone(),
                            param: param.clone(),
                            action: action.clone(),
                            overrides: learned_overrides.clone(),
                        });
                        let _ = event_tx.try_send(TaskEvent::StreamRetry {
                            task_id: task_id.clone(),
                            attempt: stream_attempt + 1,
                            max_attempts: MAX_STREAM_ATTEMPTS,
                            waiting_ms: 0,
                            error: Some(format!(
                                "Model rejected parameter '{}' — {} and retrying (saved for this model)",
                                param, action
                            )),
                        });
                        if let Ok(mut buf) = partial_assistant_text.lock() {
                            buf.clear();
                        }
                    }
                    Err(e)
                        if image_recoveries < 2
                            && crate::provider::is_provider_client_error(&e)
                            && is_image_rejection_error(&e.to_string()) =>
                    {
                        let err_str = e.to_string();
                        let report = crate::task::repair::repair_history_for_provider_error(
                            messages, &err_str,
                        );
                        if report.stubbed == 0 {
                            break 'attempt_loop Err(e);
                        }
                        image_recoveries += 1;
                        tracing::warn!(
                            task = %task_id,
                            stubbed = report.stubbed,
                            targeted = report.targeted,
                            error = %err_str,
                            "provider rejected image input — stubbed image block(s) and retrying"
                        );
                        persist_now(messages);
                        let _ = event_tx.try_send(TaskEvent::StreamRetry {
                            task_id: task_id.clone(),
                            attempt: stream_attempt + 1,
                            max_attempts: MAX_STREAM_ATTEMPTS,
                            waiting_ms: 0,
                            error: Some(format!(
                                "Provider rejected an image ({} block(s) replaced with a placeholder) — retrying",
                                report.stubbed
                            )),
                        });
                        if let Ok(mut buf) = partial_assistant_text.lock() {
                            buf.clear();
                        }
                    }
                    Err(e) if crate::provider::is_provider_client_error(&e) => {
                        // P0.1: 4xx-class error (auth, malformed request, model
                        // not found, payload too large). Retrying re-issues the
                        // same bad request — burns 90s of backoff before the
                        // user sees the real problem. Surface immediately.
                        tracing::warn!(
                            task = %task_id,
                            error = %e,
                            attempt = stream_attempt,
                            "P0.1: provider 4xx — not retrying, surfacing to user"
                        );
                        break 'attempt_loop Err(e);
                    }
                    Err(e) => {
                        // Transient — back off and retry.
                        let backoff_idx = (stream_attempt - 1) as usize;
                        let waiting_ms = STREAM_RETRY_BACKOFFS_MS
                            .get(backoff_idx)
                            .copied()
                            .unwrap_or(60_000);
                        tracing::warn!(
                            task = %task_id,
                            error = %e,
                            attempt = stream_attempt,
                            waiting_ms,
                            "P0.1: stream call failed, retrying after backoff"
                        );
                        let _ = event_tx.try_send(TaskEvent::StreamRetry {
                            task_id: task_id.clone(),
                            attempt: stream_attempt + 1,
                            max_attempts: MAX_STREAM_ATTEMPTS,
                            waiting_ms: waiting_ms as u32,
                            error: Some(summarize_provider_error(&e.to_string())),
                        });
                        // Discard any partial tokens from the failed attempt
                        // so the next attempt's stream isn't appended to a
                        // stale prefix (matters for the cancel-recovery path
                        // which reads partial_assistant_text on a hard exit).
                        if let Ok(mut buf) = partial_assistant_text.lock() {
                            buf.clear();
                        }
                        if waiting_ms > 0 {
                            // Honour cancellation during the sleep, too.
                            let _ = crate::task::retry_now::take(task_id);
                            let sleep_fut =
                                tokio::time::sleep(std::time::Duration::from_millis(waiting_ms));
                            tokio::pin!(sleep_fut);
                            let cancel_check = async {
                                loop {
                                    if let Some(token) = &context.cancel_token {
                                        if token.load(Ordering::SeqCst) {
                                            return;
                                        }
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                            };
                            tokio::pin!(cancel_check);
                            let retry_now_check = async {
                                loop {
                                    if crate::task::retry_now::take(task_id) {
                                        return;
                                    }
                                    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                                }
                            };
                            tokio::pin!(retry_now_check);
                            tokio::select! {
                                _ = &mut sleep_fut => {}
                                _ = &mut retry_now_check => {
                                    tracing::info!(task = %task_id, "user requested retry-now during retry backoff");
                                }
                                _ = &mut cancel_check => {
                                    // User cancelled during backoff — synthesize
                                    // a cancel error so the existing handler runs.
                                    break 'attempt_loop Err(anyhow::anyhow!("Task cancelled"));
                                }
                            }
                        }
                        // Loop and try again with a fresh stream_cb.
                    }
                }
            };
            // Note: the original single-attempt match below is preserved so
            // user-cancel + final-error paths behave identically to before.
            let mut response = match response {
                Ok(resp) => resp,
                Err(e) if e.to_string().contains("Task cancelled") => {
                    // The user aborted mid-stream (typically via "Stop & send"
                    // — plan §14 / §B.2). Persist whatever text the model had
                    // already streamed so the conversation history matches
                    // what the user just saw on screen, and so the queued
                    // follow-up message lands in a coherent context. Tool
                    // calls from this iteration are intentionally discarded:
                    // their JSON inputs are usually incomplete at cancel
                    // time, and re-feeding them as if executed would confuse
                    // the model on the next turn.
                    let partial = partial_assistant_text
                        .lock()
                        .ok()
                        .map(|s| s.clone())
                        .unwrap_or_default();
                    if !partial.is_empty() {
                        let assistant_msg = Message {
                            role: Role::Assistant,
                            content: vec![ContentBlock::Text { text: partial }],
                        };
                        messages.push(assistant_msg.clone());
                        let _ = event_tx.try_send(TaskEvent::MessageComplete {
                            task_id: task_id.clone(),
                            message: assistant_msg,
                        });
                    }
                    // Save right away on cancel so the worker thread doesn't
                    // need to survive the rest of the run_turn unwind for the
                    // partial response to be durable.
                    persist_now(messages);
                    let _ = event_tx.try_send(TaskEvent::StatusChange {
                        task_id: task_id.clone(),
                        status: TaskStatus::Cancelled,
                    });
                    return Ok(task_cost);
                }
                Err(e)
                    if overflow_recoveries < MAX_OVERFLOW_RECOVERIES
                        && is_context_overflow_error(&e.to_string()) =>
                {
                    // Reactive overflow recovery: the provider rejected the
                    // request as too large (a 4xx, so the retry loop surfaced
                    // it immediately). Instead of failing the task, force a
                    // condense — the chars÷4 estimate undercounted, or the
                    // condense circuit breaker left context unmanaged. The
                    // sliding-window fallback always succeeds, so this path
                    // turns a fatal "prompt too long" into a recoverable blip.
                    overflow_recoveries += 1;
                    tracing::warn!(
                        task = %task_id,
                        error = %e,
                        recovery = overflow_recoveries,
                        "context overflow from provider — forcing condense and retrying"
                    );
                    let _ = event_tx.try_send(TaskEvent::ContextCondenseStarted {
                        task_id: task_id.clone(),
                        estimated_tokens: last_input_tokens,
                        threshold: condense::condense_threshold(
                            self.config.context_window,
                            self.config.max_tokens,
                            self.config.thinking_budget,
                            self.config.condense_threshold,
                        ),
                    });
                    let original_count = messages.len() as u32;
                    let todos_snapshot = context
                        .current_todos
                        .lock()
                        .map(|t| t.clone())
                        .unwrap_or_default();
                    match condense::condense_context(
                        &self.provider,
                        &self.config,
                        messages,
                        &todos_snapshot,
                        preferred_condense_model(context).as_deref(),
                        context.conversation_archive.is_some(),
                    )
                    .await
                    {
                        Ok((condensed, condense_usage, condense_model_used)) => {
                            archive_dropped_messages(
                                context,
                                condense::condense_dropped_slice(messages),
                            );
                            *messages = condensed;
                            task_cost.add_turn(
                                &condense_model_used,
                                &condense_usage,
                                self.config.custom_input_cost,
                                self.config.custom_output_cost,
                                self.config.custom_cache_read_cost,
                                self.config.custom_cache_write_cost,
                                None,
                            );
                        }
                        Err(condense_err) => {
                            tracing::warn!(
                                task = %task_id,
                                error = %condense_err,
                                "overflow-recovery condense failed — using sliding window"
                            );
                            archive_dropped_messages(
                                context,
                                condense::sliding_window_dropped_slice(messages),
                            );
                            *messages = condense::sliding_window_fallback(
                                messages,
                                &todos_snapshot,
                                context.conversation_archive.is_some(),
                            );
                        }
                    }
                    context.file_read_registry.clear();
                    let _ = event_tx.try_send(TaskEvent::ContextCondenseCompleted {
                        task_id: task_id.clone(),
                        original_messages: original_count,
                        condensed_to: messages.len() as u32,
                    });
                    persist_now(messages);
                    last_input_tokens = 0;
                    sync_last_input(0);
                    just_condensed = true;
                    calls_since_todo_anchor = 0;
                    continue;
                }
                Err(e) => return Err(e),
            };

            // Some open models (MiMo, Qwen3-Coder via OpenRouter, …) intermittently
            // write `<function=…><parameter=…>` calls into the text instead of
            // structured tool_calls; without this the turn silently ends.
            if super::repair::recover_text_tool_calls(&mut response.content) {
                tracing::warn!(
                    "[executor] '{}' recovered text-format tool calls from model output",
                    task_id
                );
                response.stop_reason = StopReason::ToolUse;
            }

            // Accumulate cost and emit update. `actual_cost_usd` (OpenRouter's
            // reported figure) is preferred over the token estimate when present.
            task_cost.add_turn(
                model,
                &response.usage,
                self.config.custom_input_cost,
                self.config.custom_output_cost,
                self.config.custom_cache_read_cost,
                self.config.custom_cache_write_cost,
                response.actual_cost_usd,
            );
            // Track total input going into the next call — including cache reads,
            // since cached tokens still count toward the context window limit
            // even though they're billed at 10% of the input rate.
            last_input_tokens = response
                .usage
                .input_tokens
                .saturating_add(response.usage.cache_read_tokens)
                .saturating_add(response.usage.cache_write_tokens);
            sync_last_input(last_input_tokens);
            // Todo-anchor cadence: a todo_write in this response means the
            // model just looked at (and rewrote) its list — that resets the
            // drift clock as effectively as a reinjection.
            let wrote_todos = response
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { name, .. } if name == "todo_write"));
            if wrote_todos {
                calls_since_todo_anchor = 0;
            } else {
                calls_since_todo_anchor = calls_since_todo_anchor.saturating_add(1);
            }
            provider_calls_this_run = provider_calls_this_run.saturating_add(1);
            tracing::info!(
                "[executor] '{}' turn complete: in={} out={} cache_read={} cache_write={} stop={:?} blocks={}",
                task_id,
                response.usage.input_tokens,
                response.usage.output_tokens,
                response.usage.cache_read_tokens,
                response.usage.cache_write_tokens,
                response.stop_reason,
                response.content.len()
            );
            if std::env::var_os("RUSTIC_DUMP_PROMPTS").is_some() {
                // Diagnostic file IO runs on the blocking pool, never on the
                // async worker driving this turn.
                let task_id_c = task_id.clone();
                let system_prompt_c = self.config.system_prompt.clone();
                let tool_defs_c = tool_defs.clone();
                let api_messages_c = api_messages.clone();
                let usage = (
                    response.usage.cache_write_tokens,
                    response.usage.cache_read_tokens,
                    response.usage.input_tokens,
                    response.usage.output_tokens,
                );
                tokio::task::spawn_blocking(move || {
                    dump_request_if_enabled(
                        &task_id_c,
                        system_prompt_c.as_deref(),
                        &tool_defs_c,
                        &api_messages_c,
                        usage.0,
                        usage.1,
                        usage.2,
                        usage.3,
                    );
                });
            }
            // Prefer OpenRouter's authoritative per-request cost; fall back to
            // the token × price estimate for providers that don't report one.
            let request_cost_usd = response.actual_cost_usd.unwrap_or_else(|| {
                crate::task::cost::calculate_cost(
                    model,
                    &response.usage,
                    self.config.custom_input_cost,
                    self.config.custom_output_cost,
                    self.config.custom_cache_read_cost,
                    self.config.custom_cache_write_cost,
                )
            });
            // P0.4: feed this turn's spend into the daily-cost-ceiling
            // counter. No-op when the user has disabled the ceiling.
            context.budget.record_cost(request_cost_usd);
            let _ = event_tx.try_send(TaskEvent::RequestUsage {
                task_id: task_id.clone(),
                input_tokens: response.usage.input_tokens,
                output_tokens: response.usage.output_tokens,
                cache_read_tokens: response.usage.cache_read_tokens,
                cache_write_tokens: response.usage.cache_write_tokens,
                cost_usd: request_cost_usd,
                context_window: self.config.context_window,
                condense_threshold: condense::condense_threshold(
                    self.config.context_window,
                    self.config.max_tokens,
                    self.config.thinking_budget,
                    self.config.condense_threshold,
                ),
            });
            let _ = event_tx.try_send(TaskEvent::CostUpdate {
                task_id: task_id.clone(),
                cost: task_cost.clone(),
            });

            // ── P1.6: record per-turn state into the sub-agent registry ────────
            // For sub-agents only. Lets `list_subagents` show live turn count,
            // cumulative cost, and last action without waiting for completion.
            // The action is the first tool_use name in this iteration's
            // response, or "text" when the model didn't call any tools.
            if let Some((parent_task_id, agent_id)) = &context.subagent_self {
                let last_action = response.content.iter().find_map(|b| match b {
                    ContentBlock::ToolUse { name, .. } => Some(name.clone()),
                    _ => None,
                });
                let action_label = last_action.or_else(|| {
                    response.content.iter().find_map(|b| match b {
                        ContentBlock::Text { .. } => Some("text".to_string()),
                        _ => None,
                    })
                });
                context.subagent_registry.record_turn(
                    parent_task_id,
                    agent_id,
                    action_label,
                    request_cost_usd,
                );
            }

            // ── Handle max_tokens truncation ────────────────────────────────────
            // When the model hits the token limit mid-response, any in-progress
            // tool call JSON is incomplete and will fail to parse. Instead of
            // letting the model loop on cryptic errors, we strip the truncated
            // tool calls, keep any complete text/thinking blocks, and inject a
            // user message telling the model what happened so it can retry with
            // a different (smaller) strategy.
            if let StopReason::Refusal(category) = &response.stop_reason {
                let fallback =
                    crate::model_registry::refusal_fallback_model(model).map(|s| s.to_string());
                tracing::warn!(
                    "[executor] '{}' request refused by safety classifier (model={}, category={:?}) — offering fallback to {:?}",
                    task_id, model, category, fallback
                );
                let _ = event_tx.try_send(TaskEvent::Refusal {
                    task_id: task_id.clone(),
                    model: model.clone(),
                    category: category.clone(),
                    fallback_model: fallback,
                });
                // A refused sub-agent has no user to pick another model, and
                // ending the turn here would report it as completed.
                if context.subagent_self.is_some() {
                    anyhow::bail!(
                        "the provider refused this sub-agent's request (safety classifier, \
                         category: {}) on model {}. Nothing after that point was done; any \
                         files it had already written are still on disk.",
                        category.as_deref().unwrap_or("unspecified"),
                        model
                    );
                }
            }

            let was_truncated = matches!(response.stop_reason, StopReason::MaxTokens);

            let response_content = if was_truncated {
                tracing::warn!("[executor] '{}' response truncated by max_tokens — stripping incomplete tool calls", task_id);
                // Keep text and thinking blocks; drop tool_use blocks since their
                // JSON is almost certainly incomplete. Also drop tool_result
                // blocks — in an assistant message these are server-tool results
                // (web_search / web_fetch) paired with the server_tool_use we
                // just stripped. Leaving them produces orphan srvtoolu_* ids and
                // a 400 "tool_result must have a corresponding tool_use" on the
                // next request.
                response
                    .content
                    .iter()
                    .filter(|b| {
                        !matches!(
                            b,
                            ContentBlock::ToolUse { .. } | ContentBlock::ToolResult { .. }
                        )
                    })
                    .cloned()
                    .collect::<Vec<_>>()
            } else {
                response.content.clone()
            };

            // Build assistant message from response
            let assistant_msg = Message {
                role: Role::Assistant,
                content: response_content.clone(),
            };
            messages.push(assistant_msg.clone());
            // Persist as soon as the model's response is in `messages`. If
            // the user clicks Stop before the next iteration's tools run,
            // this snapshot survives.
            persist_now(messages);

            // ── Detect fabricated `[Sub-agent 'X' completed]` blocks ─────────
            // Only meaningful in the orchestrator (parent) executor, where the
            // registry holds entries keyed on this task id. In a child
            // executor `task_id` is `parent/agent_id` which won't match any
            // registry key, so `all_for_task` returns empty and the function
            // is a no-op there. Cheap to run unconditionally.
            let fabricated_subagent_ids = detect_fabricated_subagent_blocks(
                &response_content,
                task_id,
                &context.subagent_registry,
            );
            for id in &fabricated_subagent_ids {
                tracing::warn!(
                    task = %task_id,
                    agent_id = %id,
                    "[executor] orchestrator emitted a fabricated `[Sub-agent '{}' completed/FAILED/blocked]` block while the agent is still Running — a corrective system message will be injected before the next turn",
                    id,
                );
            }

            let _ = event_tx.try_send(TaskEvent::MessageComplete {
                task_id: task_id.clone(),
                message: assistant_msg,
            });

            // If truncated, inject a guidance message and loop back so the model
            // can retry with a smaller approach (e.g. write a script, use multiple
            // edit_file calls, or split content into chunks).
            if was_truncated {
                let guidance = format!(
                    "[OUTPUT_TRUNCATED] Your response was cut off because it exceeded the \
                     max_tokens limit ({} tokens). Any tool calls in that response were lost.\n\n\
                     To proceed, use a strategy that produces smaller tool calls:\n\
                     - Use `run_command` to write file content via a shell script or heredoc\n\
                     - Split large files into smaller `edit_file` calls\n\
                     - Create a helper script that generates the content, then run it\n\n\
                     Do NOT retry the same large tool call — it will be truncated again.",
                    self.config.max_tokens
                );
                messages.push(Message {
                    role: Role::User,
                    content: vec![ContentBlock::Text { text: guidance }],
                });
                continue; // loop back for the model to retry with a different strategy
            }

            // Server-resolved tool pairs (e.g. Anthropic web_search/web_fetch):
            // the assistant response contains a ToolResult block for the
            // same id, which means the server executed the call inline. UI
            // events for these were already emitted during streaming by the
            // Claude SSE parser via ProviderStreamEvent::ServerToolUse /
            // ServerToolResult, so we only need the id set here to skip local
            // re-execution below.
            let server_resolved_ids: std::collections::HashSet<String> = response_content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id.clone()),
                    _ => None,
                })
                .collect();

            // Anthropic server tools (web_search / web_fetch) are executed by
            // Anthropic's own servers — never locally. They are identified by
            // the `srvtoolu_` id prefix Anthropic assigns (NOT by tool name:
            // web_search / web_fetch are *client-side* tools for the OpenAI /
            // Gemini / Compatible providers and must still run locally there).
            // A server result normally arrives inline in THIS assistant message
            // (captured above as a ToolResult with the same `srvtoolu_*` id). A
            // server_tool_use here WITHOUT a matching result means either:
            //   1. the turn paused mid-fetch (stop_reason "pause_turn") and the
            //      result will stream back when we resubmit, or
            //   2. the result block was lost (stream cut / drop).
            // In both cases we must NOT route the `srvtoolu_*` id to the local
            // tool dispatcher: that produces a client `tool_result` carrying a
            // server id, which Anthropic rejects on the next request with
            // "tool_result ... must have a corresponding tool_use in the
            // previous message" — the exact 400 this guard prevents.
            let unresolved_server_ids: Vec<String> = response_content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. }
                        if id.starts_with("srvtoolu_") && !server_resolved_ids.contains(id) =>
                    {
                        Some(id.clone())
                    }
                    _ => None,
                })
                .collect();

            let mut orphan_server_note: Option<String> = None;
            if !unresolved_server_ids.is_empty() {
                if matches!(response.stop_reason, StopReason::PauseTurn)
                    && pause_turn_resubmits < MAX_PAUSE_TURN_RESUBMITS
                {
                    // Resume the paused server-tool call. The assistant message
                    // (ending in the server_tool_use) is already in `messages`
                    // and is exactly what the continuation request expects —
                    // append nothing and re-call the provider.
                    pause_turn_resubmits += 1;
                    tracing::info!(
                        "[executor] '{}' pause_turn — resubmitting to resume {} server-tool call(s) (attempt {}/{})",
                        task_id, unresolved_server_ids.len(), pause_turn_resubmits, MAX_PAUSE_TURN_RESUBMITS
                    );
                    continue;
                }
                // Not a pause (or we've exhausted resubmits): the server-tool
                // result is genuinely missing. Strip the orphan server_tool_use
                // from the stored assistant message so it can never be sent
                // back unpaired and 400 a later request, then proceed normally.
                tracing::warn!(
                    "[executor] '{}' {} server-tool call(s) ended without a result (stop={:?}) — dropping orphan server_tool_use block(s) to keep history valid",
                    task_id, unresolved_server_ids.len(), response.stop_reason
                );
                if let Some(last) = messages.last_mut() {
                    last.content.retain(|b| {
                        !matches!(
                            b,
                            ContentBlock::ToolUse { id, .. } if unresolved_server_ids.contains(id)
                        )
                    });
                    // The trace for the model rides on the NEXT user message: appending
                    // text after the assistant's tool_use blocks rewrote a signed
                    // assistant turn and Claude 5 rejected the request as prefill.
                    orphan_server_note = Some(format!(
                        "[{} server-side tool call(s) (e.g. web_search) ended without a result — the provider dropped them. Retry the search if its result matters.]",
                        unresolved_server_ids.len()
                    ));
                }
                persist_now(messages);
            }
            pause_turn_resubmits = 0;

            // Check if tool use is needed. Skip ids whose server already
            // executed the call — their result is already in the response — and
            // any `srvtoolu_*` id (Anthropic server tool) which is never
            // dispatched locally (see the unresolved-server-tool guard above).
            let tool_uses: Vec<_> = response_content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => {
                        if server_resolved_ids.contains(id) || id.starts_with("srvtoolu_") {
                            None
                        } else {
                            Some((id.clone(), name.clone(), input.clone()))
                        }
                    }
                    _ => None,
                })
                .collect();

            if tool_uses.is_empty() {
                // Check for active sub-agents before breaking
                let active = context.subagent_registry.active_for_task(task_id);
                tracing::info!(
                    "[executor] No tool calls from model. Active sub-agents: {} for task '{}'",
                    active.len(),
                    task_id
                );
                if active.is_empty() {
                    // A message queued while this turn ran arrives now rather
                    // than after the turn: append it and keep going.
                    if context.agent_depth == 0 && inject_user_inbox(messages, task_id, event_tx) {
                        persist_now(messages);
                        continue;
                    }
                    // /goal loop: while a goal is active the turn does not end
                    // here — re-arm with a continuation directive unless the
                    // evaluator has verified the claimed completion (in which
                    // case the slot is already cleared and we fall through).
                    if let Some(directive) = self.goal_continuation(context, messages).await {
                        let approx_tokens = (directive.len() / 4) as u32;
                        messages.push(Message {
                            role: Role::User,
                            content: vec![ContentBlock::Text { text: directive }],
                        });
                        persist_now(messages);
                        last_input_tokens = last_input_tokens.saturating_add(approx_tokens);
                        sync_last_input(last_input_tokens);
                        continue;
                    }
                    tracing::info!(
                        "[executor] No sub-agents running, ending turn for '{}'",
                        task_id
                    );
                    break; // No tool calls and no sub-agents — turn complete
                }

                // Model ended its turn with children still running: inject any
                // already-arrived completions and keep going; otherwise end the
                // turn — the host parks the task (WaitingOnSubagents) and
                // auto-resumes it on the next child completion/failure/escalation.
                let pending_events = context.subagent_registry.drain_pending(task_id);
                if pending_events.is_empty() {
                    tracing::info!(
                        "[executor] '{}' turn ended with {} sub-agent(s) running — host will auto-resume",
                        task_id,
                        active.len()
                    );
                    break;
                }
                let still_running: Vec<String> = context
                    .subagent_registry
                    .active_for_task(task_id)
                    .iter()
                    .map(|a| a.agent_id.clone())
                    .collect();
                let mut content_blocks: Vec<ContentBlock> = pending_events
                    .iter()
                    .map(|event| ContentBlock::Text {
                        text: event.format_injection(&still_running),
                    })
                    .collect();
                if !fabricated_subagent_ids.is_empty() {
                    let ids_quoted = fabricated_subagent_ids
                        .iter()
                        .map(|s| format!("'{}'", s))
                        .collect::<Vec<_>>()
                        .join(", ");
                    content_blocks.push(ContentBlock::Text {
                        text: format!(
                            "[SYSTEM CORRECTION] In your previous assistant message you emitted \
                             fabricated `[Sub-agent 'X' completed/FAILED/blocked]` block(s) for: \
                             {ids_quoted}. Those were NOT real injections. The block(s) above are \
                             the real events that have actually arrived from children. Treat any \
                             other agents you summarized as STILL RUNNING and do not act on the \
                             imaginary content you wrote.",
                            ids_quoted = ids_quoted,
                        ),
                    });
                }
                messages.push(Message {
                    role: Role::User,
                    content: content_blocks,
                });
                persist_now(messages);
                continue; // Loop back for next provider call
            }

            // Check cancellation once before executing the tool batch
            if let Some(token) = &context.cancel_token {
                if token.load(Ordering::SeqCst) {
                    if close_dangling_tool_uses(messages, &[]) {
                        persist_now(messages);
                    }
                    let _ = event_tx.try_send(TaskEvent::StatusChange {
                        task_id: task_id.clone(),
                        status: TaskStatus::Cancelled,
                    });
                    return Ok(task_cost);
                }
            }

            // Intercept tool calls with parse errors — return an immediate error
            // so the model knows its arguments were lost and can retry properly.
            let mut parse_error_results: Vec<(String, ToolOutput)> = Vec::new();
            let tool_uses: Vec<_> = tool_uses
                .into_iter()
                .filter(|(tool_id, tool_name, tool_input)| {
                    if let Some(err) = tool_input.get("__parse_error").and_then(|v| v.as_str()) {
                        tracing::warn!("[executor] Tool '{}' (id={}) has parse error, short-circuiting", tool_name, tool_id);
                        parse_error_results.push((
                            tool_id.clone(),
                            ToolOutput {
                                content: format!(
                                    "ARGUMENT_PARSE_ERROR: Your tool call for '{}' could not be executed \
                                     because the arguments failed to parse. {}\n\
                                     Please retry this tool call and make sure to include all required \
                                     parameters as valid JSON.",
                                    tool_name, err
                                ),
                                is_error: true,
                                attachments: Vec::new(),
                            },
                        ));
                        false // filter out — don't execute
                    } else {
                        true // keep for normal execution
                    }
                })
                .collect();

            // Emit all ToolUse events upfront so the UI shows them immediately
            for (tool_id, tool_name, tool_input) in &tool_uses {
                let _ = event_tx.try_send(TaskEvent::ToolUse {
                    task_id: task_id.clone(),
                    tool_use_id: tool_id.clone(),
                    tool_name: tool_name.clone(),
                    tool_input: tool_input.clone(),
                });
            }

            // Give the frontend time to render the "pending" tool cards before results arrive.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;

            // ── Suspend-on-ask_user (host-managed question delivery) ─────────
            // When the host armed `ask_user_suspend` (GitHub-issue tasks), an
            // ask_user call is NOT executed: it is captured here and the turn
            // ends after the rest of the batch, leaving the tool_use dangling
            // in the persisted history. The host posts the questions out of
            // band and resumes the task later by appending a tool_result for
            // the captured id — costing zero extra model calls while waiting.
            let mut suspended_ask: Option<crate::task::SuspendedAskUser> = None;
            let tool_uses: Vec<_> = if context.ask_user_suspend.is_some() {
                let mut kept = Vec::with_capacity(tool_uses.len());
                for (tool_id, tool_name, tool_input) in tool_uses {
                    if tool_name == "ask_user" {
                        if suspended_ask.is_none() {
                            let questions = tool_input
                                .get("questions")
                                .cloned()
                                .unwrap_or_else(|| tool_input.clone());
                            suspended_ask = Some(crate::task::SuspendedAskUser {
                                tool_use_id: tool_id,
                                questions,
                            });
                        } else {
                            // Only one question round can dangle per turn; any
                            // extra ask_user in the same batch gets a synthetic
                            // result so the history stays resumable.
                            parse_error_results.push((
                                tool_id,
                                ToolOutput {
                                    content: "ask_user: a question from this same response is \
                                              already being relayed to the user. Bundle all \
                                              questions into ONE ask_user call next time."
                                        .into(),
                                    is_error: true,
                                    attachments: Vec::new(),
                                },
                            ));
                        }
                    } else {
                        kept.push((tool_id, tool_name, tool_input));
                    }
                }
                kept
            } else {
                tool_uses
            };

            // Snapshot the parent's history into ToolContext so `spawn_subagent`
            // can inherit it into the child's initial messages. Only taken on
            // turns that actually spawn a sub-agent — the O(n) clone is wasted
            // otherwise. Tools don't mutate `messages`, so a snapshot taken
            // here stays consistent for every tool call in this turn.
            if tool_uses
                .iter()
                .any(|(_, name, _)| name == "spawn_subagent")
            {
                if let Ok(mut snap) = context.parent_message_snapshot.lock() {
                    *snap = messages.clone();
                }
            }

            // Smart concurrency: the read-only tools that lead the response run in
            // parallel, everything from the first write tool on runs one at a time in
            // the order the model sent it (see `schedule_tool_uses`).
            // MCP tools their server annotates `readOnlyHint` join the parallel batch.
            // The hint only affects scheduling: in plan mode every MCP tool stays in
            // the write set, so the plan-mode gate below still rejects it.
            let (read_only_tools, mut write_tools) =
                schedule_tool_uses(&tool_uses, context.is_plan_mode, |name| {
                    BuiltinTools::is_read_only(name)
                        || (!context.is_plan_mode
                            && !BuiltinTools::is_builtin(name)
                            && context.mcp_read_only_tools.contains_key(name))
                });

            let mut results: Vec<(String, ToolOutput)> = Vec::new();
            // Include any parse-error results from the filter step above
            results.extend(parse_error_results);

            // P0.3 plan mode: when the user has flipped this task into plan
            // mode, the agent can investigate freely (read tools run as
            // normal in parallel below) but every write- / execute-class
            // tool is rejected before it reaches its handler. The agent
            // sees PERMISSION_DENIED with a clear plan-mode message and is
            // expected to propose changes as plain text instead. Exits
            // plan mode by the user toggling it off in the task panel
            // (frontend follow-up).
            //
            // Sub-agents inherit the parent's plan-mode setting (wired in
            // tools/subagent_tools.rs), so a parent can't delegate around
            // the gate by spawning a child.
            if context.is_plan_mode && !write_tools.is_empty() {
                let blocked: Vec<(String, ToolOutput)> = write_tools
                    .iter()
                    .map(|(tool_id, tool_name, _)| {
                        (
                            tool_id.clone(),
                            ToolOutput {
                                content: format!(
                                    "PERMISSION_DENIED: `{}` is blocked because this task is in \
                                     PLAN MODE. Plan mode allows only investigation and proposal \
                                     — file writes, patches, command execution, terminal control, \
                                     and any MCP write-tools are rejected until the user disables \
                                     plan mode on the task panel. Continue investigating with \
                                     read_file / grep_search / glob / list_directory; once you \
                                     have a plan, summarise it as plain text and end your turn so \
                                     the user can review and exit plan mode.",
                                    tool_name
                                ),
                                is_error: true,
                                attachments: Vec::new(),
                            },
                        )
                    })
                    .collect();
                results.extend(blocked);
                // Drain write_tools so the sequential-execution loop below
                // skips them entirely (we've already returned synthetic
                // results for each one).
                write_tools.clear();
            }

            // Phase 1: Execute all read-only tools in parallel
            if !read_only_tools.is_empty() {
                // Calls to one MCP server share a single connection. Queue them
                // behind a per-server gate so each call's timeout starts only
                // once it owns the pipe; different servers still run in parallel.
                let mcp_gates: std::collections::HashMap<&str, tokio::sync::Mutex<()>> =
                    read_only_tools
                        .iter()
                        .filter_map(|(_, name, _)| context.mcp_read_only_tools.get(name.as_str()))
                        .map(|server| (server.as_str(), tokio::sync::Mutex::new(())))
                        .collect();
                let mcp_gates = &mcp_gates;
                let read_futures: Vec<_> = read_only_tools
                    .iter()
                    .map(|(tool_id, tool_name, tool_input)| {
                        let tool_id = tool_id.clone();
                        let tool_name = tool_name.clone();
                        let tool_input = tool_input.clone();
                        let gate = context
                            .mcp_read_only_tools
                            .get(tool_name.as_str())
                            .and_then(|server| mcp_gates.get(server.as_str()));
                        async move {
                            let result = if BuiltinTools::is_builtin(&tool_name) {
                                self.execute_builtin(&tool_name, &tool_id, tool_input, context)
                                    .await
                                    .unwrap_or_else(|e| ToolOutput {
                                        content: format!("Tool error: {}", e),
                                        is_error: true,
                                        attachments: Vec::new(),
                                    })
                            } else if let Some(mcp) = &context.mcp_manager {
                                let _serial = match gate {
                                    Some(g) => Some(g.lock().await),
                                    None => None,
                                };
                                call_mcp_tool(
                                    mcp,
                                    &tool_name,
                                    tool_input,
                                    &context.mcp_tool_defs,
                                    &context.project_root,
                                    Some((
                                        context.task_id.as_str(),
                                        context.session_label.as_str(),
                                        context.permissions()
                                            == crate::task::permissions::PermissionLevel::FullAuto,
                                    )),
                                )
                                .await
                            } else {
                                ToolOutput {
                                    content: format!("Unknown tool: {}", tool_name),
                                    is_error: true,
                                    attachments: Vec::new(),
                                }
                            };
                            (tool_id, result)
                        }
                    })
                    .collect();

                // Race the whole read batch against cancellation so "Stop" during
                // a slow read returns immediately instead of waiting it out.
                match await_or_cancel(context.cancel_token.as_ref(), join_all(read_futures)).await {
                    Some(batch) => results.extend(batch),
                    None => {
                        if close_dangling_tool_uses(messages, &results) {
                            persist_now(messages);
                        }
                        let _ = event_tx.try_send(TaskEvent::StatusChange {
                            task_id: task_id.clone(),
                            status: TaskStatus::Cancelled,
                        });
                        return Ok(task_cost);
                    }
                }
            }

            // Phase 2: Execute write/execute tools sequentially. The one exception is a
            // run of adjacent `run_command` calls that each opted in with
            // `parallel: true` — those launch together.
            let mut write_idx = 0usize;
            while write_idx < write_tools.len() {
                let (tool_id, tool_name, tool_input) = write_tools[write_idx];
                let parallel_len =
                    BuiltinTools::parallel_command_run_len(&write_tools[write_idx..]);
                let parallel_group = &write_tools[write_idx..write_idx + parallel_len];
                write_idx += parallel_len.max(1);
                // Bail before starting another write tool if the user hit Stop.
                if let Some(token) = &context.cancel_token {
                    if token.load(Ordering::SeqCst) {
                        if close_dangling_tool_uses(messages, &results) {
                            persist_now(messages);
                        }
                        let _ = event_tx.try_send(TaskEvent::StatusChange {
                            task_id: task_id.clone(),
                            status: TaskStatus::Cancelled,
                        });
                        return Ok(task_cost);
                    }
                }
                // Gate every mutating tool on the deferred baseline snapshot. The
                // baseline is captured in the background so the model can stream
                // its first response immediately; here we ensure it has finished
                // before any file mutation, so the snapshot row exists for
                // `capture` / `record_post_bash_state`. Awaiting an already-
                // resolved gate is instant. `Failed` ⇒ proceed with tracking
                // degraded for this turn (same as the legacy disabled path) —
                // never hang the turn.
                if let Some(gate) = &context.baseline_gate {
                    let t_gate = std::time::Instant::now();
                    let _ = gate.wait().await;
                    let waited_ms = t_gate.elapsed().as_millis() as u64;
                    if waited_ms > 100 {
                        tracing::info!(target: "rustic::timing", task = %context.task_id, tool = %tool_name, waited_ms, "executor: write tool blocked on baseline gate");
                    }
                }
                if !parallel_group.is_empty() {
                    let calls: Vec<(&str, &serde_json::Value)> = parallel_group
                        .iter()
                        .map(|(id, _, input)| (id.as_str(), input))
                        .collect();
                    let group_fut = self.execute_parallel_commands(&calls, context);
                    match await_or_cancel(context.cancel_token.as_ref(), group_fut).await {
                        Some(outputs) => results.extend(
                            parallel_group
                                .iter()
                                .map(|(id, _, _)| id.clone())
                                .zip(outputs),
                        ),
                        None => {
                            let _ = event_tx.try_send(TaskEvent::StatusChange {
                                task_id: task_id.clone(),
                                status: TaskStatus::Cancelled,
                            });
                            return Ok(task_cost);
                        }
                    }
                    continue;
                }
                let is_builtin_check = BuiltinTools::is_builtin(tool_name);
                tracing::debug!(
                    "[executor][write] tool '{}' is_builtin={}",
                    tool_name,
                    is_builtin_check
                );
                // Build the tool's future, then race it against cancellation so a
                // long-running write/execute tool (e.g. `run_command`) can be
                // interrupted mid-flight rather than blocking the executor.
                let tool_fut =
                    async {
                        if is_builtin_check {
                            self.execute_builtin(tool_name, tool_id, tool_input.clone(), context)
                                .await
                                .unwrap_or_else(|e| ToolOutput {
                                    content: format!("Tool error: {}", e),
                                    is_error: true,
                                    attachments: Vec::new(),
                                })
                        } else if let Some(mcp) = &context.mcp_manager {
                            match gate_mcp_call(context, tool_name, tool_input).await {
                                Some(refusal) => refusal,
                                None => call_mcp_tool(
                                    mcp,
                                    tool_name,
                                    tool_input.clone(),
                                    &context.mcp_tool_defs,
                                    &context.project_root,
                                    Some((
                                        context.task_id.as_str(),
                                        context.session_label.as_str(),
                                        context.permissions()
                                            == crate::task::permissions::PermissionLevel::FullAuto,
                                    )),
                                )
                                .await,
                            }
                        } else {
                            ToolOutput {
                                content: format!("Unknown tool: {}", tool_name),
                                is_error: true,
                                attachments: Vec::new(),
                            }
                        }
                    };
                let result = match await_or_cancel(context.cancel_token.as_ref(), tool_fut).await {
                    Some(r) => r,
                    None => {
                        let _ = event_tx.try_send(TaskEvent::StatusChange {
                            task_id: task_id.clone(),
                            status: TaskStatus::Cancelled,
                        });
                        return Ok(task_cost);
                    }
                };
                results.push((tool_id.clone(), result));
            }

            // Emit results and collect for the next message.
            // Large results are budgeted: the UI gets the full output, but the
            // API context gets a head+tail slice to save tokens. The head keeps
            // the lead-in (command, first errors); the tail keeps the end, where
            // test failures and summaries usually live. (Replaces a head-only 2K
            // preview that silently lost everything past the first 2,000 chars.)
            const MAX_RESULT_CHARS: usize = 50_000;
            const HEAD_CHARS: usize = 3_000;
            const TAIL_CHARS: usize = 9_000;

            // read_file registers line coverage inside the tool, BEFORE this
            // ingestion cap runs — so a truncated read would leave the registry
            // claiming the model saw the whole range and FILE_UNCHANGED would
            // stub any honest re-read. Map read_file ids → registry keys so the
            // truncation branch below can invalidate coverage for what was cut.
            let read_paths_by_id: std::collections::HashMap<String, Vec<std::path::PathBuf>> =
                tool_uses
                    .iter()
                    .filter(|(_, name, _)| name.as_str() == "read_file")
                    .map(|(id, _, input)| {
                        let mut paths: Vec<std::path::PathBuf> = Vec::new();
                        if let Some(p) = input.get("path").and_then(|v| v.as_str()) {
                            paths.push(context.project_root.join(p));
                        }
                        let entries: Option<Vec<serde_json::Value>> = match input.get("reads") {
                            Some(serde_json::Value::Array(a)) => Some(a.clone()),
                            Some(serde_json::Value::String(s)) => {
                                serde_json::from_str::<Vec<serde_json::Value>>(s).ok()
                            }
                            _ => None,
                        };
                        for e in entries.unwrap_or_default() {
                            if let Some(p) = e.get("path").and_then(|v| v.as_str()) {
                                paths.push(context.project_root.join(p));
                            }
                        }
                        (id.clone(), paths)
                    })
                    .collect();

            let mut tool_results = Vec::new();
            for (tool_id, result) in results {
                // UI always gets the full result
                let _ = event_tx.try_send(TaskEvent::ToolResult {
                    task_id: task_id.clone(),
                    tool_use_id: tool_id.clone(),
                    output: result.content.clone(),
                    is_error: result.is_error,
                });

                // Budget: if the result is too large, keep head + tail in the API context
                let api_content = if result.content.len() > MAX_RESULT_CHARS {
                    if let Some(paths) = read_paths_by_id.get(&tool_id) {
                        for p in paths {
                            context.file_read_registry.invalidate(p);
                        }
                    }
                    truncate_head_tail(&result.content, HEAD_CHARS, TAIL_CHARS)
                } else {
                    result.content
                };

                tool_results.push(ContentBlock::ToolResult {
                    tool_use_id: tool_id,
                    content: api_content,
                    is_error: result.is_error,
                });
                // Image attachments (user-supplied images on an `ask_user`
                // answer, image reads from read_file, …) ride along as their
                // own Image content blocks in the same user turn so the model
                // actually sees them. Without this they were silently dropped.
                for att in result.attachments {
                    if let crate::tools::ToolAttachment::Image { media_type, data } = att {
                        use base64::Engine as _;
                        let media_type = crate::tools::sniff_image_media_type(&data)
                            .map(str::to_string)
                            .unwrap_or(media_type);
                        // Payload goes straight to the media store — it never
                        // enters the in-memory history or `content_json` as
                        // base64. `hydrate_messages` refills it per request.
                        match crate::media_store::store_bytes(&data) {
                            Some(name) => tool_results.push(ContentBlock::Image {
                                media_type,
                                data: String::new(),
                                path: Some(name),
                            }),
                            None => tool_results.push(ContentBlock::Image {
                                media_type,
                                data: base64::engine::general_purpose::STANDARD.encode(&data),
                                path: None,
                            }),
                        }
                    }
                }
            }

            // Drain any non-token tool costs (media generation: image / video
            // tools that hit per-image or per-second priced endpoints). The
            // tools deposit estimated dollar spend into context.tool_cost_sink
            // during execution; we add it onto task_cost so the chat header's
            // cumulative cost reflects the real total, not just chat-model
            // token spend. Image vs video go into separate TaskCost buckets so
            // the panel can show them as their own lines. Emits a CostUpdate so
            // the UI re-renders the badge immediately rather than waiting for
            // the next provider call.
            let drained_tool_cost = {
                let mut sink = context
                    .tool_cost_sink
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                sink.take()
            };
            let extra_tool_cost = drained_tool_cost.total();
            if extra_tool_cost > 0.0 {
                task_cost.image_cost_usd += drained_tool_cost.image_usd;
                task_cost.video_cost_usd += drained_tool_cost.video_usd;
                task_cost.estimated_cost_usd += extra_tool_cost;
                let _ = event_tx.try_send(TaskEvent::CostUpdate {
                    task_id: task_id.clone(),
                    cost: task_cost.clone(),
                });
            }

            // Drain any sub-agent completions that arrived while the model was generating
            // or tools were executing. This avoids the model needing to poll with list_subagents.
            let pending_events = context.subagent_registry.drain_pending(task_id);
            for event in pending_events {
                let still_running: Vec<String> = context
                    .subagent_registry
                    .active_for_task(task_id)
                    .iter()
                    .map(|a| a.agent_id.clone())
                    .collect();
                tool_results.push(ContentBlock::Text {
                    text: event.format_injection(&still_running),
                });
            }

            // If the model fabricated `[Sub-agent 'X' completed]` blocks in
            // its just-emitted assistant text, append a corrective system
            // message to the tool_results bundle so the next turn sees a clear
            // "you made these up" notice immediately before any further work.
            // Sits AFTER any real injected completion blocks so the real ones
            // come first in the user message and the correction is the last
            // thing the model reads before its next inference.
            if !fabricated_subagent_ids.is_empty() {
                let ids_quoted = fabricated_subagent_ids
                    .iter()
                    .map(|s| format!("'{}'", s))
                    .collect::<Vec<_>>()
                    .join(", ");
                let correction = format!(
                    "[SYSTEM CORRECTION] In your last assistant message you emitted \
                     `[Sub-agent 'X' completed]` (or FAILED/blocked) block(s) for: {ids_quoted}. \
                     Those sub-agents are STILL RUNNING — those blocks were not real injections, \
                     they were fabricated by you. The real completion blocks are produced ONLY \
                     by the executor when a child actually finishes, and will arrive as user \
                     messages at a later turn. Disregard the content you wrote for these agents \
                     and do not act on it. Do not re-spawn or modify these agents, do not \
                     summarize results you have not received, and do not assume any files have \
                     been created until the real completion block arrives. If you have nothing \
                     else to do, end your turn (emit no tool calls) — the executor will park \
                     and resume you when a child actually completes.",
                    ids_quoted = ids_quoted,
                );
                tool_results.push(ContentBlock::Text { text: correction });
            }

            // Add tool results as a user message (Claude expects this). When a
            // suspended ask_user was the only call in the batch there are no
            // results — skip the (empty) message entirely; the resume path
            // creates the tool_result message when the answer arrives.
            if !tool_results.is_empty() {
                if let Some(note) = orphan_server_note.take() {
                    tool_results.push(ContentBlock::Text { text: note });
                }
                messages.push(Message {
                    role: Role::User,
                    content: tool_results,
                });
                if context.agent_depth == 0 {
                    inject_user_inbox(messages, task_id, event_tx);
                }
                // Persist again so tool outputs are durable before the next
                // provider call begins. A crash mid-call now keeps everything
                // up to and including the just-completed tool batch.
                persist_now(messages);

                // After appending tool results, the context has grown beyond what
                // `last_input_tokens` (from the previous API call) reflects.  Add a
                // char-based estimate of the new content so the condense check at the
                // top of the next iteration sees an up-to-date token count and fires
                // when needed rather than waiting until the API reports overflow.
                if let Some(last_msg) = messages.last() {
                    let new_chars: usize = last_msg
                        .content
                        .iter()
                        .map(|b| match b {
                            ContentBlock::Text { text } => text.len(),
                            ContentBlock::ToolResult { content, .. } => content.len(),
                            ContentBlock::ToolUse { input, .. } => {
                                serde_json::to_string(input).map(|s| s.len()).unwrap_or(200)
                            }
                            _ => 0,
                        })
                        .sum();
                    last_input_tokens = last_input_tokens.saturating_add((new_chars / 4) as u32);
                    sync_last_input(last_input_tokens);
                }
            }

            // ── Suspend-on-ask_user: end the turn without answering ─────────
            // The captured call is handed to the host through the slot; the
            // assistant message ending in the dangling tool_use (plus any
            // sibling tool results) is already persisted above. No further
            // provider call is made — the wait costs zero tokens.
            if let Some(susp) = suspended_ask {
                // UI-only acknowledgement so the chat doesn't show an
                // eternally-pending tool card; the real result arrives when
                // the task resumes with the user's answer.
                let _ = event_tx.try_send(TaskEvent::ToolResult {
                    task_id: task_id.clone(),
                    tool_use_id: susp.tool_use_id.clone(),
                    output: "Question relayed to the issue reporter on GitHub. The task is \
                             paused until their reply arrives as a comment."
                        .to_string(),
                    is_error: false,
                });
                if let Some(slot) = &context.ask_user_suspend {
                    if let Ok(mut s) = slot.lock() {
                        *s = Some(susp);
                    }
                }
                return Ok(task_cost);
            }

            // Loop back for next provider call
        }

        // After the loop ends (no more tool calls, cancellation, or turn limit),
        // compute the diff and emit TaskComplete so the UI shows what changed.
        //
        // Flip the UI to `Completed` BEFORE the (potentially slow) diff scan and
        // BEFORE the outer task's DB-persistence loop. The model has already
        // finished generating at this point — the cancel/reaper checks above
        // didn't fire, so the only way to get here naturally is "turn complete".
        // Without this early flip the spinner stays up for the full duration of
        // `compute_task_diff` + `delete_messages_for_task` + N inserts, which
        // is what users were perceiving as "stuck at generating after the
        // response is finished". The outer task in `mod.rs` still emits a final
        // status (and may downgrade to Failed/Cancelled if a late check trips);
        // the frontend treats repeated Completed flips as idempotent.
        let was_cancelled = context
            .cancel_token
            .as_ref()
            .map(|t| t.load(Ordering::SeqCst))
            .unwrap_or(false);
        if !was_cancelled {
            let _ = event_tx.try_send(TaskEvent::StatusChange {
                task_id: task_id.clone(),
                status: TaskStatus::Completed,
            });
        }

        // Natural termination — the model ended its turn with no tool calls.
        // The final assistant text bubble is the summary. We no longer carry
        // a separate `summary` string (that was the `complete_task` tool's job).
        let _ = event_tx.try_send(TaskEvent::TaskComplete {
            task_id: task_id.clone(),
            summary: None,
        });

        Ok(task_cost)
    }

    /// Decides what the /goal loop does at a turn boundary. Returns
    /// `Some(directive)` to re-arm the loop with a synthetic user message, or
    /// `None` to let the turn end (no goal active, goal verified met,
    /// cancellation, or evaluator failure).
    async fn goal_continuation(
        &self,
        context: &ToolContext,
        messages: &[Message],
    ) -> Option<String> {
        let slot = context.goal_state.as_ref()?;
        let goal = { slot.lock().ok()?.clone() }?;
        if let Some(token) = &context.cancel_token {
            if token.load(Ordering::SeqCst) {
                return None;
            }
        }
        let event_tx = &context.event_tx;
        let task_id = &context.task_id;
        let emit = |status: &str, turns: u32, reason: Option<String>| {
            let _ = event_tx.try_send(TaskEvent::GoalUpdate {
                task_id: task_id.clone(),
                status: status.to_string(),
                condition: goal.condition.clone(),
                turns,
                reason,
            });
        };
        let bump_turns = || -> u32 {
            let mut turns = goal.turns.saturating_add(1);
            if let Ok(mut s) = slot.lock() {
                if let Some(g) = s.as_mut() {
                    g.turns = g.turns.saturating_add(1);
                    turns = g.turns;
                }
            }
            turns
        };

        let last_text = messages
            .iter()
            .rev()
            .find(|m| matches!(m.role, Role::Assistant))
            .map(|m| {
                m.content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        match crate::task::goal::turn_end(&last_text) {
            // The worker cannot go on. Stop without an evaluator call and
            // leave the goal set, so the capsule keeps showing the reason
            // until the user sends a message or a new /goal.
            crate::task::goal::TurnEnd::Blocked(reason) => {
                tracing::info!(task_id = %task_id, turns = goal.turns, "[goal] loop stopped: worker reported it is blocked");
                emit("blocked", goal.turns, Some(reason));
                return None;
            }
            // No completion claim — re-arm without spending an evaluator call.
            crate::task::goal::TurnEnd::Continue => {
                let turns = bump_turns();
                emit("continuing", turns, None);
                return Some(crate::task::goal::continuation_message(
                    &goal.condition,
                    None,
                ));
            }
            crate::task::goal::TurnEnd::Claimed => {}
        }

        // Completion claimed — audit it with the evaluator before ending the
        // loop. The evaluator runs on the TASK'S OWN provider/model, not the
        // cheaper sub-agent model: judging "is this goal actually met" needs
        // the same capability that did the work, and a weaker judge both
        // rejects good work and accepts bad work. It is still an independent
        // session — a one-shot call with the evaluator system prompt, no
        // tools and no conversation history, so it cannot inherit the worker's
        // own conviction that it is finished.
        emit("evaluating", goal.turns, None);
        let eval_provider: Arc<dyn AiProvider> = self.provider.clone();
        let eval_config: Arc<ProviderConfig> = Arc::new(self.config.clone());

        match crate::task::goal::evaluate_goal(
            &eval_provider,
            &eval_config,
            &goal.condition,
            messages,
        )
        .await
        {
            Ok(verdict) if verdict.met => {
                if let Ok(mut s) = slot.lock() {
                    *s = None;
                }
                emit("met", goal.turns, Some(verdict.reason));
                None
            }
            Ok(verdict) => {
                let turns = bump_turns();
                emit("unmet", turns, Some(verdict.reason.clone()));
                Some(crate::task::goal::continuation_message(
                    &goal.condition,
                    Some(&verdict.reason),
                ))
            }
            Err(e) => {
                // Fail-safe: stop looping (never burn tokens on a broken
                // evaluator) but leave the goal active so the user can retry.
                tracing::error!("[executor] goal evaluator failed for '{}': {e:#}", task_id);
                emit("error", goal.turns, Some(format!("evaluator failed: {e}")));
                None
            }
        }
    }
}

/// Scan assistant-message text for fabricated sub-agent completion blocks —
/// strings shaped like `[Sub-agent 'X' completed]`, `[Sub-agent 'X' FAILED: ...]`,
/// or `[Sub-agent 'X' blocked on N write(s)]` — and return the set of agent ids
/// the model pretended had finished while they are in fact still `Running` in
/// the registry. Empty result means no fabrication detected.
///
/// Why this exists: those bracketed forms are RESERVED for the executor — they
/// are injected as user messages only when a real `SubagentCompletionEvent`
/// fires. The orchestrator model, having seen the format in earlier real
/// injections, sometimes generates the block text inside its own assistant
/// reply when it has nothing else to do after a `spawn_subagent` batch (it
/// predicts what each child will produce based on the prompt it just wrote).
/// Downstream turns then act on imaginary results — e.g. re-spawning a "v2"
/// batch while the originals are still running. See the report from
/// 2026-05-15 for the exact log trace that motivated this check.
fn detect_fabricated_subagent_blocks(
    response_content: &[ContentBlock],
    parent_task_id: &str,
    registry: &crate::task::subagent::SubagentRegistry,
) -> Vec<String> {
    use std::sync::OnceLock;
    static PAT: OnceLock<regex::Regex> = OnceLock::new();
    #[allow(clippy::expect_used)] // literal pattern; covered by tests
    let pat = PAT.get_or_init(|| {
        // Capture group 1 = agent id. The id slug uses [a-z0-9-] in spawn but
        // we accept anything except a single quote so future schema changes
        // don't silently bypass detection.
        regex::Regex::new(r"\[Sub-agent '([^']+)' (?:completed|FAILED|blocked)")
            .expect("static regex compiles")
    });

    let entries = registry.all_for_task(parent_task_id);
    if entries.is_empty() {
        return Vec::new();
    }
    let running: std::collections::HashMap<String, bool> = entries
        .into_iter()
        .map(|e| {
            let is_running = matches!(e.status, crate::task::subagent::SubagentStatus::Running);
            (e.agent_id, is_running)
        })
        .collect();

    let mut seen = std::collections::HashSet::new();
    let mut fabricated = Vec::new();
    for block in response_content {
        if let ContentBlock::Text { text } = block {
            for cap in pat.captures_iter(text) {
                let id = match cap.get(1) {
                    Some(m) => m.as_str().to_string(),
                    None => continue,
                };
                if !seen.insert(id.clone()) {
                    continue;
                }
                if matches!(running.get(&id), Some(true)) {
                    fabricated.push(id);
                }
            }
        }
    }
    fabricated
}

/// Truncate a UTF-8 string to at most `max_bytes` bytes without splitting a codepoint.
fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Condense a verbose provider error into one human-readable line suitable
/// for the retry banner in the UI. Full provider errors look like:
///
///   `Claude API error 429 Too Many Requests: {"type":"error","error":{"type":"rate_limit_error","message":"This request would exceed ..."}}`
///
/// The frontend needs a short tag-plus-detail; this picks the right one
/// based on signals in the error text (status code or known error_type).
pub(crate) fn summarize_provider_error(raw: &str) -> String {
    // Try to pull the nested JSON message — provider errors include it and
    // it's the most actionable line.
    if let Some(json_start) = raw.find('{') {
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&raw[json_start..]) {
            if let Some(msg) = v
                .get("error")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
            {
                // Some provider messages are essays. Take the first
                // sentence, cap at 240 chars so the banner stays readable.
                let first_sentence = msg.split_terminator('.').next().unwrap_or(msg).trim();
                let summary = if first_sentence.len() > 240 {
                    format!("{}…", truncate_utf8(first_sentence, 240))
                } else {
                    first_sentence.to_string()
                };
                if let Some(status_tag) = extract_status_tag(raw) {
                    return format!("{status_tag} — {summary}");
                }
                return summary;
            }
        }
    }
    // No JSON — fall back to the part before the colon (usually
    // "Provider XYZ error 502 Bad Gateway").
    if let Some(idx) = raw.find(": {") {
        return raw[..idx].to_string();
    }
    // Last resort: truncate the raw string.
    if raw.len() > 240 {
        format!("{}…", truncate_utf8(raw, 240))
    } else {
        raw.to_string()
    }
}

/// Pull a short status tag like "Rate limit (429)" or "Provider error (502)"
/// from the raw error string. Returns None when no recognisable status is
/// present.
fn extract_status_tag(raw: &str) -> Option<String> {
    // Common shape: "Claude API error 429 Too Many Requests: {...}"
    let lower = raw.to_lowercase();
    let status: Option<u16> = raw
        .split_whitespace()
        .find_map(|tok| tok.parse::<u16>().ok().filter(|n| (100..=599).contains(n)));
    if lower.contains("rate_limit") || matches!(status, Some(429)) {
        return Some(format!("Rate limit ({})", status.unwrap_or(429)));
    }
    if let Some(s) = status {
        let label = match s {
            500..=599 => "Provider unavailable",
            408 => "Request timeout",
            401 | 403 => "Auth error",
            413 => "Request too large",
            _ => "Provider error",
        };
        return Some(format!("{label} ({s})"));
    }
    None
}

/// Head+tail truncation for oversized tool results: keeps the first `head`
/// and last `tail` characters with an omission marker between, so the end of
/// long outputs (test failures, summaries) survives ingestion.
fn truncate_head_tail(content: &str, head: usize, tail: usize) -> String {
    let total_chars = content.chars().count();
    if total_chars <= head + tail {
        return content.to_string();
    }
    let head_end = content
        .char_indices()
        .nth(head)
        .map(|(i, _)| i)
        .unwrap_or(content.len());
    let tail_start = content
        .char_indices()
        .nth(total_chars - tail)
        .map(|(i, _)| i)
        .unwrap_or(0);
    format!(
        "{}\n\n[... {} of {} chars omitted — output too large for context. Head and tail kept; \
         the tail usually contains the final errors/summary. Re-run with a filter (head/tail/grep, \
         or a narrower read range) if you need the middle.]\n\n{}",
        &content[..head_end],
        total_chars - head - tail,
        total_chars,
        &content[tail_start..]
    )
}

/// Serialize `dropped` and append it as one generation to the host's
/// conversation archive; no-op when no archive is wired (sub-agents, tests).
fn archive_dropped_messages(context: &ToolContext, dropped: &[Message]) {
    let Some(archive) = context.conversation_archive.as_ref() else {
        return;
    };
    if dropped.is_empty() {
        return;
    }
    let rows: Vec<(String, String)> = dropped
        .iter()
        .filter_map(|m| {
            let role = match m.role {
                crate::provider::Role::User => "user",
                crate::provider::Role::Assistant => "assistant",
                crate::provider::Role::System => "system",
            };
            serde_json::to_string(&m.content)
                .ok()
                .map(|c| (role.to_string(), c))
        })
        .collect();
    archive.append(&context.task_id, &rows);
}

/// The user-configured fast-tier model, used for condensing when it runs on
/// the same provider as the main task (a cross-provider model id would fail
/// on the main provider's endpoint).
fn preferred_condense_model(context: &ToolContext) -> Option<String> {
    let sub = context.subagent_provider_config.as_ref()?;
    let sub_type = context.subagent_provider_type.as_deref()?;
    let parent_type = context.parent_provider_type.as_deref()?;
    if sub_type == parent_type {
        Some(sub.model.clone())
    } else {
        None
    }
}

/// True when a provider error message indicates the request exceeded the
/// model's context window — the trigger for reactive condense-and-retry.
/// Gateway body-size rejections are excluded: condensing can't fix a proxy
/// limit that is far below the model's context (issue #2).
fn is_context_overflow_error(err: &str) -> bool {
    if is_gateway_body_limit(err) {
        return false;
    }
    let e = err.to_lowercase();
    // OpenRouter's "No endpoints found … Filter by Context Length" is a routing
    // failure (pinned providers too small for prompt + max_tokens); condensing
    // a small prompt can't fix it and just loops.
    if e.contains("no endpoints found") {
        return false;
    }
    e.contains("prompt is too long")
        || e.contains("context_length_exceeded")
        || e.contains("maximum context length")
        || e.contains("context length")
        || e.contains("exceeds the maximum number of tokens")
        || e.contains("input is too long")
        || e.contains("request too large")
        || e.contains("exceed context limit")
        || e.contains("too many total text bytes")
        || e.contains("payload too large")
        || e.contains("request entity too large")
        || e.contains("length limit exceeded")
}

/// True for an HTTP 413 from a proxy / gateway body-size limit (e.g.
/// "Failed to buffer the request body"), as opposed to a model context error.
fn is_gateway_body_limit(err: &str) -> bool {
    let e = err.to_lowercase();
    if e.contains("failed to buffer the request body") {
        return true;
    }
    let is_413 = e.contains("413")
        || e.contains("payload too large")
        || e.contains("request entity too large");
    let mentions_tokens =
        e.contains("token") || e.contains("context") || e.contains("prompt is too long");
    is_413 && !mentions_tokens
}

/// Records a provider's rejection of `param` in `ov` (rename max_tokens when the error suggests `max_completion_tokens`, otherwise omit the field); returns a human-readable action, or `None` when the override was already in place.
fn learn_unsupported_param(
    ov: &mut crate::config::RequestParamOverrides,
    param: &str,
    suggested: Option<&str>,
) -> Option<String> {
    use crate::config::{MaxTokensKey, ParamOverride};
    let p = param.trim();
    if p.is_empty() {
        return None;
    }
    match (p, suggested) {
        ("max_tokens", Some("max_completion_tokens")) => {
            if ov.max_tokens_key == MaxTokensKey::MaxCompletionTokens {
                return None;
            }
            ov.max_tokens_key = MaxTokensKey::MaxCompletionTokens;
            Some("switched to max_completion_tokens".to_string())
        }
        ("max_completion_tokens", Some("max_tokens")) => {
            if ov.max_tokens_key == MaxTokensKey::MaxTokens {
                return None;
            }
            ov.max_tokens_key = MaxTokensKey::MaxTokens;
            Some("switched to max_tokens".to_string())
        }
        ("temperature", _) if !matches!(ov.temperature, ParamOverride::Omit) => {
            ov.temperature = ParamOverride::Omit;
            Some("omitting temperature".to_string())
        }
        ("top_p", _) if !matches!(ov.top_p, ParamOverride::Omit) => {
            ov.top_p = ParamOverride::Omit;
            Some("omitting top_p".to_string())
        }
        ("reasoning" | "reasoning_effort", _)
            if !matches!(ov.reasoning_effort, ParamOverride::Omit) =>
        {
            ov.reasoning_effort = ParamOverride::Omit;
            Some("omitting reasoning effort".to_string())
        }
        ("parallel_tool_calls", _) if !matches!(ov.parallel_tool_calls, ParamOverride::Omit) => {
            ov.parallel_tool_calls = ParamOverride::Omit;
            Some("omitting parallel_tool_calls".to_string())
        }
        ("stop" | "stop_sequences", _) if !matches!(ov.stop, ParamOverride::Omit) => {
            ov.stop = ParamOverride::Omit;
            Some("omitting stop".to_string())
        }
        _ => {
            if ov.omit_params.iter().any(|x| x == p) {
                return None;
            }
            ov.omit_params.push(p.to_string());
            Some(format!("omitting {}", p))
        }
    }
}

/// On cancel mid-batch, appends a user message pairing every tool_use of the trailing assistant message with a result (`results` where available, an "[interrupted]" stub otherwise) so the persisted history never holds a dangling tool_use.
/// Appends any mid-run user messages queued for `task_id` as one user turn and
/// tells the host which queue ids were delivered. Returns true if anything was added.
fn inject_user_inbox(
    messages: &mut Vec<Message>,
    task_id: &str,
    event_tx: &tokio::sync::mpsc::Sender<TaskEvent>,
) -> bool {
    let queued = crate::task::user_inbox::drain(task_id);
    if queued.is_empty() {
        return false;
    }
    let ids: Vec<String> = queued.iter().map(|m| m.id.clone()).collect();
    let Some(msg) = crate::task::user_inbox::to_message(&queued) else {
        return false;
    };
    tracing::info!(task = %task_id, count = ids.len(), "[executor] injected mid-run user message(s)");
    messages.push(msg);
    let _ = event_tx.try_send(TaskEvent::UserMessagesInjected {
        task_id: task_id.to_string(),
        ids,
    });
    true
}

fn close_dangling_tool_uses(messages: &mut Vec<Message>, results: &[(String, ToolOutput)]) -> bool {
    let Some(last) = messages.last() else {
        return false;
    };
    if !matches!(last.role, Role::Assistant) {
        return false;
    }
    let ids: Vec<String> = last
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::ToolUse { id, .. } if !id.starts_with("srvtoolu_") => Some(id.clone()),
            _ => None,
        })
        .collect();
    if ids.is_empty() {
        return false;
    }
    let blocks: Vec<ContentBlock> = ids
        .iter()
        .map(|id| match results.iter().find(|(rid, _)| rid == id) {
            Some((_, out)) => ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: out.content.clone(),
                is_error: out.is_error,
            },
            None => ContentBlock::ToolResult {
                tool_use_id: id.clone(),
                content: "[interrupted — the user stopped the run before this tool executed]"
                    .to_string(),
                is_error: true,
            },
        })
        .collect();
    messages.push(Message {
        role: Role::User,
        content: blocks,
    });
    true
}

/// Detects a deterministic provider rejection caused by an image block (model has no vision endpoint, or the image exceeds the provider's size/dimension limits).
fn is_image_rejection_error(err: &str) -> bool {
    let e = err.to_lowercase();
    e.contains("image")
        && (e.contains("support")
            || e.contains("dimension")
            || e.contains("exceed")
            || e.contains("too large")
            || e.contains("could not process")
            || e.contains("invalid"))
}

/// Wall-clock ms since the unix epoch for the stream-stall watchdog; coarse
/// wall-clock is adequate here — no monotonic precision needed.
fn now_ms_for_watchdog() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Cache-diagnostic dump. When `RUSTIC_DUMP_PROMPTS` is set to a directory:
///
/// - Always writes `<task>-turn-NNNN.summary.json` — compact fingerprints
///   (role, per-block len + hash + 120-char preview) plus the actual cache
///   token counts for this turn. Fast to load; the analysis script uses these.
///
/// - Also writes `<task>-turn-NNNN.full.json` when `RUSTIC_DUMP_PROMPTS_FULL=1`
///   — complete request body with tool results capped at 4 KB for size. Use
///   for byte-level diffing on specific turns identified by the summary pass.
///
/// Both files include the cache_write / cache_read / input / output token
/// counts from the actual API response (not estimates), so each summary file
/// can be correlated directly with the Anthropic billing line.
///
/// Called AFTER the provider response so real cache stats are available.
/// Failures are silent — diagnostic only, must never break the agent loop.
#[allow(clippy::too_many_arguments)]
fn dump_request_if_enabled(
    task_id: &str,
    system_prompt: Option<&str>,
    tool_defs: &[crate::provider::ToolDef],
    api_messages: &[Message],
    cache_write_tokens: u32,
    cache_read_tokens: u32,
    input_tokens: u32,
    output_tokens: u32,
) {
    let Ok(dir) = std::env::var("RUSTIC_DUMP_PROMPTS") else {
        return;
    };
    let dir = std::path::PathBuf::from(dir);
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::debug!(?e, dir = %dir.display(), "RUSTIC_DUMP_PROMPTS: mkdir failed");
        return;
    }
    let counter_path = dir.join(format!(
        ".rustic-dump-counter-{}",
        sanitize_for_path(task_id)
    ));
    let next: u64 = std::fs::read_to_string(&counter_path)
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
        + 1;
    let _ = std::fs::write(&counter_path, next.to_string());
    let task_slug = sanitize_for_path(task_id);

    // ── Compact summary (always written) ─────────────────────────────────
    let summary = serde_json::json!({
        "task_id": task_id,
        "turn": next,
        "system_prompt_len": system_prompt.map(|s| s.len()).unwrap_or(0),
        "system_prompt_hash": system_prompt.map(dump_hash).unwrap_or(0),
        "tool_count": tool_defs.len(),
        "tool_names": tool_defs.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        "message_count": api_messages.len(),
        "cache_write_tokens": cache_write_tokens,
        "cache_read_tokens": cache_read_tokens,
        "input_tokens": input_tokens,
        "output_tokens": output_tokens,
        "messages": api_messages.iter().map(dump_msg_fingerprint).collect::<Vec<_>>(),
    });
    let summary_path = dir.join(format!("{}-turn-{:04}.summary.json", task_slug, next));
    if let Ok(s) = serde_json::to_string_pretty(&summary) {
        if let Err(e) = std::fs::write(&summary_path, s) {
            tracing::debug!(?e, file = %summary_path.display(), "RUSTIC_DUMP_PROMPTS: summary write failed");
        }
    }

    // ── Full payload (only when RUSTIC_DUMP_PROMPTS_FULL=1) ───────────────
    if std::env::var("RUSTIC_DUMP_PROMPTS_FULL").ok().as_deref() != Some("1") {
        return;
    }
    const RESULT_CAP: usize = 4096;
    let full_messages: Vec<serde_json::Value> = api_messages
        .iter()
        .map(|msg| {
            let role = match msg.role {
                Role::User => "user",
                Role::Assistant => "assistant",
                Role::System => "system",
            };
            let content: Vec<serde_json::Value> = msg
                .content
                .iter()
                .map(|b| match b {
                    ContentBlock::Text { text } => {
                        serde_json::json!({ "type": "text", "text": text })
                    }
                    ContentBlock::ToolUse {
                        id, name, input, ..
                    } => serde_json::json!({
                        "type": "tool_use", "id": id, "name": name, "input": input,
                    }),
                    ContentBlock::ToolResult {
                        tool_use_id,
                        content,
                        is_error,
                        ..
                    } => {
                        let body = if content.len() > RESULT_CAP {
                            format!(
                                "{}…[full len={}]",
                                truncate_utf8(content, RESULT_CAP),
                                content.len()
                            )
                        } else {
                            content.clone()
                        };
                        serde_json::json!({
                            "type": "tool_result",
                            "tool_use_id": tool_use_id,
                            "content": body,
                            "is_error": is_error,
                        })
                    }
                    _ => serde_json::json!({ "type": "other" }),
                })
                .collect();
            serde_json::json!({ "role": role, "content": content })
        })
        .collect();
    let payload = serde_json::json!({
        "task_id": task_id,
        "turn": next,
        "system_prompt": system_prompt,
        "tools": tool_defs.iter().map(|t| serde_json::json!({
            "name": t.name,
            "description": t.description,
            "input_schema": t.parameters,
        })).collect::<Vec<_>>(),
        "messages": full_messages,
    });
    let full_path = dir.join(format!("{}-turn-{:04}.full.json", task_slug, next));
    if let Ok(s) = serde_json::to_string_pretty(&payload) {
        if let Err(e) = std::fs::write(&full_path, s) {
            tracing::debug!(?e, file = %full_path.display(), "RUSTIC_DUMP_PROMPTS: full write failed");
        }
    }
}

/// Fingerprint one message: role, total content length, and per-block
/// (kind, length, FNV-style hash, 120-char preview). Fast and allocation-light.
fn dump_msg_fingerprint(msg: &Message) -> serde_json::Value {
    let role = match msg.role {
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::System => "system",
    };
    let total_len: usize = msg
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => text.len(),
            ContentBlock::ToolResult { content, .. } => content.len(),
            ContentBlock::ToolUse { input, .. } => {
                serde_json::to_string(input).map(|s| s.len()).unwrap_or(0)
            }
            _ => 0,
        })
        .sum();
    let blocks: Vec<serde_json::Value> = msg
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } => {
                let preview: String = text.chars().take(120).collect();
                serde_json::json!({
                    "kind": "text",
                    "len": text.len(),
                    "hash": dump_hash(text),
                    "preview": preview,
                })
            }
            ContentBlock::ToolUse {
                id, name, input, ..
            } => {
                let s = serde_json::to_string(input).unwrap_or_default();
                serde_json::json!({
                    "kind": "tool_use",
                    "id": id,
                    "name": name,
                    "input_len": s.len(),
                    "hash": dump_hash(&s),
                })
            }
            ContentBlock::ToolResult {
                tool_use_id,
                content,
                is_error,
                ..
            } => {
                let preview: String = content.chars().take(120).collect();
                serde_json::json!({
                    "kind": "tool_result",
                    "tool_use_id": tool_use_id,
                    "len": content.len(),
                    "hash": dump_hash(content),
                    "preview": preview,
                    "is_error": is_error,
                })
            }
            ContentBlock::Thinking { thinking, .. } => serde_json::json!({
                "kind": "thinking",
                "len": thinking.len(),
                "hash": dump_hash(thinking),
            }),
            _ => serde_json::json!({ "kind": "other" }),
        })
        .collect();
    serde_json::json!({
        "role": role,
        "total_len": total_len,
        "block_count": msg.content.len(),
        "blocks": blocks,
    })
}

/// Cheap non-crypto hash for change detection — not for security.
fn dump_hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

/// Keep dump filenames filesystem-safe across task_id values that may contain
/// `:` or `/`. ASCII-only mapping; UTF-8 multibyte passes through.
fn sanitize_for_path(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Return a "call identity" string for a tool invocation. When two calls share
/// the same identity (same tool + same target), the earlier result can be
/// stubbed because the later call produces an authoritative, newer answer.
///
/// Returns None for tools where superseding doesn't make sense (shell commands,
/// write operations, agent spawns, etc.) — those always keep their results.
/// Render the todo list as the periodic anchor message reinjected by the
/// executor. The wording tells the model the list is authoritative and how to
/// react, without inviting a conversational reply.
fn format_todo_anchor(todos: &[crate::task::TodoItem]) -> String {
    let mut out = String::from(
        "[Todo checklist reminder — injected automatically]\nYour current todo list:\n",
    );
    for (i, t) in todos.iter().enumerate() {
        out.push_str(&t.line(i));
        out.push('\n');
    }
    if todos.iter().any(|t| t.group.is_some()) {
        out.push_str(
            "\nItems sharing a group label do not depend on each other — send their tool calls together in one response.\n",
        );
    }
    out.push_str(
        "\nThis list is your authoritative plan. Continue with the next incomplete item. \
         Mark finished items completed with todo_write; if the plan itself has changed, \
         rewrite the list now. Do not acknowledge this reminder in your reply.",
    );
    out
}

/// Recover the most recent todo list from persisted history by scanning
/// backwards for the last `todo_write` call. Used to refill the in-memory
/// todo slot when a task is resumed after an app restart. Malformed calls
/// are skipped (older valid ones still count).
fn rehydrate_todos_from_history(messages: &[Message]) -> Option<Vec<crate::task::TodoItem>> {
    for msg in messages.iter().rev() {
        for block in msg.content.iter().rev() {
            let ContentBlock::ToolUse { name, input, .. } = block else {
                continue;
            };
            if name != "todo_write" {
                continue;
            }
            let Some(arr) = input.get("todos").and_then(|v| v.as_array()) else {
                continue;
            };
            let todos: Vec<crate::task::TodoItem> = arr
                .iter()
                .filter_map(|item| {
                    let content = item.get("content")?.as_str()?.to_string();
                    if content.is_empty() {
                        return None;
                    }
                    let status = item
                        .get("status")
                        .and_then(|v| v.as_str())
                        .unwrap_or("pending")
                        .to_string();
                    let group = crate::task::TodoItem::parse_group(item.get("group"));
                    Some(crate::task::TodoItem {
                        content,
                        status,
                        group,
                    })
                })
                .collect();
            if !todos.is_empty() {
                return Some(todos);
            }
        }
    }
    None
}

/// Dedup key for one tool call, covering both single-call and batch-mode
/// shapes (`reads` / `queries` / `patterns` arrays). Batch calls get a
/// composite key derived from every entry's single-call key, so a repeated
/// identical batch supersedes its earlier occurrence just like a repeated
/// single call. Mixed/unkeyable entries return `None` (no dedup).
fn dedup_key_for_tool(name: &str, input: &serde_json::Value) -> Option<String> {
    let batch_field = match name {
        "read_file" => Some("reads"),
        "grep_search" => Some("queries"),
        "glob" => Some("patterns"),
        _ => None,
    };
    if let Some(field) = batch_field {
        if let Some(raw) = input.get(field) {
            // Models sometimes JSON-stringify the array — mirror
            // `coerce_batch_array`'s tolerance here.
            let entries: Option<Vec<serde_json::Value>> = match raw {
                serde_json::Value::Array(a) => Some(a.clone()),
                serde_json::Value::String(s) => {
                    serde_json::from_str::<Vec<serde_json::Value>>(s).ok()
                }
                _ => None,
            };
            if let Some(entries) = entries {
                if entries.is_empty() {
                    return None;
                }
                let mut parts: Vec<String> = Vec::with_capacity(entries.len());
                for entry in &entries {
                    parts.push(single_dedup_key(name, entry)?);
                }
                return Some(format!("batch[{}]", parts.join("|")));
            }
        }
    }
    single_dedup_key(name, input)
}

/// Single-call dedup key: the target path/pattern/query plus any range
/// params that change what the result contains. Two reads of DIFFERENT
/// ranges of the same file must not supersede each other.
fn single_dedup_key(name: &str, input: &serde_json::Value) -> Option<String> {
    let get = |k: &str| input.get(k).and_then(|v| v.as_str()).map(|s| s.to_string());
    match name {
        "read_file" => {
            let mut key = get("path")?;
            for field in [
                "offset",
                "limit",
                "start_line",
                "end_line",
                "cells",
                "pages",
                "paragraph_range",
                "sheet",
                "rows",
            ] {
                if let Some(v) = input.get(field) {
                    if !v.is_null() {
                        key.push_str(&format!("#{field}={v}"));
                    }
                }
            }
            Some(key)
        }
        "list_directory" => get("path"),
        "glob" => get("pattern"),
        "grep_search" => {
            // NOTE: the schema param is `query` — an earlier version keyed on
            // `pattern`, which never matched, so repeated greps were never
            // deduplicated and full result bodies piled up in context.
            let q = get("query").unwrap_or_default();
            if q.is_empty() {
                None
            } else {
                let path = get("path").unwrap_or_default();
                let inc = get("include").unwrap_or_default();
                let exc = get("exclude").unwrap_or_default();
                Some(format!("{}@{}#i={}#e={}", q, path, inc, exc))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod summarize_tests {
    use super::summarize_provider_error;

    #[test]
    fn rate_limit_error_extracts_429_tag_and_first_sentence() {
        let raw = "Claude API error 429 Too Many Requests: \
            {\"type\":\"error\",\"error\":{\"type\":\"rate_limit_error\",\
            \"message\":\"This request would exceed your organization's \
            rate limit of 2,000,000 input tokens per minute (org: foo, \
            model: claude-sonnet-4-5). For details, refer to: \
            https://docs.claude.com/en/api/rate-limits.\"}}";
        let summary = summarize_provider_error(raw);
        assert!(
            summary.starts_with("Rate limit (429)"),
            "expected status tag prefix, got: {summary}"
        );
        assert!(
            summary.contains("2,000,000 input tokens per minute"),
            "expected first sentence of the provider message, got: {summary}"
        );
        // The "For details" sentence should NOT be in the summary — we
        // truncate at the first period.
        assert!(
            !summary.contains("For details"),
            "summary should stop at the first sentence, got: {summary}"
        );
    }

    #[test]
    fn server_5xx_uses_provider_unavailable_label() {
        let raw = "Anthropic API error 502 Bad Gateway: \
            {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\
            \"message\":\"Service temporarily unavailable.\"}}";
        let summary = summarize_provider_error(raw);
        assert!(
            summary.starts_with("Provider unavailable (502)"),
            "got: {summary}"
        );
    }

    #[test]
    fn auth_401_uses_auth_error_label() {
        let raw = "API error 401 Unauthorized: \
            {\"type\":\"error\",\"error\":{\"type\":\"authentication_error\",\
            \"message\":\"Invalid API key.\"}}";
        let summary = summarize_provider_error(raw);
        assert!(summary.starts_with("Auth error (401)"), "got: {summary}");
        assert!(summary.contains("Invalid API key"));
    }

    #[test]
    fn falls_back_to_prefix_when_no_json() {
        let raw = "Network: connection reset by peer";
        let summary = summarize_provider_error(raw);
        // No JSON, no status code → we keep the raw string.
        assert_eq!(summary, "Network: connection reset by peer");
    }

    #[test]
    fn truncates_very_long_messages() {
        let very_long = "x".repeat(500);
        let summary = summarize_provider_error(&very_long);
        // Truncation cap is 240 chars + 1 ellipsis char. Count chars not
        // bytes — the ellipsis is multi-byte in UTF-8.
        let char_count = summary.chars().count();
        assert!(char_count <= 241, "summary too long: {} chars", char_count);
        assert!(summary.ends_with('…'));
    }
}

#[cfg(test)]
mod helper_tests {
    use super::{dedup_key_for_tool, is_context_overflow_error, truncate_head_tail};
    use serde_json::json;

    #[test]
    fn dedup_key_single_read_includes_range_params() {
        let k = dedup_key_for_tool(
            "read_file",
            &json!({"path": "src/a.rs", "offset": 10, "limit": 50}),
        )
        .unwrap();
        assert!(k.starts_with("src/a.rs"));
        assert!(k.contains("#offset=10"));
        assert!(k.contains("#limit=50"));
    }

    #[test]
    fn dedup_key_batch_read_composes_entry_keys() {
        let k = dedup_key_for_tool(
            "read_file",
            &json!({"reads": [{"path": "a.rs"}, {"path": "b.rs", "offset": 5}]}),
        )
        .unwrap();
        assert!(k.starts_with("batch["));
        assert!(k.contains("a.rs"));
        assert!(k.contains("b.rs#offset=5"));
    }

    #[test]
    fn dedup_key_batch_accepts_stringified_array() {
        let k = dedup_key_for_tool("grep_search", &json!({"queries": "[{\"query\": \"foo\"}]"}))
            .unwrap();
        assert!(k.starts_with("batch["));
        assert!(k.contains("foo"));
    }

    #[test]
    fn dedup_key_batch_with_unkeyable_entry_is_none() {
        // An entry missing its target must disable dedup for the whole call.
        let v = json!({"reads": [{"path": "a.rs"}, {"offset": 1}]});
        assert!(dedup_key_for_tool("read_file", &v).is_none());
    }

    #[test]
    fn dedup_key_batch_glob_patterns() {
        let k = dedup_key_for_tool("glob", &json!({"patterns": [{"pattern": "**/*.rs"}]}));
        // glob batch entries key on `pattern`.
        assert!(k.is_some());
        assert!(k.unwrap().contains("**/*.rs"));
    }

    #[test]
    fn head_tail_keeps_both_ends() {
        let body: String = (0..10_000).map(|i| format!("line {}\n", i)).collect();
        let out = truncate_head_tail(&body, 200, 300);
        assert!(out.starts_with("line 0\n"));
        assert!(out.trim_end().ends_with("line 9999"));
        assert!(out.contains("chars omitted"));
        assert!(out.len() < body.len());
    }

    #[test]
    fn head_tail_short_content_untouched() {
        let out = truncate_head_tail("short", 200, 300);
        assert_eq!(out, "short");
    }

    #[test]
    fn head_tail_respects_char_boundaries() {
        let body = "ä".repeat(5_000);
        let out = truncate_head_tail(&body, 100, 100);
        assert!(out.contains("chars omitted"));
        assert!(out.is_char_boundary(out.len()));
    }

    #[test]
    fn overflow_detector_matches_provider_phrasings() {
        for msg in [
            "Claude API error 400: prompt is too long: 215000 tokens > 200000 maximum",
            "openai: context_length_exceeded",
            "This model's maximum context length is 128000 tokens",
            "Gemini: input exceeds the maximum number of tokens",
            "input length and `max_tokens` exceed context limit",
        ] {
            assert!(is_context_overflow_error(msg), "should match: {}", msg);
        }
    }

    #[test]
    fn overflow_detector_ignores_unrelated_errors() {
        for msg in [
            "429 rate limit exceeded",
            "401 invalid api key",
            "model not found",
            "connection reset by peer",
            "OpenAI API error 404 Not Found: {\"error\":{\"message\":\"No endpoints found for qwen/qwen3.8-27b. Every candidate endpoint was removed during routing: Filter by Context Length removed cerebras/fp16\"}}",
        ] {
            assert!(!is_context_overflow_error(msg), "should NOT match: {}", msg);
        }
    }

    #[test]
    fn gateway_body_limit_is_not_context_overflow() {
        let proxy = "OpenAI API error 413 Payload Too Large: Failed to buffer the request body: length limit exceeded";
        assert!(super::is_gateway_body_limit(proxy));
        assert!(!is_context_overflow_error(proxy));
        let ctx = "API error 413: prompt is too long: 250000 tokens > 200000 maximum";
        assert!(!super::is_gateway_body_limit(ctx));
        assert!(is_context_overflow_error(ctx));
    }
}

#[cfg(test)]
mod context_opt_tests {
    use super::*;

    fn r(id: &str, len: usize, protected: bool) -> (String, String, usize, bool) {
        (id.to_string(), "read_file".to_string(), len, protected)
    }

    #[test]
    fn aging_keeps_newest_window_and_skips_small_or_protected() {
        // 12 results of 20K chars: newest 8 kept (160K bytes also reached).
        let mut results: Vec<_> = (0..12)
            .map(|i| r(&format!("t{i}"), 20_000, false))
            .collect();
        results[1].3 = true; // protected (exempt tool / in-flight)
        results[2].2 = 900; // already tiny
        let cold = select_aged_results(&results, 8, 160_000, 1_500, true);
        let mut ids: Vec<_> = cold.into_iter().collect();
        ids.sort();
        assert_eq!(ids, vec!["t0".to_string(), "t3".to_string()]);
    }

    #[test]
    fn aging_waits_for_batch_when_cache_warm() {
        let results: Vec<_> = (0..10)
            .map(|i| r(&format!("t{i}"), 20_000, false))
            .collect();
        // Only 2 × 20K reclaimable: below the warm batch threshold.
        assert!(select_aged_results(&results, 8, 160_000, 1_500, false).is_empty());
        assert_eq!(
            select_aged_results(&results, 8, 160_000, 1_500, true).len(),
            2
        );
        // 8 × 20K = 160K reclaimable ≥ batch → cleared even with a warm cache.
        let many: Vec<_> = (0..16)
            .map(|i| r(&format!("t{i}"), 20_000, false))
            .collect();
        assert_eq!(
            select_aged_results(&many, 8, 160_000, 1_500, false).len(),
            8
        );
    }

    #[test]
    fn aging_byte_window_keeps_more_than_k_small_results() {
        // 20 results of 5K: K=8 → 40K, byte window keeps going to 160K (32).
        let results: Vec<_> = (0..20).map(|i| r(&format!("t{i}"), 5_000, false)).collect();
        assert!(select_aged_results(&results, 8, 160_000, 1_500, true).is_empty());
    }

    #[test]
    fn tree_paths_and_delta() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/kept.rs"), "x").unwrap();
        let old = "<project_structure>\nhdr\n```\nsrc/\n  a.rs\n  kept.rs\n  util/\n    b.rs\nicons/ (9 png)\nREADME.md\n  ... (more under src/ not shown)\n```\n</project_structure>";
        let paths = tree_block_paths(old);
        assert_eq!(
            paths,
            vec![
                "src/",
                "src/a.rs",
                "src/kept.rs",
                "src/util/",
                "src/util/b.rs",
                "icons/",
                "README.md"
            ]
        );
        // kept.rs dropped out of the render but still exists on disk → not
        // reported as removed; a.rs is really gone.
        let new = "<project_structure>\n```\nsrc/\n  util/\n    b.rs\n    c.rs\nicons/ (10 png)\nREADME.md\n```\n</project_structure>";
        let (added, removed) = tree_delta(root, old, new);
        assert_eq!(added, vec!["src/util/c.rs".to_string()]);
        assert_eq!(removed, vec!["src/a.rs".to_string()]);
    }

    #[test]
    fn anchor_sig_survives_result_shrinking() {
        let mk = |body: &str| Message {
            role: Role::User,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "t1".into(),
                content: body.into(),
                is_error: false,
            }],
        };
        assert_eq!(
            message_anchor_sig(&mk("full body")),
            message_anchor_sig(&mk("[stub]"))
        );
    }
}

#[cfg(test)]
mod mcp_gate_tests {
    use super::gate_mcp_call;
    use crate::task::permission_broker::NativePermissionDecision;
    use crate::task::permissions::PermissionLevel;
    use crate::task::TaskEvent;
    use crate::tools::ToolContext;
    use serde_json::json;
    use std::sync::Arc;

    fn ctx(level: PermissionLevel) -> (ToolContext, tokio::sync::mpsc::Receiver<TaskEvent>) {
        let dir = std::env::temp_dir();
        let (mut ctx, rx) = ToolContext::new_test(dir);
        ctx.shared_permissions.set_level(level);
        ctx.mcp_read_only_tools = Arc::new(
            [("list_emails".to_string(), "mail".to_string())]
                .into_iter()
                .collect(),
        );
        (ctx, rx)
    }

    #[tokio::test]
    async fn read_only_tools_never_prompt() {
        for level in [
            PermissionLevel::Chat,
            PermissionLevel::ManualEdit,
            PermissionLevel::AutoEdit,
            PermissionLevel::FullAuto,
        ] {
            let (ctx, mut rx) = ctx(level.clone());
            assert!(gate_mcp_call(&ctx, "list_emails", &json!({}))
                .await
                .is_none());
            assert!(rx.try_recv().is_err(), "{level:?} must not prompt");
        }
    }

    #[tokio::test]
    async fn writing_tools_are_refused_in_chat_and_free_in_full_auto() {
        let (chat, mut rx) = ctx(PermissionLevel::Chat);
        let out = gate_mcp_call(&chat, "send_email", &json!({ "to": "a@b.c" }))
            .await
            .expect("refused in Chat");
        assert!(
            out.is_error && out.content.starts_with("PERMISSION_DENIED"),
            "{}",
            out.content
        );
        assert!(rx.try_recv().is_err(), "Chat refuses without asking");

        let (auto, mut rx) = ctx(PermissionLevel::FullAuto);
        assert!(gate_mcp_call(&auto, "send_email", &json!({}))
            .await
            .is_none());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn writing_tools_prompt_per_tool_in_edit_modes() {
        for level in [PermissionLevel::ManualEdit, PermissionLevel::AutoEdit] {
            let (ctx, mut rx) = ctx(level);
            let ctx = Arc::new(ctx);
            let args = json!({ "to": "a@b.c", "body": "hello" });

            // Denied.
            let call = {
                let (ctx, args) = (ctx.clone(), args.clone());
                tokio::spawn(async move { gate_mcp_call(&ctx, "send_email", &args).await })
            };
            let Some(TaskEvent::PermissionRequest {
                request_id,
                operation,
                description,
                preview,
                ..
            }) = rx.recv().await
            else {
                panic!("expected a permission request");
            };
            assert_eq!(operation, "mcp:send_email");
            assert_eq!(description, "Call MCP tool send_email");
            assert!(
                preview.unwrap().contains("\"body\": \"hello\""),
                "arguments are shown"
            );
            ctx.permission_broker
                .respond_with_decision(&request_id, NativePermissionDecision::Deny);
            let out = call.await.unwrap().expect("denied call is refused");
            assert!(
                out.content.starts_with("PERMISSION_DENIED"),
                "{}",
                out.content
            );

            // Approved for the session: that tool stops prompting, others still do.
            let call = {
                let (ctx, args) = (ctx.clone(), args.clone());
                tokio::spawn(async move { gate_mcp_call(&ctx, "send_email", &args).await })
            };
            let Some(TaskEvent::PermissionRequest { request_id, .. }) = rx.recv().await else {
                panic!("expected a permission request");
            };
            ctx.permission_broker
                .respond_with_decision(&request_id, NativePermissionDecision::AcceptForSession);
            assert!(call.await.unwrap().is_none());
            assert!(gate_mcp_call(&ctx, "send_email", &args).await.is_none());
            assert!(
                rx.try_recv().is_err(),
                "session-approved tool does not prompt again"
            );

            let other = {
                let ctx = ctx.clone();
                tokio::spawn(async move { gate_mcp_call(&ctx, "delete-service", &json!({})).await })
            };
            let Some(TaskEvent::PermissionRequest {
                request_id,
                operation,
                ..
            }) = rx.recv().await
            else {
                panic!("a different tool still prompts");
            };
            assert_eq!(operation, "mcp:delete-service");
            ctx.permission_broker
                .respond_with_decision(&request_id, NativePermissionDecision::Deny);
            assert!(other.await.unwrap().is_some());
        }
    }
}

/// One tool call of a response: (id, name, input).
type ToolUse = (String, String, serde_json::Value);

/// Split a response's tool calls into the batch that runs in parallel first and
/// the list that runs afterwards, one at a time, in the order sent.
///
/// Only the read-only calls BEFORE the first write tool are batched. A read
/// that follows a write stays behind it: the model put it there to see what the
/// write or command produced, and running it first returns the old content
/// (tracker #22: a screenshot read sent after the command that re-took it).
/// In plan mode writes are refused without running, so order cannot matter and
/// every read is batched.
fn schedule_tool_uses(
    tool_uses: &[ToolUse],
    plan_mode: bool,
    is_read_only: impl Fn(&str) -> bool,
) -> (Vec<&ToolUse>, Vec<&ToolUse>) {
    if plan_mode {
        return tool_uses
            .iter()
            .partition(|(_, name, _)| is_read_only(name));
    }
    let first_write = tool_uses
        .iter()
        .position(|(_, name, _)| !is_read_only(name))
        .unwrap_or(tool_uses.len());
    let (leading, rest) = tool_uses.split_at(first_write);
    (leading.iter().collect(), rest.iter().collect())
}

#[cfg(test)]
mod tool_schedule_tests {
    use super::{schedule_tool_uses, ToolUse};

    fn calls(names: &[&str]) -> Vec<ToolUse> {
        names
            .iter()
            .enumerate()
            .map(|(i, n)| (format!("id{i}"), n.to_string(), serde_json::json!({})))
            .collect()
    }

    fn ids(list: &[&ToolUse]) -> Vec<String> {
        list.iter().map(|(id, _, _)| id.clone()).collect()
    }

    fn is_read(name: &str) -> bool {
        matches!(name, "read_file" | "grep_search" | "glob")
    }

    #[test]
    fn a_read_sent_after_a_command_runs_after_it() {
        let uses = calls(&["run_command", "read_file", "read_file"]);
        let (batch, ordered) = schedule_tool_uses(&uses, false, is_read);
        assert!(batch.is_empty(), "nothing may run before the command");
        assert_eq!(ids(&ordered), ["id0", "id1", "id2"]);
    }

    #[test]
    fn leading_reads_are_batched_and_the_rest_keeps_its_order() {
        let uses = calls(&[
            "read_file",
            "grep_search",
            "edit_file",
            "read_file",
            "run_command",
            "glob",
        ]);
        let (batch, ordered) = schedule_tool_uses(&uses, false, is_read);
        assert_eq!(ids(&batch), ["id0", "id1"]);
        assert_eq!(ids(&ordered), ["id2", "id3", "id4", "id5"]);
    }

    #[test]
    fn only_reads_or_only_writes() {
        let reads = calls(&["read_file", "glob", "grep_search"]);
        let (batch, ordered) = schedule_tool_uses(&reads, false, is_read);
        assert_eq!((batch.len(), ordered.len()), (3, 0));

        let writes = calls(&["edit_file", "run_command"]);
        let (batch, ordered) = schedule_tool_uses(&writes, false, is_read);
        assert_eq!(
            (batch.len(), ids(&ordered)),
            (0, vec!["id0".to_string(), "id1".to_string()])
        );

        let (batch, ordered) = schedule_tool_uses(&[], false, is_read);
        assert!(batch.is_empty() && ordered.is_empty());
    }

    #[test]
    fn plan_mode_batches_every_read_because_writes_never_run() {
        let uses = calls(&["edit_file", "read_file", "run_command", "glob"]);
        let (batch, blocked) = schedule_tool_uses(&uses, true, is_read);
        assert_eq!(ids(&batch), ["id1", "id3"]);
        assert_eq!(ids(&blocked), ["id0", "id2"]);
    }
}

#[cfg(test)]
mod goal_loop_tests {
    use super::TaskExecutor;
    use crate::provider::{
        AiProvider, AiResponse, ContentBlock, Message, ModelInfo, ProviderConfig, Role,
        StreamCallback, ToolDef,
    };
    use crate::task::goal::{new_goal_slot, GoalState};
    use crate::task::TaskEvent;
    use crate::tools::ToolContext;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::Arc;

    /// Provider that counts calls and fails them: the paths under test must
    /// decide without reaching the evaluator.
    struct CountingProvider(Arc<AtomicU32>);

    #[async_trait::async_trait]
    impl AiProvider for CountingProvider {
        async fn chat(
            &self,
            _messages: &[Message],
            _tools: &[ToolDef],
            _config: &ProviderConfig,
            _stream_cb: Option<StreamCallback>,
        ) -> anyhow::Result<AiResponse> {
            self.0.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("the evaluator must not be called")
        }

        fn name(&self) -> &str {
            "counting"
        }

        fn available_models(&self) -> Vec<ModelInfo> {
            Vec::new()
        }
    }

    fn text(role: Role, text: &str) -> Message {
        Message {
            role,
            content: vec![ContentBlock::Text {
                text: text.to_string(),
            }],
        }
    }

    fn harness(
        turns: u32,
    ) -> (
        TaskExecutor,
        ToolContext,
        tokio::sync::mpsc::Receiver<TaskEvent>,
        Arc<AtomicU32>,
    ) {
        let calls = Arc::new(AtomicU32::new(0));
        let config: ProviderConfig = serde_json::from_value(serde_json::json!({
            "api_key": "k", "model": "m", "max_tokens": 10, "temperature": 0.7,
            "base_url": null, "system_prompt": "sys"
        }))
        .unwrap();
        let executor = TaskExecutor::new(Arc::new(CountingProvider(calls.clone())), config);
        let (mut ctx, rx) = ToolContext::new_test(std::env::temp_dir());
        let slot = new_goal_slot();
        *slot.lock().unwrap() = Some(GoalState {
            condition: "ship the release".to_string(),
            turns,
        });
        ctx.goal_state = Some(slot);
        (executor, ctx, rx, calls)
    }

    #[tokio::test]
    async fn blocked_marker_stops_the_loop_and_keeps_the_goal() {
        let (executor, ctx, mut rx, calls) = harness(3);
        // The blocked marker sits next to a completion claim on purpose: the
        // claim must not send the turn to the evaluator.
        let messages = vec![
            text(Role::User, "GOAL MODE"),
            text(Role::Assistant, "Working on it."),
            text(Role::User, "[Goal loop — the goal is still active]"),
            text(
                Role::Assistant,
                "Built and tested. <goal_complete>\n<goal_blocked reason=\"needs the signing key\">",
            ),
        ];

        let directive = executor.goal_continuation(&ctx, &messages).await;
        assert!(
            directive.is_none(),
            "a blocked turn must not re-arm the loop"
        );

        let Ok(TaskEvent::GoalUpdate {
            task_id,
            status,
            condition,
            turns,
            reason,
        }) = rx.try_recv()
        else {
            panic!("expected a goal update");
        };
        assert_eq!(task_id, "test-task");
        assert_eq!(status, "blocked");
        assert_eq!(condition, "ship the release");
        assert_eq!(turns, 3, "a blocked turn is not counted as a forced turn");
        assert_eq!(reason.as_deref(), Some("needs the signing key"));
        assert!(rx.try_recv().is_err(), "exactly one event");

        let goal = ctx.goal_state.as_ref().unwrap().lock().unwrap().clone();
        let goal = goal.expect("the goal stays set after a block");
        assert_eq!(goal.condition, "ship the release");
        assert_eq!(goal.turns, 3);
        assert_eq!(calls.load(Ordering::SeqCst), 0, "no evaluator call");
    }

    #[tokio::test]
    async fn turn_without_a_marker_re_arms_and_counts_the_turn() {
        let (executor, ctx, mut rx, calls) = harness(3);
        let messages = vec![
            text(Role::User, "GOAL MODE"),
            text(Role::Assistant, "Half way there."),
        ];

        let directive = executor
            .goal_continuation(&ctx, &messages)
            .await
            .expect("an unfinished turn re-arms the loop");
        assert!(directive.contains("ship the release"), "{directive}");

        let Ok(TaskEvent::GoalUpdate { status, turns, .. }) = rx.try_recv() else {
            panic!("expected a goal update");
        };
        assert_eq!((status.as_str(), turns), ("continuing", 4));
        let goal = ctx.goal_state.as_ref().unwrap().lock().unwrap().clone();
        assert_eq!(goal.map(|g| g.turns), Some(4));
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn cleared_goal_ends_the_loop_silently() {
        let (executor, ctx, mut rx, calls) = harness(3);
        // What the host does when the user sends a message mid-loop.
        *ctx.goal_state.as_ref().unwrap().lock().unwrap() = None;
        let messages = vec![text(Role::Assistant, "Half way there.")];

        assert!(executor.goal_continuation(&ctx, &messages).await.is_none());
        assert!(
            rx.try_recv().is_err(),
            "no goal event once the goal is gone"
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }
}

#[cfg(test)]
mod mcp_result_tests {
    use super::mcp_result_to_output;
    use crate::tools::ToolAttachment;
    use base64::Engine as _;
    use serde_json::json;

    /// Tracker #54: an image block becomes an attachment, not base64 in the text.
    #[test]
    fn image_blocks_become_attachments_and_is_error_is_kept() {
        let png = [0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 13];
        let b64 = base64::engine::general_purpose::STANDARD.encode(png);
        let out = mcp_result_to_output(&json!({"content": [
            {"type": "text", "text": "tab 3 at 1280x800"},
            {"type": "image", "data": b64, "mimeType": "image/jpeg"}
        ]}));
        assert_eq!(out.content, "tab 3 at 1280x800\n[image attached]");
        assert!(!out.is_error);
        match &out.attachments[..] {
            [ToolAttachment::Image { media_type, data }] => {
                assert_eq!(media_type, "image/png", "sniffed, not the declared type");
                assert_eq!(data.len(), png.len());
            }
            other => panic!("{other:?}"),
        }
        let bad = mcp_result_to_output(
            &json!({"content": [{"type": "text", "text": "no such tab"}], "isError": true}),
        );
        assert!(bad.is_error);
        assert_eq!(bad.content, "no such tab");
        let raw = mcp_result_to_output(&json!({"label": "x"}));
        assert_eq!(raw.content, r#"{"label":"x"}"#);
    }
}

#[cfg(test)]
mod builtin_coerce_tests {
    use super::coerce_builtin_arguments;
    use serde_json::json;

    /// Tracker #56: read_history must accept 660, 660.0 and "660".
    #[test]
    fn integer_params_accept_floats_and_strings() {
        for slot in [json!(660), json!(660.0), json!("660")] {
            let out = coerce_builtin_arguments(
                "read_history",
                json!({ "generation": "1", "slot": slot }),
            );
            assert_eq!(out["generation"].as_i64(), Some(1), "{out}");
            assert_eq!(out["slot"].as_i64(), Some(660), "{out}");
        }
        let frac = coerce_builtin_arguments("read_history", json!({ "slot": 6.5 }));
        assert!(frac["slot"].as_i64().is_none(), "fractions are not rounded");
        let path = coerce_builtin_arguments("read_file", json!({ "path": "42", "offset": 10.0 }));
        assert_eq!(path["path"], "42", "string params stay strings");
        assert_eq!(path["offset"].as_u64(), Some(10));
        let unknown = coerce_builtin_arguments("no_such_tool", json!({ "x": "1" }));
        assert_eq!(unknown["x"], "1");
    }
}

#[cfg(test)]
mod mcp_coerce_tests {
    use super::{coerce_mcp_arguments, validate_mcp_arguments, ToolDef};
    use serde_json::json;

    fn defs() -> Vec<ToolDef> {
        vec![ToolDef {
            name: "list-deployments".into(),
            description: String::new(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "projectId": { "type": "string" },
                    "limit": { "type": "integer", "minimum": 1 },
                    "ratio": { "type": "number" },
                    "staged": { "type": "boolean" },
                    "types": { "type": "array", "items": { "type": "string" } },
                    "limits": { "type": "object" },
                    "timeout": { "anyOf": [{ "type": "integer" }, { "type": "null" }] },
                    "status": { "enum": ["SUCCESS", "FAILED"] },
                    "label": { "type": ["string", "null"] }
                },
                "required": ["projectId"]
            }),
        }]
    }

    #[test]
    fn stringified_arguments_take_their_declared_type() {
        // Tracker #11: `limit: "4"` and `types: "[...]"` were rejected by the server.
        let out = coerce_mcp_arguments(
            "list-deployments",
            json!({
                "projectId": "129",
                "limit": "4",
                "ratio": "0.5",
                "staged": "true",
                "types": "[\"deploy\", \"build\"]",
                "limits": "{\"vCPUs\": 2}",
                "timeout": "null"
            }),
            &defs(),
        );
        assert_eq!(
            out,
            json!({
                "projectId": "129",
                "limit": 4,
                "ratio": 0.5,
                "staged": true,
                "types": ["deploy", "build"],
                "limits": { "vCPUs": 2 },
                "timeout": null
            })
        );
        assert!(validate_mcp_arguments("list-deployments", &out, &defs()).is_ok());
    }

    #[test]
    fn values_that_are_already_right_or_unparseable_are_left_alone() {
        let input = json!({
            "projectId": "42",
            "limit": 4,
            "types": ["deploy"],
            "staged": "yes",
            "ratio": "fast",
            "status": "SUCCESS",
            "label": "7",
            "timeout": "30"
        });
        let out = coerce_mcp_arguments("list-deployments", input, &defs());
        assert_eq!(
            out["projectId"],
            json!("42"),
            "string params keep digit strings"
        );
        assert_eq!(out["limit"], json!(4));
        assert_eq!(out["types"], json!(["deploy"]));
        assert_eq!(out["staged"], json!("yes"));
        assert_eq!(out["ratio"], json!("fast"));
        assert_eq!(out["status"], json!("SUCCESS"));
        assert_eq!(out["label"], json!("7"), "string is an accepted type");
        assert_eq!(out["timeout"], json!(30));
    }

    #[test]
    fn unknown_tools_and_non_object_arguments_pass_through() {
        let args = json!({ "limit": "4" });
        assert_eq!(coerce_mcp_arguments("other", args.clone(), &defs()), args);
        assert_eq!(
            coerce_mcp_arguments("list-deployments", json!(null), &defs()),
            json!(null)
        );
    }
}
