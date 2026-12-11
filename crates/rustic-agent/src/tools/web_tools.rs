//! `web_search` and `web_fetch` tool definitions and client-side executors.
//!
//! Claude/Gemini/GPT-5 can replace `web_search` with server-side search; when
//! the turn's plan is client-side, the call lands here and walks the user's
//! ordered provider chain (Perplexity / Tavily / Brave / an MCP tool).

use crate::config::{ToolConfig, WebSearchPlan, WebSearchProviderKind, WebSearchProviderSlot};
use crate::provider::{AiProvider, ContentBlock, Message, ProviderConfig, Role, ToolDef};
use crate::tools::{reject_removed_batch, ToolContext, ToolOutput};
use anyhow::Result;
use serde_json::{json, Value};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;

/// `offer_web_search` is decided per turn by the executor (native plan,
/// client chain, or FreeBuff's own web access); `web_fetch` follows config.
pub fn definitions_for(config: &ToolConfig, offer_web_search: bool) -> Vec<ToolDef> {
    let mut defs = Vec::new();

    if offer_web_search {
        defs.push(ToolDef {
            name: "web_search".to_string(),
            description:
                "Search the web for up-to-date information. Returns a list of results with \
                title, URL, and snippet. Use this when the user asks about recent events, \
                current documentation, or anything that may have changed since your knowledge \
                cutoff. Prefer focused queries; the search backend returns at most 10 results. \
                To run several searches, emit several web_search calls in the same response — \
                they run in parallel."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "The search query — phrase as a natural sentence or a set of keywords."
                    }
                },
                "required": ["query"]
            }),
        });
    }

    if config.web_fetch.enabled {
        defs.push(ToolDef {
            name: "web_fetch".to_string(),
            description:
                "Fetch a URL and return a short, prompt-focused summary of its content. Use \
                this to read documentation pages, blog posts, API references, or anything \
                where a search snippet isn't enough. The URL is downloaded, converted to \
                markdown, and summarized with a small model — do NOT rely on it for exact \
                quotes or byte-level content. Public HTTPS URLs only. To fetch several URLs, \
                emit several web_fetch calls in the same response — they run in parallel."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "url": {
                        "type": "string",
                        "description": "Absolute HTTPS URL to fetch."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Optional natural-language hint for what to extract from the page."
                    }
                },
                "required": ["url"]
            }),
        });
    }

    defs
}

pub async fn execute(
    name: &str,
    _tool_use_id: &str,
    params: Value,
    context: &ToolContext,
) -> Result<ToolOutput> {
    match name {
        "web_search" => run_web_search_dispatch(params, context).await,
        "web_fetch" => run_web_fetch_dispatch(params, context).await,
        _ => Ok(ToolOutput {
            content: format!("Unknown web tool: {}", name),
            is_error: true,
            attachments: Vec::new(),
        }),
    }
}

async fn run_web_search_dispatch(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    if let Some(rejection) = reject_removed_batch(&params, "queries", "web_search") {
        return Ok(rejection);
    }
    run_web_search_one(params, context).await
}

async fn run_web_fetch_dispatch(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    if let Some(rejection) = reject_removed_batch(&params, "fetches", "web_fetch") {
        return Ok(rejection);
    }
    run_web_fetch_one(params, context).await
}

