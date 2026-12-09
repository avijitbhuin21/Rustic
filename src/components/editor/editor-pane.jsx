import React, { Suspense, useEffect, useMemo, useState } from 'react';
import { Eye, Code2, Loader2, Clapperboard } from 'lucide-react';
import { TabBar } from '@/components/editor/tab-bar';
import { Breadcrumb } from '@/components/editor/breadcrumb';
import { UnsupportedFileView } from '@/components/editor/unsupported-file-view';
import { useEditor, TOGGLEABLE_PREVIEW_KINDS } from '@/state/editor';
import { useSettings } from '@/state/settings';
import { useSessionRestore } from '@/lib/session-restore';
import { COMMAND_BY_ID, effectiveKey, displayKey } from '@/lib/commands';
import { Skeleton } from '@/components/ui/skeleton';
import { TerminalPane } from '@/components/terminal/lazy-terminal-pane';
import { Logo } from '@/components/logo';
import { Doodle } from '@/components/ui/ink';
import { cn } from '@/lib/utils';

const _monacoImport = import('@/components/editor/monaco-editor');
const MonacoEditor   = React.lazy(() => _monacoImport);

// Cross-pane tab drag-drop: module-level capture-phase listeners.
//
// WHY module-level (not useEffect): avoids React lifecycle timing issues with
// conditional renders — the listeners are always present from first module load.
//
// WHY capture phase + stopImmediatePropagation:
//   Monaco registers its own capture dragstart/dragover/drop listeners that call
//   e.preventDefault() on non-Monaco drags, silently cancelling them (spec: a
//   cancelled dragstart fires no dragend). Since our IIFE registers before Monaco
//   mounts, our capture listeners fire first, letting us stopImmediatePropagation
//   before Monaco can interfere.
//
// WHY window.__rusticTabDrag instead of dataTransfer.types:
//   WebView2 strips custom MIME types from dataTransfer.types during drag events,
//   so types.includes('application/x-rustic-tab') returns false. We use a plain
//   global variable instead, which is reliable across all events.
(function registerTabDragListeners() {
  if (window.__rusticDnDCleanup) window.__rusticDnDCleanup();

  const paneOf = (t) => t?.closest?.('[data-rustic-pane-id]');
  const tabOf  = (t) => t?.closest?.('[data-tab-id]');

  const onDragStart = (e) => {
    const tab  = tabOf(e.target);
    const pane = paneOf(e.target);
    if (!tab || !pane) return;
    const drag = { tabId: tab.dataset.tabId, fromGroupId: pane.dataset.rusticPaneId };
    window.__rusticTabDrag = drag;
    e.dataTransfer.effectAllowed = 'move';
    e.dataTransfer.setData('application/x-rustic-tab', JSON.stringify(drag));
    e.stopImmediatePropagation();
  };

  const onDragEnd = () => { window.__rusticTabDrag = null; };

  const onDragEnter = (e) => {
    const drag = window.__rusticTabDrag;
    if (!drag) return;
    const pane = paneOf(e.target);
    if (!pane || pane.dataset.rusticPaneId === drag.fromGroupId) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
  };

  const onDragOver = (e) => {
    const drag = window.__rusticTabDrag;
    if (!drag) return;
    const pane = paneOf(e.target);
    if (!pane || pane.dataset.rusticPaneId === drag.fromGroupId) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    if (e.dataTransfer) e.dataTransfer.dropEffect = 'move';
  };

  const onDrop = (e) => {
    const drag = window.__rusticTabDrag;
    if (!drag) return;
    const pane = paneOf(e.target);
    if (!pane || pane.dataset.rusticPaneId === drag.fromGroupId) return;
    e.preventDefault();
    e.stopImmediatePropagation();
    useEditor.getState().moveTabToGroup(drag.tabId, drag.fromGroupId, pane.dataset.rusticPaneId, null);
    useEditor.getState().setActiveGroup(pane.dataset.rusticPaneId);
  };

  document.addEventListener('dragstart', onDragStart, true);
  document.addEventListener('dragend',   onDragEnd,   true);
  document.addEventListener('dragenter', onDragEnter, true);
  document.addEventListener('dragover',  onDragOver,  true);
  document.addEventListener('drop',      onDrop,      true);

  window.__rusticDnDCleanup = () => {
    document.removeEventListener('dragstart', onDragStart, true);
    document.removeEventListener('dragend',   onDragEnd,   true);
    document.removeEventListener('dragenter', onDragEnter, true);
    document.removeEventListener('dragover',  onDragOver,  true);
    document.removeEventListener('drop',      onDrop,      true);
  };
}());
const MarkdownPreview = React.lazy(() => import('@/components/editor/previews/markdown-preview'));
const ImagePreview    = React.lazy(() => import('@/components/editor/previews/image-preview'));
const PdfPreview      = React.lazy(() => import('@/components/editor/previews/pdf-preview'));
const SvgPreview      = React.lazy(() => import('@/components/editor/previews/svg-preview'));
const MermaidPreview  = React.lazy(() => import('@/components/editor/previews/mermaid-preview'));
const HtmlPreview     = React.lazy(() => import('@/components/editor/previews/html-preview'));
const VideoPreview    = React.lazy(() => import('@/components/editor/previews/video-preview'));
const AudioPreview    = React.lazy(() => import('@/components/editor/previews/audio-preview'));
const DocxPreview     = React.lazy(() => import('@/components/editor/previews/docx-preview'));
const XlsxPreview     = React.lazy(() => import('@/components/editor/previews/xlsx-preview'));
const NotebookPreview = React.lazy(() => import('@/components/editor/previews/notebook-preview'));
const HexPreview      = React.lazy(() => import('@/components/editor/previews/hex-preview'));
const DecodedImagePreview = React.lazy(() => import('@/components/editor/previews/decoded-image-preview'));
const FontPreview     = React.lazy(() => import('@/components/editor/previews/font-preview'));
const ArchivePreview  = React.lazy(() => import('@/components/editor/previews/archive-preview'));
const SqlitePreview   = React.lazy(() => import('@/components/editor/previews/sqlite-preview'));
const PptxPreview     = React.lazy(() => import('@/components/editor/previews/pptx-preview'));
const ModelPreview    = React.lazy(() => import('@/components/editor/previews/model-preview'));
const FilmPreview     = React.lazy(() => import('@/components/editor/previews/film-preview'));
const DiffView        = React.lazy(() => import('@/components/scm/diff-view'));

