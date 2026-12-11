use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Per-model flags to suppress request fields that some providers reject with 400.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelCapabilities {
    /// When false, omits `temperature` from the request.
    #[serde(default = "default_true")]
    pub supports_temperature: bool,
    /// When false, omits thinking/reasoning params even if `thinking_budget > 0`.
    #[serde(default = "default_true")]
    pub supports_reasoning_effort: bool,
    /// When true, uses adaptive thinking API (Claude 4.6+). When false, uses manual budget_tokens.
    #[serde(default)]
    pub supports_adaptive_thinking: bool,
    /// Context window the user registered for this model id. `0` means unset —
    /// resolution falls through to the static registry. This is what makes a
    /// hand-registered 1M-context model actually run with 1M instead of the
    /// registry's family default.
    #[serde(default)]
    pub context_window: u32,
    /// Max output tokens the user registered for this model id. `0` = unset.
    #[serde(default)]
    pub max_output_tokens: u32,
    /// Fine-grained per-parameter request overrides (send / omit / value) so a
    /// newly released model with a different parameter surface works without
    /// a code change.
    #[serde(default)]
    pub request_params: RequestParamOverrides,
}

impl Default for ModelCapabilities {
    fn default() -> Self {
        Self {
            supports_temperature: true,
            supports_reasoning_effort: true,
            supports_adaptive_thinking: false,
            context_window: 0,
            max_output_tokens: 0,
            request_params: RequestParamOverrides::default(),
        }
    }
}

/// Tri-state override for one request parameter: leave the adapter's default
/// (`Auto`), force a value (`Send`), or strip the field (`Omit`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum ParamOverride {
    #[default]
    Auto,
    Send {
        value: serde_json::Value,
    },
    Omit,
}

impl ParamOverride {
    pub fn is_auto(&self) -> bool {
        matches!(self, ParamOverride::Auto)
    }
}

/// Which JSON key carries the output-token cap on OpenAI-style bodies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum MaxTokensKey {
    #[default]
    Auto,
    MaxTokens,
    MaxCompletionTokens,
    Omit,
}

/// Per-model request-body overrides applied by every adapter right before the
/// HTTP send. Logical names are mapped to each provider's wire keys.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub struct RequestParamOverrides {
    #[serde(default)]
    pub max_tokens_key: MaxTokensKey,
    #[serde(default)]
    pub max_tokens: ParamOverride,
    #[serde(default)]
    pub temperature: ParamOverride,
    #[serde(default)]
    pub top_p: ParamOverride,
    #[serde(default)]
    pub reasoning_effort: ParamOverride,
    #[serde(default)]
    pub thinking_budget: ParamOverride,
    #[serde(default)]
    pub parallel_tool_calls: ParamOverride,
    #[serde(default)]
    pub tool_choice: ParamOverride,
    #[serde(default)]
    pub stop: ParamOverride,
    /// Free-form JSON object deep-merged into the request body last.
    #[serde(default)]
    pub extra_body: Option<serde_json::Value>,
    /// Parameter names (logical or literal dotted body paths) to strip. Filled
    /// automatically when a provider answers 400 "Unsupported parameter: X".
    #[serde(default)]
    pub omit_params: Vec<String>,
}