async fn run_web_search_one(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    let query = match params.get("query").and_then(|v| v.as_str()) {
        Some(q) if !q.trim().is_empty() => q.trim().to_string(),
        _ => {
            return Ok(ToolOutput {
                content: "web_search requires a non-empty `query` parameter.".to_string(),
                is_error: true,
                attachments: Vec::new(),
            });
        }
    };

    let available: std::collections::HashSet<&str> = context
        .mcp_tool_defs
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    // Native search never reaches this executor (it runs inside the model),
    // so the client chain is resolved as if the provider had none.
    let chain = match context
        .tool_config
        .web_search
        .plan(false, |t| available.contains(t))
    {
        WebSearchPlan::Client(chain) => chain,
        WebSearchPlan::Off(why) => {
            return Ok(ToolOutput {
                content: format!("web_search is unavailable: {}.", why),
                is_error: true,
                attachments: Vec::new(),
            });
        }
        WebSearchPlan::Native => Vec::new(),
    };

    let mut failures: Vec<String> = Vec::new();
    for slot in &chain {
        match run_slot(slot, &query, context).await {
            Ok(body) => {
                let mut out = format!(
                    "Web search results for \"{}\" (via {}):\n",
                    query,
                    slot_label(slot)
                );
                if !failures.is_empty() {
                    out.push_str(&format!("(Fell back after: {}.)\n", failures.join("; ")));
                }
                out.push_str(&body);
                return Ok(ToolOutput {
                    content: out,
                    is_error: false,
                    attachments: Vec::new(),
                });
            }
            Err(e) => failures.push(format!("{} failed: {}", slot_label(slot), e)),
        }
    }
    Ok(ToolOutput {
        content: format!(
            "web_search failed on every configured provider: {}",
            failures.join("; ")
        ),
        is_error: true,
        attachments: Vec::new(),
    })
}

/// Display name for a slot, including the MCP tool name when relevant.
fn slot_label(slot: &WebSearchProviderSlot) -> String {
    match slot.kind {
        WebSearchProviderKind::McpTool => format!("MCP tool `{}`", slot.mcp_tool.trim()),
        k => k.label().to_string(),
    }
}

/// One search hit, normalised across backends.
struct Hit {
    title: String,
    url: String,
    snippet: String,
}

const SEARCH_TIMEOUT_SECS: u64 = 30;
const MAX_MCP_SEARCH_CHARS: usize = 20_000;

/// Run one provider; `Err` carries a short reason so the chain can fall through.
async fn run_slot(
    slot: &WebSearchProviderSlot,
    query: &str,
    context: &ToolContext,
) -> std::result::Result<String, String> {
    let key = slot.api_key.trim();
    let hits = match slot.kind {
        WebSearchProviderKind::Perplexity => search_perplexity(query, key).await?,
        WebSearchProviderKind::Tavily => search_tavily(query, key).await?,
        WebSearchProviderKind::Brave => search_brave(query, key).await?,
        WebSearchProviderKind::McpTool => return search_mcp_tool(slot, query, context).await,
        WebSearchProviderKind::Native => return Err("runs inside the model".to_string()),
    };
    Ok(format_hits(query, &hits))
}

/// Render hits as the numbered list every backend shares.
fn format_hits(query: &str, hits: &[Hit]) -> String {
    if hits.is_empty() {
        return format!("No results for \"{}\".\n", query);
    }
    let mut out = String::new();
    for (i, h) in hits.iter().take(10).enumerate() {
        let title = if h.title.is_empty() {
            "(untitled)"
        } else {
            &h.title
        };
        out.push_str(&format!(
            "\n{}. {} — {}\n   {}\n",
            i + 1,
            title,
            h.url,
            truncate(&h.snippet, 280)
        ));
    }
    out
}

/// Shared HTTP client with a bounded timeout for search backends.
fn search_client() -> std::result::Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(SEARCH_TIMEOUT_SECS))
        .build()
        .map_err(|e| e.to_string())
}

/// Turn a non-2xx response into a short fallback reason.
fn http_failure(status: reqwest::StatusCode, body: &str) -> String {
    let hint = match status.as_u16() {
        401 | 403 => " (API key rejected)",
        429 => " (rate limited)",
        _ => "",
    };
    format!("HTTP {}{}: {}", status.as_u16(), hint, truncate(body, 300))
}

/// Pull `results[]` entries into hits using the given field names.
fn hits_from(results: &[Value], title: &str, url: &str, snippet: &str) -> Vec<Hit> {
    results
        .iter()
        .map(|r| Hit {
            title: r
                .get(title)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            url: r
                .get(url)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
            snippet: r
                .get(snippet)
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string(),
        })
        .collect()
}