const HTML_VIEW_MODES = [
  { id: 'edit', label: 'Edit', title: 'Edit source', Icon: Code2 },
  { id: 'preview', label: 'Preview', title: 'Open preview (scripts do not run)', Icon: Eye },
  { id: 'film', label: 'Film', title: 'Film view: runs this page\'s own scripts in a sandbox and scrubs window.render(t)', Icon: Clapperboard },
];

/** Edit ⇄ Preview toggle for markdown/svg/html tabs, shown in the breadcrumb bar beside Reveal. HTML tabs also get Film. */
function ViewModeToggle({ tab, groupId }) {
  const setTabViewMode = useEditor((s) => s.setTabViewMode);
  const mode = tab.viewMode ?? 'edit';
  if (tab.kind === 'html') {
    return (
      <div className="flex items-center gap-0.5" role="group" aria-label="View mode">
        {HTML_VIEW_MODES.map(({ id, label, title, Icon }) => (
          <button
            key={id}
            onClick={() => setTabViewMode(tab.id, groupId, id)}
            aria-pressed={mode === id}
            title={title}
            className={cn(
              'flex h-6 items-center gap-1 rounded px-1.5 text-xs text-muted-foreground hover:bg-muted hover:text-foreground',
              mode === id && 'bg-muted text-foreground',
            )}
          >
            <Icon className="size-3.5" />
            {label}
          </button>
        ))}
      </div>
    );
  }
  const isPreview = mode === 'preview';
  const next = isPreview ? 'edit' : 'preview';
  return (
    <button
      onClick={() => setTabViewMode(tab.id, groupId, next)}
      className="flex h-6 items-center gap-1 rounded px-1.5 text-xs text-muted-foreground hover:bg-muted hover:text-foreground"
      title={isPreview ? 'Edit source' : 'Open preview'}
      aria-label={isPreview ? 'Edit source' : 'Open preview'}
    >
      {isPreview ? <Code2 className="size-3.5" /> : <Eye className="size-3.5" />}
      {isPreview ? 'Edit' : 'Preview'}
    </button>
  );
}

function PaneFallback() {
  return (
    <div className="flex h-full w-full flex-col gap-2 p-6">
      <Skeleton className="h-5 w-1/3" />
      <Skeleton className="h-4 w-2/3" />
      <Skeleton className="h-4 w-1/2" />
    </div>
  );
}

