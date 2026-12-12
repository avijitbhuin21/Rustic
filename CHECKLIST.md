# Rustic work checklist

Open work only. Completed items are removed (git history keeps the record). Mark `[x]` when done, then delete the line in the next cleanup.

## All-projects agent (design: `docs/all-projects-agent.md`)

- [ ] Verify the hub in the built desktop app, including the sub-agent hierarchy (alerts, `subagent_id` on check/message/stop). Live runs so far: rustic-server (web), real models and a scripted mock.

## Automedon browser integration (design: `docs/automedon-integration.md`)

- [ ] Swap the `AUTOMEDON_TOKEN` Actions secret (set 12 Dec 2026 to the gh CLI's OAuth token as a stopgap: `repo`+`workflow` on all repos; breaks if that gh login is revoked) for a fine-grained token limited to `avijitbhuin21/automedon`, Contents: Read. First release run proves the fetch step in CI
- [ ] Browser in the built desktop app, by hand: Settings → Browser tab, two chats with their own tabs (sidecar placement + startup detection + visible window already verified on a debug bundle)
- [ ] Antigravity sessions get no browser: agy 1.5.26 reads MCP servers only from its global config, which Rustic never edits; revisit if agy adds a workspace/launch-time MCP option

## Needs real-hardware verification

- [ ] Two devices: peer sync across a Wi-Fi switch, the Cloudflare path, and the pairing pop-up bringing the window forward. LAN pairing with the new commit-reveal protocol is verified Mac ↔ Windows.

## Verify in a built desktop app (WKWebView / WebView2)

Checked in the Windows desktop build (WebView2) on 8 Dec 2026 and passed, so they are removed here: app ACL (main + remote-backend window), navigation guard, live HTML preview, rustic-media images/video/PDF/DOCX, remote-image placeholder, 100-call turn scrolling, mermaid, `/goal` clear + restore, `ask_user` after restart, paste after `.pptx`, tracker #13–#17. Not yet run in macOS WKWebView. Still open:
- [ ] `rustic-media://` fonts load, and a sandboxed preview frame is refused (the browser devtools pane is web-server only)
- [ ] Terminals (macOS): after a long session `lsof -p <pid> | wc -l` stays flat, no zombies; `open-file limit before=256 after=10240` at startup
- [ ] MCP: a non-read-only tool prompts in Ask/Auto-edit, is refused in Chat, runs unasked in Full auto; "always allow" covers that one tool only
- [ ] Code editor: undo, scroll and folding survive tab switches; the inline chat and the save-conflict dialog still work (headless Chromium only)
- [ ] Chat history eviction: open more than 10 chats, then switch model on, truncate, and send in an old one; its history is intact
- [ ] Backgrounded command credit: a build that runs past 25 s and exits on its own shows its outputs under Changed files; a dev server's do not

Release:
- [ ] `docker-compose.yml` sets `RUSTIC_TRUSTED_PROXIES` for the bundled Caddy; the 0.8.8 changelog entry tells anyone publishing the port directly to remove it
- [ ] Pairing protocol v2: both devices must be on 0.8.8 (older peers get "update required")
