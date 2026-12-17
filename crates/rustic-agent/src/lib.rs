pub mod agent_shell;
pub mod budget;
pub mod commit_message;
pub mod config;
pub mod extensions;
pub mod file_history;
pub mod file_tree;
pub mod history_dto;
pub mod index;
pub mod inline_edit;
pub mod io_util;
pub mod mcp;
pub mod media_maintenance;
pub mod media_store;
pub mod model_registry;
pub mod provider;
pub mod rules;
pub mod skills;
pub mod system_prompt;
pub mod task;
pub mod terminal_text;
pub mod tools;
pub mod workflows;
pub mod workspace;

pub use config::{
    AiConfig, AudioInputConfig, MaxTokensKey, ModelCapabilities, ParamOverride, ProviderEntry,
    ProviderType, RequestParamOverrides, SourceControlConfig, SubagentConfig, ToolConfig,
    WebFetchConfig, WebSearchBackend, WebSearchConfig, WebSearchPlan, WebSearchProviderKind,
    WebSearchProviderSlot,
};
pub use file_history::{
    BaselineGate, BaselineState, CaptureOutcome, ChangeCallback, DirtyPathAccumulator, DirtySet,
    FileChangeStats, FileDiff, FileHistory, FileHistoryError, FileWatcher, FileWatcherError,
    FileWatcherFeed, RestoreOutcome, RevertPlanEntry, ShadowSnapshot, SweepJob, SweepWorker,
    TaskNetChange,
};
pub use file_tree::{generate_file_tree, generate_file_tree_with_limits, tool_mutates_file_tree};
pub use index::{IndexStatus, SymbolEntry, SymbolIndex, SymbolKind};
pub use mcp::{
    project_key as mcp_project_key, sha256_hex as mcp_sha256_hex, LoadProjectScopeResult,
    McpConnectionStatus, McpManager, McpProjectSaveResult, McpProjectServerView, McpScope,
    McpServerWithStatus, McpStatusListener, McpTransport, McpTurnTools, ServerConfig,
};
pub use provider::{
    AiProvider, AiResponse, ContentBlock, Message, ModelInfo, ProviderConfig, Role, StopReason,
    TokenUsage, ToolDef,
};
pub use rules::{
    build_user_rules_system_section, discover_global_rules, forget_rule, global_rules_dir,
    load_rules_state, parse_rule_frontmatter, rule_active_projects, rule_body, rule_state,
    set_rule_projects, set_rule_state, RuleDef, RuleState, RulesState,
};
pub use skills::{
    build_skills_system_section, discover_global_skills, discover_skills, global_skills_dir,
    skill_body, SkillDef, SkillScope,
};
pub use system_prompt::{
    browser_addendum, build_project_tree_block, build_subagent_prompt, build_system_prompt,
    hub_addendum, is_project_tree_block, issue_reporting_addendum, models_from_providers,
    plan_mode_addendum, shell_env, PROJECT_TREE_CLOSE, PROJECT_TREE_OPEN,
};
pub use task::condense::{
    is_condense_artifact_blocks, is_condense_artifact_json, is_condense_artifact_values,
};
pub use task::cost::{
    calculate_cost, calculate_cost_breakdown, merge_model_costs, CostBreakdown, ModelCost, TaskCost,
};
pub use task::executor::TaskExecutor;
pub use task::file_lock::FileLockRegistry;
pub use task::hub_broker::{
    format_manager_message, hub_status_is_active, parse_search_terms, ChatEntry, ChatSearchHit,
    ChatSearchRequest, ChatTranscriptPage, HubAgents, HubProject, HubTask, HubTaskDetail,
    HubWriteTarget, ReadChatRequest, SpawnTaskRequest, HUB_CHILD_UPDATE_PREFIX,
    MANAGER_MESSAGE_PREFIX,
};
pub use task::peer_broker::{
    format_peer_message, parse_peer_message_origin, peer_info_from_history, peer_status_is_active,
    peer_status_str, unreplied_inbound_peer_messages, InboundPeerMessage, PeerAgentInfo,
    PeerAgents, PeerToolCall, PEER_MESSAGE_PREFIX,
};
pub use task::permission_broker::{NativePermissionDecision, PermissionBroker};
pub use task::permissions::{PermissionLevel, SharedPermissions};
pub use task::subagent::{SubagentCompletionEvent, SubagentRegistry, SubagentResult};
pub use task::terminal_broker::{
    format_terminal_notices, AgentTerminalExit, AgentTerminalInfo, AgentTerminals,
    TerminalNoticeKind,
};
pub use task::tool_search::{build_deferred_tools_directory, is_always_on as is_always_on_tool};
pub use task::TodoItem;
pub use task::{
    EventTx, FileTrackedKind, PermissionOp, TaskEvent, TaskInfo, TaskStatus, EVENT_CHANNEL_CAP,
};
pub use tools::{
    ArchivedMessage, BuiltinTools, ConversationArchive, FileReadRegistry, PersistMessagesFn,
    ToolContext, ToolExecutor, ToolOutput,
};
pub use workflows::{
    build_workflows_system_section, discover_global_workflows, discover_workflows,
    global_workflows_dir, seed_default_workflows, workflow_body, WorkflowDef,
};
pub use workspace::{WorkspaceRegistry, WorkspaceServices};