function EmptyState() {
  // Watermark + actionable shortcut hints. Hints derive from the command
  // registry so they always show the user's actual (possibly remapped) keys.
  const keybindings = useSettings((s) => s.settings?.keybindings);
  const hints = useMemo(
    () =>
      ['quickOpen.show', 'terminal.new', 'help.showKeyboardShortcuts']
        .map((id) => {
          const cmd = COMMAND_BY_ID[id];
          const key = effectiveKey(id, keybindings);
          return cmd?.run && key
            ? { id, label: cmd.label, kbd: displayKey(key), run: cmd.run }
            : null;
        })
        .filter(Boolean),
    [keybindings],
  );
  const restoring = useSessionRestore((s) => s.restoring);
  if (restoring) {
    return (
      <div className="flex h-full w-full flex-1 flex-col items-center justify-center gap-6" role="status" aria-live="polite">
        <Logo className="pointer-events-none size-48 animate-pulse opacity-20 select-none" />
        <div className="flex items-center gap-2 text-xs text-muted-foreground">
          <Loader2 className="size-3.5 animate-spin" />
          Restoring your last session…
        </div>
      </div>
    );
  }
  return (
    <div className="flex h-full w-full flex-1 flex-col items-center justify-center gap-8">
      <div className="relative">
        <Logo className="pointer-events-none size-48 opacity-20 select-none" />
        <Doodle name="paper-plane" size={56} className="pointer-events-none absolute -right-10 -top-4" />
        <Doodle name="sparkle" size={30} className="pointer-events-none absolute -left-6 bottom-2" />
      </div>
      <div className="flex flex-col gap-1">
        {hints.map((h) => (
          <button
            key={h.id}
            onClick={() => h.run()}
            className="flex items-center justify-between gap-10 rounded-md px-3 py-1 text-[12px] text-muted-foreground/80 transition-colors hover:bg-accent/30 hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring/60"
          >
            <span>{h.label}</span>
            <kbd className="rounded border border-border/60 bg-muted/40 px-1.5 py-0.5 font-mono text-[10px]">
              {h.kbd}
            </kbd>
          </button>
        ))}
      </div>
    </div>
  );
}

const CODE_FREE_KINDS = new Set([
  'markdown', 'image', 'pdf', 'svg', 'mermaid', 'html', 'video', 'audio', 'docx', 'xlsx',
  'notebook', 'hex', 'decoded-image', 'font', 'archive', 'sqlite', 'pptx', 'model3d', 'diff',
  'unsupported',
]);

/** Whether a tab renders in the shared Monaco code editor (kept mounted across code tabs). */
function isCodeView(tab) {
  if (TOGGLEABLE_PREVIEW_KINDS.has(tab.kind) && (tab.viewMode ?? 'edit') === 'edit') return true;
  return !CODE_FREE_KINDS.has(tab.kind);
}

function ActiveView({ tab }) {
  // Toggleable text-backed previews (markdown/svg/html) default to the Monaco
  // editor and only render their preview when the user flips viewMode.
  if (TOGGLEABLE_PREVIEW_KINDS.has(tab.kind) && (tab.viewMode ?? 'edit') === 'edit') {
    return <MonacoEditor tab={tab} />;
  }
  if (tab.kind === 'html' && tab.viewMode === 'film') {
    return <FilmPreview tab={tab} />;
  }
  switch (tab.kind) {
    case 'markdown': return <MarkdownPreview tab={tab} />;
    case 'image':    return <ImagePreview tab={tab} />;
    case 'pdf':      return <PdfPreview tab={tab} />;
    case 'svg':      return <SvgPreview tab={tab} />;
    case 'mermaid':  return <MermaidPreview tab={tab} />;
    case 'html':     return <HtmlPreview tab={tab} />;
    case 'video':    return <VideoPreview tab={tab} />;
    case 'audio':    return <AudioPreview tab={tab} />;
    case 'docx':     return <DocxPreview tab={tab} />;
    case 'xlsx':     return <XlsxPreview tab={tab} />;
    case 'notebook': return <NotebookPreview tab={tab} />;
    case 'hex':      return <HexPreview tab={tab} />;
    case 'decoded-image': return <DecodedImagePreview tab={tab} />;
    case 'font':     return <FontPreview tab={tab} />;
    case 'archive':  return <ArchivePreview tab={tab} />;
    case 'sqlite':   return <SqlitePreview tab={tab} />;
    case 'pptx':     return <PptxPreview tab={tab} />;
    case 'model3d':  return <ModelPreview tab={tab} />;
    case 'diff':     return <DiffView file={tab.diff} />;
    case 'unsupported': return <UnsupportedFileView tab={tab} />;
    default:         return <MonacoEditor tab={tab} />;
  }
}