/// Perplexity Search API: ranked results (no generated answer).
async fn search_perplexity(query: &str, api_key: &str) -> std::result::Result<Vec<Hit>, String> {
    let resp = search_client()?
        .post("https://api.perplexity.ai/search")
        .bearer_auth(api_key)
        .json(&json!({ "query": query, "max_results": 10 }))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(http_failure(status, &text));
    }
    let data: Value = serde_json::from_str(&text).map_err(|e| format!("bad JSON: {}", e))?;
    let results = data
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(hits_from(&results, "title", "url", "snippet"))
}

async fn search_tavily(query: &str, api_key: &str) -> std::result::Result<Vec<Hit>, String> {
    let body = json!({
        "api_key": api_key,
        "query": query,
        "max_results": 10,
        "search_depth": "basic",
        "include_answer": false,
        "include_raw_content": false,
    });
    let resp = search_client()?
        .post("https://api.tavily.com/search")
        .json(&body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(http_failure(status, &text));
    }
    let data: Value = serde_json::from_str(&text).map_err(|e| format!("bad JSON: {}", e))?;
    let results = data
        .get("results")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(hits_from(&results, "title", "url", "content"))
}

async fn search_brave(query: &str, api_key: &str) -> std::result::Result<Vec<Hit>, String> {
    let resp = search_client()?
        .get("https://api.search.brave.com/res/v1/web/search")
        .query(&[("q", query), ("count", "10")])
        .header("Accept", "application/json")
        .header("X-Subscription-Token", api_key)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(http_failure(status, &text));
    }
    let data: Value = serde_json::from_str(&text).map_err(|e| format!("bad JSON: {}", e))?;
    let results = data
        .get("web")
        .and_then(|w| w.get("results"))
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(hits_from(&results, "title", "url", "description"))
}

/// Forward the query to the configured MCP tool as `{ "query": ... }`.
async fn search_mcp_tool(
    slot: &WebSearchProviderSlot,
    query: &str,
    context: &ToolContext,
) -> std::result::Result<String, String> {
    let Some(mgr) = context.mcp_manager.as_ref() else {
        return Err("no MCP manager on this host".to_string());
    };
    let out = crate::task::executor::call_mcp_tool(
        mgr,
        slot.mcp_tool.trim(),
        json!({ "query": query }),
        &context.mcp_tool_defs,
        &context.project_root,
        None,
    )
    .await;
    if out.is_error {
        return Err(truncate(&out.content, 300));
    }
    Ok(format!("\n{}\n", mcp_result_text(&out.content)))
}