impl RequestParamOverrides {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum ProviderType {
    Claude,
    OpenAi,
    Gemini,
    Compatible,
    OpenRouter,
    /// FreeBuff (codebuff) — native provider talking directly to codebuff.com,
    /// reading the auth token from the local `freebuff` CLI login. Keyless:
    /// no user-entered API key (token comes from `credentials.json` at runtime).
    FreeBuff,
}

impl ProviderType {
    /// Matches `format!("{:?}", pt)` — keep in sync when adding variants.
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderType::Claude => "Claude",
            ProviderType::OpenAi => "OpenAi",
            ProviderType::Gemini => "Gemini",
            ProviderType::Compatible => "Compatible",
            ProviderType::OpenRouter => "OpenRouter",
            ProviderType::FreeBuff => "FreeBuff",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderEntry {
    pub provider_type: ProviderType,
    pub api_key: String,
    pub default_model: String,
    pub base_url: Option<String>,
    pub enabled: bool,
    /// Use 1M token context window (Claude & Gemini only). Default: false (200k).
    #[serde(default)]
    pub large_context: bool,
    /// User-specified max output tokens for Compatible provider models.
    /// When > 0, overrides the global max_tokens for models not in the registry.
    #[serde(default)]
    pub custom_max_output_tokens: u32,
    /// User-specified cost per 1M input tokens (USD) for Compatible provider.
    #[serde(default)]
    pub custom_input_cost: f64,
    /// User-specified cost per 1M output tokens (USD) for Compatible provider.
    #[serde(default)]
    pub custom_output_cost: f64,
    /// User-specified cost per 1M cached-input tokens (USD) for Compatible provider.
    #[serde(default)]
    pub custom_cached_input_cost: f64,
    /// User-specified cost per 1M cached-output tokens (USD) for Compatible provider.
    #[serde(default)]
    pub custom_cached_output_cost: f64,
    /// User-specified context window size (tokens). When > 0, overrides the
    /// family-based default. Applies to every model served by this provider.
    #[serde(default)]
    pub custom_context_window: u32,
    /// Overrides the default thinking budget. `u32::MAX` disables thinking.
    #[serde(default)]
    pub custom_thinking_budget: u32,
    /// Display name, used only by Compatible providers to disambiguate
    /// multiple instances (e.g. "Groq", "DeepSeek"). `None` for single-instance
    /// providers (Claude, OpenAi, Gemini).
    #[serde(default)]
    pub name: Option<String>,
}

/// Slugify a Compatible-provider display name to match the frontend's
/// `slugify` in `src/components/settings/ai-settings.js`. Both sides must
/// agree on the slug, otherwise `find_by_key` lookups miss and chats fail
/// with "provider … is no longer configured".
fn slugify_name(name: &str) -> String {
    let lowered = name.trim().to_lowercase();
    let mut out = String::with_capacity(lowered.len());
    let mut prev_dash = false;
    for ch in lowered.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

impl ProviderEntry {
    /// Unique string key identifying this provider instance, used as the
    /// `provider_type` stored on tasks and sent between frontend and backend.
    ///
    /// - `"Claude"`, `"OpenAi"`, `"Gemini"` — singletons.
    /// - `"Compatible:<slug>"` — Compatible providers with a user-supplied name.
    /// - `"Compatible"` — legacy unnamed Compatible (pre-multi-provider).
    pub fn provider_key(&self) -> String {
        match (&self.provider_type, &self.name) {
            (ProviderType::Compatible, Some(raw)) if !raw.trim().is_empty() => {
                let slug = slugify_name(raw);
                if slug.is_empty() {
                    format!("{:?}", self.provider_type)
                } else {
                    format!("Compatible:{}", slug)
                }
            }
            _ => format!("{:?}", self.provider_type),
        }
    }
}

impl AiConfig {
    /// Find a provider entry by its key. Falls back to the first Compatible
    /// entry when looking up legacy `"Compatible"` keys stored on old tasks.
    pub fn find_by_key(&self, key: &str) -> Option<&ProviderEntry> {
        if let Some(entry) = self.providers.iter().find(|p| p.provider_key() == key) {
            return Some(entry);
        }
        if key == "Compatible" {
            return self
                .providers
                .iter()
                .find(|p| matches!(p.provider_type, ProviderType::Compatible));
        }
        None
    }
}

/// Cheaper model used for sub-agents when `model_tier: "fast"` is selected.
/// When unset, sub-agents inherit the main model.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SubagentConfig {
    /// Provider key from `ProviderEntry::provider_key()`, e.g. `"Claude"`.
    pub provider_key: String,
    pub model: String,
}

/// Speech-to-text model used by the prompt-box mic. When set (both fields
/// non-empty), the mic affordance appears in the composer and recorded audio is
/// transcribed via the referenced provider's OpenAI-compatible
/// `/audio/transcriptions` endpoint. When `None`, no mic is shown.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct AudioInputConfig {
    /// Provider key from `ProviderEntry::provider_key()`, e.g. `"OpenAi"`.
    pub provider_key: String,
    pub model: String,
}

/// Model used to generate commit messages from the Source Control panel's AI
/// button. When set (both fields non-empty), the button diffs the working tree
/// and routes it through the referenced provider. When `None`, the button
/// prompts the user to configure a model in Settings.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
pub struct SourceControlConfig {
    /// Provider key from `ProviderEntry::provider_key()`, e.g. `"Claude"`.
    pub provider_key: String,
    pub model: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AiConfig {
    pub providers: Vec<ProviderEntry>,
    pub default_provider: Option<ProviderType>,
    pub temperature: f32,
    pub max_tokens: u32,
    /// Per-model capability overrides keyed by model id.
    #[serde(default)]
    pub model_capabilities: HashMap<String, ModelCapabilities>,
    /// OpenRouter per-model provider allow-list, keyed by model id. Each value
    /// is the set of lowercase provider slugs the user ticked for that model.
    /// Empty / missing → no restriction (route across all providers).
    #[serde(default)]
    pub openrouter_provider_allowlist: HashMap<String, Vec<String>>,
    #[serde(default)]
    pub subagent: Option<SubagentConfig>,
    #[serde(default)]
    pub audio_input: Option<AudioInputConfig>,
    #[serde(default)]
    pub source_control: Option<SourceControlConfig>,
    #[serde(default)]
    pub budget: crate::budget::BudgetSettings,
    /// "Auto-condense at" token cap applied to every chat. 0 = automatic.
    #[serde(default)]
    pub condense_threshold: u32,
    /// Opt-out for the agent auto-filing Rustic bugs on the public tracker.
    /// Negative so both old saved configs and `Default` keep reporting on.
    #[serde(default)]
    pub disable_auto_report_issues: bool,
}

impl AiConfig {
    pub fn new() -> Self {
        Self {
            providers: Vec::new(),
            default_provider: None,
            temperature: 0.7,
            max_tokens: 16384,
            model_capabilities: HashMap::new(),
            openrouter_provider_allowlist: HashMap::new(),
            subagent: None,
            audio_input: None,
            source_control: None,
            budget: crate::budget::BudgetSettings::default(),
            condense_threshold: 0,
            disable_auto_report_issues: false,
        }
    }