export default function EditorPane({ groupId }) {
  const group           = useEditor((s) => (s.groups ?? []).find(g => g.id === groupId));
  const activeGroupId   = useEditor((s) => s.activeGroupId);
  const setActiveGroup  = useEditor((s) => s.setActiveGroup);
  const openFileInGroup = useEditor((s) => s.openFileInGroup);

  const [isFileDragOver, setIsFileDragOver] = useState(false);

  // Ctrl+W: ref-counted so only one global listener exists across all panes.
  useEffect(() => {
    if (typeof window.__rusticCtrlWCount === 'undefined') window.__rusticCtrlWCount = 0;
    window.__rusticCtrlWCount += 1;
    if (window.__rusticCtrlWCount === 1) {
      window.__rusticCtrlWHandler = (e) => {
        if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'w') {
          const { groups, activeGroupId, closeTabInGroup } = useEditor.getState();
          const ag = (groups ?? []).find(g => g.id === activeGroupId);
          if (ag?.activeId) { e.preventDefault(); closeTabInGroup(ag.activeId, ag.id); }
        }
      };
      window.addEventListener('keydown', window.__rusticCtrlWHandler);
    }
    return () => {
      window.__rusticCtrlWCount -= 1;
      if (window.__rusticCtrlWCount === 0) {
        window.removeEventListener('keydown', window.__rusticCtrlWHandler);
        delete window.__rusticCtrlWHandler;
      }
    };
  // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  if (!group) return null;

  const { tabs, activeId } = group;
  const active = tabs.find(t => t.id === activeId) ?? null;
  const isThisPaneFocused = activeGroupId === groupId;

  // ── File drag (from explorer) ────────────────────────────────────────────
  const handleDragOver = (e) => {
    const types = [...(e.dataTransfer?.types ?? [])];
    if (types.includes('application/x-rustic-file') || types.includes('text/plain')) {
      e.preventDefault();
      e.dataTransfer.dropEffect = 'copy';
      setIsFileDragOver(true);
    }
  };
  const handleDrop = (e) => {
    e.preventDefault();
    setIsFileDragOver(false);
    const path = e.dataTransfer.getData('application/x-rustic-file') || e.dataTransfer.getData('text/plain');
    if (path?.trim()) {
      openFileInGroup(path.trim(), groupId);
      setActiveGroup(groupId);
    }
  };
  const handlePaneDragLeave = (e) => {
    if (!e.currentTarget.contains(e.relatedTarget)) setIsFileDragOver(false);
  };

  const terminalTabs     = tabs.filter(t => t.kind === 'terminal');
  const isTerminalActive = active?.kind === 'terminal';

  return (
    <div
      data-rustic-pane-id={groupId}
      className={cn(
        'flex h-full w-full flex-col bg-background',
        isThisPaneFocused && 'ring-1 ring-inset ring-primary/15'
      )}
      onMouseDown={() => setActiveGroup(groupId)}
      onDragOver={handleDragOver}
      onDragLeave={handlePaneDragLeave}
      onDrop={handleDrop}
    >
      <TabBar groupId={groupId} />
      {active?.path && active.kind !== 'diff' && active.kind !== 'terminal' && (
        <Breadcrumb
          tab={active}
          actions={
            TOGGLEABLE_PREVIEW_KINDS.has(active.kind) ? (
              <ViewModeToggle tab={active} groupId={groupId} />
            ) : null
          }
        />
      )}

      <div className="relative flex-1 overflow-hidden">
        {/* File drag-over indicator */}
        {isFileDragOver && (
          <div className="pointer-events-none absolute inset-0 z-30 flex items-center justify-center rounded border-2 border-dashed border-primary/50 bg-primary/5">
            <span className="rounded-md bg-background/80 px-3 py-1.5 text-xs font-medium text-primary backdrop-blur-sm">
              Drop to open here
            </span>
          </div>
        )}

        {/* Terminal panes — always mounted to preserve PTY session state */}
        {terminalTabs.map(t => (
          <div key={t.id} className={cn('absolute inset-0', t.id === activeId ? 'z-10 block' : 'hidden')}>
            <TerminalPane sessionId={t.terminalSessionId} active={t.id === activeId} />
          </div>
        ))}

        {/* Non-terminal content */}
        {!isTerminalActive && (
          active ? (
            <div className="absolute inset-0">
              <Suspense fallback={<PaneFallback />}>
                <ActiveView key={isCodeView(active) ? 'code' : active.id} tab={active} />
              </Suspense>
            </div>
          ) : (
            <EmptyState />
          )
        )}
      </div>
    </div>
  );
}