/// Prefer the text parts of an MCP `content` array over raw JSON.
fn mcp_result_text(raw: &str) -> String {
    let text = serde_json::from_str::<Value>(raw)
        .ok()
        .and_then(|v| {
            v.get("content").and_then(|c| c.as_array()).map(|parts| {
                parts
                    .iter()
                    .filter_map(|p| p.get("text").and_then(|t| t.as_str()))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        })
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| raw.to_string());
    truncate(&text, MAX_MCP_SEARCH_CHARS)
}

const MAX_FETCH_BYTES: usize = 10 * 1024 * 1024;
const MAX_MARKDOWN_CHARS: usize = 100_000;
/// 60 s keeps us below the executor's stall watchdog on a hanging host.
const FETCH_TIMEOUT_SECS: u64 = 60;

async fn run_web_fetch_one(params: Value, context: &ToolContext) -> Result<ToolOutput> {
    let url_str = match params.get("url").and_then(|v| v.as_str()) {
        Some(u) if !u.trim().is_empty() => u.trim().to_string(),
        _ => {
            return Ok(ToolOutput {
                content: "web_fetch requires a non-empty `url` parameter.".to_string(),
                is_error: true,
                attachments: Vec::new(),
            });
        }
    };

    let prompt_hint = params
        .get("prompt")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    if !context.tool_config.web_fetch.enabled {
        return Ok(ToolOutput {
            content: "web_fetch is disabled. Enable it in Settings → Tools.".to_string(),
            is_error: true,
            attachments: Vec::new(),
        });
    }

    let final_resp = match send_checked(&url_str, FETCH_TIMEOUT_SECS).await {
        Ok(resp) => resp,
        Err(msg) => {
            return Ok(ToolOutput {
                content: format!("web_fetch {}", msg),
                is_error: true,
                attachments: Vec::new(),
            });
        }
    };

    let final_url = final_resp.url().to_string();

    // Reject oversized bodies before buffering: check the declared length
    // first, then read incrementally and abort as soon as the cap is exceeded
    // (never holding more than MAX_FETCH_BYTES in memory).
    if let Some(len) = final_resp.content_length() {
        if len as usize > MAX_FETCH_BYTES {
            return Ok(ToolOutput {
                content: format!(
                    "web_fetch body too large ({} bytes declared, cap {}). Refine the URL or use a direct API.",
                    len, MAX_FETCH_BYTES
                ),
                is_error: true,
                attachments: Vec::new(),
            });
        }
    }
    let mut resp = final_resp;
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        match resp.chunk().await {
            Ok(Some(chunk)) => {
                if bytes.len() + chunk.len() > MAX_FETCH_BYTES {
                    return Ok(ToolOutput {
                        content: format!(
                            "web_fetch body too large (over {} byte cap). Refine the URL or use a direct API.",
                            MAX_FETCH_BYTES
                        ),
                        is_error: true,
                        attachments: Vec::new(),
                    });
                }
                bytes.extend_from_slice(&chunk);
            }
            Ok(None) => break,
            Err(e) => {
                return Ok(ToolOutput {
                    content: format!("web_fetch could not read body: {}", e),
                    is_error: true,
                    attachments: Vec::new(),
                });
            }
        }
    }

    let body_text = String::from_utf8_lossy(&bytes).to_string();

    let mut markdown = strip_html(&body_text);
    if markdown.len() > MAX_MARKDOWN_CHARS {
        let mut cut = MAX_MARKDOWN_CHARS;
        while cut > 0 && !markdown.is_char_boundary(cut) {
            cut -= 1;
        }
        markdown.truncate(cut);
        markdown.push_str("\n\n[... content truncated at 100K chars]");
    }

    let summary = summarize_page(&final_url, &markdown, prompt_hint.as_deref(), context).await;
    let header = format!(
        "Fetched {} ({} bytes, {} chars after HTML strip).\n\n",
        final_url,
        bytes.len(),
        markdown.len()
    );
    match summary {
        Some(text) => Ok(ToolOutput {
            content: format!("{}{}", header, text),
            is_error: false,
            attachments: Vec::new(),
        }),
        None => Ok(ToolOutput {
            content: format!("{}{}", header, markdown),
            is_error: false,
            attachments: Vec::new(),
        }),
    }
}