    /// Look up the capability flags for `model_id`, falling back to defaults
    /// when the model has no explicit entry.
    pub fn capabilities_for(&self, model_id: &str) -> ModelCapabilities {
        self.model_capabilities
            .get(model_id)
            .cloned()
            .unwrap_or_default()
    }

    /// The OpenRouter provider allow-list for `model_id`, or `None` when the
    /// user hasn't restricted it (no entry, or an empty set). `None` means
    /// "route across all providers".
    pub fn allowed_providers_for(&self, model_id: &str) -> Option<Vec<String>> {
        self.openrouter_provider_allowlist
            .get(model_id)
            .filter(|v| !v.is_empty())
            .cloned()
    }
}

/// Supported client-side search backends. `Mcp` means "let the user's MCP
/// server handle it" — our code registers no `web_search` tool in that case
/// and the MCP-registered one takes over.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Default)]
pub enum WebSearchBackend {
    #[default]
    Tavily,
    Brave,
    Mcp,
    Perplexity,
}

/// One entry in the ordered web-search provider chain.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
pub enum WebSearchProviderKind {
    /// The model provider's own server-side search (Claude, Gemini, OpenAI).
    Native,
    Perplexity,
    Tavily,
    Brave,
    /// Forward the query to a connected MCP tool chosen by name.
    McpTool,
}

impl WebSearchProviderKind {
    pub const ALL: [WebSearchProviderKind; 5] = [
        WebSearchProviderKind::Native,
        WebSearchProviderKind::Perplexity,
        WebSearchProviderKind::Tavily,
        WebSearchProviderKind::Brave,
        WebSearchProviderKind::McpTool,
    ];

