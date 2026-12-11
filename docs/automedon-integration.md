# Automedon as Rustic's browser

Status: planned Dec 2026, building. Automedon repo: `projects/Personal/Automedon` (binary `medon`). Its side of the contract (tab ownership per session, saved tabs, per-tab profiles, protocol handshake) shipped in medon v0.2.0; see `Automedon/requirements.md`.

## User decisions (Dec 2026)

| Question | Decision |
|---|---|
| Built-in tools or MCP | MCP. Automedon keeps one MCP server; Rustic bundles and auto-connects it, and shares it with the CLI agents |
| When the browser starts | Lazily: one visible `medon` the first time any agent calls a browser tool, reused after. No window at Rustic startup |
| One session per chat | Every chat / sub-agent / CLI session talks through its own `medon attach --label <chat title>` stdio bridge |
| Tool-name clashes | No prefix. Rustic prefers medon's tools when a name clashes (chrome-devtools' `click` is hidden while medon is on) |
| CLI agents | Claude Code (`--mcp-config` file), Codex (`-c mcp_servers.…`, live-test), Antigravity (probe for a project-level MCP file first; never edit the user's global agy config) |
| Server build | Also; medon runs headless on the VM |
| Shipping | Rustic CI downloads medon from Automedon's GitHub release (pinned version) for each target, as a Tauri `externalBin` |
| Pinned tabs | Not reopened at launch |
| Profiles | Per tab; agents may create and delete them; never cloud-synced; root `<app_data>/browser-profiles/` |
| chrome-devtools rule | Replaced once this ships |

## Design

**Lazy bridge (Automedon).** `medon attach --launch --profiles-root <dir> --label <title> [--headless]` answers `initialize` and `tools/list` itself (the tool router is static), so listing tools never opens a window. The first other request finds the running browser through `<dir>/mcp.json` (pid alive, endpoint answers), or starts one detached (`medon --profiles-root <dir>`) under a launch lock so two chats don't start two browsers, then opens an HTTP MCP session labelled `<title>` and bridges. If the user closes the browser mid-chat, the next call starts it again with a fresh session.

**Bundled server (Rustic).** A server config that lives in code, not in `mcp.json` (so cloud sync and project files never carry it), shown in Settings as "Browser (built in)" with an on/off switch but no remove/edit. Command: `MEDON_BIN`, else the `externalBin` next to Rustic's executable.

**Per-task clients.** The MCP manager keeps one shared client per server for listing tools. For the bundled server, `call_mcp_tool` instead uses a client per `(server, task id)`, spawned with `--label <chat title>`, created on first use. Closing it ends the bridge's session, so that chat's tabs go back to the user. Closed when the task is stopped, deleted or evicted, and when a sub-agent finishes. Calls on different tasks no longer queue behind each other.

**Routing.** When several servers offer the same tool name, the bundled browser wins.

**Default rule.** A trusted system-prompt addendum (task and sub-agent prompts), present only while the browser server is enabled: use the browser tools for any browser work unless the user names another browser tool or MCP server.

**Permissions.** Unchanged: read tools carry `readOnlyHint` (added in Automedon) and run without prompts; acting tools prompt in Ask/Auto-edit and are refused in Chat. Automedon's own confirm-before banners (pay, send, delete, passwords) stay in the browser.

## Phases

1. Automedon: lazy launching bridge, `readOnlyHint` on read tools, `x86_64-apple-darwin` release build. **Done** (Automedon `041e8ba`, e2e `tests/e2e/launch_bridge.py` 15/15).
2. Rustic core: bundled server, per-task clients and clean-up, routing preference, default-rule addendum, both hosts. **Done**: `McpScope::Bundled` + `BUNDLED_BROWSER_ID` (`bundled-browser`, sorts first so it wins name clashes), per-`(server, task)` clients in `McpManager::task_clients` used by `call_mcp_tool` with `ToolContext::session_label` (chat title; sub-agents `"<chat> / <agent>"`), released on abort/delete and when a sub-agent's turn ends; `rustic_app::browser` finds `medon` (`MEDON_BIN` or the sidecar next to the exe) and installs it at startup / on `set_tool_config` (`ToolConfig.disable_browser` opt-out; server build passes `--headless`); `browser_addendum` in task + sub-agent prompts while installed; panels show "built in" and hide Remove. MCP tools stay deferred behind `tool_search`, so the addendum says how to load them. Verified: unit tests (`mcp::bundled_browser_tests`) and a live two-chat run on rustic-server with the real `medon` (one shared headless browser, each chat its own labelled tab, stop releases the session).
3. Settings → Browser: on/off, binary status and version, profiles list (create/rename/delete), which chats hold tabs. **Done**: top-level Settings tab "Browser" (`src/components/settings/browser-settings.jsx`); commands `medon_status` / `medon_list_profiles` / `medon_profile_op` / `medon_set_enabled` on both hosts (named `medon_*` because the server already has `browser_status` for its Chromium panel); profiles are read from disk (no browser start), create/rename/delete run through a short-lived "Rustic settings" session (starts the shared browser if needed). Verified in the web build against rustic-server with the real medon, plus `browser::tests::profile_round_trip_through_real_medon` (ignored; needs `MEDON_BIN`).
4. CLI agents: Claude Code, Codex, Antigravity (after the probe).
5. Shipping: CI downloads the pinned medon per target into `externalBin`; server image gets medon + headless support.
6. Replace the user's global `agent-browser` rule (needs the user's OK; it is their file).