/// Summarize fetched markdown via a cheap sibling model. Returns `None` to fall
/// back to raw markdown when no suitable provider is available.
async fn summarize_page(
    url: &str,
    markdown: &str,
    prompt_hint: Option<&str>,
    context: &ToolContext,
) -> Option<String> {
    let parent = context.parent_provider_config.as_ref()?;

    let small_model = small_model_for(&parent.model);
    let provider: Arc<dyn AiProvider> = if small_model.starts_with("claude-") {
        Arc::new(crate::provider::claude::ClaudeProvider::new())
    } else if small_model.starts_with("gemini-") {
        Arc::new(crate::provider::gemini::GeminiProvider::new())
    } else if small_model.starts_with("gpt-")
        || small_model.starts_with("chatgpt-")
        || (small_model.starts_with('o')
            && small_model
                .chars()
                .nth(1)
                .is_some_and(|c| c.is_ascii_digit()))
    {
        Arc::new(crate::provider::openai::OpenAiProvider::new())
    } else {
        // Unknown/custom model — route via compatible; requires parent's base_url.
        parent.base_url.as_ref()?;
        Arc::new(crate::provider::compatible::CompatibleProvider::new(
            "Compatible".to_string(),
        ))
    };

    let system = "You summarize a single web page for an AI coding agent. \
        Output a clean, compact markdown distillation: preserve headings, code \
        blocks, CLI flags, and URLs referenced in the page. Omit navigation, \
        ads, cookie notices, footers, and share-widget text. If a user hint is \
        given, bias the summary toward answering it. Aim for 200–800 words.";

    let hint_line = prompt_hint
        .map(|h| format!("User hint: {}\n\n", h))
        .unwrap_or_default();
    let user_prompt = format!(
        "{}URL: {}\n\nPage content (already HTML-stripped; may contain noise):\n\n{}",
        hint_line, url, markdown
    );

    let sum_config = ProviderConfig {
        api_key: parent.api_key.clone(),
        model: small_model,
        max_tokens: 4096,
        temperature: 0.0,
        base_url: parent.base_url.clone(),
        system_prompt: Some(system.to_string()),
        thinking_budget: 0,
        context_window: 0,
        condense_threshold: 0,
        web_search_enabled: false,
        web_fetch_enabled: false,
        supports_temperature: parent.supports_temperature,
        supports_reasoning_effort: parent.supports_reasoning_effort,
        supports_adaptive_thinking: parent.supports_adaptive_thinking,
        cancel_token: context.cancel_token.clone(),
        custom_input_cost: parent.custom_input_cost,
        custom_output_cost: parent.custom_output_cost,
        custom_cache_read_cost: parent.custom_cache_read_cost,
        custom_cache_write_cost: parent.custom_cache_write_cost,
        // Internal summarizer uses its own small model; don't inherit the
        // parent's per-model provider allow-list (it may not serve this model).
        allowed_providers: None,
        request_overrides: parent.request_overrides.clone(),
    };

    let messages = vec![Message {
        role: Role::User,
        content: vec![ContentBlock::Text { text: user_prompt }],
    }];

    let resp = provider
        .chat(&messages, &[], &sum_config, None)
        .await
        .ok()?;

    let text: String = resp
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

fn small_model_for(model: &str) -> String {
    let m = model.to_lowercase();
    if m.contains("claude") {
        return "claude-haiku-4-5-20251001".to_string();
    }
    if m.starts_with("gpt-")
        || m.starts_with("chatgpt-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
    {
        return "gpt-4o-mini".to_string();
    }
    if m.starts_with("gemini") {
        return "gemini-2.5-flash-lite".to_string();
    }
    model.to_string()
}

/// GET `raw_url` over https with every hop vetted against private and reserved
/// addresses and pinned to the address that was vetted (so DNS cannot answer
/// differently between the check and the connect). Returns the first
/// successful response, or the reason the request was refused or failed.
pub(crate) async fn send_checked(
    raw_url: &str,
    timeout_secs: u64,
) -> std::result::Result<reqwest::Response, String> {
    let mut current_url = normalize_url(raw_url).map_err(|msg| format!("rejected URL: {}", msg))?;
    for _hop in 0..10 {
        let pinned_ip = resolve_and_check(&current_url)
            .await
            .map_err(|msg| format!("rejected URL {}: {}", current_url, msg))?;
        let host_for_pin = host_of(&current_url)
            .ok_or_else(|| format!("could not parse host from {}", current_url))?;
        let port = if current_url.starts_with("https://") {
            443
        } else {
            80
        };
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(timeout_secs))
            .redirect(reqwest::redirect::Policy::none())
            .resolve(&host_for_pin, SocketAddr::new(pinned_ip, port))
            .user_agent("Rustic/0.1 (+https://github.com/avijitbhuin21/Rustic)")
            .build()
            .map_err(|e| format!("request failed: {}", e))?;
        let resp = client
            .get(&current_url)
            .send()
            .await
            .map_err(|e| format!("request failed: {}", e))?;

        let status = resp.status();
        if status.is_redirection() {
            let location = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    format!(
                        "got redirect status {} with no Location header from {}",
                        status, current_url
                    )
                })?;
            let next = resolve_redirect(&current_url, location).ok_or_else(|| {
                format!(
                    "got redirect with un-resolvable Location {} from {}",
                    location, current_url
                )
            })?;
            current_url = normalize_url(&next)
                .map_err(|msg| format!("refused redirect to {}: {}", next, msg))?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("got HTTP {} from {}", status, current_url));
        }
        return Ok(resp);
    }
    Err(format!("refused: too many redirects from {}", raw_url))
}