    /// Human-readable name used in tool output and errors.
    pub fn label(self) -> &'static str {
        match self {
            WebSearchProviderKind::Native => "Native",
            WebSearchProviderKind::Perplexity => "Perplexity",
            WebSearchProviderKind::Tavily => "Tavily",
            WebSearchProviderKind::Brave => "Brave",
            WebSearchProviderKind::McpTool => "MCP tool",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WebSearchProviderSlot {
    pub kind: WebSearchProviderKind,
    #[serde(default)]
    pub enabled: bool,
    /// API key for Perplexity / Tavily / Brave. Unused by Native and McpTool.
    #[serde(default)]
    pub api_key: String,
    /// Tool name to call when `kind` is `McpTool`.
    #[serde(default)]
    pub mcp_tool: String,
}

impl WebSearchProviderSlot {
    fn new(kind: WebSearchProviderKind, enabled: bool) -> Self {
        Self {
            kind,
            enabled,
            api_key: String::new(),
            mcp_tool: String::new(),
        }
    }
}

/// How `web_search` is served for one turn.
#[derive(Debug, Clone, PartialEq)]
pub enum WebSearchPlan {
    /// No search this turn; the string says why (shown to the agent).
    Off(String),
    /// The model provider runs search server-side.
    Native,
    /// The client-side `web_search` tool tries these slots in order.
    Client(Vec<WebSearchProviderSlot>),
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct WebSearchConfig {
    #[serde(default)]
    pub enabled: bool,
    /// Legacy single-backend field, read only to migrate configs saved
    /// before `providers` existed.
    #[serde(default)]
    pub backend: WebSearchBackend,
    /// Legacy API key paired with `backend`.
    #[serde(default)]
    pub api_key: String,
    /// Ordered fallback chain. Empty = not yet migrated (see `effective_providers`).
    #[serde(default)]
    pub providers: Vec<WebSearchProviderSlot>,
}

impl WebSearchConfig {
    /// The ordered chain with every provider kind present exactly once,
    /// migrating the legacy `backend`/`api_key` pair when `providers` is empty.
    pub fn effective_providers(&self) -> Vec<WebSearchProviderSlot> {
        use WebSearchProviderKind as K;
        let mut out: Vec<WebSearchProviderSlot> = Vec::new();
        if self.providers.is_empty() {
            let legacy_key = self.api_key.trim().to_string();
            let keyed = |kind: K, matches: bool| {
                let mut s = WebSearchProviderSlot::new(kind, matches && !legacy_key.is_empty());
                if matches {
                    s.api_key = legacy_key.clone();
                }
                s
            };
            if self.backend == WebSearchBackend::Mcp {
                let mut mcp = WebSearchProviderSlot::new(K::McpTool, true);
                mcp.mcp_tool = "web_search".to_string();
                out.push(mcp);
            }
            out.push(WebSearchProviderSlot::new(K::Native, true));
            out.push(keyed(
                K::Perplexity,
                self.backend == WebSearchBackend::Perplexity,
            ));
            out.push(keyed(K::Tavily, self.backend == WebSearchBackend::Tavily));
            out.push(keyed(K::Brave, self.backend == WebSearchBackend::Brave));
        } else {
            for slot in &self.providers {
                if !out.iter().any(|s| s.kind == slot.kind) {
                    out.push(slot.clone());
                }
            }
        }
        for kind in K::ALL {
            if !out.iter().any(|s| s.kind == kind) {
                out.push(WebSearchProviderSlot::new(kind, false));
            }
        }
        out
    }

    /// Whether the user allows the model provider's native search at all.
    pub fn native_allowed(&self) -> bool {
        self.enabled
            && self
                .effective_providers()
                .iter()
                .any(|s| s.kind == WebSearchProviderKind::Native && s.enabled)
    }

    /// Decide how search is served: the first usable enabled slot picks the
    /// mode. Native wins only when it comes first and the provider supports
    /// it; otherwise every usable client-side slot forms the fallback chain
    /// (Native can't be a runtime fallback since it runs inside the model).
    pub fn plan(
        &self,
        provider_has_native: bool,
        mcp_tool_available: impl Fn(&str) -> bool,
    ) -> WebSearchPlan {
        if !self.enabled {
            return WebSearchPlan::Off(
                "web search is turned off in Settings → Agent → Tools → Web Search".to_string(),
            );
        }
        let mut chain: Vec<WebSearchProviderSlot> = Vec::new();
        let mut skipped: Vec<String> = Vec::new();
        for slot in self.effective_providers().into_iter().filter(|s| s.enabled) {
            let usable = match slot.kind {
                WebSearchProviderKind::Native => {
                    if provider_has_native && chain.is_empty() {
                        return WebSearchPlan::Native;
                    }
                    if !provider_has_native {
                        skipped.push("Native (this model has no built-in search)".to_string());
                    }
                    false
                }
                WebSearchProviderKind::McpTool => {
                    let tool = slot.mcp_tool.trim();
                    if tool.is_empty() {
                        skipped.push("MCP tool (no tool name set)".to_string());
                        false
                    } else if !mcp_tool_available(tool) {
                        skipped.push(format!(
                            "MCP tool `{}` (not provided by any MCP server active in this project)",
                            tool
                        ));
                        false
                    } else {
                        true
                    }
                }
                _ => {
                    if slot.api_key.trim().is_empty() {
                        skipped.push(format!("{} (no API key)", slot.kind.label()));
                        false
                    } else {
                        true
                    }
                }
            };
            if usable {
                chain.push(slot);
            }
        }
        if chain.is_empty() {
            let why = if skipped.is_empty() {
                "every web search provider is switched off in Settings → Agent → Tools → Web Search"
                    .to_string()
            } else {
                format!(
                    "no web search provider is usable right now: {}",
                    skipped.join("; ")
                )
            };
            WebSearchPlan::Off(why)
        } else {
            WebSearchPlan::Client(chain)
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebFetchConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
}

impl Default for WebFetchConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn default_true() -> bool {
    true
}

/// One configured media-generation tool. The user picks an existing provider
/// (by its `ProviderEntry::provider_key()`), the concrete model id the
/// provider supports, and a per-call output count. The agent only sees the
/// corresponding tool (image_create / video_create / animate) when this entry
/// is filled in — `provider_key` empty disables registration.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaModelEntry {
    /// Provider key produced by `ProviderEntry::provider_key()`. Examples:
    /// `"OpenAi"`, `"Gemini"`, `"OpenRouter"`. The provider's API key is
    /// looked up via `AiConfig::find_by_key` at tool-call time so users do
    /// not double-configure credentials.
    #[serde(default)]
    pub provider_key: String,
    /// Concrete model id sent to the provider. Examples:
    /// `"gpt-image-1"`, `"gemini-2.5-flash-image"`,
    /// `"google/gemini-2.5-flash-image-preview"` (OpenRouter),
    /// `"sora-2"`, `"veo-3.1-generate-preview"`.
    #[serde(default)]
    pub model: String,
    /// Max outputs the model is permitted to request in a single call.
    /// `0` (the serde default) is treated as `1` at the tool boundary.
    #[serde(default)]
    pub max_per_call: u32,
}

impl MediaModelEntry {
    pub fn is_configured(&self) -> bool {
        !self.provider_key.trim().is_empty() && !self.model.trim().is_empty()
    }

    pub fn effective_max(&self) -> u32 {
        if self.max_per_call == 0 {
            1
        } else {
            self.max_per_call.min(10)
        }
    }
}

/// User-configured media-generation tools. Each tool is independently
/// enabled by setting the corresponding entry's `provider_key` + `model`.
/// `animate` is image-to-video: the model takes an image (from a path
/// inside the project) plus a prompt and returns a short clip.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MediaConfig {
    #[serde(default)]
    pub image: MediaModelEntry,
    #[serde(default)]
    pub video: MediaModelEntry,
    #[serde(default)]
    pub animate: MediaModelEntry,
    /// When true, the `animate` tool reuses the `video` tool's configured
    /// provider+model+max instead of `animate`'s own entry. Surfaced as a
    /// toggle in Settings → Tools so users who run the same model for both
    /// don't have to enter it twice.
    #[serde(default)]
    pub link_animate_to_video: bool,
}

impl MediaConfig {
    /// Effective `animate` config — returns `video` when `link_animate_to_video`
    /// is set, otherwise the dedicated `animate` entry.
    pub fn effective_animate(&self) -> &MediaModelEntry {
        if self.link_animate_to_video {
            &self.video
        } else {
            &self.animate
        }
    }
}

/// Agent-level tool configuration. Persisted in the DB under key "tool_config"
/// and loaded into `AgentState` at startup. Plumbed into `ToolContext` for
/// client-side tools; consumed by the provider adapters (claude/gemini) for
/// server-side tool injection.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ToolConfig {
    #[serde(default)]
    pub web_search: WebSearchConfig,
    #[serde(default)]
    pub web_fetch: WebFetchConfig,
    #[serde(default)]
    pub media: MediaConfig,
    /// Opt-out for the bundled Automedon browser (on by default when `medon` is found).
    #[serde(default)]
    pub disable_browser: bool,
}

impl ToolConfig {
    pub fn new() -> Self {
        Self::default()
    }
}

#[cfg(test)]
mod web_search_plan_tests {
    use super::*;
    use WebSearchProviderKind as K;

    fn slot(kind: K, enabled: bool, key: &str) -> WebSearchProviderSlot {
        WebSearchProviderSlot {
            kind,
            enabled,
            api_key: key.to_string(),
            mcp_tool: String::new(),
        }
    }

    #[test]
    fn legacy_mcp_backend_falls_back_to_native() {
        let cfg = WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Mcp,
            ..Default::default()
        };
        let order: Vec<K> = cfg.effective_providers().iter().map(|s| s.kind).collect();
        assert_eq!(order[0], K::McpTool);
        assert_eq!(order[1], K::Native);
        assert_eq!(cfg.plan(true, |_| false), WebSearchPlan::Native);
        match cfg.plan(true, |t| t == "web_search") {
            WebSearchPlan::Client(chain) => assert_eq!(chain[0].kind, K::McpTool),
            other => panic!("expected client chain, got {:?}", other),
        }
    }

    #[test]
    fn legacy_tavily_key_migrates_into_its_slot() {
        let cfg = WebSearchConfig {
            enabled: true,
            backend: WebSearchBackend::Tavily,
            api_key: "tvly-x".into(),
            ..Default::default()
        };
        match cfg.plan(false, |_| false) {
            WebSearchPlan::Client(chain) => {
                assert_eq!(chain.len(), 1);
                assert_eq!(chain[0].kind, K::Tavily);
                assert_eq!(chain[0].api_key, "tvly-x");
            }
            other => panic!("expected client chain, got {:?}", other),
        }
    }

    #[test]
    fn native_first_wins_only_when_supported() {
        let cfg = WebSearchConfig {
            enabled: true,
            providers: vec![
                slot(K::Native, true, ""),
                slot(K::Perplexity, true, "pplx"),
                slot(K::Brave, true, "brv"),
            ],
            ..Default::default()
        };
        assert_eq!(cfg.plan(true, |_| false), WebSearchPlan::Native);
        match cfg.plan(false, |_| false) {
            WebSearchPlan::Client(chain) => {
                let kinds: Vec<K> = chain.iter().map(|s| s.kind).collect();
                assert_eq!(kinds, vec![K::Perplexity, K::Brave]);
            }
            other => panic!("expected client chain, got {:?}", other),
        }
    }

    #[test]
    fn client_slot_above_native_takes_precedence() {
        let cfg = WebSearchConfig {
            enabled: true,
            providers: vec![slot(K::Perplexity, true, "pplx"), slot(K::Native, true, "")],
            ..Default::default()
        };
        assert!(matches!(
            cfg.plan(true, |_| false),
            WebSearchPlan::Client(_)
        ));
    }

    #[test]
    fn off_explains_why() {
        let cfg = WebSearchConfig {
            enabled: true,
            providers: vec![slot(K::Native, true, ""), slot(K::Tavily, true, "")],
            ..Default::default()
        };
        match cfg.plan(false, |_| false) {
            WebSearchPlan::Off(why) => {
                assert!(why.contains("no built-in search"), "{}", why);
                assert!(why.contains("Tavily (no API key)"), "{}", why);
            }
            other => panic!("expected Off, got {:?}", other),
        }
        let disabled = WebSearchConfig::default();
        assert!(matches!(
            disabled.plan(true, |_| true),
            WebSearchPlan::Off(_)
        ));
    }

    #[test]
    fn effective_providers_fills_missing_kinds_once() {
        let cfg = WebSearchConfig {
            enabled: true,
            providers: vec![slot(K::Brave, true, "b"), slot(K::Brave, false, "")],
            ..Default::default()
        };
        let eff = cfg.effective_providers();
        assert_eq!(eff.len(), K::ALL.len());
        assert_eq!(eff[0].kind, K::Brave);
        assert!(eff[0].enabled);
    }
}
