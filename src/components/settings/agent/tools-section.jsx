// Built-in tools section: web search + media tool dialogs, per-tool toggles.
// Split out of agent-settings.jsx (A4).
import React, { createContext, useCallback, useContext, useEffect, useMemo, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import {
  ChevronRight, ChevronDown, Plus, Eye, EyeOff, Pencil, Trash2, Info, RefreshCw,
  ClipboardEdit, X, Check, FileText, Copy, List, Loader2,
} from 'lucide-react';
import { Button } from '@/components/ui/button';
import { Input } from '@/components/ui/input';
import { Badge } from '@/components/ui/badge';
import { InfoTip } from '@/components/ui/info-tip';
import { Switch } from '@/components/ui/switch';
import { Textarea } from '@/components/ui/textarea';
import {
  Dialog, DialogContent, DialogHeader, DialogTitle, DialogFooter,
} from '@/components/ui/dialog';
import {
  Select, SelectTrigger, SelectValue, SelectContent, SelectItem, SelectGroup, SelectLabel,
} from '@/components/ui/select';
import { ScrollArea } from '@/components/ui/scroll-area';
import { toastError } from '@/lib/toast-error';
import { cn } from '@/lib/utils';
import { useAgent } from '@/state/agent';
import { useExplorer } from '@/state/explorer';
import { useLayout } from '@/state/layout';
import { useLiveModels } from '@/state/live-models';
import { IS_WEB } from '@/lib/platform';
import { Section, isTauri, slugify, useAiConfig } from './shared';
import { RowGroup } from '../setting-row';
import { SearchableSelect } from '@/components/ui/searchable-select';
import { SubAgentSection } from './subagent-section';

// ─── Tools ───────────────────────────────────────────────────────────────────

export const WEB_SEARCH_KINDS = ['Native', 'Perplexity', 'Tavily', 'Brave', 'McpTool'];
const WEB_SEARCH_LABELS = {
  Native: 'Native', Perplexity: 'Perplexity', Tavily: 'Tavily', Brave: 'Brave', McpTool: 'MCP tool',
};
const WEB_SEARCH_HINTS = {
  Native: "The model's own search (Claude, Gemini, OpenAI). Skipped on models without it.",
  Perplexity: 'Perplexity Search API key (pplx-…)',
  Tavily: 'Tavily API key (tvly-…)',
  Brave: 'Brave Search API key',
  McpTool: 'Name of an MCP tool that takes { "query" }',
};

// Mirrors WebSearchConfig::effective_providers in crates/rustic-agent/src/config.rs:
// migrates the legacy backend/api_key pair and lists every provider once.
export function effectiveWebSearchProviders(ws) {
  const slot = (kind, enabled = false) => ({ kind, enabled, api_key: '', mcp_tool: '' });
  let out = [];
  if (Array.isArray(ws?.providers) && ws.providers.length > 0) {
    for (const s of ws.providers) {
      if (WEB_SEARCH_KINDS.includes(s?.kind) && !out.some((o) => o.kind === s.kind)) {
        out.push({ ...slot(s.kind), ...s });
      }
    }
  } else {
    const backend = ws?.backend || 'Tavily';
    const key = (ws?.api_key || '').trim();
    if (backend === 'Mcp') out.push({ ...slot('McpTool', true), mcp_tool: 'web_search' });
    out.push(slot('Native', true));
    for (const kind of ['Perplexity', 'Tavily', 'Brave']) {
      const s = slot(kind, backend === kind && !!key);
      if (backend === kind) s.api_key = key;
      out.push(s);
    }
  }
  for (const kind of WEB_SEARCH_KINDS) {
    if (!out.some((o) => o.kind === kind)) out.push(slot(kind));
  }
  return out;
}

// Why a slot can't serve right now, or '' when it's ready.
function slotProblem(s) {
  if (s.kind === 'Native') return '';
  if (s.kind === 'McpTool') return s.mcp_tool?.trim() ? '' : 'no tool name';
  return s.api_key?.trim() ? '' : 'no key';
}

export function webSearchSummary(ws) {
  const on = effectiveWebSearchProviders(ws).filter((s) => s.enabled);
  if (on.length === 0) return 'No providers enabled';
  return on.map((s) => {
    const p = slotProblem(s);
    return `${WEB_SEARCH_LABELS[s.kind]}${p ? ` (${p})` : ''}`;
  }).join(' → ');
}

// Tool names from every connected MCP server, for the MCP tool suggestions.
async function loadMcpToolNames() {
  if (!isTauri()) return [];
  try {
    const servers = await invoke('list_mcp_servers', { projectId: null });
    const connected = (Array.isArray(servers) ? servers : [])
      .filter((s) => s?.status?.state === 'connected');
    const lists = await Promise.all(connected.map((s) =>
      invoke('list_mcp_server_tools', { id: s.id || s.name }).catch(() => [])));
    return [...new Set(lists.flat().map((t) => t?.name).filter(Boolean))].sort();
  } catch {
    return [];
  }
}

export function WebSearchDialog({ open, onClose, value, onSave }) {
  const [slots, setSlots] = useState(() => effectiveWebSearchProviders(value));
  const [reveal, setReveal] = useState({});
  const [mcpTools, setMcpTools] = useState([]);

  useEffect(() => {
    if (!open) return;
    setSlots(effectiveWebSearchProviders(value));
    setReveal({});
    let cancelled = false;
    loadMcpToolNames().then((names) => { if (!cancelled) setMcpTools(names); });
    return () => { cancelled = true; };
  }, [open, value]);

  const patch = (i, p) => setSlots((list) => list.map((s, j) => (j === i ? { ...s, ...p } : s)));
  const move = (i, d) => setSlots((list) => {
    const j = i + d;
    if (j < 0 || j >= list.length) return list;
    const next = [...list];
    [next[i], next[j]] = [next[j], next[i]];
    return next;
  });

  return (
    <Dialog open={open} onOpenChange={(v) => !v && onClose()}>
      <DialogContent aria-describedby={undefined} className="w-[600px] sm:max-w-[600px] p-0 gap-0">
        <DialogHeader className="px-5 pt-5 pb-3 border-b border-border/60">
          <DialogTitle className="flex items-center gap-1.5 text-[14px]">
            Web Search providers
            <InfoTip side="bottom">
              Tried top to bottom. If Native comes first and the model has built-in search, the model searches
              itself. Otherwise web_search walks the remaining providers in order and falls through on a missing
              key, an error or a rate limit. Native can&apos;t be a fallback below another provider, because it
              runs inside the model.
            </InfoTip>
          </DialogTitle>
        </DialogHeader>
        <div className="px-5 py-4">
          <RowGroup inset>
            {slots.map((s, i) => {
              const problem = s.enabled ? slotProblem(s) : '';
              return (
                <div key={s.kind} className="flex items-center gap-2 px-2 py-2">
                  <div className="flex flex-col">
                    <Button
                      size="icon-sm" variant="ghost" className="size-5 text-muted-foreground"
                      disabled={i === 0} onClick={() => move(i, -1)} title="Move up"
                    >
                      <ChevronDown className="size-3.5 rotate-180" />
                    </Button>
                    <Button
                      size="icon-sm" variant="ghost" className="size-5 text-muted-foreground"
                      disabled={i === slots.length - 1} onClick={() => move(i, 1)} title="Move down"
                    >
                      <ChevronDown className="size-3.5" />
                    </Button>
                  </div>
                  <span className="w-4 text-[11px] text-muted-foreground tabular-nums">{i + 1}</span>
                  <div className="w-[88px] shrink-0">
                    <div className="text-[12px] font-medium">{WEB_SEARCH_LABELS[s.kind]}</div>
                    {problem && <div className="text-[10px] text-muted-foreground">{problem}</div>}
                  </div>
                  <div className="min-w-0 flex-1">
                    {s.kind === 'Native' ? (
                      <div className="text-[11px] text-muted-foreground leading-snug">{WEB_SEARCH_HINTS.Native}</div>
                    ) : s.kind === 'McpTool' ? (
                      <>
                        <Input
                          value={s.mcp_tool || ''}
                          onChange={(e) => patch(i, { mcp_tool: e.target.value })}
                          placeholder={WEB_SEARCH_HINTS.McpTool}
                          list="web-search-mcp-tools"
                          className="h-7 text-xs font-mono"
                        />
                        <datalist id="web-search-mcp-tools">
                          {mcpTools.map((n) => <option key={n} value={n} />)}
                        </datalist>
                      </>
                    ) : (
                      <div className="relative">
                        <Input
                          type={reveal[s.kind] ? 'text' : 'password'}
                          value={s.api_key || ''}
                          onChange={(e) => patch(i, { api_key: e.target.value })}
                          placeholder={WEB_SEARCH_HINTS[s.kind]}
                          className="h-7 pr-8 text-xs"
                        />
                        <Button
                          size="icon-sm" variant="ghost"
                          className="absolute right-0.5 top-1/2 size-6 -translate-y-1/2 text-muted-foreground"
                          onClick={() => setReveal((r) => ({ ...r, [s.kind]: !r[s.kind] }))}
                          title={reveal[s.kind] ? 'Hide key' : 'Show key'}
                        >
                          {reveal[s.kind] ? <EyeOff className="size-3.5" /> : <Eye className="size-3.5" />}
                        </Button>
                      </div>
                    )}
                  </div>
                  <Switch checked={!!s.enabled} onCheckedChange={(v) => patch(i, { enabled: v })} />
                </div>
              );
            })}
          </RowGroup>
        </div>
        <DialogFooter className="mx-0 mb-0 px-5 py-3 border-t border-border/60">
          <Button variant="outline" size="sm" className="text-xs" onClick={onClose}>Cancel</Button>
          <Button
            size="sm" className="text-xs"
            onClick={() => {
              onSave({
                providers: slots.map((s) => ({
                  kind: s.kind,
                  enabled: !!s.enabled,
                  api_key: (s.api_key || '').trim(),
                  mcp_tool: (s.mcp_tool || '').trim(),
                })),
              });
              onClose();
            }}
          >
            Save
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function MediaToolDialog({ open, onClose, title, badge, hint, providers, maxLimit, value, onSave, capability }) {
  const [providerKey, setProviderKey] = useState('');
  const [model, setModel] = useState('');
  const [maxPerCall, setMaxPerCall] = useState(1);
  // Provider's model catalog. null = not loaded, [] = loaded empty / fetch
  // failed, array = ready. Re-fetched whenever the selected provider changes.
  const [providerModels, setProviderModels] = useState(null);
  const [modelsLoading, setModelsLoading] = useState(false);

  useEffect(() => {
    if (open) {
      setProviderKey(value?.provider_key || '');
      setModel(value?.model || '');
      setMaxPerCall(value?.max_per_call || 1);
    }
  }, [open, value]);

  // Mirror the SubAgentSection model-loading pattern so the user picks from a
  // real model list instead of pasting a raw model id.
  useEffect(() => {
    let cancelled = false;
    const found = providers.find((p) => p.key === providerKey);
    if (!isTauri() || !found || !found.providerType) {
      setProviderModels(null);
      return () => { cancelled = true; };
    }
    setModelsLoading(true);
    (async () => {
      try {
        const list = await invoke('fetch_ai_models', {
          providerType: found.providerType,
          apiKey: '__STORED__',
          baseUrl: found.baseUrl || null,
          forceRefresh: false,
          // Media tools need image / video / audio model ids that the
          // chat-only filter would drop (e.g. Gemini VEO, Imagen, Nano Banana
          // variants that don't expose generateContent).
          includeAll: true,
          capability: capability || null,
        });
        if (!cancelled) setProviderModels(Array.isArray(list) ? list : []);
      } catch {
        if (!cancelled) setProviderModels([]);
      } finally {
        if (!cancelled) setModelsLoading(false);
      }
    })();
    return () => { cancelled = true; };
  }, [providerKey, providers, capability]);

  return (
    <Dialog open={open} onOpenChange={(v) => !v && onClose()}>
      <DialogContent aria-describedby={undefined} className="w-[480px] sm:max-w-[480px] p-0 gap-0">
        <DialogHeader className="px-5 pt-5 pb-3 border-b border-border/60">
          <DialogTitle className="text-[14px] flex items-center gap-2">
            {title}
            <Badge variant="outline" className="h-5 text-[10px] font-mono">{badge}</Badge>
            <InfoTip side="bottom">{hint}</InfoTip>
          </DialogTitle>
        </DialogHeader>
        <div className="px-5 py-4 space-y-3">
          <div>
            <div className="text-[10px] uppercase tracking-wider text-muted-foreground/70 mb-1">Provider</div>
            <Select value={providerKey} onValueChange={(v) => { setProviderKey(v); setModel(''); }}>
              <SelectTrigger className="h-8 text-xs"><SelectValue placeholder="Pick a provider…" /></SelectTrigger>
              <SelectContent>
                {providers.length === 0 ? (
                  <div className="px-2 py-1.5 text-xs text-muted-foreground">No providers configured.</div>
                ) : providers.map((p) => (
                  <SelectItem key={p.key} value={p.key}>{p.label}</SelectItem>
                ))}
              </SelectContent>
            </Select>
          </div>
          <div>
            <div className="text-[10px] uppercase tracking-wider text-muted-foreground/70 mb-1">Model</div>
            <SearchableSelect
              value={model}
              onValueChange={setModel}
              disabled={!providerKey}
              options={providerModels || []}
              placeholder={
                !providerKey
                  ? 'Pick a provider first'
                  : modelsLoading
                    ? 'Loading models…'
                    : 'Pick a model…'
              }
              searchPlaceholder="Search models…"
              emptyText={modelsLoading ? 'Loading models…' : 'No models returned.'}
            />
          </div>
          <div>
            <div className="text-[10px] uppercase tracking-wider text-muted-foreground/70 mb-1">Max per call (1–{maxLimit})</div>
            <Input
              type="number" min={1} max={maxLimit}
              value={maxPerCall}
              onChange={(e) => setMaxPerCall(parseInt(e.target.value, 10) || 1)}
              disabled={!providerKey}
              className="h-8 text-xs w-24"
            />
          </div>
        </div>
        <DialogFooter className="mx-0 mb-0 px-5 py-3 border-t border-border/60 flex-row justify-between sm:justify-between">
          <Button
            variant="ghost" size="sm" className="text-xs text-muted-foreground hover:text-destructive"
            onClick={() => { onSave({ provider_key: '', model: '', max_per_call: 1 }); onClose(); }}
          >
            Disable tool
          </Button>
          <div className="flex gap-2">
            <Button variant="outline" size="sm" className="text-xs" onClick={onClose}>Cancel</Button>
            <Button
              size="sm" className="text-xs"
              onClick={() => { onSave({ provider_key: providerKey, model: model.trim(), max_per_call: maxPerCall }); onClose(); }}
            >
              Save
            </Button>
          </div>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}

export function ToolRow({ name, enabled, summary, statusLabel, onToggle, onConfigure, configurable = true }) {
  return (
    <div className="flex items-center gap-3 px-3 py-2.5">
      <div className="min-w-0 flex-1">
        <div className="flex items-center gap-2">
          <span className="text-[13px] font-medium">{name}</span>
          {statusLabel && (
            <span className="text-[11px] text-muted-foreground">{statusLabel}</span>
          )}
        </div>
        {summary && <div className="mt-0.5 text-[11px] text-muted-foreground line-clamp-1">{summary}</div>}
      </div>
      {configurable && (
        <Button
          size="icon-sm" variant="ghost" className="size-7 text-muted-foreground hover:text-foreground"
          onClick={onConfigure} title="Configure"
        >
          <Pencil className="size-3.5" />
        </Button>
      )}
      {onToggle && <Switch checked={enabled} onCheckedChange={onToggle} />}
    </div>
  );
}

export function ToolsSection() {
  // Honor the one-shot deep-link from the prompt-box "Tool settings…" entry —
  // when settings was opened with section='tools', we render this section
  // already expanded. SettingsPanel clears the hint right after first mount,
  // so the user's manual collapses stick on subsequent visits.
  const [defaultOpen] = useState(
    () => useLayout.getState().settingsInitialSection === 'tools',
  );
  const wrapperRef = useRef(null);
  const { aiConfig } = useAiConfig();
  const [tool, setTool] = useState(null);
  const [wsOpen, setWsOpen] = useState(false);
  const [openMedia, setOpenMedia] = useState(null); // 'image' | 'video' | 'animate' | null

  // When opened via the deep-link, slide the section into view. The tab-switch
  // slideVariants animation takes ~200ms, so we wait a tick for layout to
  // settle before scrolling — otherwise the target's position is still being
  // animated and the scroll lands short.
  useEffect(() => {
    if (!defaultOpen) return;
    const t = setTimeout(() => {
      wrapperRef.current?.scrollIntoView({ block: 'start', behavior: 'smooth' });
    }, 260);
    return () => clearTimeout(t);
  }, [defaultOpen]);

  const refreshTool = async () => {
    if (!isTauri()) return;
    try { setTool(await invoke('get_tool_config')); }
    catch {}
  };
  useEffect(() => { refreshTool(); }, []);

  const providers = (aiConfig?.providers || []).map((p) => {
    const key = p.name ? `Compatible:${slugify(p.name)}` : p.provider_type;
    const label = p.name ? `${p.provider_type} — ${p.name}` : p.provider_type;
    return {
      key,
      label,
      providerType: p.provider_type,
      baseUrl: p.base_url || null,
    };
  });

  const update = async (patch) => {
    if (!tool) return;
    const next = { ...tool, ...patch };
    setTool(next);
    try { await invoke('set_tool_config', { config: next }); }
    catch (e) { toastError(null, e); refreshTool(); }
  };

  if (!tool) return (
    <div ref={wrapperRef}>
      <Section title="Tools" defaultOpen={defaultOpen}>
        <div className="text-xs text-muted-foreground">Loading…</div>
      </Section>
    </div>
  );

  const ws = tool.web_search || { enabled: false, backend: 'Tavily', api_key: '' };
  const wf = tool.web_fetch || { enabled: true };
  const media = tool.media || { image: {}, video: {}, animate: {}, link_animate_to_video: false };

  const mediaStatus = (m) => m?.provider_key && m?.model ? `${m.provider_key} · ${m.model}` : 'Not configured';
  const animateEffective = media.link_animate_to_video ? media.video : media.animate;

  return (
    <div ref={wrapperRef}>
    <Section title="Tools" defaultOpen={defaultOpen}>
      <RowGroup inset>
        <ToolRow
          name="Web Search"
          enabled={ws.enabled}
          summary={webSearchSummary(ws)}
          onToggle={(v) => update({ web_search: { ...ws, enabled: v } })}
          onConfigure={() => setWsOpen(true)}
        />
        <ToolRow
          name="Web Fetch"
          enabled={wf.enabled}
          summary="Fetch and summarize a URL"
          onToggle={(v) => update({ web_fetch: { enabled: v } })}
          configurable={false}
        />
        <ToolRow
          name="Image creator"
          statusLabel="image_create"
          summary={mediaStatus(media.image)}
          onConfigure={() => setOpenMedia('image')}
        />
        <ToolRow
          name="Video creator"
          statusLabel="video_create"
          summary={mediaStatus(media.video)}
          onConfigure={() => setOpenMedia('video')}
        />
        <div className="px-3 py-2.5">
          <div className="flex items-center gap-3">
            <div className="min-w-0 flex-1">
              <div className="flex items-center gap-2">
                <span className="text-[13px] font-medium">Animator</span>
                <span className="text-[11px] text-muted-foreground">animate</span>
              </div>
              <div className="mt-0.5 text-[11px] text-muted-foreground line-clamp-1">
                {media.link_animate_to_video
                  ? `Linked to Video creator · ${mediaStatus(media.video)}`
                  : mediaStatus(media.animate)}
              </div>
            </div>
            <label className="flex items-center gap-1.5 text-[11px] text-muted-foreground select-none cursor-pointer">
              <Switch
                checked={!!media.link_animate_to_video}
                onCheckedChange={(v) => update({ media: { ...media, link_animate_to_video: v } })}
              />
              link to video
            </label>
            {!media.link_animate_to_video && (
              <Button
                size="icon-sm" variant="ghost" className="size-7 text-muted-foreground hover:text-foreground"
                onClick={() => setOpenMedia('animate')} title="Configure"
              >
                <Pencil className="size-3.5" />
              </Button>
            )}
          </div>
        </div>
      </RowGroup>

      <p className="mt-2.5 text-[11px] text-muted-foreground/80">
        Media outputs save under <code className="text-[11px]">.rustic/generated/</code>.
      </p>

      <WebSearchDialog
        open={wsOpen}
        onClose={() => setWsOpen(false)}
        value={ws}
        onSave={(v) => update({ web_search: { ...ws, ...v } })}
      />
      <MediaToolDialog
        open={openMedia === 'image'}
        onClose={() => setOpenMedia(null)}
        title="Image creator"
        badge="image_create"
        hint="Suggested: OpenAI gpt-image-1 · Gemini gemini-2.5-flash-image"
        providers={providers}
        maxLimit={10}
        capability="image"
        value={media.image}
        onSave={(v) => update({ media: { ...media, image: v } })}
      />
      <MediaToolDialog
        open={openMedia === 'video'}
        onClose={() => setOpenMedia(null)}
        title="Video creator"
        badge="video_create"
        hint="Suggested: OpenAI sora-2 · Gemini veo-3.1-generate-preview. Veo 3.1 also enables first+last frame interpolation."
        providers={providers}
        maxLimit={4}
        capability="video"
        value={media.video}
        onSave={(v) => update({ media: { ...media, video: v } })}
      />
      <MediaToolDialog
        open={openMedia === 'animate'}
        onClose={() => setOpenMedia(null)}
        title="Animator"
        badge="animate"
        hint="Animates an existing project image into a short clip. With Veo 3.1 you can also pass an end frame to interpolate between two images."
        providers={providers}
        maxLimit={4}
        capability="video"
        value={media.animate}
        onSave={(v) => update({ media: { ...media, animate: v } })}
      />
    </Section>
    </div>
  );
}