/// Fetch UTF-8 text from a public URL through [`send_checked`], reading at most `max_bytes`.
pub(crate) async fn fetch_public_text(
    url: &str,
    max_bytes: usize,
    timeout_secs: u64,
) -> std::result::Result<String, String> {
    let mut resp = send_checked(url, timeout_secs).await?;
    let too_large = || format!("content too large (cap {} bytes)", max_bytes);
    if resp
        .content_length()
        .is_some_and(|len| len as usize > max_bytes)
    {
        return Err(too_large());
    }
    let mut bytes: Vec<u8> = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("could not read body: {}", e))?
    {
        if bytes.len() + chunk.len() > max_bytes {
            return Err(too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    String::from_utf8(bytes).map_err(|_| "content is not valid UTF-8 text".to_string())
}

/// Require https scheme, reject localhost and private-range IP literals (SSRF hardening).
fn normalize_url(raw: &str) -> std::result::Result<String, String> {
    if raw.len() > 2000 {
        return Err("URL exceeds 2000 chars".to_string());
    }
    let lowered = raw.to_ascii_lowercase();
    let upgraded = if let Some(rest) = lowered.strip_prefix("http://") {
        format!("https://{}", rest)
    } else if lowered.starts_with("https://") {
        raw.to_string()
    } else {
        return Err("URL must start with http:// or https://".to_string());
    };

    // Single canonical host parser (also used by the redirect-hop SSRF gate in
    // resolve_and_check) — strips userinfo, port, and IPv6 brackets.
    let host_lc = match host_of(&upgraded) {
        Some(h) => h.to_ascii_lowercase(),
        None => return Err("URL has no host".to_string()),
    };

    if matches!(host_lc.as_str(), "localhost") {
        return Err("refusing to fetch localhost".to_string());
    }

    if let Some(reason) = ip_literal_is_private(&host_lc) {
        return Err(format!("refusing to fetch {}: {}", host_lc, reason));
    }

    Ok(upgraded)
}

/// Returns `Some(reason)` if `host` is an IP literal in a private/reserved range.
fn ip_literal_is_private(host: &str) -> Option<&'static str> {
    let candidate = host.trim_start_matches('[').trim_end_matches(']');
    let parsed: IpAddr = candidate.parse().ok()?;
    ip_addr_is_private(&parsed)
}

fn ip_addr_is_private(addr: &IpAddr) -> Option<&'static str> {
    use std::net::{Ipv4Addr, Ipv6Addr};
    match addr {
        IpAddr::V4(v4) => {
            if *v4 == Ipv4Addr::UNSPECIFIED {
                return Some("unspecified address");
            }
            if v4.is_loopback() {
                return Some("loopback");
            }
            if v4.is_link_local() {
                return Some("link-local");
            }
            if v4.is_private() {
                return Some("RFC1918 private");
            }
            let octets = v4.octets();
            if octets[0] == 100 && (octets[1] >= 64 && octets[1] <= 127) {
                return Some("CGNAT");
            }
            if v4.is_broadcast() {
                return Some("broadcast");
            }
            // 192.0.0.0/24 — IETF protocol assignments (RFC 6890).
            if octets[0] == 192 && octets[1] == 0 && octets[2] == 0 {
                return Some("IETF protocol assignments");
            }
            // 198.18.0.0/15 — network benchmarking (RFC 2544).
            if octets[0] == 198 && (octets[1] == 18 || octets[1] == 19) {
                return Some("benchmarking range");
            }
            // 240.0.0.0/4 — reserved for future use (RFC 1112).
            if octets[0] >= 240 {
                return Some("reserved (240.0.0.0/4)");
            }
            // Explicit check for cloud metadata endpoint (also link-local, but be clear).
            if octets == [169, 254, 169, 254] {
                return Some("cloud metadata");
            }
            None
        }
        IpAddr::V6(v6) => {
            if *v6 == Ipv6Addr::UNSPECIFIED {
                return Some("unspecified address");
            }
            if v6.is_loopback() {
                return Some("loopback");
            }
            let segs = v6.segments();
            if (segs[0] & 0xfe00) == 0xfc00 {
                return Some("unique-local");
            }
            if (segs[0] & 0xffc0) == 0xfe80 {
                return Some("link-local");
            }
            // NAT64 well-known prefix 64:ff9b::/96 (RFC 6052): the last 32 bits
            // embed an IPv4 address — vet it like a direct IPv4 target.
            if segs[0] == 0x0064 && segs[1] == 0xff9b && segs[2..6] == [0, 0, 0, 0] {
                let embedded = std::net::Ipv4Addr::new(
                    (segs[6] >> 8) as u8,
                    (segs[6] & 0xff) as u8,
                    (segs[7] >> 8) as u8,
                    (segs[7] & 0xff) as u8,
                );
                return ip_addr_is_private(&IpAddr::V4(embedded))
                    .map(|_| "NAT64-embedded private address");
            }
            if let Some(mapped) = v6.to_ipv4() {
                return ip_addr_is_private(&IpAddr::V4(mapped));
            }
            None
        }
    }
}

/// Host of `url` exactly as the HTTP client will see it. Parsed with the URL
/// parser reqwest itself uses, so a URL cannot name one host to the SSRF
/// checks and another on the wire (backslashes in the authority, userinfo
/// tricks, hex or decimal IPv4 forms). IPv6 brackets are stripped.
fn host_of(url: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() {
        None
    } else {
        Some(host.to_string())
    }
}

/// Resolve `url`'s host, verify every address is public (SSRF gate), return first IP for pinning.
async fn resolve_and_check(url: &str) -> std::result::Result<IpAddr, String> {
    let host = host_of(url).ok_or_else(|| "URL has no host".to_string())?;

    let lookup_target = format!("{}:80", host);
    let addrs = tokio::net::lookup_host(lookup_target)
        .await
        .map_err(|e| format!("DNS lookup failed for {}: {}", host, e))?;

    let mut chosen: Option<IpAddr> = None;
    for sa in addrs {
        let ip = sa.ip();
        if let Some(reason) = ip_addr_is_private(&ip) {
            return Err(format!("host {} resolves to {} ({})", host, ip, reason));
        }
        if chosen.is_none() {
            chosen = Some(ip);
        }
    }
    chosen.ok_or_else(|| format!("DNS returned no addresses for {}", host))
}

fn resolve_redirect(current: &str, location: &str) -> Option<String> {
    let loc = location.trim();
    if loc.is_empty() {
        return None;
    }
    if loc.starts_with("http://") || loc.starts_with("https://") {
        return Some(loc.to_string());
    }
    // Strip query/fragment from current to get the path base.
    let scheme_end = current.find("://")? + 3;
    let after_scheme = &current[scheme_end..];
    let path_start = after_scheme.find('/').map(|i| scheme_end + i);
    let scheme_and_host = match path_start {
        Some(i) => &current[..i],
        None => current,
    };
    if loc.starts_with('/') {
        return Some(format!("{}{}", scheme_and_host, loc));
    }
    let cur_path = match path_start {
        Some(i) => &current[i..],
        None => "/",
    };
    let cur_path = cur_path.split('?').next().unwrap_or(cur_path);
    let cur_path = cur_path.split('#').next().unwrap_or(cur_path);
    let dir_end = cur_path.rfind('/').map(|i| i + 1).unwrap_or(0);
    Some(format!(
        "{}{}{}",
        scheme_and_host,
        &cur_path[..dir_end],
        loc
    ))
}

/// Strip HTML tags, drop `<script>`/`<style>` blocks, decode common entities,
/// collapse whitespace — sufficient for prompt-grade summarization.
fn strip_html(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    // Lowercase ONCE up front for case-insensitive tag search. ASCII lowering
    // preserves byte lengths, so indices into `lower` align with `html` —
    // re-lowering the remainder on every iteration was O(n²) on script-heavy pages.
    let lower = html.to_ascii_lowercase();
    let mut pos = 0;
    loop {
        let lower_rest = &lower[pos..];
        let script = lower_rest.find("<script");
        let style = lower_rest.find("<style");
        let start = match (script, style) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        };
        match start {
            None => {
                out.push_str(&html[pos..]);
                break;
            }
            Some(s) => {
                out.push_str(&html[pos..pos + s]);
                // Find matching close tag (case-insensitive)
                let lower_tail = &lower[pos + s..];
                let close = lower_tail
                    .find("</script>")
                    .or_else(|| lower_tail.find("</style>"));
                match close {
                    None => break,
                    Some(c) => {
                        let advance = c + 9; // +9 = len of "</script>" or "</style>"
                        if pos + s + advance >= html.len() {
                            break;
                        }
                        pos += s + advance;
                    }
                }
            }
        }
    }

    let mut text = String::with_capacity(out.len());
    let mut in_tag = false;
    for ch in out.chars() {
        match (ch, in_tag) {
            ('<', _) => in_tag = true,
            ('>', true) => in_tag = false,
            (_, true) => {}
            (c, false) => text.push(c),
        }
    }

    let text = text
        .replace("&nbsp;", " ")
        .replace("&amp;", "&")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'");

    let mut collapsed = String::with_capacity(text.len());
    let mut last_was_ws = false;
    let mut blank_lines: u32 = 0;
    for ch in text.chars() {
        if ch == '\n' {
            blank_lines += 1;
            if blank_lines <= 2 {
                collapsed.push('\n');
            }
            last_was_ws = true;
        } else if ch.is_whitespace() {
            if !last_was_ws {
                collapsed.push(' ');
            }
            last_was_ws = true;
        } else {
            collapsed.push(ch);
            last_was_ws = false;
            blank_lines = 0;
        }
    }
    collapsed.trim().to_string()
}

fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let end = s.char_indices().nth(max).map(|(i, _)| i).unwrap_or(s.len());
    format!("{}…", &s[..end])
}

#[cfg(test)]
mod url_guard_tests {
    use super::{host_of, normalize_url};

    #[test]
    fn host_is_the_one_the_http_client_connects_to() {
        for (url, host) in [
            ("https://example.com/a?b#c", "example.com"),
            ("https://user:pw@example.com:8443/", "example.com"),
            ("https://[2001:db8::1]:443/", "2001:db8::1"),
            // A backslash ends the authority, so the host is the part before it.
            ("https://127.0.0.1\\@example.com/", "127.0.0.1"),
            ("https://127.0.0.1\\.example.com/", "127.0.0.1"),
            // Numeric IPv4 spellings are the address they denote.
            ("https://2130706433/", "127.0.0.1"),
            ("https://0x7f.1/", "127.0.0.1"),
            ("https://EXAMPLE.com/", "example.com"),
        ] {
            assert_eq!(host_of(url).as_deref(), Some(host), "{url}");
        }
        assert_eq!(host_of("ftp://example.com/"), None);
        assert_eq!(host_of("not a url"), None);
    }

    #[test]
    fn private_targets_are_refused_however_they_are_written() {
        for url in [
            "https://localhost/",
            "http://127.0.0.1/",
            "https://127.0.0.1\\@example.com/",
            "https://example.com\\@127.0.0.1/..\\..@10.0.0.1/",
            "https://2130706433/",
            "https://0x7f.0.0.1/",
            "https://[::1]/",
            "https://169.254.169.254/latest/meta-data/",
            "https://192.168.1.1/",
            "file:///etc/passwd",
        ] {
            let checked = normalize_url(url);
            // The second form's host really is example.com; everything else must be refused.
            if url.starts_with("https://example.com\\") {
                assert!(checked.is_ok(), "{url}: {checked:?}");
            } else {
                assert!(checked.is_err(), "{url} must be refused, got {checked:?}");
            }
        }
        assert!(normalize_url("https://example.com/path").is_ok());
    }
}
